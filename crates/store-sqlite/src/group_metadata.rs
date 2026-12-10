use super::*;
use silian_kernel::SharedGroupBrief;
use std::collections::BTreeSet;

/// Persisted OneBot group metadata record (`v22` `group_metadata` table).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupMetadataRecord {
    pub route_instance: String,
    pub self_id: String,
    pub group_id: String,
    pub group_name: String,
    pub aliases: Vec<String>,
    pub member_count: Option<u32>,
    pub updated_at: i64,
    pub updated_by: String,
}

fn sanitize_group_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
                )
        })
        .collect();
    cleaned.trim().chars().take(120).collect()
}

fn sanitize_aliases(aliases: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in aliases {
        let cleaned = sanitize_group_name(raw);
        if !cleaned.is_empty() && seen.insert(cleaned.to_lowercase()) {
            out.push(cleaned);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

fn parse_aliases_json(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw)
        .map(|v| sanitize_aliases(&v))
        .unwrap_or_default()
}

/// Extract `(route_instance, self_id, group_id)` for a group conversation from `conversation_routes`
/// or by parsing canonical `onebot:<instance>:<self_id>:group:<group_id>` format.
pub(crate) fn resolve_group_route_key_in_tx(
    tx: &Transaction,
    conv: &str,
) -> Result<Option<(String, String, String)>, Error> {
    let from_table: Option<(String, String, String)> = db(tx
        .query_row(
            "select route_instance, self_id, peer_id from conversation_routes
             where conversation=?1 and peer_kind='group'",
            [conv],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional())?;
    if let Some((ri, sid, gid)) = from_table
        && !gid.trim().is_empty()
    {
        return Ok(Some((ri, sid, gid)));
    }
    if let Some(rest) = conv.strip_prefix("onebot:") {
        let parts: Vec<&str> = rest.splitn(4, ':').collect();
        if let [ri, sid, "group", gid] = parts.as_slice()
            && !gid.trim().is_empty()
        {
            return Ok(Some((
                (*ri).to_owned(),
                (*sid).to_owned(),
                (*gid).to_owned(),
            )));
        }
    }
    Ok(None)
}

pub(crate) fn lookup_group_metadata_by_key_in_tx(
    tx: &Transaction,
    route_instance: &str,
    self_id: &str,
    group_id: &str,
) -> Result<Option<GroupMetadataRecord>, Error> {
    let row: Option<(String, String, Option<i64>, i64, String)> = db(tx
        .query_row(
            "select group_name, aliases_json, member_count, updated_at, updated_by
             from group_metadata
             where route_instance=?1 and self_id=?2 and group_id=?3",
            params![route_instance, self_id, group_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional())?;
    Ok(row.map(
        |(group_name, aliases_json, member_count, updated_at, updated_by)| GroupMetadataRecord {
            route_instance: route_instance.to_owned(),
            self_id: self_id.to_owned(),
            group_id: group_id.to_owned(),
            group_name,
            aliases: parse_aliases_json(&aliases_json),
            member_count: member_count.and_then(|n| u32::try_from(n).ok()),
            updated_at,
            updated_by,
        },
    ))
}

pub(crate) fn lookup_group_metadata_in_tx(
    tx: &Transaction,
    conv: &str,
) -> Result<Option<GroupMetadataRecord>, Error> {
    let Some((ri, sid, gid)) = resolve_group_route_key_in_tx(tx, conv)? else {
        return Ok(None);
    };
    lookup_group_metadata_by_key_in_tx(tx, &ri, &sid, &gid)
}

/// Format a human-readable group provenance label for recalled group facts:
/// `群:<group_name>` when known, otherwise `群:<group_id>` (or `群:<conv>`).
pub(crate) fn format_group_room_label_in_tx(
    tx: &Transaction,
    conv: &str,
) -> Result<Option<String>, Error> {
    let trimmed = conv.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Some((ri, sid, gid)) = resolve_group_route_key_in_tx(tx, trimmed)? {
        if let Some(meta) = lookup_group_metadata_by_key_in_tx(tx, &ri, &sid, &gid)? {
            let name = meta.group_name.trim();
            if !name.is_empty() {
                return Ok(Some(format!("群:{name}")));
            }
        }
        return Ok(Some(format!("群:{gid}")));
    }
    Ok(Some(format!("群:{trimmed}")))
}

/// Format `cross_chat_context` room label: prefer `group_metadata.group_name`, fallback to `group:<id>`.
pub(crate) fn format_cross_chat_room_label_in_tx(
    tx: &Transaction,
    conv: &str,
    fallback_peer_id: &str,
) -> Result<String, Error> {
    if let Some(meta) = lookup_group_metadata_in_tx(tx, conv)? {
        let name = meta.group_name.trim();
        if !name.is_empty() {
            return Ok(name.to_owned());
        }
    }
    Ok(format!("group:{fallback_peer_id}"))
}

/// Load the bounded L4 `shared_groups` directory strictly from verified `recall_rooms`
/// (excluding `audience` itself and non-group rooms). Never queries unauthorized groups.
pub(crate) fn load_shared_groups_in_tx(
    tx: &Transaction,
    recall_rooms: &[String],
    audience: &str,
    max_groups: usize,
) -> Result<Vec<SharedGroupBrief>, Error> {
    if max_groups == 0 {
        return Ok(Vec::new());
    }
    let mut out: Vec<SharedGroupBrief> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for room in recall_rooms {
        if room == audience {
            continue;
        }
        let conv_kind: Option<String> = db(tx
            .query_row("select kind from conversations where id=?1", [room], |r| {
                r.get(0)
            })
            .optional())?;
        if conv_kind.as_deref() != Some("group") {
            continue;
        }
        let (group_id, group_name, aliases) =
            if let Some((ri, sid, gid)) = resolve_group_route_key_in_tx(tx, room)? {
                let meta = lookup_group_metadata_by_key_in_tx(tx, &ri, &sid, &gid)?;
                let (name, al) = meta
                    .map(|m| (m.group_name, m.aliases))
                    .unwrap_or_else(|| (String::new(), Vec::new()));
                (gid, name, al)
            } else {
                (room.clone(), String::new(), Vec::new())
            };
        if !seen_ids.insert(group_id.clone()) {
            continue;
        }
        out.push(SharedGroupBrief {
            group_id,
            group_name,
            aliases,
        });
    }
    out.sort_by(|a, b| a.group_id.cmp(&b.group_id));
    out.truncate(max_groups);
    Ok(out)
}

/// Match an optional `memory_search(group=...)` filter strictly within authorized `recall_rooms`.
/// Substring-matches (case-insensitive) against `group_name`, `aliases`, `group_id`, or room id.
/// Never touches or reveals any group outside `recall_rooms`.
pub(crate) fn resolve_matching_group_rooms_in_tx(
    tx: &Transaction,
    recall_rooms: &[String],
    group_filter: &str,
) -> Result<Vec<String>, Error> {
    let needle = group_filter.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let mut matched = Vec::new();
    for room in recall_rooms {
        let conv_kind: Option<String> = db(tx
            .query_row("select kind from conversations where id=?1", [room], |r| {
                r.get(0)
            })
            .optional())?;
        if conv_kind.as_deref() != Some("group") {
            continue;
        }
        let mut is_match = room.to_lowercase().contains(&needle);
        if !is_match && let Some((ri, sid, gid)) = resolve_group_route_key_in_tx(tx, room)? {
            if gid.to_lowercase().contains(&needle) {
                is_match = true;
            } else if let Some(meta) = lookup_group_metadata_by_key_in_tx(tx, &ri, &sid, &gid)?
                && ((!meta.group_name.trim().is_empty()
                    && meta.group_name.to_lowercase().contains(&needle))
                    || meta
                        .aliases
                        .iter()
                        .any(|a| !a.trim().is_empty() && a.to_lowercase().contains(&needle)))
            {
                is_match = true;
            }
        }
        if is_match && !matched.contains(room) {
            matched.push(room.clone());
        }
    }
    Ok(matched)
}

impl Store {
    /// Insert or update cached group metadata (`group_name`, optional `member_count`).
    /// Preserves existing `aliases_json` and never overwrites a non-empty `group_name` with blank.
    pub fn upsert_group_metadata(
        &self,
        route: &Route,
        group_id: &str,
        group_name: &str,
        member_count: Option<u32>,
        updated_by: &str,
        now: i64,
    ) -> Result<(), Error> {
        let gid = group_id.trim();
        if gid.is_empty() {
            return Err(Error::Invalid);
        }
        let clean_name = sanitize_group_name(group_name);
        let mc_i64 = member_count.map(i64::from);
        let by = if updated_by.trim().is_empty() {
            "onebot"
        } else {
            updated_by.trim()
        };
        self.write(|tx| {
            db(tx.execute(
                "insert into group_metadata(
                    route_instance, self_id, group_id, group_name, aliases_json, member_count, updated_at, updated_by
                 ) values(?1, ?2, ?3, ?4, '[]', ?5, ?6, ?7)
                 on conflict(route_instance, self_id, group_id) do update set
                    group_name = case when excluded.group_name != '' then excluded.group_name else group_metadata.group_name end,
                    member_count = coalesce(excluded.member_count, group_metadata.member_count),
                    updated_at = excluded.updated_at,
                    updated_by = excluded.updated_by",
                params![route.instance, route.self_id, gid, clean_name, mc_i64, now, by],
            ))?;
            Ok(())
        })
    }

    /// Set custom aliases for a group (creating the `group_metadata` row if absent).
    pub fn set_group_aliases(
        &self,
        route: &Route,
        group_id: &str,
        aliases: &[String],
        updated_by: &str,
        now: i64,
    ) -> Result<(), Error> {
        let gid = group_id.trim();
        if gid.is_empty() {
            return Err(Error::Invalid);
        }
        let cleaned = sanitize_aliases(aliases);
        let aliases_json = serde_json::to_string(&cleaned).map_err(|_| Error::Invalid)?;
        let by = if updated_by.trim().is_empty() {
            "admin"
        } else {
            updated_by.trim()
        };
        self.write(|tx| {
            db(tx.execute(
                "insert into group_metadata(
                    route_instance, self_id, group_id, group_name, aliases_json, member_count, updated_at, updated_by
                 ) values(?1, ?2, ?3, '', ?4, null, ?5, ?6)
                 on conflict(route_instance, self_id, group_id) do update set
                    aliases_json = excluded.aliases_json,
                    updated_at = excluded.updated_at,
                    updated_by = excluded.updated_by",
                params![route.instance, route.self_id, gid, aliases_json, now, by],
            ))?;
            Ok(())
        })
    }

    /// Returns true if `group_metadata` already stores a non-empty `group_name` for `(route, group_id)`.
    pub fn has_group_name(&self, route: &Route, group_id: &str) -> bool {
        let Ok(conn) = self.db.lock() else {
            return false;
        };
        conn.query_row(
            "select exists(
                select 1 from group_metadata
                where route_instance=?1 and self_id=?2 and group_id=?3
                  and length(trim(group_name)) > 0
             )",
            params![route.instance, route.self_id, group_id],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
    }

    /// Query `group_metadata` by `(route, group_id)`.
    pub fn get_group_metadata(
        &self,
        route: &Route,
        group_id: &str,
    ) -> Result<Option<GroupMetadataRecord>, Error> {
        let mut conn = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(conn.transaction())?;
        lookup_group_metadata_by_key_in_tx(&tx, &route.instance, &route.self_id, group_id)
    }

    /// Query `group_metadata` by `conversation_id` (e.g. `onebot:qq:9000:group:2001`).
    pub fn get_group_metadata_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<GroupMetadataRecord>, Error> {
        let mut conn = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(conn.transaction())?;
        lookup_group_metadata_in_tx(&tx, conversation_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use silian_kernel::{
        CallContext, CallMeta, CheckedDecision, DecisionStore, DeliberateInput, EndpointPolicy,
        ExpressDraft, ExpressInput, Intent, LimitsPolicy, ModelError, OverflowPolicy, Proposal,
        RecallSubQuery, ReflectInput, ReflectOutput, ReviewDecision, ReviewInput, Role,
        RoleGateway, RoleResult, SummarizeInput, SummarizeOutput, ToolWireMode, WireMessage,
        run_turn,
    };

    const T0: i64 = 1_763_632_800_000; // 2025-11-20 18:00+08:00

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("silian-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct EchoGateway {
        reply: String,
        limits: LimitsPolicy,
        policy: EndpointPolicy,
    }

    impl EchoGateway {
        fn new(reply: &str) -> Self {
            Self {
                reply: reply.to_owned(),
                limits: LimitsPolicy::default(),
                policy: EndpointPolicy {
                    role: Role::Express,
                    provider_id: "test-echo".into(),
                    model: "test-echo".into(),
                    allow_private: true,
                    timeout_ms: 10_000,
                    max_output_tokens: 512,
                    max_context_tokens: 8192,
                    context_window_source: "explicit".into(),
                    reasoning_effort: None,
                    temperature: None,
                    top_p: None,
                    context_overflow: OverflowPolicy::TruncateRounds,
                    keep_recent_rounds: 2,
                    adapter_version: "test-v1".into(),
                    custom_header_names: Vec::new(),
                    custom_extra_body_keys: Vec::new(),
                    tool_mode: ToolWireMode::Json,
                },
            }
        }
    }

    impl RoleGateway for EchoGateway {
        fn limits(&self) -> &LimitsPolicy {
            &self.limits
        }
        fn policy(&self, _role: Role) -> &EndpointPolicy {
            &self.policy
        }
        fn deliberate(
            &self,
            _cx: &CallContext,
            input: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            let fids: Vec<String> = input.facts.iter().map(|f| f.id.clone()).collect();
            Ok(RoleResult {
                value: Proposal::Decide {
                    intent: Intent::Answer {},
                    fact_ids: fids,
                    target_speaker_id: None,
                    stance_hint: silian_kernel::StanceHint::Normal,
                    chat_hold: Default::default(),
                },
                meta: CallMeta::default(),
            })
        }
        fn express(
            &self,
            _cx: &CallContext,
            _input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            Ok(RoleResult {
                value: ExpressDraft {
                    text: self.reply.clone(),
                },
                meta: CallMeta::default(),
            })
        }
        fn review(
            &self,
            _cx: &CallContext,
            _input: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            Ok(RoleResult {
                value: ReviewDecision {
                    allow: true,
                    reason: None,
                    reject_code: silian_kernel::ReviewRejectCode::None,
                },
                meta: CallMeta::default(),
            })
        }
        fn summarize(
            &self,
            _cx: &CallContext,
            _input: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            Ok(RoleResult {
                value: SummarizeOutput {
                    text: "摘要".into(),
                    evidence_ids: Vec::new(),
                    key_facts: Vec::new(),
                    topics: Vec::new(),
                },
                meta: CallMeta::default(),
            })
        }
        fn reflect(
            &self,
            _cx: &CallContext,
            _input: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            Ok(RoleResult {
                value: ReflectOutput::default(),
                meta: CallMeta::default(),
            })
        }
    }

    fn setup_onebot_store_with_batching(
        tag: &str,
        groups: &[&str],
        batching: ChatBatchingConfig,
    ) -> (std::path::PathBuf, Store, Origin) {
        let dir = temp_dir(tag);
        let store = Store::open(&dir).unwrap();
        let route = Route {
            instance: "qq-ws-a".into(),
            self_id: "9000".into(),
        };
        let origin = Origin {
            route: route.clone(),
            generation: 1,
        };
        let gvec: Vec<String> = groups.iter().map(|s| (*s).to_owned()).collect();
        store
            .configure_onebot_route_with_access(
                route,
                &["1001".into()],
                true,
                &["1001".into(), "1002".into()],
                &gvec,
                false,
                0,
                batching,
            )
            .unwrap();
        store.on_connection_ready(&origin, T0).unwrap();
        (dir, store, origin)
    }

    fn setup_onebot_store(tag: &str, groups: &[&str]) -> (std::path::PathBuf, Store, Origin) {
        setup_onebot_store_with_batching(tag, groups, ChatBatchingConfig::default())
    }

    #[test]
    fn v21_to_v22_migration_reopen_and_sealed_tail_restore() {
        let dir = temp_dir("v22-mig");
        let backup = temp_dir("v22-mig-bak");
        let tail_dir = temp_dir("v22-mig-tail");
        let restored_parent = temp_dir("v22-mig-restored");

        // 1. Construct a real v21 database on disk.
        {
            let conn = Connection::open(dir.join("silian.db")).unwrap();
            conn.execute_batch(include_str!("schema.sql")).unwrap();
            conn.execute_batch(include_str!("v2.sql")).unwrap();
            {
                let mut c = Connection::open(dir.join("silian.db")).unwrap();
                let tx = c.transaction().unwrap();
                history::baseline(&tx).unwrap();
                tx.commit().unwrap();
            }
            for (ver, sql) in [
                (3, include_str!("v3.sql")),
                (4, include_str!("v4.sql")),
                (5, include_str!("v5.sql")),
                (6, include_str!("v6.sql")),
                (7, include_str!("v7.sql")),
                (8, include_str!("v8.sql")),
                (9, include_str!("v9.sql")),
                (10, include_str!("v10.sql")),
                (11, include_str!("v11.sql")),
                (12, include_str!("v12.sql")),
                (13, include_str!("v13.sql")),
                (14, include_str!("v14.sql")),
                (15, include_str!("v15.sql")),
                (16, include_str!("v16.sql")),
                (17, include_str!("v17.sql")),
                (18, include_str!("v18.sql")),
                (19, include_str!("v19.sql")),
                (20, include_str!("v20.sql")),
                (21, include_str!("v21.sql")),
            ] {
                let mut c = Connection::open(dir.join("silian.db")).unwrap();
                let tx = c.transaction().unwrap();
                tx.execute_batch(sql).unwrap();
                decision::append(
                    &tx,
                    serde_json::json!({"migration": ver, "instance": "seed"}),
                )
                .unwrap();
                tx.commit().unwrap();
            }
            let cur: i64 = conn
                .query_row("pragma user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(cur, 21);
        }

        // Keep v21 backup snapshot before upgrade.
        std::fs::copy(dir.join("silian.db"), backup.join("silian.db")).unwrap();

        // 2. Open with Store -> upgrades losslessly to v22.
        let route = Route {
            instance: "qq-v22".into(),
            self_id: "9000".into(),
        };
        {
            let store = Store::open(&dir).unwrap();
            let ver: i64 = store
                .db
                .lock()
                .unwrap()
                .query_row("pragma user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);
            assert_eq!(ver, CURRENT_SCHEMA_VERSION);

            store
                .upsert_group_metadata(
                    &route,
                    "973161634",
                    "相亲相爱一家原",
                    Some(42),
                    "onebot",
                    T0,
                )
                .unwrap();
            store
                .set_group_aliases(&route, "973161634", &["一家原".into()], "admin", T0 + 10)
                .unwrap();
            store
                .write(|tx| {
                    decision::record_event_origin_in_tx(
                        tx,
                        "msg-cmd-1",
                        Some("in-cmd-1"),
                        ReplyOrigin::Command,
                        T0 + 20,
                    )
                })
                .unwrap();
        }

        // 3. Reopen v22 DB cleanly and verify persisted rows survive.
        {
            let reopened = Store::open(&dir).unwrap();
            let meta = reopened
                .get_group_metadata(&route, "973161634")
                .unwrap()
                .expect("group_metadata must persist across reopen");
            assert_eq!(meta.group_name, "相亲相爱一家原");
            assert_eq!(meta.aliases, vec!["一家原".to_owned()]);
            assert_eq!(meta.member_count, Some(42));
            let origin_str: String = reopened
                .db
                .lock()
                .unwrap()
                .query_row(
                    "select origin from event_origins where message_id='msg-cmd-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(origin_str, "command");
        }

        // 4. Seal tail and restore from v21 backup -> verifies V22_TABLES projection & replay!
        let tail_path = tail_dir.join("tail.json");
        let seal_path = tail_dir.join("seal.json");
        let seal = Store::seal_memory(&dir, Some(&tail_path)).unwrap();
        std::fs::write(&seal_path, seal).unwrap();

        let restored = restored_parent.join("db");
        Store::restore_memory(&restored, &backup, &tail_path, &seal_path).unwrap();
        let rstore = Store::open(&restored).unwrap();
        let restored_meta = rstore
            .get_group_metadata(&route, "973161634")
            .unwrap()
            .expect("group_metadata must survive v21->v22 restore");
        assert_eq!(restored_meta.group_name, "相亲相爱一家原");
        assert_eq!(restored_meta.aliases, vec!["一家原".to_owned()]);

        drop(rstore);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&backup);
        let _ = std::fs::remove_dir_all(&tail_dir);
        let _ = std::fs::remove_dir_all(&restored_parent);
    }

    #[test]
    fn ws_a_cross_group_room_label_acl_memory_search_and_shared_groups() {
        let (dir, store, origin) =
            setup_onebot_store("ws-a-groups", &["973161634", "88220011", "99999999"]);
        let gw = EchoGateway::new("收到啦。");

        // Group A (member 1001), Group B (member 1001), Group C (member 1002 ONLY - 1001 NOT member!)
        store
            .sync_group_members(&origin, "973161634", &["9000".into(), "1001".into()], T0)
            .unwrap();
        store
            .sync_group_members(&origin, "88220011", &["9000".into(), "1001".into()], T0)
            .unwrap();
        store
            .sync_group_members(&origin, "99999999", &["9000".into(), "1002".into()], T0)
            .unwrap();

        // Populate group metadata for A, B, and unauthorized C; leave an extra group D unnamed if needed.
        store
            .upsert_group_metadata(
                &origin.route,
                "973161634",
                "相亲相爱一家原",
                Some(20),
                "onebot",
                T0,
            )
            .unwrap();
        store
            .set_group_aliases(
                &origin.route,
                "973161634",
                &["一家原".into(), "原群".into()],
                "admin",
                T0,
            )
            .unwrap();
        store
            .upsert_group_metadata(
                &origin.route,
                "88220011",
                "游戏开黑群",
                Some(50),
                "onebot",
                T0,
            )
            .unwrap();
        store
            .upsert_group_metadata(
                &origin.route,
                "99999999",
                "秘密核心群",
                Some(5),
                "onebot",
                T0,
            )
            .unwrap();

        // Enable group_to_private cross-chat continuity.
        store
            .sync_global_social_from_config(
                &GlobalSocialConfig {
                    group_to_private_enabled: true,
                    max_group_to_private_items: 6,
                    group_to_private_window_ms: 3_600_000,
                    ..GlobalSocialConfig::default()
                },
                T0,
            )
            .unwrap();

        // Verify lookup by conversation_id works.
        let conv_a = origin
            .route
            .conversation_id(&Peer::Group("973161634".into()))
            .0;
        assert_eq!(
            store
                .get_group_metadata_by_conversation(&conv_a)
                .unwrap()
                .unwrap()
                .group_name,
            "相亲相爱一家原"
        );

        // 1. User 1001 speaks in Group A (verify current_group_name in group turn).
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group("973161634".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "m-ga-1".into(),
                    occurred_ms: T0 + 1_000,
                    segments: vec![Segment::Text("周末团本攻略记得带药".into())],
                },
                T0 + 1_000,
            )
            .unwrap();
        let va = store.begin_attempt(T0 + 2_000).unwrap().unwrap();
        assert_eq!(va.current_group_name.as_deref(), Some("相亲相爱一家原"));
        assert!(va.shared_groups.is_empty());
        run_turn(&store, &gw, &va, || Ok(T0 + 2_500)).unwrap();

        // 2. User 1001 speaks in Group B.
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group("88220011".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "m-gb-1".into(),
                    occurred_ms: T0 + 3_000,
                    segments: vec![Segment::Text("游戏团本周二例行维护公告".into())],
                },
                T0 + 3_000,
            )
            .unwrap();
        let vb = store.begin_attempt(T0 + 4_000).unwrap().unwrap();
        assert_eq!(vb.current_group_name.as_deref(), Some("游戏开黑群"));
        run_turn(&store, &gw, &vb, || Ok(T0 + 4_500)).unwrap();

        // 3. User 1002 speaks in Group C (unauthorized for 1001!).
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group("99999999".into()),
                    sender: "1002".into(),
                    sender_nick: Some("外人".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "m-gc-1".into(),
                    occurred_ms: T0 + 5_000,
                    segments: vec![Segment::Text("秘密核心群团本内部暗号X99".into())],
                },
                T0 + 5_000,
            )
            .unwrap();
        let vc = store.begin_attempt(T0 + 6_000).unwrap().unwrap();
        run_turn(&store, &gw, &vc, || Ok(T0 + 6_500)).unwrap();

        // 4. User 1001 sends private message asking about 团本.
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "m-dm-1".into(),
                    occurred_ms: T0 + 10_000,
                    segments: vec![Segment::Text("刚才团本聊了啥".into())],
                },
                T0 + 10_000,
            )
            .unwrap();
        let vdm = store.begin_attempt(T0 + 11_000).unwrap().unwrap();

        // 4a. shared_groups contains A & B, NEVER unauthorized C!
        let sg_ids: Vec<&str> = vdm
            .shared_groups
            .iter()
            .map(|g| g.group_id.as_str())
            .collect();
        assert!(sg_ids.contains(&"973161634"), "got {sg_ids:?}");
        assert!(sg_ids.contains(&"88220011"), "got {sg_ids:?}");
        assert!(
            !sg_ids.contains(&"99999999"),
            "unauthorized group C must NEVER appear in shared_groups: {sg_ids:?}"
        );
        let sg_a = vdm
            .shared_groups
            .iter()
            .find(|g| g.group_id == "973161634")
            .unwrap();
        assert_eq!(sg_a.group_name, "相亲相爱一家原");
        assert_eq!(sg_a.aliases, vec!["一家原".to_owned(), "原群".to_owned()]);

        // 4b. cross_chat_context uses group_metadata.group_name instead of bare group:<id>.
        assert!(
            vdm.cross_chat_context
                .iter()
                .any(|c| c.room_label == "相亲相爱一家原" && c.text.contains("带药")),
            "cross_chat_context should use group_name: {:?}",
            vdm.cross_chat_context
        );

        // 4c. Recalled group facts carry room_label = Some("群:相亲相爱一家原") / Some("群:游戏开黑群").
        let fact_a = vdm
            .candidate_facts
            .iter()
            .find(|f| f.text.contains("带药"))
            .expect("expected Group A fact in private recall");
        assert_eq!(fact_a.room_label.as_deref(), Some("群:相亲相爱一家原"));
        assert!(
            !vdm.candidate_facts
                .iter()
                .any(|f| f.text.contains("内部暗号X99")),
            "unauthorized Group C memory must never be recalled"
        );

        // 4d. memory_search(group="相亲相爱") hits ONLY Group A; alias "一家原" also hits Group A.
        let hits_a = store
            .execute_recall_subquery(
                &vdm,
                &RecallSubQuery::Search {
                    query: "团本".into(),
                    speaker_only: false,
                    after_ms: None,
                    before_ms: None,
                    group: Some("相亲相爱".into()),
                },
                &vdm.candidate_facts,
                T0 + 11_000,
            )
            .unwrap();
        assert_eq!(hits_a.len(), 1, "expected only Group A hit: {hits_a:?}");
        assert!(hits_a[0].text.contains("带药"));
        assert_eq!(hits_a[0].room_label.as_deref(), Some("群:相亲相爱一家原"));

        let hits_alias = store
            .execute_recall_subquery(
                &vdm,
                &RecallSubQuery::Search {
                    query: "团本".into(),
                    speaker_only: false,
                    after_ms: None,
                    before_ms: None,
                    group: Some("一家原".into()),
                },
                &vdm.candidate_facts,
                T0 + 11_000,
            )
            .unwrap();
        assert_eq!(hits_alias.len(), 1);
        assert!(hits_alias[0].text.contains("带药"));

        // 4e. memory_search(group="秘密核心") or group_id="99999999" returns EMPTY (strict ACL!).
        let hits_unauth = store
            .execute_recall_subquery(
                &vdm,
                &RecallSubQuery::Search {
                    query: "团本".into(),
                    speaker_only: false,
                    after_ms: None,
                    before_ms: None,
                    group: Some("秘密核心".into()),
                },
                &vdm.candidate_facts,
                T0 + 11_000,
            )
            .unwrap();
        assert!(
            hits_unauth.is_empty(),
            "unauthorized group filter must return empty, got {hits_unauth:?}"
        );
        let hits_unauth_id = store
            .execute_recall_subquery(
                &vdm,
                &RecallSubQuery::Search {
                    query: "团本".into(),
                    speaker_only: false,
                    after_ms: None,
                    before_ms: None,
                    group: Some("99999999".into()),
                },
                &vdm.candidate_facts,
                T0 + 11_000,
            )
            .unwrap();
        assert!(hits_unauth_id.is_empty());

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws_a_command_history_filter_and_batch_gap_and_vision_default() {
        // 1. VisionConfig::default() enables open-floor group images by default.
        let default_vision = VisionConfig::default();
        assert!(
            default_vision.allow_group_open_floor_images,
            "VisionConfig::default().allow_group_open_floor_images must be true"
        );

        let (dir, store, origin) = setup_onebot_store_with_batching(
            "ws-a-cmd-hist",
            &["2001"],
            ChatBatchingConfig {
                private_debounce_ms: 1_500,
                ..ChatBatchingConfig::default()
            },
        );
        store
            .sync_group_members(&origin, "2001", &["9000".into(), "1001".into()], T0)
            .unwrap();
        let gw = EchoGateway::new("今天天气不错呀。");

        // 2. Normal LLM chat round -> MUST appear in subsequent history_rounds.
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "h-chat-1".into(),
                    occurred_ms: T0 + 1_000,
                    segments: vec![Segment::Text("今天天气怎么样".into())],
                },
                T0 + 1_000,
            )
            .unwrap();
        let v1 = store.begin_attempt(T0 + 3_000).unwrap().unwrap();
        run_turn(&store, &gw, &v1, || Ok(T0 + 3_500)).unwrap();

        // 3. Command reply (`CheckedDecision::command_reply`) -> recorded as `command` in `event_origins`
        //    and MUST NOT appear (neither trigger nor reply) in subsequent `history_rounds`.
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "h-cmd-1".into(),
                    occurred_ms: T0 + 4_000,
                    segments: vec![Segment::Text("/mc status".into())],
                },
                T0 + 4_000,
            )
            .unwrap();
        let v2 = store.begin_attempt(T0 + 4_500).unwrap().unwrap();
        let cmd_commit = store
            .commit(
                &v2,
                &CheckedDecision::command_reply("MC bridge 连接失败：ECONNREFUSED".into()),
                T0 + 5_000,
            )
            .unwrap();
        let cmd_mid = cmd_commit.message.expect("command reply message id");
        let origin_val: String = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select origin from event_origins where message_id=?1",
                [&cmd_mid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(origin_val, "command");

        // 4. Legacy pre-v22 command input/reply (`#查询` without `event_origins` row) -> also filtered!
        let dm_conv = origin
            .route
            .conversation_id(&Peer::Private("1001".into()))
            .0;
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "h-legacy-cmd".into(),
                    occurred_ms: T0 + 6_000,
                    segments: vec![Segment::Text("#查询 某某角色".into())],
                },
                T0 + 6_000,
            )
            .unwrap();
        let v3 = store.begin_attempt(T0 + 8_000).unwrap().unwrap();
        let legacy_commit = store
            .commit(
                &v3,
                &CheckedDecision::command_reply("外部查询超时错误".into()),
                T0 + 8_500,
            )
            .unwrap();
        // Simulate pre-v22 row by deleting its event_origins entry.
        if let Some(lmid) = legacy_commit.message {
            store
                .write(|tx| {
                    db(tx.execute("delete from event_origins where message_id=?1", [&lmid]))?;
                    Ok(())
                })
                .unwrap();
        }
        // Also emit a debug notice directly.
        store
            .write(|tx| {
                decision::enqueue_debug_notice_in_tx(
                    tx,
                    &dm_conv,
                    None,
                    "内部调试诊断信息",
                    T0 + 9_000,
                )?;
                Ok(())
            })
            .unwrap();

        // 5. Open next normal chat turn AND batch two messages separated by 5 minutes (>= 180_000ms)
        //    to verify BOTH clean history_rounds AND delayed-batch gap annotation!
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "h-batch-1".into(),
                    occurred_ms: T0 + 10_000,
                    segments: vec![Segment::Text("刚吃完饭".into())],
                },
                T0 + 10_000,
            )
            .unwrap();
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "h-batch-2".into(),
                    occurred_ms: T0 + 10_000 + 300_000, // +5 minutes
                    segments: vec![Segment::Text("对了周末有空吗".into())],
                },
                T0 + 10_000 + 300_000,
            )
            .unwrap();
        let v4 = store.begin_attempt(T0 + 315_000).unwrap().unwrap();

        // Verify history_rounds has ONLY the normal chat round, zero command/debug pollution.
        let all_hist_text: Vec<String> = v4
            .history_rounds
            .iter()
            .flat_map(|r| r.messages.iter())
            .filter_map(|m| match m {
                WireMessage::User { content } => Some(content.clone()),
                WireMessage::Assistant { content, .. } => content.clone(),
                _ => None,
            })
            .collect();
        assert!(
            all_hist_text.iter().any(|t| t.contains("今天天气怎么样")),
            "normal user chat must remain: {all_hist_text:?}"
        );
        assert!(
            all_hist_text.iter().any(|t| t.contains("今天天气不错呀")),
            "normal assistant chat must remain: {all_hist_text:?}"
        );
        assert!(
            all_hist_text.iter().all(|t| !t.contains("/mc status")
                && !t.contains("ECONNREFUSED")
                && !t.contains("#查询")
                && !t.contains("外部查询超时错误")
                && !t.contains("内部调试诊断信息")),
            "command/debug messages must be excluded from history_rounds: {all_hist_text:?}"
        );

        // Verify >= 180_000ms batch gap hint on presented_messages[1].
        assert_eq!(v4.presented_messages.len(), 2);
        assert_eq!(v4.presented_messages[0].text, "刚吃完饭");
        assert!(
            v4.presented_messages[1].text.contains("[间隔约5分钟后]"),
            "expected >=3m gap hint on batched message, got: {:?}",
            v4.presented_messages[1].text
        );
        assert!(v4.presented_messages[1].text.contains("对了周末有空吗"));

        // 6. Verify unmentioned open-floor group image with default VisionConfig is NOT skipped.
        let Ingress::Accepted(img_in) = store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group("2001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: "g-open-img".into(),
                    occurred_ms: T0 + 320_000,
                    segments: vec![Segment::Image(ImageRefData {
                        file: "open_floor.png".into(),
                        media_ref: Some("ntpic:open-floor:0".into()),
                        ..Default::default()
                    })],
                },
                T0 + 320_000,
            )
            .unwrap()
        else {
            panic!("expected open-floor group image accepted");
        };
        let disp: String = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select disposition from inbox where input_id=?1",
                [&img_in.0],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            disp, "pending",
            "open-floor group image must default to pending (not skipped) under VisionConfig::default()"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

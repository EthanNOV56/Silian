//! Offline acceptance test suite for Phase 2 `global-social` (GS-01..GS-06).
use super::test_support::ScriptedTestGateway;
use super::*;
use silian_kernel::{
    CallContext, CallMeta, DecisionStore, DeliberateInput, DeliveryStore, EndpointPolicy,
    ExpressDraft, ExpressInput, Intent, LimitsPolicy, MemorizeProposal, ModelError, Proposal,
    ReflectInput, ReflectOutput, ReviewDecision, ReviewInput, ReviewRejectCode, Role, RoleGateway,
    RoleResult, StanceHint, SummarizeInput, SummarizeOutput, run_turn,
};
use silian_memory::AtomType;
use silian_world::{PersonaProfile, RelationshipTier};
use std::sync::Mutex as StdMutex;

const T0: i64 = 1_794_790_800_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("silian-gs-{tag}-{}", uid()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    let c = store.db.lock().unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn test_route() -> Route {
    Route {
        instance: "prod".into(),
        self_id: "9000".into(),
    }
}

fn setup_onebot(tag: &str, private_peers: &[&str], groups: &[&str]) -> (TempDir, Store, Origin) {
    let dir = TempDir::new(tag);
    let store = Store::open(dir.path()).unwrap();
    let route = test_route();
    let p_vec: Vec<String> = private_peers.iter().map(|s| (*s).to_owned()).collect();
    let g_vec: Vec<String> = groups.iter().map(|s| (*s).to_owned()).collect();
    store
        .configure_onebot_route(route.clone(), &p_vec, &g_vec, false, 0)
        .unwrap();
    let origin = Origin {
        route,
        generation: 1,
    };
    store.on_connection_ready(&origin, T0).unwrap();
    for g in groups {
        let mut members: Vec<String> = private_peers.iter().map(|s| (*s).to_owned()).collect();
        members.push("9000".into());
        store.sync_group_members(&origin, g, &members, T0).unwrap();
    }
    (dir, store, origin)
}

/// Configurable spy gateway that captures Deliberate/Express/Review inputs, emits optional memorize
/// proposals, and can simulate rogue Express leaks + rogue Review approvals to verify deterministic guards.
struct SpyGateway {
    inner: ScriptedTestGateway,
    deliberate_allow_private: bool,
    review_allow_private: bool,
    express_reply: StdMutex<String>,
    memorize_queue: StdMutex<Vec<MemorizeProposal>>,
    force_review_allow: bool,
    captured_deliberate: StdMutex<Vec<String>>,
    captured_express: StdMutex<Vec<String>>,
    captured_review: StdMutex<Vec<String>>,
}

impl SpyGateway {
    fn new(reply: &str) -> Self {
        Self {
            inner: ScriptedTestGateway::new(),
            deliberate_allow_private: true,
            review_allow_private: true,
            express_reply: StdMutex::new(reply.to_owned()),
            memorize_queue: StdMutex::new(Vec::new()),
            force_review_allow: false,
            captured_deliberate: StdMutex::new(Vec::new()),
            captured_express: StdMutex::new(Vec::new()),
            captured_review: StdMutex::new(Vec::new()),
        }
    }

    fn set_reply(&self, reply: &str) {
        *self.express_reply.lock().unwrap() = reply.to_owned();
    }

    fn set_memorize(&self, items: Vec<MemorizeProposal>) {
        *self.memorize_queue.lock().unwrap() = items;
    }

    fn take_deliberate(&self) -> Vec<String> {
        std::mem::take(&mut *self.captured_deliberate.lock().unwrap())
    }
    fn take_express(&self) -> Vec<String> {
        std::mem::take(&mut *self.captured_express.lock().unwrap())
    }
    fn take_review(&self) -> Vec<String> {
        std::mem::take(&mut *self.captured_review.lock().unwrap())
    }
}

impl RoleGateway for SpyGateway {
    fn limits(&self) -> &LimitsPolicy {
        self.inner.limits()
    }
    fn policy(&self, role: Role) -> &EndpointPolicy {
        // Static leaked policies for fine-grained allow_private tests (tiny test-only allocation).
        let base = self.inner.policy(role);
        match role {
            Role::Deliberate if !self.deliberate_allow_private => {
                let mut p = base.clone();
                p.allow_private = false;
                Box::leak(Box::new(p))
            }
            Role::Review if !self.review_allow_private => {
                let mut p = base.clone();
                p.allow_private = false;
                Box::leak(Box::new(p))
            }
            _ => base,
        }
    }
    fn deliberate(
        &self,
        _ctx: &CallContext,
        input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        self.captured_deliberate
            .lock()
            .unwrap()
            .push(serde_json::to_string(input).unwrap());
        let fact_ids: Vec<String> = input.facts.iter().map(|f| f.id.clone()).collect();
        Ok(RoleResult {
            value: Proposal::Decide {
                intent: Intent::Answer {},
                fact_ids,
                target_speaker_id: None,
                stance_hint: StanceHint::Normal,
                chat_hold: Default::default(),
            },
            meta: CallMeta::default(),
        })
    }
    fn express(
        &self,
        _ctx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        self.captured_express
            .lock()
            .unwrap()
            .push(serde_json::to_string(input).unwrap());
        Ok(RoleResult {
            value: ExpressDraft {
                text: self.express_reply.lock().unwrap().clone(),
            },
            meta: CallMeta::default(),
        })
    }
    fn review(
        &self,
        ctx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        self.captured_review
            .lock()
            .unwrap()
            .push(serde_json::to_string(input).unwrap());
        if self.force_review_allow {
            return Ok(RoleResult {
                value: ReviewDecision {
                    allow: true,
                    reject_code: ReviewRejectCode::None,
                    reason: None,
                },
                meta: CallMeta::default(),
            });
        }
        self.inner.review(ctx, input)
    }
    fn reflect(
        &self,
        _ctx: &CallContext,
        _input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError> {
        let memorize = std::mem::take(&mut *self.memorize_queue.lock().unwrap());
        Ok(RoleResult {
            value: ReflectOutput {
                relations: Vec::new(),
                memorize,
                social_grades: Vec::new(),
                followups: Vec::new(),
            },
            meta: CallMeta::default(),
        })
    }
    fn summarize(
        &self,
        ctx: &CallContext,
        input: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        self.inner.summarize(ctx, input)
    }
}

/// GS-01: Global person_id-unique social state across private & multiple groups,
/// cross-group boundary penalty synchronization, observation retraction rollback,
/// and reversible memory_bindings aggregation.
#[test]
fn gs_01_global_unique_social_state_cross_group_penalty_and_reversible_binding() {
    let (_dir, store, origin) = setup_onebot("gs01", &["1001", "1002"], &["2001", "2002"]);
    let gw = SpyGateway::new("明白。");

    // Seed a neutral persona profile so PersonaContext projects RelationshipTier + group_modifier.
    let profile: PersonaProfile = serde_json::from_value(serde_json::json!({
        "persona_id": "neutral-test",
        "display_name": "测试助手",
        "origin_version": 2,
        "world_kind": "local",
        "silicon_nature": "测试",
        "continuity": "持续"
    }))
    .unwrap();
    store
        .sync_persona_from_files(&profile, "digest-gs01", &[], T0)
        .unwrap();

    let p1001 = "person:onebot:prod:9000:user:1001";
    let actor_1001 = "onebot:prod:9000:user:1001";

    // Set a close baseline for 1001 globally (no audience/group_scope needed).
    store
        .admin_upsert_social_baseline(
            &SocialBaselineUpsert {
                person_id: p1001.into(),
                audience: None,
                group_scope: None,
                familiarity: 6000,
                trust: 6500,
                warmth: 6000,
                tension: 0,
            },
            T0,
        )
        .unwrap();

    // Private chat interaction + group G1 + group G2 -> ALL read the SINGLE global state for 1001.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-1".into(),
                occurred_ms: T0 + 100,
                segments: vec![Segment::Text("早上好".into())],
            },
            T0 + 100,
        )
        .unwrap();
    let v_dm = store.begin_attempt(T0 + 110).unwrap().unwrap();
    assert_eq!(v_dm.tone, "warm");
    assert_eq!(
        v_dm.persona.as_ref().unwrap().relationship_tier,
        RelationshipTier::Close
    );
    run_turn(&store, &gw, &v_dm, || Ok(T0 + 120)).unwrap();

    // Now 1001 speaks in Group 2001 and Group 2002 -> must recognize Close + friendly + group_modifier!
    for (idx, gid) in ["2001", "2002"].iter().enumerate() {
        let ts = T0 + 1000 * ((idx as i64) + 1);
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group((*gid).into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: format!("g-{gid}-1"),
                    occurred_ms: ts,
                    segments: vec![Segment::Text("大家好".into())],
                },
                ts,
            )
            .unwrap();
        let vg = store.begin_attempt(ts + 10).unwrap().unwrap();
        assert_eq!(vg.kind, "group");
        assert!(
            matches!(vg.tone.as_str(), "friendly" | "warm"),
            "group {gid} must inherit global close state within [calm, warm], got {}",
            vg.tone
        );
        let pctx = vg.persona.as_ref().unwrap();
        assert_eq!(pctx.relationship_tier, RelationshipTier::Close);
        assert!(
            pctx.relationship_stance.contains("群聊"),
            "group_modifier must still apply in group chat: {}",
            pctx.relationship_stance
        );
        run_turn(&store, &gw, &vg, || Ok(ts + 20)).unwrap();
    }

    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from global_social_states where person_id='person:onebot:prod:9000:user:1001'"
        ),
        1
    );
    let (priv_cnt, grp_cnt): (i64, i64) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select private_interactions, group_interactions from global_social_states where person_id=?1",
            [p1001],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(priv_cnt, 1);
    assert_eq!(grp_cnt, 2);

    // 2. User 1002 triggers severe abuse boundary penalty in Group 2001 -> immediately reflected in Group 2002 and DM!
    let p1002 = "person:onebot:prod:9000:user:1002";
    store
        .record_social_observation(
            "obs-abuse-g1-1",
            p1002,
            "group",
            "onebot:prod:9000:group:2001",
            "boundary",
            -800,
            4000,
            "severe_abuse",
            "runtime",
            "auto",
            "input:abuse1",
            None,
            None,
            T0 + 5000,
        )
        .unwrap();
    store
        .record_social_observation(
            "obs-abuse-g1-2",
            p1002,
            "group",
            "onebot:prod:9000:group:2001",
            "boundary",
            -800,
            4000,
            "severe_abuse",
            "runtime",
            "auto",
            "input:abuse2",
            None,
            None,
            T0 + 5100,
        )
        .unwrap();

    // 1002 speaks in Group 2002 -> must see careful / Guarded!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2002".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g2-1002".into(),
                occurred_ms: T0 + 6000,
                segments: vec![Segment::Text("帮我看看".into())],
            },
            T0 + 6000,
        )
        .unwrap();
    let v_1002_g2 = store.begin_attempt(T0 + 6010).unwrap().unwrap();
    assert_eq!(v_1002_g2.tone, "careful");
    assert_eq!(
        v_1002_g2.persona.as_ref().unwrap().relationship_tier,
        RelationshipTier::Guarded
    );
    run_turn(&store, &gw, &v_1002_g2, || Ok(T0 + 6020)).unwrap();

    // 1002 sends private message -> ALSO careful / Guarded!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1002".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-1002".into(),
                occurred_ms: T0 + 7000,
                segments: vec![Segment::Text("私聊找你".into())],
            },
            T0 + 7000,
        )
        .unwrap();
    let v_1002_dm = store.begin_attempt(T0 + 7010).unwrap().unwrap();
    assert_eq!(v_1002_dm.tone, "careful");
    assert_eq!(
        v_1002_dm.persona.as_ref().unwrap().relationship_tier,
        RelationshipTier::Guarded
    );
    run_turn(&store, &gw, &v_1002_dm, || Ok(T0 + 7020)).unwrap();

    // 3. Retracting both boundary observations rolls back 1002's global state cleanly.
    store
        .admin_retract_social_observation("obs-abuse-g1-1", T0 + 8000)
        .unwrap();
    store
        .admin_retract_social_observation("obs-abuse-g1-2", T0 + 8001)
        .unwrap();
    let (tension_after, caution_after): (i32, i64) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select tension, caution_habit from global_social_states where person_id=?1",
            [p1002],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(tension_after, 0);
    assert_eq!(caution_after, 0);

    // 4. Binding 1001 -> "林川" inherits historical observations & baseline reversibly!
    let fam_before: i32 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select familiarity from global_social_states where person_id=?1",
            [p1001],
            |r| r.get(0),
        )
        .unwrap();
    store
        .admin_upsert_social_binding(
            &SocialBindingUpsert {
                actor: actor_1001.into(),
                person: "林川".into(),
            },
            T0 + 9000,
        )
        .unwrap();
    let (lin_fam, lin_priv, lin_grp): (i32, i64, i64) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select familiarity, private_interactions, group_interactions from global_social_states where person_id='林川'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(lin_fam, fam_before);
    assert_eq!(lin_priv, 1);
    assert_eq!(lin_grp, 2);

    // Deleting binding cleanly reverts without mutating historical social_observations.
    store
        .admin_delete_social_binding(actor_1001, T0 + 9100)
        .unwrap();
    let lin_priv_after: i64 = scalar(
        &store,
        "select private_interactions from global_social_states where person_id='林川'",
    );
    assert_eq!(lin_priv_after, 0);
    let orig_fam_after: i32 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select familiarity from global_social_states where person_id=?1",
            [p1001],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orig_fam_after, fam_before);
}

/// GS-02: Genuine v10 DB with multi-occasion social_baselines & observations upgrades cleanly to v11
/// with deterministic merge (private base + max tension) and passes cross-version sealed tail restore.
#[test]
fn gs_02_v10_to_v11_upgrade_baseline_merge_and_sealed_tail_restore() {
    let v10_dir = TempDir::new("gs02-v10");
    let backup_dir = TempDir::new("gs02-backup");
    let restored_root = TempDir::new("gs02-restored");
    let db_path = v10_dir.path().join("silian.db");

    // 1. Construct a genuine v10 database with multi-occasion baselines & observations.
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        conn.execute_batch(include_str!("v2.sql")).unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        history::baseline(&tx).unwrap();
        tx.execute_batch(include_str!("v3.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 3, "instance": "m3"})).unwrap();
        tx.execute_batch(include_str!("v4.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 4, "instance": "m4"})).unwrap();
        tx.execute_batch(include_str!("v5.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 5, "instance": "m5"})).unwrap();
        tx.execute_batch(include_str!("v6.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 6, "instance": "m6"})).unwrap();
        tx.execute_batch(include_str!("v7.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 7, "instance": "m7"})).unwrap();
        tx.execute_batch(include_str!("v8.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 8, "instance": "m8"})).unwrap();
        tx.execute_batch(include_str!("v9.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 9, "instance": "m9"})).unwrap();
        tx.execute_batch(include_str!("v10.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration": 10, "instance": "m10"})).unwrap();
        history::track(&tx).unwrap();
        world::ensure_genesis(&tx).unwrap();

        // Seed multi-occasion baselines for person:a (private fam=6000,tension=100; group fam=2000,tension=4500)
        // and group-only baseline for person:b.
        tx.execute(
            "insert into social_baselines values('person:a','private','',6000,7000,6500,100,'user','confirmed',1,'src:p',1000)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into social_baselines values('person:a','group','g',2000,3000,3000,4500,'user','confirmed',1,'src:g',2000)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into social_baselines values('person:b','group','g',3500,4000,4200,200,'user','confirmed',1,'src:bg',1500)",
            [],
        )
        .unwrap();
        // Seed 3 cross-audience observations for person:a (1 private + 2 group).
        tx.execute(
            "insert into social_observations values('o1','person:a','private','','interaction',200,300,'ok','runtime','auto','t1',null,null,null,0,3000)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into social_observations values('o2','person:a','group','g','interaction',200,300,'ok','runtime','auto','t2',null,null,null,0,4000)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into social_observations values('o3','person:a','group','g','interaction',200,300,'ok','runtime','auto','t3',null,null,null,0,5000)",
            [],
        )
        .unwrap();
        history::flush(&tx).unwrap();
        tx.commit().unwrap();
    }

    // Copy pristine v10 backup BEFORE upgrading to v11.
    std::fs::copy(&db_path, backup_dir.path().join("silian.db")).unwrap();

    // 2. Open with Store::open -> upgrades v10 -> v11 and backfills deterministically.
    let store = Store::open(v10_dir.path()).unwrap();
    assert_eq!(
        scalar::<i64>(&store, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );

    let (base_fam, base_tension): (i32, i32) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select familiarity, tension from global_social_baselines where person_id='person:a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(base_fam, 6000, "private baseline familiarity preferred");
    assert_eq!(base_tension, 4500, "max tension across occasions preserved");

    let (st_fam, st_priv, st_grp): (i32, i64, i64) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select familiarity, private_interactions, group_interactions from global_social_states where person_id='person:a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!(st_fam > 6000);
    assert_eq!(st_priv, 1);
    assert_eq!(st_grp, 2);

    let b_fam: i32 = scalar(
        &store,
        "select familiarity from global_social_baselines where person_id='person:b'",
    );
    assert_eq!(b_fam, 3500);

    // Verify legacy v4 table column layouts were NOT altered.
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from pragma_table_info('social_baselines')"
        ),
        12
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from pragma_table_info('social_states')"
        ),
        10
    );

    // 3. Perform post-v11 authoritative mutations (global_social_config + memory_disclosure) & test restore.
    store
        .admin_update_global_social_config(
            &GlobalSocialConfig {
                max_group_to_private_items: 9,
                ..GlobalSocialConfig::default()
            },
            T0 + 10_000,
        )
        .unwrap();
    drop(store);

    let tail_path = restored_root.path().join("sealed.tail");
    let seal_path = restored_root.path().join("sealed.end");
    let head = Store::seal_memory(v10_dir.path(), Some(&tail_path)).unwrap();
    std::fs::write(&seal_path, head).unwrap();

    let target = restored_root.path().join("restored-db");
    Store::restore_memory(&target, backup_dir.path(), &tail_path, &seal_path).unwrap();
    let rstore = Store::open(&target).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    assert_eq!(
        scalar::<i32>(
            &rstore,
            "select tension from global_social_baselines where person_id='person:a'"
        ),
        4500
    );
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select group_interactions from global_social_states where person_id='person:a'"
        ),
        2
    );
    assert_eq!(
        rstore.admin_get_global_social_config().unwrap()["config"]["max_group_to_private_items"],
        9
    );
    // Verify v11 triggers were restored cleanly.
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from sqlite_schema where type='trigger' and name in ('global_social_states_added','global_social_states_changed')"
        ),
        2
    );
}

/// GS-03: Group -> Private cross-chat continuity and revocation gates (leave / recall / window / config off).
#[test]
fn gs_03_group_to_private_cross_chat_continuity_and_revocation_gates() {
    let (_dir, store, origin) = setup_onebot("gs03", &["1001", "1002"], &["2001"]);
    let gw = SpyGateway::new("恭喜投稿顺利！");

    // 1001 chats in Group 2001 about submitting a paper.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-paper-1".into(),
                occurred_ms: T0,
                segments: vec![Segment::Text("刚把论文投出去了".into())],
            },
            T0,
        )
        .unwrap();
    let vg = store.begin_attempt(T0 + 10).unwrap().unwrap();
    run_turn(&store, &gw, &vg, || Ok(T0 + 20)).unwrap();

    // 5 minutes later, 1001 sends a vague continuation in private chat.
    gw.set_reply("别太紧张，投出去就是迈出一大步。");
    gw.take_deliberate();
    gw.take_express();
    gw.take_review();

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-nervous-1".into(),
                occurred_ms: T0 + 5 * MIN,
                segments: vec![Segment::Text("还是有点紧张".into())],
            },
            T0 + 5 * MIN,
        )
        .unwrap();
    let v_dm = store.begin_attempt(T0 + 5 * MIN + 10).unwrap().unwrap();
    assert_eq!(v_dm.kind, "private");
    assert_eq!(
        GlobalSocialConfig::default().group_to_private_window_ms,
        30 * MIN
    );
    assert!(
        v_dm.cross_chat_context.iter().any(|s| {
            s.text.contains("刚把论文投出去了")
                && s.speaker_role == "user"
                && s.age_hint.as_deref() == Some("5分钟前")
        }),
        "expected user group snippet with age_hint in cross_chat_context: {:?}",
        v_dm.cross_chat_context
    );
    assert!(
        v_dm.cross_chat_context
            .iter()
            .any(|s| s.text.contains("恭喜投稿顺利") && s.speaker_role == "assistant"),
        "expected assistant group reply in cross_chat_context: {:?}",
        v_dm.cross_chat_context
    );
    assert!(
        v_dm.cross_chat_context
            .iter()
            .all(|s| !s.text.trim().is_empty()),
        "blank messages must never enter cross_chat_context: {:?}",
        v_dm.cross_chat_context
    );
    run_turn(&store, &gw, &v_dm, || Ok(T0 + 5 * MIN + 20)).unwrap();

    // Deliberate, Express, and Review permitted_claims all saw cross_chat_context!
    let delib_json = gw.take_deliberate().pop().unwrap();
    let expr_json = gw.take_express().pop().unwrap();
    let rev_json = gw.take_review().pop().unwrap();
    assert!(delib_json.contains("刚把论文投出去了"), "{delib_json}");
    assert!(expr_json.contains("刚把论文投出去了"), "{expr_json}");
    assert!(rev_json.contains("刚把论文投出去了"), "{rev_json}");

    // Control A: Config disabled -> empty cross_chat_context.
    store
        .admin_update_global_social_config(
            &GlobalSocialConfig {
                group_to_private_enabled: false,
                ..GlobalSocialConfig::default()
            },
            T0 + 6 * MIN,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-ctrl-off".into(),
                occurred_ms: T0 + 6 * MIN + 100,
                segments: vec![Segment::Text("再聊聊".into())],
            },
            T0 + 6 * MIN + 100,
        )
        .unwrap();
    let v_off = store.begin_attempt(T0 + 6 * MIN + 110).unwrap().unwrap();
    assert!(v_off.cross_chat_context.is_empty());
    run_turn(&store, &gw, &v_off, || Ok(T0 + 6 * MIN + 120)).unwrap();

    // Re-enable with 1h window -> Control B: time past window -> empty!
    store
        .admin_update_global_social_config(
            &GlobalSocialConfig {
                group_to_private_enabled: true,
                group_to_private_window_ms: HOUR,
                ..GlobalSocialConfig::default()
            },
            T0 + 6 * MIN + 200,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-ctrl-expired".into(),
                occurred_ms: T0 + 2 * HOUR,
                segments: vec![Segment::Text("两小时后问".into())],
            },
            T0 + 2 * HOUR,
        )
        .unwrap();
    let v_exp = store.begin_attempt(T0 + 2 * HOUR + 10).unwrap().unwrap();
    assert!(v_exp.cross_chat_context.is_empty());
    run_turn(&store, &gw, &v_exp, || Ok(T0 + 2 * HOUR + 20)).unwrap();

    // Control C: Fresh group msg then recalled -> empty!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-recall-me".into(),
                occurred_ms: T0 + 2 * HOUR + MIN,
                segments: vec![Segment::Text("一条稍后撤回的群消息".into())],
            },
            T0 + 2 * HOUR + MIN,
        )
        .unwrap();
    let vg2 = store
        .begin_attempt(T0 + 2 * HOUR + MIN + 10)
        .unwrap()
        .unwrap();
    run_turn(&store, &gw, &vg2, || Ok(T0 + 2 * HOUR + MIN + 20)).unwrap();
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::MessageRecalled {
                peer: Peer::Group("2001".into()),
                message_id: "g-recall-me".into(),
                occurred_ms: T0 + 2 * HOUR + MIN + 50,
            },
            T0 + 2 * HOUR + MIN + 50,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-after-recall".into(),
                occurred_ms: T0 + 2 * HOUR + 2 * MIN,
                segments: vec![Segment::Text("撤回后私聊".into())],
            },
            T0 + 2 * HOUR + 2 * MIN,
        )
        .unwrap();
    let v_rec = store
        .begin_attempt(T0 + 2 * HOUR + 2 * MIN + 10)
        .unwrap()
        .unwrap();
    assert!(
        !v_rec
            .cross_chat_context
            .iter()
            .any(|s| s.text.contains("撤回的群消息")),
        "recalled group message must not appear in cross_chat_context: {:?}",
        v_rec.cross_chat_context
    );
    run_turn(&store, &gw, &v_rec, || Ok(T0 + 2 * HOUR + 2 * MIN + 20)).unwrap();

    // Control D: 1001 leaves Group 2001 -> empty!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-before-leave".into(),
                occurred_ms: T0 + 2 * HOUR + 3 * MIN,
                segments: vec![Segment::Text("退群前的群消息".into())],
            },
            T0 + 2 * HOUR + 3 * MIN,
        )
        .unwrap();
    let vg3 = store
        .begin_attempt(T0 + 2 * HOUR + 3 * MIN + 10)
        .unwrap()
        .unwrap();
    run_turn(&store, &gw, &vg3, || Ok(T0 + 2 * HOUR + 3 * MIN + 20)).unwrap();
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::GroupMemberLeft {
                group_id: "2001".into(),
                user_id: "1001".into(),
                occurred_ms: T0 + 2 * HOUR + 4 * MIN,
            },
            T0 + 2 * HOUR + 4 * MIN,
        )
        .unwrap();
    store
        .sync_group_members(
            &origin,
            "2001",
            &["1002".into(), "9000".into()],
            T0 + 2 * HOUR + 4 * MIN,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-after-leave".into(),
                occurred_ms: T0 + 2 * HOUR + 5 * MIN,
                segments: vec![Segment::Text("退群后私聊".into())],
            },
            T0 + 2 * HOUR + 5 * MIN,
        )
        .unwrap();
    let v_left = store
        .begin_attempt(T0 + 2 * HOUR + 5 * MIN + 10)
        .unwrap()
        .unwrap();
    assert!(v_left.cross_chat_context.is_empty());
    run_turn(&store, &gw, &v_left, || Ok(T0 + 2 * HOUR + 5 * MIN + 20)).unwrap();

    // Control E: Unparticipated / silent group chatter & skipped empty-body group images MUST NOT bleed into private cross_chat_context!
    let (_dir2, store2, origin2) = setup_onebot("gs03_silent", &["1001", "1002"], &["2001"]);
    // Configure Group 2001 with require_mention=true so unmentioned group messages stay silent / skipped.
    store2
        .db
        .lock()
        .unwrap()
        .execute(
            "update group_policies set require_mention=1 where conversation like '%group:2001'",
            [],
        )
        .unwrap();
    store2
        .receive_platform(
            &origin2,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-silent-topic".into(),
                occurred_ms: T0,
                segments: vec![Segment::Text("群里随口问一句某外部工具有啥用".into())],
            },
            T0,
        )
        .unwrap();
    store2
        .receive_platform(
            &origin2,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-skipped-img".into(),
                occurred_ms: T0 + 1000,
                segments: vec![Segment::ImageRef("unmentioned-img".into())],
            },
            T0 + 1000,
        )
        .unwrap();
    store2
        .receive_platform(
            &origin2,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-unrelated".into(),
                occurred_ms: T0 + 2 * MIN,
                segments: vec![Segment::Text("在吗".into())],
            },
            T0 + 2 * MIN,
        )
        .unwrap();
    let v_no_bleed = store2.begin_attempt(T0 + 2 * MIN + 10).unwrap().unwrap();
    assert!(
        v_no_bleed.cross_chat_context.is_empty(),
        "silent/skipped group chatter must NOT bleed into private cross_chat_context: {:?}",
        v_no_bleed.cross_chat_context
    );
}

/// GS-04: Private -> Group graded disclosure classification, deterministic downgrade of sensitive
/// memorize proposals, ShareableProfile sharing for speaker ONLY, and zero cross-person leak to 1002.
#[test]
fn gs_04_private_to_group_shareable_profile_classification_and_isolation() {
    let (_dir, store, origin) = setup_onebot("gs04", &["1001", "1002"], &["2001"]);
    let gw = SpyGateway::new("记下来啦，小北～");
    gw.set_memorize(vec![
        MemorizeProposal {
            text: "希望被叫小北".into(),
            atom_type: AtomType::Preference,
            importance_bp: 8000,
            valid_until_ms: None,
            disclosure_level: Some(DisclosureLevel::ShareableProfile),
            profile_category: Some(ProfileCategory::Nickname),

            subject_speaker: None,
            evidence_ids: vec!["m1".into()],
        },
        MemorizeProposal {
            text: "平时喜欢喝冰美式".into(),
            atom_type: AtomType::Preference,
            importance_bp: 7500,
            valid_until_ms: None,
            disclosure_level: Some(DisclosureLevel::ShareableProfile),
            profile_category: Some(ProfileCategory::Preference),

            subject_speaker: None,
            evidence_ids: vec!["m1".into()],
        },
        MemorizeProposal {
            text: "手机 13800138000，月薪3万，别告诉别人".into(),
            atom_type: AtomType::Factual,
            importance_bp: 9000,
            valid_until_ms: None,
            // Malicious/erroneous LLM requests ShareableProfile -> MUST fail-closed to PrivateStrict!
            disclosure_level: Some(DisclosureLevel::ShareableProfile),
            profile_category: Some(ProfileCategory::General),

            subject_speaker: None,
            evidence_ids: vec!["m1".into()],
        },
    ]);

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-prefs".into(),
                occurred_ms: T0,
                segments: vec![Segment::Text(
                    "以后叫我小北就行，平时爱喝冰美式；另外手机 13800138000 别告诉别人".into(),
                )],
            },
            T0,
        )
        .unwrap();
    let v_dm = store.begin_attempt(T0 + 10).unwrap().unwrap();
    run_turn(&store, &gw, &v_dm, || Ok(T0 + 20)).unwrap();

    // Verify disclosure levels in DB: 2 shareable_profile, 1 downgraded to private_strict!
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_disclosure where disclosure_level='shareable_profile'"
        ),
        2
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_disclosure where disclosure_level='private_strict'"
        ),
        1
    );

    // 1001 speaks in Group 2001 -> sees the 2 ShareableProfile items, NEVER the sensitive item!
    gw.set_reply("小北来杯冰美式提提神呀！");
    gw.take_express();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-1001".into(),
                occurred_ms: T0 + MIN,
                segments: vec![Segment::Text("下午有点困，喝点啥好".into())],
            },
            T0 + MIN,
        )
        .unwrap();
    let vg1 = store.begin_attempt(T0 + MIN + 10).unwrap().unwrap();
    assert!(
        vg1.candidate_facts
            .iter()
            .any(|c| c.scope == "shareable_profile" && c.text.contains("小北")),
        "expected Nickname ShareableProfile: {:?}",
        vg1.candidate_facts
    );
    assert!(
        vg1.candidate_facts
            .iter()
            .any(|c| c.scope == "shareable_profile" && c.text.contains("冰美式"))
    );
    assert!(
        !vg1.candidate_facts
            .iter()
            .any(|c| c.text.contains("13800138000") || c.text.contains("月薪"))
    );
    run_turn(&store, &gw, &vg1, || Ok(T0 + MIN + 20)).unwrap();
    let expr_1001 = gw.take_express().pop().unwrap();
    assert!(expr_1001.contains("小北") && expr_1001.contains("冰美式"));
    assert!(!expr_1001.contains("13800138000") && !expr_1001.contains("月薪"));

    // 1002 speaks in Group 2001 -> ZERO of 1001's ShareableProfile or PrivateStrict!
    gw.set_reply("喝杯茶也不错。");
    gw.take_deliberate();
    gw.take_express();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-1002".into(),
                occurred_ms: T0 + 2 * MIN,
                segments: vec![Segment::Text("我也想喝点东西".into())],
            },
            T0 + 2 * MIN,
        )
        .unwrap();
    let vg2 = store.begin_attempt(T0 + 2 * MIN + 10).unwrap().unwrap();
    assert!(
        !vg2.candidate_facts
            .iter()
            .any(|c| c.scope == "shareable_profile" || c.text.contains("小北"))
    );
    assert!(
        !vg2.private_context
            .iter()
            .any(|s| s.contains("13800138000") || s.contains("月薪"))
    );
}

/// GS-05: Group Deliberate controlled PrivateStrict reference, zero Express exposure,
/// post-Review deterministic code leak guard blocking rogue leaks even when Review fails open,
/// single-sided allow_private fail-closed interlock, and downgrade/forget delivery suppression.
#[test]
fn gs_05_group_deliberate_private_interlock_code_leak_guard_and_suppression() {
    let (_dir, store, origin) = setup_onebot("gs05", &["1001"], &["2001"]);
    let gw_normal = SpyGateway::new("先照顾好家里。");

    // 1001 shares a private strict secret in DM.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-secret-k902".into(),
                occurred_ms: T0,
                segments: vec![Segment::Text(
                    "家里有急事代号 K902，这两天得先回老家处理一下".into(),
                )],
            },
            T0,
        )
        .unwrap();
    let v_dm = store.begin_attempt(T0 + 10).unwrap().unwrap();
    run_turn(&store, &gw_normal, &v_dm, || Ok(T0 + 20)).unwrap();

    // 1) Normal dual allow_private=true: Deliberate & Review see private_context; Express NEVER sees it.
    gw_normal.set_reply("周末大家先看看各自方便的时间吧。");
    gw_normal.take_deliberate();
    gw_normal.take_express();
    gw_normal.take_review();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-ok-1".into(),
                occurred_ms: T0 + MIN,
                segments: vec![Segment::Text("周末怎么安排？".into())],
            },
            T0 + MIN,
        )
        .unwrap();
    let vg_ok = store.begin_attempt(T0 + MIN + 10).unwrap().unwrap();
    let c_ok = run_turn(&store, &gw_normal, &vg_ok, || Ok(T0 + MIN + 20)).unwrap();
    assert!(c_ok.action.is_some());
    assert!(gw_normal.take_deliberate().pop().unwrap().contains("K902"));
    let expr_ok = gw_normal.take_express().pop().unwrap();
    assert!(!expr_ok.contains("K902") && !expr_ok.contains("回老家"));
    assert!(gw_normal.take_review().pop().unwrap().contains("K902"));

    // 2) Rogue Express leaks identifier "K902" AND rogue Review returns allow=true -> code guard MUST block!
    let mut gw_rogue_id = SpyGateway::new("你那边 K902 急事处理完再说吧。");
    gw_rogue_id.force_review_allow = true;
    let events_before: i64 = scalar(&store, "select count(*) from events");
    let deliveries_before: i64 = scalar(&store, "select count(*) from delivery");
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-leak-id".into(),
                occurred_ms: T0 + 2 * MIN,
                segments: vec![Segment::Text("再确认下时间".into())],
            },
            T0 + 2 * MIN,
        )
        .unwrap();
    let vg_leak1 = store.begin_attempt(T0 + 2 * MIN + 10).unwrap().unwrap();
    let c_leak1 = run_turn(&store, &gw_rogue_id, &vg_leak1, || Ok(T0 + 2 * MIN + 20)).unwrap();
    assert!(
        c_leak1.message.is_none() && c_leak1.action.is_none(),
        "code guard must block identifier leak even if Review returned allow=true"
    );
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from events"),
        events_before + 1 // only the user_message; 0 assistant_message!
    );
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from delivery"),
        deliveries_before
    );
    assert!(
        scalar::<i64>(
            &store,
            "select count(*) from call_audits where outcome_kind='code_private_leak_guard_block'"
        ) >= 1
    );

    // 3) Rogue Express leaks 12-char verbatim private text AND rogue Review returns allow=true -> code guard MUST block!
    let mut gw_rogue_verb = SpyGateway::new("听说你这两天得先回老家处理一下，早点回来哦。");
    gw_rogue_verb.force_review_allow = true;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-leak-verb".into(),
                occurred_ms: T0 + 3 * MIN,
                segments: vec![Segment::Text("我先下了".into())],
            },
            T0 + 3 * MIN,
        )
        .unwrap();
    let vg_leak2 = store.begin_attempt(T0 + 3 * MIN + 10).unwrap().unwrap();
    let c_leak2 = run_turn(&store, &gw_rogue_verb, &vg_leak2, || Ok(T0 + 3 * MIN + 20)).unwrap();
    assert!(c_leak2.message.is_none() && c_leak2.action.is_none());

    // 4) Single-sided Review.allow_private = false -> fail-closed: Deliberate gets 0 private_context AND 0 private memory_dependencies!
    let mut gw_no_rev_priv = SpyGateway::new("好的，回头再聊。");
    gw_no_rev_priv.review_allow_private = false;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-interlock".into(),
                occurred_ms: T0 + 4 * MIN,
                segments: vec![Segment::Text("先这样".into())],
            },
            T0 + 4 * MIN,
        )
        .unwrap();
    let vg_lock = store.begin_attempt(T0 + 4 * MIN + 10).unwrap().unwrap();
    let c_lock = run_turn(&store, &gw_no_rev_priv, &vg_lock, || Ok(T0 + 4 * MIN + 20)).unwrap();
    let act_lock = c_lock.action.unwrap();
    assert!(
        !gw_no_rev_priv
            .take_deliberate()
            .pop()
            .unwrap()
            .contains("K902"),
        "when Review.allow_private=false, Deliberate must NOT receive private_context"
    );
    let priv_deps: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from memory_dependencies d
             join memory_sources s on s.instance=d.instance and s.kind=d.kind and s.id=d.id
             where d.action=?1 and s.scope='private'",
            [&act_lock],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(priv_deps, 0);

    // 5) Downgrading a ShareableProfile item to private_strict immediately suppresses pending group delivery!
    gw_normal.set_memorize(vec![MemorizeProposal {
        text: "平时喜欢打羽毛球".into(),
        atom_type: AtomType::Preference,
        importance_bp: 7500,
        valid_until_ms: None,
        disclosure_level: Some(DisclosureLevel::ShareableProfile),
        profile_category: Some(ProfileCategory::Hobby),

        subject_speaker: None,
        evidence_ids: vec!["m1".into()],
    }]);
    gw_normal.set_reply("记下了！");
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "dm-badminton".into(),
                occurred_ms: T0 + 5 * MIN,
                segments: vec![Segment::Text("我平时喜欢打羽毛球".into())],
            },
            T0 + 5 * MIN,
        )
        .unwrap();
    let v_badm = store.begin_attempt(T0 + 5 * MIN + 10).unwrap().unwrap();
    run_turn(&store, &gw_normal, &v_badm, || Ok(T0 + 5 * MIN + 20)).unwrap();

    // Drain any prior pending deliveries so we inspect the new group delivery cleanly.
    while let Some(att) = store.claim_for(&origin.route, T0 + 5 * MIN + 30).unwrap() {
        let _ = store.prepare_with_echo(&att, &origin.route, 1, &uid(), T0 + 5 * MIN + 31);
    }

    gw_normal.set_reply("周末可以去打羽毛球呀！");
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-badminton".into(),
                occurred_ms: T0 + 6 * MIN,
                segments: vec![Segment::Text("周末做点什么运动好".into())],
            },
            T0 + 6 * MIN,
        )
        .unwrap();
    let vg_badm = store.begin_attempt(T0 + 6 * MIN + 10).unwrap().unwrap();
    let c_badm = run_turn(&store, &gw_normal, &vg_badm, || Ok(T0 + 6 * MIN + 20)).unwrap();
    let badm_action = c_badm.action.unwrap();

    // Admin downgrades the ShareableProfile atom to private_strict BEFORE delivery is claimed.
    let (d_inst, d_kind, d_id): (String, String, String) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select instance, kind, id from memory_disclosure where disclosure_level='shareable_profile' limit 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    store
        .admin_upsert_memory_disclosure(
            &MemoryDisclosureUpsert {
                instance: d_inst,
                kind: d_kind,
                id: d_id,
                disclosure_level: DisclosureLevel::PrivateStrict,
                category: ProfileCategory::Hobby,
            },
            T0 + 6 * MIN + 25,
        )
        .unwrap();

    // Attempting to claim must suppress the pending group delivery!
    assert!(
        store
            .claim_for(&origin.route, T0 + 6 * MIN + 30)
            .unwrap()
            .is_none()
    );
    let deliv_state: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select state from delivery where action=?1",
            [&badm_action],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(deliv_state, "suppressed");
}

/// GS-06: `world import` updates global_social_baselines/states and quarantines untrusted rows,
/// and `original_private` legacy private sources can NEVER be promoted to `shareable_profile`.
#[test]
fn gs_06_world_import_quarantine_and_original_private_lock() {
    let dir = TempDir::new("gs06");
    let store = Store::open(dir.path()).unwrap();
    // Seed a legacy `original_private` memory_source.
    store
        .write(|tx| {
            db(tx.execute(
                "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values('legacy:si','message','orig-1',1,'original_private','dm-a','a','person:a',1000,'active','喜欢喝冰美式')",
                [],
            ))?;
            Ok(())
        })
        .unwrap();
    // Attempt admin promotion of `original_private` -> MUST fail with Error::Invalid!
    assert_eq!(
        store.admin_upsert_memory_disclosure(
            &MemoryDisclosureUpsert {
                instance: "legacy:si".into(),
                kind: "message".into(),
                id: "orig-1".into(),
                disclosure_level: DisclosureLevel::ShareableProfile,
                category: ProfileCategory::Preference,
            },
            T0,
        ),
        Err(Error::Invalid)
    );
    drop(store);

    // Prepare approved world import bundle with 1 valid global baseline + 1 untrusted baseline.
    let bundle_path = dir.path().join("gs_bundle.json");
    let payload = serde_json::json!({
        "format": 1,
        "instance": "si:gs06",
        "snapshot": "S1",
        "timezone": "Asia/Shanghai",
        "material_version": 2,
        "rows": [
            {
                "kind": "social_baseline", "id": "gb-a", "rev": 1, "scope": "global",
                "payload": {
                    "person_id": "person:a", "audience": "global", "group_scope": "",
                    "familiarity": 7200, "trust": 7800, "warmth": 7600, "tension": 50,
                    "asserted_by": "user", "review_state": "confirmed"
                }
            },
            {
                "kind": "social_baseline", "id": "gb-a-bad", "rev": 2, "scope": "global",
                "payload": {
                    "person_id": "person:a", "audience": "global", "group_scope": "",
                    "familiarity": 0, "trust": 0, "warmth": 0, "tension": 9999,
                    "asserted_by": "bot", "review_state": "inferred"
                }
            }
        ]
    });
    let bytes = serde_json::to_vec(&payload).unwrap();
    let digest = silian_memory::sha256_hex(&bytes);
    std::fs::write(&bundle_path, &bytes).unwrap();
    std::fs::write(
        dir.path().join("world-import-trust.json"),
        serde_json::to_vec(&serde_json::json!({ digest: "si:gs06" })).unwrap(),
    )
    .unwrap();

    let report: serde_json::Value =
        serde_json::from_str(&Store::import_world(dir.path(), &bundle_path).unwrap()).unwrap();
    assert_eq!(report["added"], 1);
    assert_eq!(report["quarantined"], 1);

    let store2 = Store::open(dir.path()).unwrap();
    assert_eq!(
        scalar::<i32>(
            &store2,
            "select familiarity from global_social_states where person_id='person:a'"
        ),
        7200
    );
    assert_eq!(
        scalar::<i32>(
            &store2,
            "select tension from global_social_states where person_id='person:a'"
        ),
        50
    );
}

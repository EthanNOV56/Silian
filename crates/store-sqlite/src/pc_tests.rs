//! Offline acceptance test suite for Phase 2 `proactive-companion` (`v14 -> v15`):
//! Covers PC-01, PC-02, PC-03, PC-04, PC-05, PC-06, and PC-07.

use super::*;
use silian_kernel::{
    CallContext, CallMeta, DeliberateInput, EndpointPolicy, ExpressDraft, ExpressInput,
    LimitsPolicy, ModelError, Proposal, ReflectInput, ReflectOutput, ReviewDecision, ReviewInput,
    ReviewRejectCode, Role, RoleGateway, RoleResult, SummarizeInput, SummarizeOutput,
};
use silian_protocol::{
    ExternalActivityLockReq, Origin, Peer, PlatformMessage, ProactiveCandidateCreateReq,
    ProactiveCompanionConfig, Route, Segment, SegmentedReplyConfig, WorldLifeConfig,
};
use silian_world::{SleepPhase, parse_life_profile_toml, parse_world_map_toml};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

// Saturday 2026-11-21 14:00:00 Asia/Shanghai (UTC+8) = 2026-11-21 06:00:00 UTC.
const T_DAY_1400: i64 = 1_795_240_800_000;
const MIN_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "silian-pc-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockProactiveGateway {
    express_text: String,
    review_allow: bool,
    express_calls: Arc<AtomicUsize>,
    review_calls: Arc<AtomicUsize>,
    limits: LimitsPolicy,
    express_policy: EndpointPolicy,
    review_policy: EndpointPolicy,
}

impl MockProactiveGateway {
    fn new(text: &str, allow: bool) -> Self {
        let mk_pol = |role: Role| EndpointPolicy {
            role,
            provider_id: format!("mock:{}", role.as_str()),
            model: "mock-model".into(),
            timeout_ms: 5_000,
            max_output_tokens: 256,
            allow_private: true,
            max_context_tokens: 8_192,
            context_window_source: "mock".into(),
            reasoning_effort: None,
            temperature: None,
            top_p: None,
            context_overflow: silian_kernel::OverflowPolicy::TruncateRounds,
            keep_recent_rounds: 2,
            adapter_version: "mock".into(),
            custom_header_names: Vec::new(),
            custom_extra_body_keys: Vec::new(),
            tool_mode: silian_protocol::ToolWireMode::Json,
        };
        Self {
            express_text: text.into(),
            review_allow: allow,
            express_calls: Arc::new(AtomicUsize::new(0)),
            review_calls: Arc::new(AtomicUsize::new(0)),
            limits: LimitsPolicy::default(),
            express_policy: mk_pol(Role::Express),
            review_policy: mk_pol(Role::Review),
        }
    }
}

impl RoleGateway for MockProactiveGateway {
    fn limits(&self) -> &LimitsPolicy {
        &self.limits
    }
    fn policy(&self, role: Role) -> &EndpointPolicy {
        match role {
            Role::Review => &self.review_policy,
            _ => &self.express_policy,
        }
    }
    fn deliberate(
        &self,
        _: &CallContext,
        _: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        Err(ModelError::Unavailable)
    }
    fn express(
        &self,
        _: &CallContext,
        _: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        self.express_calls.fetch_add(1, Ordering::SeqCst);
        Ok(RoleResult {
            value: ExpressDraft {
                text: self.express_text.clone(),
            },
            meta: CallMeta::default(),
        })
    }
    fn review(
        &self,
        _: &CallContext,
        _: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        self.review_calls.fetch_add(1, Ordering::SeqCst);
        Ok(RoleResult {
            value: ReviewDecision {
                allow: self.review_allow,
                reject_code: if self.review_allow {
                    ReviewRejectCode::None
                } else {
                    ReviewRejectCode::AdversarialUnsafe
                },
                reason: (!self.review_allow).then(|| "mock_blocked".into()),
            },
            meta: CallMeta::default(),
        })
    }
    fn reflect(
        &self,
        _: &CallContext,
        _: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError> {
        Err(ModelError::Unavailable)
    }
    fn summarize(
        &self,
        _: &CallContext,
        _: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        Err(ModelError::Unavailable)
    }
}

fn setup_store(
    tag: &str,
    now: i64,
    mode: &str,
    allowed_peers: Vec<String>,
) -> (PathBuf, Store, Route) {
    let dir = temp_dir(tag);
    let store = Store::open(&dir).unwrap();
    let route = Route {
        instance: "pc-test".into(),
        self_id: "90001".into(),
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()],
            true,
            &["10001".into(), "10002".into()],
            &["20001".into()],
            true,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    let orig = Origin {
        route: route.clone(),
        generation: 1,
    };
    store.on_connection_ready(&orig, now).unwrap();

    // Establish private conversations for 10001 & 10002 cleanly via initial historic messages
    // well before `now` so `recent_chat_cooldown_ms` doesn't block tests, and mark them done.
    let old_t = now - 2 * HOUR_MS;
    for (uid, mid) in [("10001", "init-1"), ("10002", "init-2")] {
        store
            .receive_platform(
                &orig,
                PlatformMessage {
                    peer: Peer::Private(uid.into()),
                    sender: uid.into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: mid.into(),
                    occurred_ms: old_t,
                    segments: vec![Segment::Text("嗨".into())],
                },
                old_t,
            )
            .unwrap();
    }
    // Clear initial inbox pending items so they don't count as concurrent inbound.
    store
        .db
        .lock()
        .unwrap()
        .execute("update inbox set disposition='done', known_at=?1", [old_t])
        .unwrap();

    // Load persona & world packs.
    let root = repo_root();
    let orig_raw =
        std::fs::read_to_string(root.join("personas/example/persona_origin.toml")).unwrap();
    let p_prof = silian_world::parse_persona_origin_toml(&orig_raw).unwrap();
    let wb_raw = std::fs::read_to_string(root.join("personas/example/worldbook.toml")).unwrap();
    let wb = silian_world::parse_worldbook_toml(&wb_raw).unwrap();
    store
        .sync_persona_from_files(&p_prof, "pc-pd", &wb, now)
        .unwrap();

    let map_raw = std::fs::read_to_string(root.join("worlds/example/world_map.toml")).unwrap();
    let map = parse_world_map_toml(&map_raw).unwrap();
    let lp_raw = std::fs::read_to_string(root.join("personas/example/life_profile.toml")).unwrap();
    let lp = parse_life_profile_toml(&lp_raw, &map).unwrap();
    store
        .sync_world_life_from_config(
            &WorldLifeConfig {
                enabled: true,
                ..WorldLifeConfig::default()
            },
            now,
        )
        .unwrap();
    store
        .sync_world_life_packs(&map, "m-d", &lp, "p-d", now)
        .unwrap();

    let pc_cfg = ProactiveCompanionConfig {
        enabled: true,
        mode: mode.into(),
        allowed_private_peers: allowed_peers,
        quiet_start_hour: 23,
        quiet_end_hour: 7,
        min_interval_ms: 3 * HOUR_MS,
        daily_budget: 3,
        max_unreplied_streak: 2,
        backoff_base_ms: 6 * HOUR_MS,
        recent_chat_cooldown_ms: 15 * MIN_MS,
        checkin_idle_threshold_ms: 36 * HOUR_MS,
        ..ProactiveCompanionConfig::default()
    };
    store
        .sync_proactive_companion_from_config(&pc_cfg, now)
        .unwrap();
    (dir, store, route)
}

fn confirm_all_pending_outbound(store: &Store, origin: &Origin, start_ms: i64) -> usize {
    let mut now = start_ms;
    let mut count = 0usize;
    while let Some(att) = store.claim_outbound_for_origin(origin, now).unwrap() {
        let echo = format!(
            "pc-confirm-{}-{}-{:?}",
            att.action, att.number, att.part_index
        );
        store
            .prepare_outbound_part_for_origin(
                origin,
                &att.action,
                att.part_index,
                att.number,
                &echo,
                now,
            )
            .unwrap()
            .unwrap();
        store
            .settle_outbound_by_echo(
                origin,
                &echo,
                OutboundReceipt::Confirmed {
                    platform_msg_id: format!("pm-{count}"),
                    status: "ok".into(),
                    retcode: 0,
                },
                now + 50,
            )
            .unwrap();
        count += 1;
        now += 60_000;
    }
    count
}

#[test]
fn pc_08_stab_01_03_onebot_1200_retry_backoff_and_failed_proactive_no_budget() {
    let (dir, store, route) = setup_store("pc08", T_DAY_1400, "send", vec!["10001".into()]);
    let orig = Origin {
        route,
        generation: 1,
    };
    let gw = MockProactiveGateway::new("刚泡了杯热茶。", true);

    // 1. Enqueue proactive #1 -> stays pending(queued), peer sent_count MUST remain 0 before confirm!
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "t-fail".into(),
                context_fact: "刚泡茶".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + 2 * HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();
    let r1 = store
        .step_proactive_companion_once(&gw, T_DAY_1400)
        .unwrap();
    assert_eq!(r1.state.as_deref(), Some("queued"));
    let act1 = r1.action_id.unwrap();

    // Claim & hit retryable OneBot v11 peer 1200 (1006514) -> must NOT re-claim before 2s backoff!
    let att1 = store
        .claim_outbound_for_origin(&orig, T_DAY_1400 + 100)
        .unwrap()
        .unwrap();
    assert_eq!(att1.action, act1);
    store
        .prepare_outbound_part_for_origin(
            &orig,
            &att1.action,
            att1.part_index,
            att1.number,
            "pc08-try-1",
            T_DAY_1400 + 100,
        )
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &orig,
            "pc08-try-1",
            OutboundReceipt::NotExecuted {
                retryable: true,
                status: "failed".into(),
                retcode: 1200,
                detail: "result: 1006514 网络连接异常!".into(),
            },
            T_DAY_1400 + 200,
        )
        .unwrap();
    assert!(
        store
            .claim_outbound_for_origin(&orig, T_DAY_1400 + 500)
            .unwrap()
            .is_none(),
        "retcode=1200 retry must honor 2s backoff"
    );

    // After 2s backoff, claim attempt #2 and hit terminal non-retryable 1200 -> canceled, 0 budget charged!
    let att2 = store
        .claim_outbound_for_origin(&orig, T_DAY_1400 + 2_500)
        .unwrap()
        .unwrap();
    assert_eq!(att2.action, act1);
    assert_eq!(att2.number, 2);
    store
        .prepare_outbound_part_for_origin(
            &orig,
            &att2.action,
            att2.part_index,
            att2.number,
            "pc08-try-2",
            T_DAY_1400 + 2_500,
        )
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &orig,
            "pc08-try-2",
            OutboundReceipt::NotExecuted {
                retryable: false,
                status: "failed".into(),
                retcode: 1200,
                detail: "opaque onebot peer rejection".into(),
            },
            T_DAY_1400 + 2_600,
        )
        .unwrap();

    let (c_state, c_reason): (String, Option<String>) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select state, outcome_reason from proactive_candidates where action_id=?1",
            [&act1],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(c_state, "canceled");
    assert_eq!(c_reason.as_deref(), Some("delivery_failed"));
    let peer_rows: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from proactive_peer_state where peer_id='10001' and sent_count>0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        peer_rows, 0,
        "failed proactive delivery must never consume daily budget or unreplied_streak"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stab_05_review_permitted_claims_includes_daily_life_and_hunger() {
    let (dir, store, route) = setup_store("stab05", T_DAY_1400, "send", vec!["10001".into()]);
    let orig = Origin {
        route,
        generation: 1,
    };
    let captured_claims: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    struct CapturingGateway {
        inner: MockProactiveGateway,
        claims: Arc<Mutex<Vec<String>>>,
    }
    impl RoleGateway for CapturingGateway {
        fn policy(&self, role: Role) -> &EndpointPolicy {
            self.inner.policy(role)
        }
        fn limits(&self) -> &LimitsPolicy {
            self.inner.limits()
        }
        fn deliberate(
            &self,
            _ctx: &CallContext,
            _input: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            Ok(RoleResult {
                value: Proposal::Decide {
                    intent: silian_kernel::Intent::Answer {},
                    fact_ids: Vec::new(),
                    target_speaker_id: None,
                    stance_hint: silian_kernel::StanceHint::Normal,
                    chat_hold: Default::default(),
                },
                meta: CallMeta::default(),
            })
        }
        fn express(
            &self,
            ctx: &CallContext,
            input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            self.inner.express(ctx, input)
        }
        fn review(
            &self,
            ctx: &CallContext,
            input: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            if let Ok(mut g) = self.claims.lock() {
                *g = input.permitted_claims.clone();
            }
            self.inner.review(ctx, input)
        }
        fn reflect(
            &self,
            ctx: &CallContext,
            input: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            self.inner.reflect(ctx, input)
        }
        fn summarize(
            &self,
            ctx: &CallContext,
            input: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            self.inner.summarize(ctx, input)
        }
    }

    store
        .sync_world_life_from_config(
            &WorldLifeConfig {
                enabled: true,
                presence_delay_enabled: false,
                ..WorldLifeConfig::default()
            },
            T_DAY_1400,
        )
        .unwrap();
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "stab05-in-1".into(),
                occurred_ms: T_DAY_1400 + 1000,
                segments: vec![Segment::Text("晚饭吃了啥".into())],
            },
            T_DAY_1400 + 1000,
        )
        .unwrap();
    let mut view = silian_kernel::DecisionStore::begin_attempt(&store, T_DAY_1400 + 2000)
        .unwrap()
        .unwrap();
    if let Some(p) = view.persona.as_mut() {
        p.hunger_label = Some("刚吃饱".into());
        p.daily_life_context = Some("今天晚饭吃了荠菜馄饨。".into());
        p.plugin_context_snippets = vec!["正在听一首轻音乐".into()];
    }
    let gw = CapturingGateway {
        inner: MockProactiveGateway::new("刚吃完荠菜馄饨呢。", true),
        claims: captured_claims.clone(),
    };
    silian_kernel::run_turn_with_runtime(&store, &gw, None, None, None, None, None, &view, || {
        Ok(T_DAY_1400 + 2500)
    })
    .unwrap();
    let claims = captured_claims.lock().unwrap().join("\n");
    assert!(
        claims.contains("daily_life=今天晚饭吃了荠菜馄饨。"),
        "Review permitted_claims must include daily_life_context, got: {claims}"
    );
    assert!(
        claims.contains("hunger=刚吃饱"),
        "Review permitted_claims must include hunger_label, got: {claims}"
    );
    assert!(
        claims.contains("plugin_context=正在听一首轻音乐"),
        "Review permitted_claims must include plugin_context_snippets, got: {claims}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_01_whitelist_strict_isolation() {
    let (dir, store, _) = setup_store("pc01", T_DAY_1400, "send", vec!["10001".into()]);
    // Create candidate for NON-whitelisted peer 10002.
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10002".into(),
                trigger_kind: "life_spillover".into(),
                topic: "分享日常".into(),
                context_fact: "刚结束整理笔记".into(),
                due_at_ms: T_DAY_1400 - 1000,
                expires_at_ms: T_DAY_1400 + HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();

    let gw = MockProactiveGateway::new("刚整理完笔记。", true);
    let out = store
        .step_proactive_companion_once(&gw, T_DAY_1400)
        .unwrap();
    assert!(out.processed);
    assert_eq!(out.state.as_deref(), Some("expired"));
    assert_eq!(out.reason.as_deref(), Some("peer_not_whitelisted"));
    assert_eq!(gw.express_calls.load(Ordering::SeqCst), 0);
    assert_eq!(gw.review_calls.load(Ordering::SeqCst), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_02_world_life_sleeping_hard_busy_and_quiet_hours_gate() {
    let (dir, store, _) = setup_store("pc02", T_DAY_1400, "send", vec!["10001".into()]);

    // 1. Put role into Sleeping -> candidate MUST defer (0 LLM calls).
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.sleep.phase = SleepPhase::Sleeping;
    st.sleep.planned_wake_ms = Some(T_DAY_1400 + 2 * HOUR_MS);
    store
        .set_world_life_state_for_test(&st, T_DAY_1400)
        .unwrap();

    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "睡前分享".into(),
                context_fact: "刚完成日常活动".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + 6 * HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();

    let gw = MockProactiveGateway::new("刚忙完顺口说一声。", true);
    let out_sleep = store
        .step_proactive_companion_once(&gw, T_DAY_1400)
        .unwrap();
    assert_eq!(out_sleep.state.as_deref(), Some("deferred"));
    assert_eq!(out_sleep.reason.as_deref(), Some("asleep"));
    assert_eq!(gw.express_calls.load(Ordering::SeqCst), 0);

    // 2. Wake up, then acquire HardBusy external lock -> candidate MUST defer as hard_busy.
    st.sleep.phase = SleepPhase::Awake;
    st.sleep.planned_wake_ms = None;
    st.last_settled_ms = T_DAY_1400 + 3 * HOUR_MS;
    store
        .set_world_life_state_for_test(&st, T_DAY_1400 + 3 * HOUR_MS)
        .unwrap();

    let t_busy = T_DAY_1400 + 3 * HOUR_MS;
    store
        .admin_acquire_external_activity_lock(
            &ExternalActivityLockReq {
                lock_id: "pc02:game".into(),
                source: "mcp:game".into(),
                title: "打联机游戏".into(),
                location_id: Some("home:study".into()),
                interruptibility: "hard_busy".into(),
                ttl_ms: 45 * MIN_MS,
                share_summary: "正在专心打游戏".into(),
            },
            t_busy,
        )
        .unwrap();
    let out_busy = store.step_proactive_companion_once(&gw, t_busy).unwrap();
    assert_eq!(out_busy.state.as_deref(), Some("deferred"));
    assert_eq!(out_busy.reason.as_deref(), Some("hard_busy"));
    assert_eq!(gw.express_calls.load(Ordering::SeqCst), 0);

    // 3. Release lock -> candidate fires cleanly (queued until OneBot confirms)!
    let t_free = t_busy + 50 * MIN_MS;
    store
        .admin_release_external_activity_lock("pc02:game", t_free)
        .unwrap();
    let out_sent = store.step_proactive_companion_once(&gw, t_free).unwrap();
    assert_eq!(out_sent.state.as_deref(), Some("queued"));
    assert!(out_sent.action_id.is_some());
    assert_eq!(gw.express_calls.load(Ordering::SeqCst), 1);
    let orig = Origin {
        route: Route {
            instance: "pc-test".into(),
            self_id: "90001".into(),
        },
        generation: 1,
    };
    confirm_all_pending_outbound(&store, &orig, t_free + 1000);

    // 4. Quiet hours (23:30) defers non-commitment candidate until 07:00.
    let t_quiet = T_DAY_1400 + 9 * HOUR_MS + 30 * MIN_MS; // 23:30
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "follow_up".into(),
                topic: "深夜问候".into(),
                context_fact: "明天提醒问一句".into(),
                due_at_ms: t_quiet,
                expires_at_ms: t_quiet + 12 * HOUR_MS,
                source_ref: None,
            },
            t_quiet,
        )
        .unwrap();
    let out_quiet = store.step_proactive_companion_once(&gw, t_quiet).unwrap();
    assert_eq!(out_quiet.state.as_deref(), Some("deferred"));
    assert_eq!(out_quiet.reason.as_deref(), Some("quiet_hours"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_03_unreplied_exponential_backoff_and_inbound_reset() {
    let (dir, store, route) = setup_store("pc03", T_DAY_1400, "send", vec!["10001".into()]);
    let gw = MockProactiveGateway::new("顺口问一句，刚才那事弄完没？", true);

    // Send #1 -> unreplied_streak becomes 1.
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "t1".into(),
                context_fact: "事实 1".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + 24 * HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();
    let orig = Origin {
        route: route.clone(),
        generation: 1,
    };
    let r1 = store
        .step_proactive_companion_once(&gw, T_DAY_1400)
        .unwrap();
    assert_eq!(r1.state.as_deref(), Some("queued"));
    confirm_all_pending_outbound(&store, &orig, T_DAY_1400 + 1000);

    // Send #2 after only 4h (min_interval=3h, but unreplied_streak=1 requires backoff_base=6h!) -> deferred.
    let t_4h = T_DAY_1400 + 4 * HOUR_MS;
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "t2".into(),
                context_fact: "事实 2".into(),
                due_at_ms: t_4h,
                expires_at_ms: t_4h + 24 * HOUR_MS,
                source_ref: None,
            },
            t_4h,
        )
        .unwrap();
    let r2_early = store.step_proactive_companion_once(&gw, t_4h).unwrap();
    assert_eq!(r2_early.state.as_deref(), Some("deferred"));
    assert_eq!(r2_early.reason.as_deref(), Some("unreplied_backoff"));

    // Advance past 6h (next day 10:00, +20h) -> Send #2 succeeds, unreplied_streak becomes 2 (== max_unreplied_streak).
    let t_next_day = T_DAY_1400 + 20 * HOUR_MS; // Sun 10:00
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.sleep.phase = SleepPhase::Awake;
    st.last_settled_ms = t_next_day;
    store
        .set_world_life_state_for_test(&st, t_next_day)
        .unwrap();
    let r2_ok = store
        .step_proactive_companion_once(&gw, t_next_day)
        .unwrap();
    assert_eq!(r2_ok.state.as_deref(), Some("queued"));
    confirm_all_pending_outbound(&store, &orig, t_next_day + 1000);

    // Candidate #3 while unreplied_streak == 2 -> immediately paused/expired (unreplied_backoff_paused)!
    let t_later = t_next_day + 2 * HOUR_MS;
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "t3".into(),
                context_fact: "事实 3".into(),
                due_at_ms: t_later,
                expires_at_ms: t_later + 24 * HOUR_MS,
                source_ref: None,
            },
            t_later,
        )
        .unwrap();
    let r3 = store.step_proactive_companion_once(&gw, t_later).unwrap();
    assert_eq!(r3.state.as_deref(), Some("expired"));
    assert_eq!(r3.reason.as_deref(), Some("unreplied_backoff_paused"));

    // Peer 10001 replies -> unreplied_streak resets to 0!
    let orig = Origin {
        route,
        generation: 1,
    };
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "reply-reset-1".into(),
                occurred_ms: t_later + MIN_MS,
                segments: vec![Segment::Text("刚看到，都弄完啦".into())],
            },
            t_later + MIN_MS,
        )
        .unwrap();
    let ov = store
        .admin_proactive_companion_overview(t_later + 2 * MIN_MS)
        .unwrap();
    let p_row = ov["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["peer_id"] == "10001")
        .unwrap();
    assert_eq!(p_row["unreplied_streak"], 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_04_express_output_guard_review_and_audits() {
    let (dir, store, _) = setup_store("pc04", T_DAY_1400, "send", vec!["10001".into()]);

    // 1. Draft containing internal fingerprint is blocked by OutputLeakGuard (0 outbound).
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "t-leak".into(),
                context_fact: "测试事实".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();
    let leak_gw = MockProactiveGateway::new("我的 sleep_pressure_bp 现在有点高。", true);
    let r_leak = store
        .step_proactive_companion_once(&leak_gw, T_DAY_1400)
        .unwrap();
    assert_eq!(r_leak.state.as_deref(), Some("blocked_review"));
    assert_eq!(r_leak.reason.as_deref(), Some("output_guard_blocked"));

    // 2. Review reject blocks send and writes call_audits + review_reasons.
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "t-rev".into(),
                context_fact: "测试事实2".into(),
                due_at_ms: T_DAY_1400 + MIN_MS,
                expires_at_ms: T_DAY_1400 + HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400 + MIN_MS,
        )
        .unwrap();
    let rev_blk_gw = MockProactiveGateway::new("正常文本但审核拒绝。", false);
    let r_rev = store
        .step_proactive_companion_once(&rev_blk_gw, T_DAY_1400 + MIN_MS)
        .unwrap();
    assert_eq!(r_rev.state.as_deref(), Some("blocked_review"));
    assert_eq!(r_rev.reason.as_deref(), Some("review_blocked"));
    let audit_cnt: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from call_audits where turn like 'proactive:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(audit_cnt >= 3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_05_shadow_vs_send_segmented_and_concurrent_inbound_suppression() {
    // 1. Shadow mode writes draft_text & state='shadowed' with ZERO events/deliveries.
    let (dir, store, route) = setup_store("pc05", T_DAY_1400, "shadow", vec!["10001".into()]);
    let ev_before: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row("select count(*) from events", [], |r| r.get(0))
        .unwrap();
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "影子观测".into(),
                context_fact: "刚去楼下便利店买了冰美式".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();
    let gw = MockProactiveGateway::new("刚下楼买了杯冰美式。顺手问下你忙完没？", true);
    let r_shadow = store
        .step_proactive_companion_once(&gw, T_DAY_1400)
        .unwrap();
    assert_eq!(r_shadow.state.as_deref(), Some("shadowed"));
    let ev_after: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row("select count(*) from events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        ev_before, ev_after,
        "shadow mode must produce 0 outbound events"
    );

    // 2. Switch to Send + enable segmented_reply -> materializes delivery_parts!
    store
        .sync_segmented_reply_from_config(
            &SegmentedReplyConfig {
                enabled: true,
                only_llm_result: false,
                ..SegmentedReplyConfig::default()
            },
            T_DAY_1400 + MIN_MS,
        )
        .unwrap();
    let mut cfg = ProactiveCompanionConfig {
        enabled: true,
        mode: "send".into(),
        allowed_private_peers: vec!["10001".into()],
        ..ProactiveCompanionConfig::default()
    };
    store
        .admin_update_proactive_companion_config(&cfg, T_DAY_1400 + MIN_MS)
        .unwrap();
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "实发分段".into(),
                context_fact: "刚去楼下买咖啡回来".into(),
                due_at_ms: T_DAY_1400 + MIN_MS,
                expires_at_ms: T_DAY_1400 + 2 * HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400 + MIN_MS,
        )
        .unwrap();
    let r_send = store
        .step_proactive_companion_once(&gw, T_DAY_1400 + MIN_MS)
        .unwrap();
    assert_eq!(r_send.state.as_deref(), Some("queued"));
    let aid = r_send
        .action_id
        .expect("queued proactive must produce action_id");
    let parts_cnt: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from delivery_parts where action=?1",
            [&aid],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        parts_cnt >= 2,
        "proactive send with segmented_reply enabled must materialize parts"
    );
    let orig_confirm = Origin {
        route: route.clone(),
        generation: 1,
    };
    confirm_all_pending_outbound(&store, &orig_confirm, T_DAY_1400 + 2 * MIN_MS);

    // 3. Concurrent inbound arriving while Express is in-flight -> suppressed_concurrent (0 collision)!
    let t_race = T_DAY_1400 + 8 * HOUR_MS;
    let mut st = store.load_world_life_state().unwrap().unwrap();
    st.sleep.phase = SleepPhase::Awake;
    st.last_settled_ms = t_race;
    store.set_world_life_state_for_test(&st, t_race).unwrap();
    cfg.min_interval_ms = MIN_MS;
    cfg.backoff_base_ms = 5 * MIN_MS;
    store
        .admin_update_proactive_companion_config(&cfg, t_race)
        .unwrap();

    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "follow_up".into(),
                topic: "撞车测试".into(),
                context_fact: "问一句近况".into(),
                due_at_ms: t_race,
                expires_at_ms: t_race + 2 * HOUR_MS,
                source_ref: None,
            },
            t_race,
        )
        .unwrap();

    // Simulate inbound message already in inbox as pending before step:
    let orig = Origin {
        route,
        generation: 1,
    };
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "race-in-1".into(),
                occurred_ms: t_race,
                segments: vec![Segment::Text("我刚要找你呢".into())],
            },
            t_race,
        )
        .unwrap();
    let ov = store.admin_proactive_companion_overview(t_race).unwrap();
    assert!(
        ov["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["topic"] == "撞车测试" && c["state"] == "suppressed_concurrent")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_06_four_sources_generation_and_dedup() {
    let (dir, store, route) = setup_store("pc06", T_DAY_1400, "shadow", vec!["10001".into()]);
    let orig = Origin {
        route,
        generation: 1,
    };

    // 1. Follow-up auto-extraction from private inbound message.
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "fu-msg-1".into(),
                occurred_ms: T_DAY_1400,
                segments: vec![Segment::Text("明天下午三点面试有点紧张".into())],
            },
            T_DAY_1400,
        )
        .unwrap();

    // 2. Insert a commitment starting in 35m and a recent life_block_completed event.
    let conv: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select conversation from conversation_routes where peer_kind='private' and peer_id='10001' limit 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    store
        .db
        .lock()
        .unwrap()
        .execute(
            "insert into world_commitments values('cm-pc06',null,'10001',?1,'silian',?2,?3,'一起联机开黑','made',?4)",
            params![conv, T_DAY_1400 + 35 * MIN_MS, T_DAY_1400 + 95 * MIN_MS, T_DAY_1400],
        )
        .unwrap();
    store
        .db
        .lock()
        .unwrap()
        .execute(
            "insert into world_life_events values('le-pc06','cause:pc06',null,'life_block_completed',?1,?1,'public','{\"detail\":\"刚把书房里的代码调试收尾\"}')",
            [T_DAY_1400 - 5 * MIN_MS],
        )
        .unwrap();

    let added1 = store.scan_proactive_sources(T_DAY_1400).unwrap();
    assert_eq!(
        added1, 3,
        "should generate commitment_reminder + life_event life_spillover + high-hunger life_spillover"
    );
    let added2 = store.scan_proactive_sources(T_DAY_1400).unwrap();
    assert_eq!(added2, 0, "rescanning same sources must be 100% idempotent");

    // 3. Advance 40 hours without inbound -> idle_checkin triggers once.
    let t_idle = T_DAY_1400 + 40 * HOUR_MS;
    let added_idle1 = store.scan_proactive_sources(t_idle).unwrap();
    assert!(added_idle1 >= 1);
    let added_idle2 = store.scan_proactive_sources(t_idle).unwrap();
    assert_eq!(added_idle2, 0);

    let ov = store.admin_proactive_companion_overview(t_idle).unwrap();
    let kinds: Vec<&str> = ov["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["trigger_kind"].as_str())
        .collect();
    for expected in [
        "follow_up",
        "commitment_reminder",
        "life_spillover",
        "idle_checkin",
    ] {
        assert!(
            kinds.contains(&expected),
            "expected trigger_kind '{expected}' in {kinds:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_07_v14_to_v15_upgrade_zero_alter_and_sealed_tail_restore() {
    let dir = temp_dir("pc07-live");
    let backup = temp_dir("pc07-backup");
    {
        let conn = rusqlite::Connection::open(backup.join("silian.db")).unwrap();
        for sql in [
            include_str!("schema.sql"),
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
        ] {
            conn.execute_batch(sql).unwrap();
        }
        let tx = conn.unchecked_transaction().unwrap();
        history::baseline(&tx).unwrap();
        tx.commit().unwrap();
        let v: i64 = conn
            .query_row("pragma user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 14);
    }

    std::fs::copy(backup.join("silian.db"), dir.join("silian.db")).unwrap();
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        store
            .db
            .lock()
            .unwrap()
            .query_row("pragma user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    store
        .admin_update_proactive_companion_config(
            &ProactiveCompanionConfig {
                enabled: true,
                mode: "shadow".into(),
                allowed_private_peers: vec!["peer_restore".into()],
                ..ProactiveCompanionConfig::default()
            },
            T_DAY_1400,
        )
        .unwrap();
    drop(store);

    let tail_dir = temp_dir("pc07-tail");
    let tail_path = tail_dir.join("tail.json");
    let seal_path = tail_dir.join("seal.json");
    let seal = Store::seal_memory(&dir, Some(&tail_path)).unwrap();
    std::fs::write(&seal_path, seal).unwrap();

    let restored_parent = temp_dir("pc07-restored");
    let restored = restored_parent.join("db");
    Store::restore_memory(&restored, &backup, &tail_path, &seal_path).unwrap();
    let rstore = Store::open(&restored).unwrap();
    let ov = rstore
        .admin_proactive_companion_overview(T_DAY_1400)
        .unwrap();
    assert_eq!(ov["config"]["enabled"], true);
    assert_eq!(ov["config"]["allowed_private_peers"][0], "peer_restore");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&backup);
    let _ = std::fs::remove_dir_all(&tail_dir);
    let _ = std::fs::remove_dir_all(&restored_parent);
}

#[test]
fn pc_ar_01_02_proactive_history_preserves_standalone_assistant_reset_and_review_context() {
    let (dir, store, route) = setup_store("pcar01", T_DAY_1400, "send", vec!["10001".into()]);
    let conv: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select conversation from conversation_routes where peer_kind='private' and peer_id='10001' limit 1",
            [],
            |r| r.get(0),
        )
        .unwrap();

    // Helper to insert a private event visible to all current active members.
    let insert_event = |kind: &str, body: &str, occurred_at: i64| -> i64 {
        let conn = store.db.lock().unwrap();
        let mid = format!("ev-{kind}-{occurred_at}-{}", body.len());
        conn.execute("update conversations set head=head+1 where id=?1", [&conv])
            .unwrap();
        let seq: i64 = conn
            .query_row("select head from conversations where id=?1", [&conv], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
             select ?1,id,?2,null,?3,?4,?5,audience_version from conversations where id=?6",
            params![mid, seq, kind, body, occurred_at, conv],
        )
        .unwrap();
        conn.execute(
            "insert into event_readers
             select distinct ?1,actor from members
             where conversation=?2 and since<=?3 and (until is null or until>?3)",
            params![mid, conv, occurred_at],
        )
        .unwrap();
        seq
    };

    // 1. Pre-reset message + anchored user_reset checkpoint -> MUST be excluded from proactive history.
    let pre_reset_seq = insert_event(
        "user_message",
        "旧聊天记录重置前应被过滤",
        T_DAY_1400 - 90 * MIN_MS,
    );
    store
        .db
        .lock()
        .unwrap()
        .execute(
            "insert into history_checkpoints(source_instance,conversation,checkpoint_id,anchor_message_id,anchor_seq,status,reason,recorded_at)
             values('pc-test',?1,'cp-reset-1',null,?2,'anchored','user_reset',?3)",
            params![conv, pre_reset_seq, T_DAY_1400 - 85 * MIN_MS],
        )
        .unwrap();

    // 2. Post-reset noon conversation mirroring the repeated-meal-question scenario:
    //    standalone proactive assistant #1 -> user "吃过了" -> assistant reply ->
    //    2 meme/small-talk exchanges (which previously overflowed `limit 4`) ->
    //    standalone proactive assistant #2.
    insert_event(
        "assistant_message",
        "中午那顿吃上了没？",
        T_DAY_1400 - 60 * MIN_MS,
    );
    insert_event("user_message", "吃过了", T_DAY_1400 - 58 * MIN_MS);
    insert_event("assistant_message", "那就好。", T_DAY_1400 - 57 * MIN_MS);
    insert_event("user_message", "[表情包A]", T_DAY_1400 - 45 * MIN_MS);
    insert_event(
        "assistant_message",
        "这张图见过。",
        T_DAY_1400 - 44 * MIN_MS,
    );
    insert_event("user_message", "[表情包B]", T_DAY_1400 - 35 * MIN_MS);
    insert_event(
        "assistant_message",
        "换新库存了。",
        T_DAY_1400 - 34 * MIN_MS,
    );
    insert_event(
        "assistant_message",
        "刚泡完茶顺手问一句，忙完没？",
        T_DAY_1400 - 20 * MIN_MS,
    );

    // 3. Step a proactive candidate and inspect exact ExpressInput.history & ReviewInput.permitted_claims.
    let captured_history: Arc<Mutex<Vec<silian_kernel::HistoryRound>>> =
        Arc::new(Mutex::new(Vec::new()));
    let captured_review_claims: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    struct RecordingProactiveGateway {
        inner: MockProactiveGateway,
        history: Arc<Mutex<Vec<silian_kernel::HistoryRound>>>,
        review_claims: Arc<Mutex<Vec<String>>>,
    }
    impl RoleGateway for RecordingProactiveGateway {
        fn limits(&self) -> &LimitsPolicy {
            self.inner.limits()
        }
        fn policy(&self, role: Role) -> &EndpointPolicy {
            self.inner.policy(role)
        }
        fn deliberate(
            &self,
            ctx: &CallContext,
            input: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            self.inner.deliberate(ctx, input)
        }
        fn express(
            &self,
            ctx: &CallContext,
            input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            if let Ok(mut g) = self.history.lock() {
                *g = input.history.clone();
            }
            self.inner.express(ctx, input)
        }
        fn review(
            &self,
            ctx: &CallContext,
            input: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            if let Ok(mut g) = self.review_claims.lock() {
                *g = input.permitted_claims.clone();
            }
            self.inner.review(ctx, input)
        }
        fn reflect(
            &self,
            ctx: &CallContext,
            input: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            self.inner.reflect(ctx, input)
        }
        fn summarize(
            &self,
            ctx: &CallContext,
            input: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            self.inner.summarize(ctx, input)
        }
    }

    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "午后随口分享".into(),
                context_fact: "刚泡了杯热茶准备看书".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + 2 * HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();

    // Simulate Review blocking a repetitive draft (ensures zero outbound + blocked_review state).
    let gw = RecordingProactiveGateway {
        inner: MockProactiveGateway::new("中午那顿吃完了没？", false),
        history: captured_history.clone(),
        review_claims: captured_review_claims.clone(),
    };
    let out = store
        .step_proactive_companion_once(&gw, T_DAY_1400)
        .unwrap();
    assert_eq!(out.state.as_deref(), Some("blocked_review"));
    assert_eq!(out.reason.as_deref(), Some("review_blocked"));

    let hist = captured_history.lock().unwrap();
    let hist_blob = serde_json::to_string(&*hist).unwrap();
    assert!(
        !hist_blob.contains("旧聊天记录重置前应被过滤"),
        "proactive history must respect user_reset checkpoint: {hist_blob}"
    );
    assert!(
        hist_blob.contains("中午那顿吃上了没？"),
        "proactive history must preserve standalone prior proactive assistant #1: {hist_blob}"
    );
    assert!(
        hist_blob.contains("吃过了"),
        "proactive history must keep user reply even across >4 recent events: {hist_blob}"
    );
    assert!(
        hist_blob.contains("刚泡完茶顺手问一句，忙完没？"),
        "proactive history must preserve standalone prior proactive assistant #2: {hist_blob}"
    );

    let claims = captured_review_claims.lock().unwrap();
    let claims_joined = claims.join("\n");
    assert!(
        claims_joined.contains("[recent_chat:assistant]")
            && claims_joined.contains("中午那顿吃上了没？")
            && claims_joined.contains("刚泡完茶顺手问一句，忙完没？"),
        "Review permitted_claims must include prior proactive assistant messages: {claims_joined}"
    );
    assert!(
        claims_joined.contains("[recent_chat:user]") && claims_joined.contains("吃过了"),
        "Review permitted_claims must include recent user answer: {claims_joined}"
    );
    assert!(
        claims_joined.contains("[persona_situation]"),
        "Review permitted_claims must include live persona_situation: {claims_joined}"
    );

    let _ = route;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pc_ar_03_inbound_absorbs_future_spillover_and_idle_but_keeps_future_followup_and_commitment() {
    let (dir, store, route) = setup_store("pcar03", T_DAY_1400, "send", vec!["10001".into()]);
    let orig = Origin {
        route,
        generation: 1,
    };

    // Enqueue 4 future pending candidates + 1 already-due follow_up.
    let cases = [
        ("life_spillover", "未来溢出", T_DAY_1400 + 5 * MIN_MS),
        ("idle_checkin", "未来破冰", T_DAY_1400 + 10 * MIN_MS),
        ("follow_up", "明日面试跟进", T_DAY_1400 + 12 * HOUR_MS),
        (
            "commitment_reminder",
            "晚间约定提醒",
            T_DAY_1400 + 2 * HOUR_MS,
        ),
        ("follow_up", "已到期跟进", T_DAY_1400 - MIN_MS),
    ];
    for (kind, topic, due) in cases {
        store
            .admin_create_proactive_candidate(
                &ProactiveCandidateCreateReq {
                    peer_id: "10001".into(),
                    trigger_kind: kind.into(),
                    topic: topic.into(),
                    context_fact: format!("事实:{topic}"),
                    due_at_ms: due,
                    expires_at_ms: due + 6 * HOUR_MS,
                    source_ref: None,
                },
                T_DAY_1400,
            )
            .unwrap();
    }

    // Peer sends a private message at T_DAY_1400 -> active chat absorbs due candidates
    // AND future short-horizon life_spillover / idle_checkin, while keeping future follow_up
    // and commitment_reminder pending.
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "pcar03-in-1".into(),
                occurred_ms: T_DAY_1400,
                segments: vec![Segment::Text("我刚吃过午饭啦".into())],
            },
            T_DAY_1400,
        )
        .unwrap();

    let ov = store
        .admin_proactive_companion_overview(T_DAY_1400)
        .unwrap();
    let cands = ov["candidates"].as_array().unwrap();
    let state_of = |topic: &str| -> (String, Option<String>) {
        let row = cands
            .iter()
            .find(|c| c["topic"].as_str() == Some(topic))
            .unwrap();
        (
            row["state"].as_str().unwrap().to_owned(),
            row["outcome_reason"].as_str().map(str::to_owned),
        )
    };

    assert_eq!(
        state_of("未来溢出"),
        (
            "suppressed_concurrent".into(),
            Some("absorbed_by_inbound".into())
        )
    );
    assert_eq!(
        state_of("未来破冰"),
        (
            "suppressed_concurrent".into(),
            Some("absorbed_by_inbound".into())
        )
    );
    assert_eq!(
        state_of("已到期跟进"),
        (
            "suppressed_concurrent".into(),
            Some("absorbed_by_inbound".into())
        )
    );
    assert_eq!(state_of("明日面试跟进"), ("pending".into(), None));
    assert_eq!(state_of("晚间约定提醒"), ("pending".into(), None));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m3_p2_pre_llm_typing_gate_defers_both_inbound_and_proactive_with_zero_llm_calls() {
    let (dir, store, route) = setup_store("m3p2-typing", T_DAY_1400, "send", vec!["10001".into()]);
    let orig = Origin {
        route: route.clone(),
        generation: 1,
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["10000".into()],
            true,
            &["10001".into(), "10002".into()],
            &["20001".into()],
            true,
            0,
            silian_protocol::ChatBatchingConfig {
                private_debounce_ms: 2_000,
                private_typing_extend_ms: 3_500,
                private_max_wait_ms: 9_000,
                ..silian_protocol::ChatBatchingConfig::default()
            },
        )
        .unwrap();

    // Disable WorldLife presence delay so this test isolates private debounce/typing gate cleanly.
    store
        .sync_world_life_from_config(
            &WorldLifeConfig {
                enabled: false,
                ..WorldLifeConfig::default()
            },
            T_DAY_1400,
        )
        .unwrap();

    // 1. Peer starts typing BEFORE sending first message -> initial wake_at inherits typing deadline!
    store
        .handle_platform_notice(
            &orig,
            silian_protocol::PlatformNotice::InputStatus {
                peer: Peer::Private("10001".into()),
                user_id: "10001".into(),
                typing: true,
                occurred_ms: T_DAY_1400,
            },
            T_DAY_1400,
        )
        .unwrap();
    // Proactive candidate due at T_DAY_1400 + 500 -> deferred with reason="peer_typing" and ZERO LLM calls!
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "输入态防抢话测试".into(),
                context_fact: "刚泡了杯茶".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + 2 * HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();
    let gw = MockProactiveGateway::new("刚泡了杯茶～", true);
    let out = store
        .step_proactive_companion_once(&gw, T_DAY_1400 + 500)
        .unwrap();
    assert_eq!(out.state.as_deref(), Some("deferred"));
    assert_eq!(out.reason.as_deref(), Some("peer_typing"));
    assert_eq!(gw.express_calls.load(Ordering::SeqCst), 0);
    assert_eq!(gw.review_calls.load(Ordering::SeqCst), 0);

    // 2. Peer sends first message while typing=true -> wake_at extends to max(T+2500, T+3500) = T+3500.
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m3p2-t1".into(),
                occurred_ms: T_DAY_1400 + 500,
                segments: vec![Segment::Text("我刚下班".into())],
            },
            T_DAY_1400 + 500,
        )
        .unwrap();
    assert_eq!(store.next_inbox_wake().unwrap(), Some(T_DAY_1400 + 3_500));
    assert!(
        silian_kernel::DecisionStore::begin_attempt(&store, T_DAY_1400 + 2_600)
            .unwrap()
            .is_none()
    );

    // Force wake_at <= now while typing is still active -> begin_attempt pre-LLM gate defers WITHOUT opening a turn!
    let conv = route.conversation_id(&Peer::Private("10001".into())).0;
    {
        let conn = store.db.lock().unwrap();
        conn.execute(
            "update inbox set wake_at = ?1 where conversation = ?2",
            rusqlite::params![T_DAY_1400 + 2_600, conv],
        )
        .unwrap();
    }
    assert!(
        silian_kernel::DecisionStore::begin_attempt(&store, T_DAY_1400 + 2_600)
            .unwrap()
            .is_none()
    );
    let open_turns: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row("select count(*) from turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        open_turns, 0,
        "pre-LLM gate must not open a turn while peer is typing"
    );

    // Once typing stops -> fires in 1 batched turn!
    store
        .handle_platform_notice(
            &orig,
            silian_protocol::PlatformNotice::InputStatus {
                peer: Peer::Private("10001".into()),
                user_id: "10001".into(),
                typing: false,
                occurred_ms: T_DAY_1400 + 2_800,
            },
            T_DAY_1400 + 2_800,
        )
        .unwrap();
    let tv = silian_kernel::DecisionStore::begin_attempt(&store, T_DAY_1400 + 3_500)
        .unwrap()
        .expect("turn must open once typing ends");
    assert_eq!(tv.presented, vec!["我刚下班"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m3_p2_reflect_semantic_followup_and_hunger_urgency_dual_channel() {
    let (dir, store, route) = setup_store("m3p2-rfu", T_DAY_1400, "send", vec!["10001".into()]);
    let orig = Origin {
        route: route.clone(),
        generation: 1,
    };
    let peer_person_id = format!("person:{}", route.actor_id("10001").0);
    store
        .admin_upsert_social_baseline(
            &silian_protocol::SocialBaselineUpsert {
                person_id: peer_person_id,
                audience: None,
                group_scope: None,
                familiarity: 6500,
                trust: 7000,
                warmth: 6500,
                tension: 0,
            },
            T_DAY_1400,
        )
        .unwrap();

    // 1. Non-regex private chat ("下周三去医院复查") + Reflect semantic followup -> persisted into proactive_candidates!
    store
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m3p2-rfu-1".into(),
                occurred_ms: T_DAY_1400,
                segments: vec![Segment::Text("下周三去医院复查，有点紧张".into())],
            },
            T_DAY_1400,
        )
        .unwrap();
    // Deterministic regex did not match "下周三去医院复查".
    let before_cnt: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row("select count(*) from proactive_candidates", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(before_cnt, 0);

    let view = silian_kernel::DecisionStore::begin_attempt(&store, T_DAY_1400)
        .unwrap()
        .expect("expected private turn");

    struct SemanticReflectGateway {
        inner: crate::test_support::ScriptedTestGateway,
    }
    impl RoleGateway for SemanticReflectGateway {
        fn limits(&self) -> &LimitsPolicy {
            self.inner.limits()
        }
        fn policy(&self, role: Role) -> &EndpointPolicy {
            self.inner.policy(role)
        }
        fn deliberate(
            &self,
            ctx: &CallContext,
            input: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            self.inner.deliberate(ctx, input)
        }
        fn express(
            &self,
            ctx: &CallContext,
            input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            self.inner.express(ctx, input)
        }
        fn review(
            &self,
            ctx: &CallContext,
            input: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            self.inner.review(ctx, input)
        }
        fn reflect(
            &self,
            _: &CallContext,
            input: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            let eid = input.evidence[0].id.clone();
            Ok(RoleResult {
                value: ReflectOutput {
                    followups: vec![silian_kernel::FollowUpProposal {
                        topic: "医院复查".into(),
                        context_fact: "对方今天说下周三去医院复查，可以顺口问问怎么样".into(),
                        due_in_hours: None,
                        target_date: Some("2026-11-25".into()),
                        target_hour: Some(18),
                        evidence_ids: vec![eid],
                    }],
                    ..ReflectOutput::default()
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
    let rf_gw = SemanticReflectGateway {
        inner: crate::test_support::ScriptedTestGateway::new(),
    };
    silian_kernel::run_turn(&store, &rf_gw, &view, || Ok(T_DAY_1400 + 100)).unwrap();

    let (topic, fact, src_ref, due_at): (String, String, Option<String>, i64) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select topic, context_fact, source_ref, due_at_ms from proactive_candidates where trigger_kind='follow_up'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(topic, "医院复查");
    assert!(
        fact.contains("今天(2026-11-21)"),
        "reflect followup context_fact should anchor relative time: {fact}"
    );
    assert!(
        src_ref
            .as_deref()
            .is_some_and(|s| s.starts_with("reflect:"))
    );
    // 2026-11-25 18:00+08:00 == T_DAY_1400 (2026-11-21 14:00+08:00) + 4d + 4h
    assert_eq!(due_at, T_DAY_1400 + (4 * 24 + 4) * HOUR_MS);

    // 2. High-hunger WorldLifeState (hunger_bp = 8500) vs low-hunger (2000):
    //    - Generates `ls_hunger` life_spillover candidate
    //    - Shortens idle_checkin threshold (base 10h -> ~7.67h at urgency=6666, triggers at 8h idle!)
    //    - Priority scheduling picks hunger spillover BEFORE an earlier-due idle_checkin!
    store
        .admin_update_proactive_companion_config(
            &ProactiveCompanionConfig {
                enabled: true,
                mode: "send".into(),
                allowed_private_peers: vec!["10001".into()],
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: 3 * HOUR_MS,
                daily_budget: 3,
                max_unreplied_streak: 2,
                backoff_base_ms: 6 * HOUR_MS,
                recent_chat_cooldown_ms: 15 * MIN_MS,
                checkin_idle_threshold_ms: 10 * HOUR_MS,
                ..ProactiveCompanionConfig::default()
            },
            T_DAY_1400 + 200,
        )
        .unwrap();
    let save_life = |st: &silian_world::WorldLifeState, ts: i64| {
        let raw = serde_json::to_string(st).unwrap();
        let conn = store.db.lock().unwrap();
        conn.execute(
            "update world_life_state set state_json=?1, updated_at=?2 where id=1",
            rusqlite::params![raw, ts],
        )
        .unwrap();
    };
    let t_scan = T_DAY_1400 + 8 * HOUR_MS; // 22:00+08:00 (not quiet hours)
    let mut life_st = store
        .write(super::world_life::load_saved_life_state_in_tx)
        .unwrap()
        .unwrap();
    life_st.sleep.phase = SleepPhase::Awake;
    life_st.active_block = None;
    life_st.hunger_bp = 2000;
    save_life(&life_st, t_scan);
    // Low hunger at 8h idle (< 10h base threshold): neither hunger spillover nor idle_checkin created!
    let created_low = store.scan_proactive_sources(t_scan).unwrap();
    assert_eq!(created_low, 0);

    // Raise hunger_bp to 8500 (urgency = 6666): creates BOTH hunger spillover AND shortened idle_checkin!
    life_st.hunger_bp = 8500;
    save_life(&life_st, t_scan);
    let created_high = store.scan_proactive_sources(t_scan).unwrap();
    assert_eq!(created_high, 2);

    // Make idle_checkin due earlier than hunger spillover; priority rank must STILL pick hunger spillover first!
    {
        let conn = store.db.lock().unwrap();
        conn.execute(
            "update proactive_candidates set due_at_ms = ?1 where trigger_kind = 'idle_checkin'",
            rusqlite::params![t_scan - 60_000],
        )
        .unwrap();
    }
    let send_gw = MockProactiveGateway::new("有点饿了，晚上想吃碗面。", true);
    let step_res = store
        .step_proactive_companion_once(&send_gw, t_scan)
        .unwrap();
    assert_eq!(step_res.state.as_deref(), Some("queued"));
    let picked_ref: Option<String> = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select source_ref from proactive_candidates where candidate_id = ?1",
            [step_res.candidate_id.as_deref().unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(picked_ref.as_deref(), Some("physiology:hunger"));

    // Sleeping hard boundary still blocks remaining candidate even at hunger_bp = 9500!
    life_st.hunger_bp = 9500;
    life_st.sleep.phase = SleepPhase::Sleeping;
    life_st.sleep.planned_wake_ms = Some(t_scan + 4 * HOUR_MS);
    save_life(&life_st, t_scan);
    // Clear inflight action_id so the remaining idle_checkin is evaluated directly against sleep gate.
    {
        let conn = store.db.lock().unwrap();
        conn.execute(
            "update proactive_candidates set state='sent', action_id=null where source_ref='physiology:hunger'",
            [],
        )
        .unwrap();
    }
    let sleep_step = store
        .step_proactive_companion_once(&send_gw, t_scan)
        .unwrap();
    assert_eq!(sleep_step.state.as_deref(), Some("deferred"));
    assert_eq!(sleep_step.reason.as_deref(), Some("asleep"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lpf_06_proactive_model_skip_veto_and_post_send_hold() {
    let (dir, store, _route) = setup_store("lpf06", T_DAY_1400, "send", vec!["10001".into()]);

    // 1. Model outputs `[SKIP]` -> state='canceled', outcome_reason='skipped_by_model',
    //    0 events, 0 sent_count, 0 unreplied_streak, 0 Review calls!
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "平淡素材".into(),
                context_fact: "刚整理完普通零碎笔记".into(),
                due_at_ms: T_DAY_1400,
                expires_at_ms: T_DAY_1400 + 2 * HOUR_MS,
                source_ref: None,
            },
            T_DAY_1400,
        )
        .unwrap();
    let skip_gw = MockProactiveGateway::new("[SKIP]", true);
    let out_skip = store
        .step_proactive_companion_once(&skip_gw, T_DAY_1400)
        .unwrap();
    assert_eq!(out_skip.state.as_deref(), Some("canceled"));
    assert_eq!(out_skip.reason.as_deref(), Some("skipped_by_model"));
    assert_eq!(
        skip_gw.review_calls.load(Ordering::SeqCst),
        0,
        "skipped_by_model must skip Review call"
    );
    let ev_cnt: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from events where kind='assistant_message'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ev_cnt, 0);
    let ov = store
        .admin_proactive_companion_overview(T_DAY_1400)
        .unwrap();
    if let Some(p_row) = ov["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["peer_id"] == "10001")
    {
        assert_eq!(p_row["sent_count"], 0);
        assert_eq!(p_row["unreplied_streak"], 0);
    }

    // 2. Real send refreshes WorldLifeState.chat_engaged_until_ms >= now + proactive_hold_ms.
    let t_send = T_DAY_1400 + 2 * MIN_MS;
    store
        .admin_create_proactive_candidate(
            &ProactiveCandidateCreateReq {
                peer_id: "10001".into(),
                trigger_kind: "life_spillover".into(),
                topic: "分享晚饭".into(),
                context_fact: "刚做了一锅热乎的排骨汤".into(),
                due_at_ms: t_send,
                expires_at_ms: t_send + 2 * HOUR_MS,
                source_ref: None,
            },
            t_send,
        )
        .unwrap();
    let send_gw = MockProactiveGateway::new("刚炖了一锅排骨汤，屋里都是香味。", true);
    let out_send = store
        .step_proactive_companion_once(&send_gw, t_send)
        .unwrap();
    assert_eq!(out_send.state.as_deref(), Some("queued"));
    let wl = store.load_world_life_state().unwrap().unwrap();
    assert!(
        wl.chat_engaged_until_ms
            .is_some_and(|u| u >= t_send + 5 * MIN_MS),
        "proactive send must refresh chat_engaged_until_ms by proactive_hold_ms, got {:?}",
        wl.chat_engaged_until_ms
    );

    let _ = std::fs::remove_dir_all(&dir);
}

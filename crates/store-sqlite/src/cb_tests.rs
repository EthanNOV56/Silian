use super::test_support::ScriptedTestGateway;
use super::*;
use silian_kernel::{
    CallContext, CallMeta, DecisionStore, DeliberateInput, EndpointPolicy, ExpressDraft,
    ExpressInput, Intent, LimitsPolicy, ModelError, Proposal, ReflectInput, ReflectOutput,
    ReviewDecision, ReviewInput, ReviewRejectCode, Role, RoleGateway, RoleResult, StanceHint,
    SummarizeInput, SummarizeOutput,
};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};

const T0: i64 = 1_794_790_800_000; // 2026-11-16 09:00:00 Asia/Shanghai

fn test_route() -> Route {
    Route {
        instance: "qq-cb".into(),
        self_id: "9000".into(),
    }
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    let c = store.db.lock().unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn setup_cb_store(
    dir: &Path,
    require_mention: bool,
    cooldown_ms: i64,
    batching: ChatBatchingConfig,
) -> (Store, Origin) {
    let store = Store::open(dir).unwrap();
    let route = test_route();
    store
        .configure_onebot_route_with_batching(
            route.clone(),
            &["1001".into(), "1002".into()],
            &["2001".into()],
            require_mention,
            cooldown_ms,
            batching,
        )
        .unwrap();
    let origin = Origin {
        route,
        generation: 1,
    };
    store.on_connection_ready(&origin, T0).unwrap();
    store
        .sync_group_members(
            &origin,
            "2001",
            &["1001".into(), "1002".into(), "1003".into(), "9000".into()],
            T0,
        )
        .unwrap();
    (store, origin)
}

struct RecordedDeliberate {
    _presented: Vec<String>,
    trigger_kind: Option<String>,
    group_thread_context: Vec<String>,
}

/// Counting & recording RoleGateway wrapper for asserting exact model calls and DeliberateInput fields.
struct CountingGateway {
    inner: ScriptedTestGateway,
    deliberate_calls: AtomicUsize,
    deliberate_inputs: StdMutex<Vec<RecordedDeliberate>>,
    force_silent: bool,
    force_review_block: bool,
}

impl CountingGateway {
    fn new() -> Self {
        Self {
            inner: ScriptedTestGateway::new(),
            deliberate_calls: AtomicUsize::new(0),
            deliberate_inputs: StdMutex::new(Vec::new()),
            force_silent: false,
            force_review_block: false,
        }
    }

    fn calls(&self) -> usize {
        self.deliberate_calls.load(Ordering::SeqCst)
    }
}

impl RoleGateway for CountingGateway {
    fn limits(&self) -> &LimitsPolicy {
        self.inner.limits()
    }
    fn policy(&self, role: Role) -> &EndpointPolicy {
        self.inner.policy(role)
    }
    fn deliberate(
        &self,
        cx: &CallContext,
        input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        self.deliberate_calls.fetch_add(1, Ordering::SeqCst);
        self.deliberate_inputs
            .lock()
            .unwrap()
            .push(RecordedDeliberate {
                _presented: input.presented.clone(),
                trigger_kind: input.trigger_kind.clone(),
                group_thread_context: input.group_thread_context.clone(),
            });
        if self.force_silent {
            return Ok(RoleResult {
                value: Proposal::Decide {
                    intent: Intent::Silent {},
                    fact_ids: Vec::new(),
                    target_speaker_id: None,
                    stance_hint: StanceHint::Normal,
                    chat_hold: Default::default(),
                },
                meta: CallMeta::default(),
            });
        }
        self.inner.deliberate(cx, input)
    }
    fn express(
        &self,
        cx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        self.inner.express(cx, input)
    }
    fn review(
        &self,
        cx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        if self.force_review_block {
            return Ok(RoleResult {
                value: ReviewDecision {
                    allow: false,
                    reject_code: ReviewRejectCode::None,
                    reason: Some("blocked by test".into()),
                },
                meta: CallMeta::default(),
            });
        }
        self.inner.review(cx, input)
    }
    fn reflect(
        &self,
        cx: &CallContext,
        input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError> {
        self.inner.reflect(cx, input)
    }
    fn summarize(
        &self,
        cx: &CallContext,
        input: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        self.inner.summarize(cx, input)
    }
}

#[test]
fn cb_01_input_status_whitelist_and_zero_side_effects() {
    let dir = std::env::temp_dir().join(format!("silian-cb-01-{}", uid()));
    let (store, origin) = setup_cb_store(
        &dir,
        false,
        0,
        ChatBatchingConfig {
            private_debounce_ms: 2_000,
            private_typing_extend_ms: 3_500,
            private_max_wait_ms: 9_000,
            ..ChatBatchingConfig::default()
        },
    );

    // Authorized private peer typing on/off with no pending inbox -> 0 anomalies, 0 inbox, 0 events.
    for (typing, ts) in [(true, T0 + 100), (false, T0 + 200)] {
        store
            .handle_platform_notice(
                &origin,
                PlatformNotice::InputStatus {
                    peer: Peer::Private("1001".into()),
                    user_id: "1001".into(),
                    typing,
                    occurred_ms: ts,
                },
                ts,
            )
            .unwrap();
    }
    // Unauthorized peer -> silently ignored, 0 anomalies, 0 inbox.
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private("9999".into()),
                user_id: "9999".into(),
                typing: true,
                occurred_ms: T0 + 300,
            },
            T0 + 300,
        )
        .unwrap();
    // Group input_status -> silently ignored, 0 anomalies, 0 inbox.
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Group("2001".into()),
                user_id: "1001".into(),
                typing: true,
                occurred_ms: T0 + 400,
            },
            T0 + 400,
        )
        .unwrap();

    assert_eq!(
        scalar::<i64>(&store, "select count(*) from channel_anomalies"),
        0
    );
    assert_eq!(scalar::<i64>(&store, "select count(*) from inbox"), 0);
    assert_eq!(scalar::<i64>(&store, "select count(*) from events"), 0);

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cb_02_private_debounce_typing_extend_hard_cap_and_command_bypass() {
    let dir = std::env::temp_dir().join(format!("silian-cb-02-{}", uid()));
    let (store, origin) = setup_cb_store(
        &dir,
        false,
        0,
        ChatBatchingConfig {
            private_debounce_ms: 2_000,
            private_typing_extend_ms: 3_500,
            private_max_wait_ms: 9_000,
            ..ChatBatchingConfig::default()
        },
    );
    let model = CountingGateway::new();

    // Scenario A: T=0 "买了冰美式", T=1000 typing=true, T=2500 "暗号A", T=3200 typing=false -> fires at T=3800 in 1 turn!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "201".into(),
                occurred_ms: T0,
                segments: vec![Segment::Text("买了冰美式".into())],
            },
            T0,
        )
        .unwrap();
    assert_eq!(store.next_inbox_wake().unwrap(), Some(T0 + 2_000));
    assert!(store.begin_attempt(T0 + 500).unwrap().is_none());

    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private("1001".into()),
                user_id: "1001".into(),
                typing: true,
                occurred_ms: T0 + 1_000,
            },
            T0 + 1_000,
        )
        .unwrap();
    assert_eq!(store.next_inbox_wake().unwrap(), Some(T0 + 4_500));

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "202".into(),
                occurred_ms: T0 + 2_500,
                segments: vec![Segment::Text("暗号A".into())],
            },
            T0 + 2_500,
        )
        .unwrap();
    assert_eq!(store.next_inbox_wake().unwrap(), Some(T0 + 4_500));

    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private("1001".into()),
                user_id: "1001".into(),
                typing: false,
                occurred_ms: T0 + 3_200,
            },
            T0 + 3_200,
        )
        .unwrap();
    assert_eq!(store.next_inbox_wake().unwrap(), Some(T0 + 3_800));
    assert!(store.begin_attempt(T0 + 3_799).unwrap().is_none());

    let view_a = store
        .begin_attempt(T0 + 3_800)
        .unwrap()
        .expect("expected batched private turn at T=3800");
    assert_eq!(view_a.presented, vec!["买了冰美式", "暗号A"]);
    silian_kernel::run_turn(&store, &model, &view_a, || Ok(T0 + 3_850)).unwrap();
    assert_eq!(model.calls(), 1);
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from calls where state='stale'"),
        0
    );

    // Scenario B: Continuous typing=true every 2s for 12s -> MUST fire at exact hard cap T_b + 9000ms!
    let tb = T0 + 20_000;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1002".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "203".into(),
                occurred_ms: tb,
                segments: vec![Segment::Text("持续打字测试".into())],
            },
            tb,
        )
        .unwrap();
    for step in [1_500, 3_500, 5_500, 7_500] {
        store
            .handle_platform_notice(
                &origin,
                PlatformNotice::InputStatus {
                    peer: Peer::Private("1002".into()),
                    user_id: "1002".into(),
                    typing: true,
                    occurred_ms: tb + step,
                },
                tb + step,
            )
            .unwrap();
    }
    assert_eq!(store.next_inbox_wake().unwrap(), Some(tb + 9_000));
    assert!(store.begin_attempt(tb + 8_999).unwrap().is_none());
    let view_b = store
        .begin_attempt(tb + 9_000)
        .unwrap()
        .expect("expected hard-cap fire at tb+9000");
    assert_eq!(view_b.presented, vec!["持续打字测试"]);
    silian_kernel::run_turn(&store, &model, &view_b, || Ok(tb + 9_010)).unwrap();
    assert_eq!(model.calls(), 2);

    // Scenario C: Explicit "/" command bypasses debounce with 0ms wait, even if a stray typing=true arrives.
    let tc = T0 + 40_000;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "204".into(),
                occurred_ms: tc,
                segments: vec![Segment::Text("/状态".into())],
            },
            tc,
        )
        .unwrap();
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::InputStatus {
                peer: Peer::Private("1001".into()),
                user_id: "1001".into(),
                typing: true,
                occurred_ms: tc,
            },
            tc,
        )
        .unwrap();
    let view_c = store
        .begin_attempt(tc)
        .unwrap()
        .expect("slash command must bypass debounce immediately even after typing=true");
    assert_eq!(view_c.presented, vec!["/状态"]);
    // All slash-prefixed messages bypass conversational LLM completely (0 extra model calls).
    silian_kernel::run_turn(&store, &model, &view_c, || Ok(tc + 10)).unwrap();
    assert_eq!(model.calls(), 2);

    // Scenario D: In-flight open turn hits Conflict (stale) while new message arrives -> waits for debounce and absorbs batch!
    let td = T0 + 60_000;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "205".into(),
                occurred_ms: td,
                segments: vec![Segment::Text("第一半".into())],
            },
            td,
        )
        .unwrap();
    let stale_view = store.begin_attempt(td + 2_000).unwrap().unwrap();
    assert_eq!(stale_view.presented, vec!["第一半"]);
    // Simulate concurrent second message arriving while first turn is open, plus a scoped identity
    // binding change on 1001 making the first turn genuinely stale.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "206".into(),
                occurred_ms: td + 2_400,
                segments: vec![Segment::Text("第二半".into())],
            },
            td + 2_400,
        )
        .unwrap();
    let actor_1001 = origin.route.actor_id("1001").0;
    store
        .db
        .lock()
        .unwrap()
        .execute(
            "insert or replace into memory_bindings(actor, person) values(?1, 'person:rebound-1001')",
            [&actor_1001],
        )
        .unwrap();
    // Stale commit fails with Conflict.
    let err = silian_kernel::run_turn(&store, &model, &stale_view, || Ok(td + 2_500)).unwrap_err();
    assert_eq!(err, Error::Conflict);
    // Next attempt waits until debounce wake (td + 4400) rather than immediately firing again!
    assert!(store.begin_attempt(td + 2_600).unwrap().is_none());
    let converged_view = store
        .begin_attempt(td + 4_400)
        .unwrap()
        .expect("expected converged batch after stale retry wait");
    assert_eq!(converged_view.presented, vec!["第一半", "第二半"]);
    silian_kernel::run_turn(&store, &model, &converged_view, || Ok(td + 4_450)).unwrap();

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cb_03_group_addressing_direct_to_other_and_reply_to_self() {
    let dir = std::env::temp_dir().join(format!("silian-cb-03-{}", uid()));
    let (store, origin) = setup_cb_store(
        &dir,
        false,
        0,
        ChatBatchingConfig {
            group_natural_join: true,
            ..ChatBatchingConfig::default()
        },
    );
    let model = CountingGateway::new();

    // Real-world counterexample: 1001 @1002 asks a question -> DirectToOther -> silent, 0 model calls.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "301".into(),
                occurred_ms: T0 + 1_000,
                segments: vec![
                    Segment::At("1002".into()),
                    Segment::Text("你晚上五点去哪？".into()),
                ],
            },
            T0 + 1_000,
        )
        .unwrap();
    assert!(store.begin_attempt(T0 + 1_100).unwrap().is_none());
    assert_eq!(model.calls(), 0);

    // 1002 replies to 1001's message 301 containing "你" -> MUST be DirectToOther, silent, 0 model calls!
    let in_reply_other = match store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "302".into(),
                occurred_ms: T0 + 2_000,
                segments: vec![
                    Segment::Reply("301".into()),
                    Segment::Text("你刚说五点去朋友家玩，顺路一起吗？".into()),
                ],
            },
            T0 + 2_000,
        )
        .unwrap()
    {
        Ingress::Accepted(id) => id,
        other => panic!("unexpected ingress: {other:?}"),
    };
    assert!(store.begin_attempt(T0 + 2_100).unwrap().is_none());
    assert_eq!(model.calls(), 0);
    let disp_302: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition from inbox where input_id=?1",
            [&in_reply_other.0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(disp_302, "silent");

    // Now Silian replies to a direct @self in group 2001 and gets confirmed platform_msg_id "bot-501".
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "303".into(),
                occurred_ms: T0 + 3_000,
                segments: vec![Segment::At("9000".into()), Segment::Text("你好呀".into())],
            },
            T0 + 3_000,
        )
        .unwrap();
    let v303 = store.begin_attempt(T0 + 3_100).unwrap().unwrap();
    assert_eq!(v303.trigger_kind, "direct");
    let c303 = silian_kernel::run_turn(&store, &model, &v303, || Ok(T0 + 3_150)).unwrap();
    let action_id = c303.action.expect("expected outbound group action");
    let att = store
        .claim_outbound_for_origin(&origin, T0 + 3_200)
        .unwrap()
        .unwrap();
    assert_eq!(att.action, action_id);
    let echo = "ob-1-bot-501";
    let _disp = store
        .prepare_outbound_for_origin(&origin, &att.action, att.number, echo, T0 + 3_210)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            echo,
            OutboundReceipt::Confirmed {
                platform_msg_id: "501".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 3_220,
        )
        .unwrap();

    // Even if require_mention is turned ON, replying directly to Silian's own msg "501" WITHOUT @self
    // MUST classify as ReplyToSelf and respond normally!
    let group_conv = origin.route.conversation_id(&Peer::Group("2001".into())).0;
    store.set_group_policy(&group_conv, true, true, 0).unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "304".into(),
                occurred_ms: T0 + 4_000,
                segments: vec![
                    Segment::Reply("501".into()),
                    Segment::Text("顺便问下你的安排".into()),
                ],
            },
            T0 + 4_000,
        )
        .unwrap();
    let v304 = store
        .begin_attempt(T0 + 4_100)
        .unwrap()
        .expect("ReplyToSelf must bypass require_mention and open turn");
    assert_eq!(v304.trigger_kind, "direct");
    silian_kernel::run_turn(&store, &model, &v304, || Ok(T0 + 4_150)).unwrap();
    assert_eq!(model.calls(), 2);

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cb_04_group_micro_window_batching_and_steering_cancel() {
    let dir = std::env::temp_dir().join(format!("silian-cb-04-{}", uid()));
    let (store, origin) = setup_cb_store(
        &dir,
        false,
        0,
        ChatBatchingConfig {
            group_batch_window_ms: 1_500,
            group_batch_max_messages: 6,
            group_natural_join: true,
            ..ChatBatchingConfig::default()
        },
    );
    let model = CountingGateway::new();

    // Scenario A: T=0 pure @self (empty text), T=600 "明天几点？" -> merged into 1 turn at T=1500!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "401".into(),
                occurred_ms: T0,
                segments: vec![Segment::At("9000".into())],
            },
            T0,
        )
        .unwrap();
    assert_eq!(store.next_inbox_wake().unwrap(), Some(T0 + 1_500));

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "402".into(),
                occurred_ms: T0 + 600,
                segments: vec![Segment::Text("明天几点？".into())],
            },
            T0 + 600,
        )
        .unwrap();
    assert!(store.begin_attempt(T0 + 1_499).unwrap().is_none());
    let va = store
        .begin_attempt(T0 + 1_500)
        .unwrap()
        .expect("expected merged group turn at T+1500");
    assert_eq!(va.trigger_kind, "direct");
    assert_eq!(va.presented, vec!["明天几点？"]);
    let turn_input_count: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from turn_inputs where turn=?1",
            [&va.turn],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(turn_input_count, 2);
    silian_kernel::run_turn(&store, &model, &va, || Ok(T0 + 1_550)).unwrap();
    assert_eq!(model.calls(), 1);

    // Scenario B: OpenFloor candidate enters window, 500ms later same sender @other -> cancels candidate!
    let tb = T0 + 10_000;
    let open_in = match store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "403".into(),
                occurred_ms: tb,
                segments: vec![Segment::Text("有人知道附近哪家咖啡好喝吗？".into())],
            },
            tb,
        )
        .unwrap()
    {
        Ingress::Accepted(id) => id,
        other => panic!("unexpected ingress: {other:?}"),
    };
    assert_eq!(store.next_inbox_wake().unwrap(), Some(tb + 1_500));

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "404".into(),
                occurred_ms: tb + 500,
                segments: vec![
                    Segment::At("1003".into()),
                    Segment::Text("你常去那家叫啥？".into()),
                ],
            },
            tb + 500,
        )
        .unwrap();

    let (disp, wake): (String, Option<i64>) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition, wake_at from inbox where input_id=?1",
            [&open_in.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(disp, "silent");
    assert!(wake.is_none());
    assert!(store.begin_attempt(tb + 2_000).unwrap().is_none());
    assert_eq!(model.calls(), 1);

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cb_05_density_cap_fatigue_decay_decline_and_restart_persistence() {
    let dir = std::env::temp_dir().join(format!("silian-cb-05-{}", uid()));
    let cfg = ChatBatchingConfig {
        group_batch_window_ms: 0,
        group_natural_join: true,
        group_followup_window_ms: 90_000,
        group_density_window_ms: 300_000,
        group_density_max_replies: 2,
        group_fatigue_halflife_ms: 300_000,
        ..ChatBatchingConfig::default()
    };
    let (store, origin) = setup_cb_store(&dir, false, 0, cfg);
    for u in ["1001", "1002"] {
        let pid = format!("person:{}", origin.route.actor_id(u).0);
        store
            .admin_upsert_social_baseline(
                &SocialBaselineUpsert {
                    person_id: pid,
                    audience: Some("private".into()),
                    group_scope: Some(String::new()),
                    familiarity: 3500,
                    trust: 4500,
                    warmth: 4500,
                    tension: 0,
                },
                T0,
            )
            .unwrap();
    }
    let model = CountingGateway::new();

    // 1st open topic -> RespondNaturalJoin, deliberate sees trigger_kind="natural_join" + thread context!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "501".into(),
                occurred_ms: T0 + 1_000,
                segments: vec![Segment::Text("有人知道周末天气怎么样吗？".into())],
            },
            T0 + 1_000,
        )
        .unwrap();
    let v1 = store.begin_attempt(T0 + 1_100).unwrap().unwrap();
    assert_eq!(v1.trigger_kind, "natural_join");
    assert!(!v1.group_thread_context.is_empty());
    silian_kernel::run_turn(&store, &model, &v1, || Ok(T0 + 1_150)).unwrap();
    assert_eq!(model.calls(), 1);
    {
        let recorded = model.deliberate_inputs.lock().unwrap();
        assert_eq!(recorded[0].trigger_kind.as_deref(), Some("natural_join"));
        assert!(!recorded[0].group_thread_context.is_empty());
    }

    // 2nd open topic -> RespondNaturalJoin -> committed reply 2!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "502".into(),
                occurred_ms: T0 + 10_000,
                segments: vec![Segment::Text("请问附近有推荐的书店吗？".into())],
            },
            T0 + 10_000,
        )
        .unwrap();
    let v2 = store.begin_attempt(T0 + 10_100).unwrap().unwrap();
    assert_eq!(v2.trigger_kind, "natural_join");
    silian_kernel::run_turn(&store, &model, &v2, || Ok(T0 + 10_150)).unwrap();
    assert_eq!(model.calls(), 2);

    // Restart Store to verify GroupConversationHeat persists across restarts!
    drop(store);
    let (store, origin) = setup_cb_store(&dir, false, 0, cfg);

    // 3rd open topic within 5m -> blocked by SilenceDensityLimit (0 model calls)!
    let in3 = match store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1003".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "503".into(),
                occurred_ms: T0 + 20_000,
                segments: vec![Segment::Text("大家觉得哪部电影好看？".into())],
            },
            T0 + 20_000,
        )
        .unwrap()
    {
        Ingress::Accepted(id) => id,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(store.begin_attempt(T0 + 20_100).unwrap().is_none());
    assert_eq!(model.calls(), 2);
    let disp3: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition from inbox where input_id=?1",
            [&in3.0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(disp3, "silent");

    // Explicit @self STILL replies despite density cap!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1003".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "504".into(),
                occurred_ms: T0 + 25_000,
                segments: vec![
                    Segment::At("9000".into()),
                    Segment::Text("帮我记一下这个".into()),
                ],
            },
            T0 + 25_000,
        )
        .unwrap();
    let v4 = store
        .begin_attempt(T0 + 25_100)
        .unwrap()
        .expect("explicit @self must bypass density limit");
    assert_eq!(v4.trigger_kind, "direct");
    silian_kernel::run_turn(&store, &model, &v4, || Ok(T0 + 25_150)).unwrap();
    assert_eq!(model.calls(), 3);

    // After density window + fatigue halflife expires (T0 + 400_000), explicit decline suppresses next open topic.
    let td = T0 + 400_000;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "505".into(),
                occurred_ms: td,
                segments: vec![Segment::Text("别插嘴，我们自己聊".into())],
            },
            td,
        )
        .unwrap();
    assert!(store.begin_attempt(td + 100).unwrap().is_none());

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "506".into(),
                occurred_ms: td + 5_000,
                segments: vec![Segment::Text("有人知道地铁几点停运吗？".into())],
            },
            td + 5_000,
        )
        .unwrap();
    assert!(store.begin_attempt(td + 5_100).unwrap().is_none());
    assert_eq!(model.calls(), 3);

    // Blocked review does NOT increment heat / density.
    let te = td + 200_000;
    let blocking_model = CountingGateway {
        force_review_block: true,
        ..CountingGateway::new()
    };
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "507".into(),
                occurred_ms: te,
                segments: vec![Segment::Text("请问这里几点关门？".into())],
            },
            te,
        )
        .unwrap();
    let v507 = store.begin_attempt(te + 100).unwrap().unwrap();
    let c507 = silian_kernel::run_turn(&store, &blocking_model, &v507, || Ok(te + 150)).unwrap();
    assert!(c507.action.is_none());
    // Heat still has 0 replies in current window!
    let reply_events_after: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from events where kind='assistant_message' and occurred_at>=?1",
            [te],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reply_events_after, 0);

    // Two-party back-and-forth with double-texting (A, B, A, B, B) still suppresses natural_join!
    let tf = te + 200_000;
    for (idx, (sender, text)) in [
        ("1001", "今天加班吗"),
        ("1002", "不加，准点走"),
        ("1001", "那一起吃晚饭"),
        ("1002", "行啊"),
        ("1002", "请问你几点能到地铁口？"),
    ]
    .iter()
    .enumerate()
    {
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group("2001".into()),
                    sender: (*sender).into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: format!("52{idx}"),
                    occurred_ms: tf + (idx as i64) * 1_000,
                    segments: vec![Segment::Text((*text).into())],
                },
                tf + (idx as i64) * 1_000,
            )
            .unwrap();
    }
    assert!(
        store.begin_attempt(tf + 6_000).unwrap().is_none(),
        "double-texted two-party exchange (A,B,A,B,B) must not trigger natural_join"
    );

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cb_06_unpresented_recall_suppression_private_and_group() {
    let dir = std::env::temp_dir().join(format!("silian-cb-06-{}", uid()));
    let (store, origin) = setup_cb_store(
        &dir,
        false,
        0,
        ChatBatchingConfig {
            private_debounce_ms: 2_000,
            private_typing_extend_ms: 3_500,
            private_max_wait_ms: 9_000,
            group_batch_window_ms: 1_500,
            ..ChatBatchingConfig::default()
        },
    );

    // Private message recalled 500ms after send (inside 2000ms debounce window) -> recalled, 0 turns!
    let p_in = match store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "601".into(),
                occurred_ms: T0,
                segments: vec![Segment::Text("test".into())],
            },
            T0,
        )
        .unwrap()
    {
        Ingress::Accepted(id) => id,
        other => panic!("unexpected: {other:?}"),
    };
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::MessageRecalled {
                peer: Peer::Private("1001".into()),
                message_id: "601".into(),
                occurred_ms: T0 + 500,
            },
            T0 + 500,
        )
        .unwrap();

    let (p_disp, p_wake, p_known): (String, Option<i64>, Option<i64>) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition, wake_at, known_at from inbox where input_id=?1",
            [&p_in.0],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(p_disp, "recalled");
    assert!(p_wake.is_none());
    assert!(p_known.is_none());
    assert!(store.begin_attempt(T0 + 5_000).unwrap().is_none());

    // Group @self message recalled inside 1500ms micro-window -> recalled, 0 turns!
    let g_in = match store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "602".into(),
                occurred_ms: T0 + 10_000,
                segments: vec![Segment::At("9000".into()), Segment::Text("误发消息".into())],
            },
            T0 + 10_000,
        )
        .unwrap()
    {
        Ingress::Accepted(id) => id,
        other => panic!("unexpected: {other:?}"),
    };
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::MessageRecalled {
                peer: Peer::Group("2001".into()),
                message_id: "602".into(),
                occurred_ms: T0 + 10_400,
            },
            T0 + 10_400,
        )
        .unwrap();

    let (g_disp, g_wake): (String, Option<i64>) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition, wake_at from inbox where input_id=?1",
            [&g_in.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(g_disp, "recalled");
    assert!(g_wake.is_none());
    assert!(store.begin_attempt(T0 + 15_000).unwrap().is_none());
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from platform_recalls"),
        2
    );

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

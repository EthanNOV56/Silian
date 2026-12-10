//! Offline acceptance test suite for `segmented-reply` Phase 1 (SR-03, SR-04, SR-05, SR-06).
use super::test_support::ScriptedTestGateway;
use super::*;
use silian_kernel::{
    CallContext, CallMeta, DecisionStore, DeliberateInput, EndpointPolicy, ExpressDraft,
    ExpressInput, Intent, LimitsPolicy, ModelError, Proposal, ReflectInput, ReflectOutput,
    ReviewDecision, ReviewInput, ReviewRejectCode, Role, RoleGateway, RoleResult, StanceHint,
    SummarizeInput, SummarizeOutput,
};
use std::sync::Mutex as StdMutex;

const T0: i64 = 1_794_790_800_000;

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("silian-sr-{tag}-{}", uid()));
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
        instance: "qq-sr".into(),
        self_id: "9000".into(),
    }
}

/// Scripted RoleGateway that returns caller-controlled reply text and optionally cites recalled memory.
struct CustomReplyGateway {
    inner: ScriptedTestGateway,
    reply_text: StdMutex<String>,
    recall_all_candidates: bool,
}

impl CustomReplyGateway {
    fn new(reply: &str) -> Self {
        Self {
            inner: ScriptedTestGateway::new(),
            reply_text: StdMutex::new(reply.to_owned()),
            recall_all_candidates: false,
        }
    }

    fn with_recall_all(mut self) -> Self {
        self.recall_all_candidates = true;
        self
    }

    fn set_reply(&self, reply: &str) {
        *self.reply_text.lock().unwrap() = reply.to_owned();
    }
}

impl RoleGateway for CustomReplyGateway {
    fn limits(&self) -> &LimitsPolicy {
        self.inner.limits()
    }
    fn policy(&self, role: Role) -> &EndpointPolicy {
        self.inner.policy(role)
    }
    fn deliberate(
        &self,
        _ctx: &CallContext,
        input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        let fact_ids: Vec<String> = if self.recall_all_candidates {
            input.facts.iter().map(|e| e.id.clone()).collect()
        } else {
            input.facts.iter().map(|e| e.id.clone()).collect()
        };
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
        _input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        Ok(RoleResult {
            value: ExpressDraft {
                text: self.reply_text.lock().unwrap().clone(),
            },
            meta: CallMeta::default(),
        })
    }
    fn review(
        &self,
        _ctx: &CallContext,
        _input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        Ok(RoleResult {
            value: ReviewDecision {
                allow: true,
                reject_code: ReviewRejectCode::None,
                reason: None,
            },
            meta: CallMeta::default(),
        })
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

fn run_one(store: &Store, model: &impl RoleGateway, now: i64) -> silian_kernel::CommitRef {
    let view = store
        .begin_attempt(now)
        .unwrap()
        .expect("expected pending turn");
    silian_kernel::run_turn(store, model, &view, || Ok(now)).unwrap()
}

fn setup_store(dir: &Path, seg_cfg: Option<SegmentedReplyConfig>) -> (Store, Origin) {
    let store = Store::open(dir).unwrap();
    let route = test_route();
    store
        .configure_onebot_route(
            route.clone(),
            &["1001".into(), "1002".into()],
            &["2001".into()],
            false,
            0,
        )
        .unwrap();
    if let Some(cfg) = seg_cfg {
        store.sync_segmented_reply_from_config(&cfg, T0).unwrap();
    }
    let origin = Origin {
        route,
        generation: 1,
    };
    store.on_connection_ready(&origin, T0).unwrap();
    store
        .sync_group_members(
            &origin,
            "2001",
            &["1001".into(), "1002".into(), "9000".into()],
            T0,
        )
        .unwrap();
    (store, origin)
}

fn create_v9_db(dir: &Path) {
    let mut conn = Connection::open(dir.join("silian.db")).unwrap();
    conn.execute_batch("pragma foreign_keys=on;").unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute_batch(include_str!("schema.sql")).unwrap();
    tx.execute_batch(include_str!("v2.sql")).unwrap();
    history::baseline(&tx).unwrap();
    tx.execute_batch(include_str!("v3.sql")).unwrap();
    decision::append(&tx, serde_json::json!({"migration": 3, "instance": uid()})).unwrap();
    tx.execute_batch(include_str!("v4.sql")).unwrap();
    decision::append(&tx, serde_json::json!({"migration": 4, "instance": uid()})).unwrap();
    tx.execute_batch(include_str!("v5.sql")).unwrap();
    decision::append(&tx, serde_json::json!({"migration": 5, "instance": uid()})).unwrap();
    tx.execute_batch(include_str!("v6.sql")).unwrap();
    decision::append(&tx, serde_json::json!({"migration": 6, "instance": uid()})).unwrap();
    tx.execute_batch(include_str!("v7.sql")).unwrap();
    decision::append(&tx, serde_json::json!({"migration": 7, "instance": uid()})).unwrap();
    tx.execute_batch(include_str!("v8.sql")).unwrap();
    decision::append(&tx, serde_json::json!({"migration": 8, "instance": uid()})).unwrap();
    tx.execute_batch(include_str!("v9.sql")).unwrap();
    decision::append(&tx, serde_json::json!({"migration": 9, "instance": uid()})).unwrap();
    history::track(&tx).unwrap();
    history::flush(&tx).unwrap();
    tx.commit().unwrap();
}

/// SR-03: v9 -> v10 lossless upgrade + cross-version restore_memory + default disabled zero regression.
#[test]
fn sr_03_default_disabled_zero_regression_and_v9_to_v10_upgrade_restore() {
    let live = TempDir::new("sr03-live");
    let backup_v9 = TempDir::new("sr03-bkp9");
    let tail_dir = TempDir::new("sr03-tail");
    let restored_parent = TempDir::new("sr03-restored-parent");
    let restored_target = restored_parent.path().join("restored-v10");

    create_v9_db(live.path());
    std::fs::copy(
        live.path().join("silian.db"),
        backup_v9.path().join("silian.db"),
    )
    .unwrap();

    // 1. Upgrade v9 -> v10 and verify default enabled=false produces 0 delivery_parts.
    {
        let (store, origin) = setup_store(live.path(), None);
        assert_eq!(
            scalar::<i64>(&store, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
        assert!(
            !scalar::<bool>(
                &store,
                "select exists(select 1 from pragma_foreign_key_check)"
            ),
            "v9 -> v10 FK check failed"
        );
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: "m-sr03-1".into(),
                    occurred_ms: T0 + 10,
                    segments: vec![Segment::Text("今天怎么样".into())],
                },
                T0 + 10,
            )
            .unwrap();
        let gw = CustomReplyGateway::new("今天天气真好。你要不要出门呀？我去买杯咖啡~");
        let cr = run_one(&store, &gw, T0 + 20);
        let aid = cr.action.expect("action expected");
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from delivery_parts"),
            0,
            "default enabled=false must keep delivery_parts empty"
        );
        let att = store
            .claim_outbound_for_origin(&origin, T0 + 30)
            .unwrap()
            .expect("single outbound attempt");
        assert_eq!(att.action, aid);
        assert_eq!(att.part_index, None);
        let disp = store
            .prepare_outbound_part_for_origin(
                &origin,
                &att.action,
                att.part_index,
                att.number,
                "ob-1-single-1",
                T0 + 30,
            )
            .unwrap()
            .expect("dispatch");
        assert_eq!(disp.text, "今天天气真好。你要不要出门呀？我去买杯咖啡~");
        assert_eq!(disp.part_index, None);
        assert_eq!(disp.part_total, None);
        store
            .settle_outbound_by_echo(
                &origin,
                "ob-1-single-1",
                OutboundReceipt::Confirmed {
                    platform_msg_id: "pm-single-1".into(),
                    status: "ok".into(),
                    retcode: 0,
                },
                T0 + 40,
            )
            .unwrap();

        // Also write a v10 segmented_reply_config row to verify V10_TABLES journal replay!
        let admin_cfg = SegmentedReplyConfig {
            enabled: true,
            max_segments: 4,
            ..Default::default()
        };
        store
            .admin_update_segmented_reply_config(&admin_cfg, T0 + 50)
            .unwrap();
    }

    // Reopen live to verify journal projection check passes on v10.
    {
        let reopened = Store::open(live.path()).unwrap();
        assert_eq!(
            scalar::<i64>(&reopened, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // Seal tail and cross-version restore from v9 backup -> v10 restored dir!
    let tail_file = tail_dir.path().join("tail.json");
    let seal_file = tail_dir.path().join("seal.json");
    let seal_json = Store::seal_memory(live.path(), Some(&tail_file)).unwrap();
    std::fs::write(&seal_file, seal_json).unwrap();
    Store::restore_memory(&restored_target, backup_v9.path(), &tail_file, &seal_file).unwrap();

    let rstore = Store::open(&restored_target).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    let cfg_json = rstore.admin_get_segmented_reply_config().unwrap();
    assert_eq!(cfg_json["config"]["enabled"], true);
    assert_eq!(cfg_json["config"]["max_segments"], 4);
    assert_eq!(cfg_json["updated_by"], "admin");
}

/// SR-04: Ordered multi-part delivery, cross-session non-blocking, single full event/memory,
/// per-part platform_receipts, and ReplyToSelf quote resolution for any bubble.
#[test]
fn sr_04_ordered_segmented_delivery_cross_session_non_blocking_and_receipt_quotes() {
    let dir = TempDir::new("sr04");
    let seg_cfg = SegmentedReplyConfig {
        enabled: true,
        min_interval_ms: 1_000,
        max_interval_ms: 2_500,
        log_jitter_ms: 200,
        strip_trailing_periods: true,
        ..SegmentedReplyConfig::default()
    };
    let (store, origin) = setup_store(dir.path(), Some(seg_cfg));

    // Session A (group 2001 so we can also test ReplyToSelf addressing on bubble #2!).
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-in-1".into(),
                occurred_ms: T0 + 100,
                segments: vec![
                    Segment::At("9000".into()),
                    Segment::Text("今天有什么安排呀".into()),
                ],
            },
            T0 + 100,
        )
        .unwrap();
    let full_reply = "今天天气真好。你要不要出门呀？我去买杯咖啡~";
    let gw = CustomReplyGateway::new(full_reply);
    let cr_a = run_one(&store, &gw, T0 + 1_000);
    let aid_a = cr_a.action.expect("action A");
    let mid_a = cr_a.message.expect("message A");

    // 1) events keeps exactly 1 full assistant_message; delivery_parts has 3 ordered parts.
    let ev_body: String = scalar(
        &store,
        &format!("select body from events where message_id='{mid_a}'"),
    );
    assert_eq!(ev_body, full_reply);
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!("select count(*) from delivery_parts where action='{aid_a}'")
        ),
        3
    );

    // Command reply (/生活) is exempt from segmentation even when enabled=true!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "p-cmd-1".into(),
                occurred_ms: T0 + 1_001,
                segments: vec![Segment::Text("/生活".into())],
            },
            T0 + 1_001,
        )
        .unwrap();
    let cr_cmd = run_one(&store, &gw, T0 + 1_002);
    let aid_cmd = cr_cmd.action.expect("cmd action");
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!("select count(*) from delivery_parts where action='{aid_cmd}'")
        ),
        0,
        "command replies must never be segmented"
    );

    // Claim & confirm part 0 of Session A at T0 + 1_000 (first drain or prioritize part 0).
    let att0 = store
        .claim_outbound_for_origin(&origin, T0 + 1_000)
        .unwrap()
        .expect("part 0 ready immediately");
    assert_eq!(att0.action, aid_a);
    assert_eq!(att0.part_index, Some(0));
    let echo0 = format!("ob-1-{aid_a}-p0-{}", att0.number);
    let disp0 = store
        .prepare_outbound_part_for_origin(&origin, &aid_a, Some(0), att0.number, &echo0, T0 + 1_000)
        .unwrap()
        .expect("disp 0");
    assert_eq!(disp0.text, "今天天气真好");
    assert_eq!(disp0.part_index, Some(0));
    assert_eq!(disp0.part_total, Some(3));
    store
        .settle_outbound_by_echo(
            &origin,
            &echo0,
            OutboundReceipt::Confirmed {
                platform_msg_id: "pm-a0".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 1_000,
        )
        .unwrap();

    // Part 1 now has not_before_ms = (T0 + 1_000) + delay_ms >= T0 + 2_000.
    let part1_due: i64 = scalar(
        &store,
        &format!(
            "select not_before_ms from delivery_parts where action='{aid_a}' and part_index=1"
        ),
    );
    assert!(part1_due >= T0 + 2_000);

    // Drain cmd single delivery first so Session B test is isolated.
    let att_cmd = store
        .claim_outbound_for_origin(&origin, T0 + 1_050)
        .unwrap()
        .expect("cmd delivery not blocked by session A part 1");
    assert_eq!(att_cmd.action, aid_cmd);
    assert_eq!(att_cmd.part_index, None);
    store
        .prepare_outbound_part_for_origin(
            &origin,
            &aid_cmd,
            None,
            att_cmd.number,
            "ob-1-cmd-1",
            T0 + 1_050,
        )
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            "ob-1-cmd-1",
            OutboundReceipt::Confirmed {
                platform_msg_id: "pm-cmd".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 1_050,
        )
        .unwrap();

    // 2) At T0 + 1_100 (BEFORE Session A's part 1 is due), Session B (private 1002) gets a reply
    // and MUST be claimed and delivered immediately without being blocked!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1002".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "p-b-1".into(),
                occurred_ms: T0 + 1_100,
                segments: vec![Segment::Text("在吗".into())],
            },
            T0 + 1_100,
        )
        .unwrap();
    gw.set_reply("在的呀");
    let cr_b = run_one(&store, &gw, T0 + 1_100);
    let aid_b = cr_b.action.expect("action B");

    let att_b = store
        .claim_outbound_for_origin(&origin, T0 + 1_100)
        .unwrap()
        .expect("Session B must be claimed immediately while Session A waits");
    assert_eq!(att_b.action, aid_b);
    assert_eq!(att_b.part_index, None);
    let disp_b = store
        .prepare_outbound_part_for_origin(
            &origin,
            &aid_b,
            None,
            att_b.number,
            "ob-1-b-1",
            T0 + 1_100,
        )
        .unwrap()
        .unwrap();
    assert_eq!(disp_b.text, "在的呀");
    store
        .settle_outbound_by_echo(
            &origin,
            "ob-1-b-1",
            OutboundReceipt::Confirmed {
                platform_msg_id: "pm-b0".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 1_100,
        )
        .unwrap();

    // Still before part1_due: nothing ready.
    assert!(
        store
            .claim_outbound_for_origin(&origin, part1_due - 1)
            .unwrap()
            .is_none()
    );

    // 3) Advance to part1_due -> claim/send/confirm part 1, then part 2.
    let att1 = store
        .claim_outbound_for_origin(&origin, part1_due)
        .unwrap()
        .expect("part 1 ready at not_before_ms");
    assert_eq!(att1.action, aid_a);
    assert_eq!(att1.part_index, Some(1));
    let echo1 = format!("ob-1-{aid_a}-p1-{}", att1.number);
    let disp1 = store
        .prepare_outbound_part_for_origin(&origin, &aid_a, Some(1), att1.number, &echo1, part1_due)
        .unwrap()
        .unwrap();
    assert_eq!(disp1.text, "你要不要出门呀？");
    store
        .settle_outbound_by_echo(
            &origin,
            &echo1,
            OutboundReceipt::Confirmed {
                platform_msg_id: "pm-a1".into(),
                status: "ok".into(),
                retcode: 0,
            },
            part1_due,
        )
        .unwrap();

    let part2_due: i64 = scalar(
        &store,
        &format!(
            "select not_before_ms from delivery_parts where action='{aid_a}' and part_index=2"
        ),
    );
    assert!(part2_due >= part1_due + 1_000);
    assert!(
        store
            .claim_outbound_for_origin(&origin, part2_due - 1)
            .unwrap()
            .is_none()
    );

    let att2 = store
        .claim_outbound_for_origin(&origin, part2_due)
        .unwrap()
        .expect("part 2 ready");
    assert_eq!(att2.part_index, Some(2));
    let echo2 = format!("ob-1-{aid_a}-p2-{}", att2.number);
    let disp2 = store
        .prepare_outbound_part_for_origin(&origin, &aid_a, Some(2), att2.number, &echo2, part2_due)
        .unwrap()
        .unwrap();
    assert_eq!(disp2.text, "我去买杯咖啡~");
    store
        .settle_outbound_by_echo(
            &origin,
            &echo2,
            OutboundReceipt::Confirmed {
                platform_msg_id: "pm-a2".into(),
                status: "ok".into(),
                retcode: 0,
            },
            part2_due,
        )
        .unwrap();

    // Parent delivery converged to 'confirmed'; all 3 receipts point to mid_a!
    let parent_state: String = scalar(
        &store,
        &format!("select state from delivery where action='{aid_a}'"),
    );
    assert_eq!(parent_state, "confirmed");
    let receipt_count: i64 = scalar(
        &store,
        &format!(
            "select count(*) from platform_receipts where action='{aid_a}' and message_id='{mid_a}'"
        ),
    );
    assert_eq!(receipt_count, 3);

    // 4) User quotes bubble #2 ("pm-a1") in group 2001 -> resolves to original assistant message & ReplyToSelf!
    let quote_ts = part2_due + 500;
    let ing = store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-in-quote-2".into(),
                occurred_ms: quote_ts,
                segments: vec![
                    Segment::Reply("pm-a1".into()),
                    Segment::Text("好呀一起去".into()),
                ],
            },
            quote_ts,
        )
        .unwrap();
    let Ingress::Accepted(inp_quote) = ing else {
        panic!("expected accepted quote message");
    };
    let (quote_mid, target_mid): (String, String) = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select e.message_id, mr.target_message_id
             from events e join message_replies mr on mr.message_id=e.message_id
             where e.input_id=?1",
            [&inp_quote.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(target_mid, mid_a);
    let conv_g = origin.route.conversation_id(&Peer::Group("2001".into())).0;
    let (addr, expanded) = store
        .write(|tx| {
            let addr = store.resolve_group_addressing_in_tx(
                tx,
                &inp_quote.0,
                &conv_g,
                "好呀一起去",
                false,
                &origin.route.namespace(),
            )?;
            let exp =
                super::onebot::resolve_reply_structured_in_tx(tx, &conv_g, &quote_mid, quote_ts)?;
            Ok((addr, exp))
        })
        .unwrap();
    assert_eq!(addr, silian_world::GroupAddressing::ReplyToSelf);
    let resolved = expanded.unwrap();
    assert_eq!(resolved.author_label.as_deref(), Some("self"));
    assert_eq!(resolved.body, full_reply);
}

/// SR-05: Disconnect/reconnect resumes remaining parts with zero resend of confirmed parts;
/// retryable failure retries only the failed part; non-retryable fails & suppresses tail; Unknown holds tail.
#[test]
fn sr_05_disconnect_reconnect_resume_and_retryable_failure_no_resend() {
    let dir = TempDir::new("sr05");
    let seg_cfg = SegmentedReplyConfig {
        enabled: true,
        min_interval_ms: 500,
        max_interval_ms: 800,
        log_jitter_ms: 0,
        ..SegmentedReplyConfig::default()
    };
    let (store, origin1) = setup_store(dir.path(), Some(seg_cfg));
    let gw = CustomReplyGateway::new("第一句到了。第二句接着来！第三句收尾~");

    // --- Scenario 1: Disconnect after part 0 confirmed, reconnect on gen 2 ---
    store
        .receive_platform(
            &origin1,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "sr05-s1".into(),
                occurred_ms: T0 + 100,
                segments: vec![Segment::Text("断线续发测试".into())],
            },
            T0 + 100,
        )
        .unwrap();
    let aid1 = run_one(&store, &gw, T0 + 100).action.unwrap();

    // Send & confirm part 0 on gen 1.
    let att0 = store
        .claim_outbound_for_origin(&origin1, T0 + 100)
        .unwrap()
        .unwrap();
    assert_eq!(att0.part_index, Some(0));
    let echo0 = format!("ob-1-{aid1}-p0-{}", att0.number);
    store
        .prepare_outbound_part_for_origin(&origin1, &aid1, Some(0), att0.number, &echo0, T0 + 100)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin1,
            &echo0,
            OutboundReceipt::Confirmed {
                platform_msg_id: "s1-p0".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 100,
        )
        .unwrap();

    // Disconnect WS while part 1 is still pending (not in-flight!).
    store
        .on_connection_closed(&origin1, T0 + 200, "peer_close")
        .unwrap();
    let parent_after_disc: String = scalar(
        &store,
        &format!("select state from delivery where action='{aid1}'"),
    );
    assert_eq!(
        parent_after_disc, "sending",
        "parent must remain 'sending' when no part was in-flight at disconnect"
    );

    // Reconnect on gen 2 after part 1's not_before_ms.
    let origin2 = Origin {
        route: origin1.route.clone(),
        generation: 2,
    };
    let p1_due: i64 = scalar(
        &store,
        &format!("select not_before_ms from delivery_parts where action='{aid1}' and part_index=1"),
    );
    store.on_connection_ready(&origin2, p1_due + 10).unwrap();

    // Claim resumes directly at part 1 (part 0 is NEVER resent!).
    let att1 = store
        .claim_outbound_for_origin(&origin2, p1_due + 10)
        .unwrap()
        .unwrap();
    assert_eq!(att1.action, aid1);
    assert_eq!(att1.part_index, Some(1));
    let echo1 = format!("ob-2-{aid1}-p1-{}", att1.number);
    store
        .prepare_outbound_part_for_origin(
            &origin2,
            &aid1,
            Some(1),
            att1.number,
            &echo1,
            p1_due + 10,
        )
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &echo1,
            OutboundReceipt::Confirmed {
                platform_msg_id: "s1-p1".into(),
                status: "ok".into(),
                retcode: 0,
            },
            p1_due + 20,
        )
        .unwrap();

    let p2_due: i64 = scalar(
        &store,
        &format!("select not_before_ms from delivery_parts where action='{aid1}' and part_index=2"),
    );
    let att2 = store
        .claim_outbound_for_origin(&origin2, p2_due + 10)
        .unwrap()
        .unwrap();
    assert_eq!(att2.part_index, Some(2));
    let echo2 = format!("ob-2-{aid1}-p2-{}", att2.number);
    store
        .prepare_outbound_part_for_origin(
            &origin2,
            &aid1,
            Some(2),
            att2.number,
            &echo2,
            p2_due + 10,
        )
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &echo2,
            OutboundReceipt::Confirmed {
                platform_msg_id: "s1-p2".into(),
                status: "ok".into(),
                retcode: 0,
            },
            p2_due + 20,
        )
        .unwrap();

    assert_eq!(
        scalar::<i64>(
            &store,
            &format!(
                "select count(*) from delivery_part_attempts where action='{aid1}' and part_index=0"
            )
        ),
        1,
        "part 0 must be sent strictly once"
    );
    assert_eq!(
        scalar::<String>(
            &store,
            &format!("select state from delivery where action='{aid1}'")
        ),
        "confirmed"
    );

    // --- Scenario 2: Retryable failure (retcode=100) on part 1 retries ONLY part 1 ---
    let t2 = p2_due + 1_000;
    store
        .receive_platform(
            &origin2,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "sr05-s2".into(),
                occurred_ms: t2,
                segments: vec![Segment::Text("重试测试".into())],
            },
            t2,
        )
        .unwrap();
    let aid2 = run_one(&store, &gw, t2).action.unwrap();

    // Confirm part 0.
    let a0 = store
        .claim_outbound_for_origin(&origin2, t2)
        .unwrap()
        .unwrap();
    assert_eq!(a0.part_index, Some(0));
    let e0 = format!("ob-2-{aid2}-p0-{}", a0.number);
    store
        .prepare_outbound_part_for_origin(&origin2, &aid2, Some(0), a0.number, &e0, t2)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &e0,
            OutboundReceipt::Confirmed {
                platform_msg_id: "s2-p0".into(),
                status: "ok".into(),
                retcode: 0,
            },
            t2,
        )
        .unwrap();

    // Attempt 1 of part 1 fails with retryable retcode 100.
    let s2_p1_due: i64 = scalar(
        &store,
        &format!("select not_before_ms from delivery_parts where action='{aid2}' and part_index=1"),
    );
    let a1_try1 = store
        .claim_outbound_for_origin(&origin2, s2_p1_due)
        .unwrap()
        .unwrap();
    assert_eq!(a1_try1.part_index, Some(1));
    assert_eq!(a1_try1.number, 1);
    let e1_1 = format!("ob-2-{aid2}-p1-1");
    store
        .prepare_outbound_part_for_origin(&origin2, &aid2, Some(1), 1, &e1_1, s2_p1_due)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &e1_1,
            OutboundReceipt::NotExecuted {
                retryable: true,
                status: "failed".into(),
                retcode: 100,
                detail: "temporary_reject".into(),
            },
            s2_p1_due + 10,
        )
        .unwrap();

    // Retry claims part 1 (number=2), NEVER re-sends part 0!
    let a1_try2 = store
        .claim_outbound_for_origin(&origin2, s2_p1_due + 20)
        .unwrap()
        .unwrap();
    assert_eq!(a1_try2.action, aid2);
    assert_eq!(a1_try2.part_index, Some(1));
    assert_eq!(a1_try2.number, 2);
    let e1_2 = format!("ob-2-{aid2}-p1-2");
    store
        .prepare_outbound_part_for_origin(&origin2, &aid2, Some(1), 2, &e1_2, s2_p1_due + 20)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &e1_2,
            OutboundReceipt::Confirmed {
                platform_msg_id: "s2-p1".into(),
                status: "ok".into(),
                retcode: 0,
            },
            s2_p1_due + 30,
        )
        .unwrap();

    // Confirm part 2.
    let s2_p2_due: i64 = scalar(
        &store,
        &format!("select not_before_ms from delivery_parts where action='{aid2}' and part_index=2"),
    );
    let a2 = store
        .claim_outbound_for_origin(&origin2, s2_p2_due)
        .unwrap()
        .unwrap();
    assert_eq!(a2.part_index, Some(2));
    let e2 = format!("ob-2-{aid2}-p2-1");
    store
        .prepare_outbound_part_for_origin(&origin2, &aid2, Some(2), 1, &e2, s2_p2_due)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &e2,
            OutboundReceipt::Confirmed {
                platform_msg_id: "s2-p2".into(),
                status: "ok".into(),
                retcode: 0,
            },
            s2_p2_due + 10,
        )
        .unwrap();

    assert_eq!(
        scalar::<i64>(
            &store,
            &format!(
                "select count(*) from delivery_part_attempts where action='{aid2}' and part_index=0"
            )
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!(
                "select count(*) from delivery_part_attempts where action='{aid2}' and part_index=1"
            )
        ),
        2
    );
    assert_eq!(
        scalar::<String>(
            &store,
            &format!("select state from delivery where action='{aid2}'")
        ),
        "confirmed"
    );

    // --- Scenario 3: Unknown on part 1 holds part 2 without skipping out of order ---
    let t3 = s2_p2_due + 1_000;
    store
        .receive_platform(
            &origin2,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "sr05-s3".into(),
                occurred_ms: t3,
                segments: vec![Segment::Text("超时未知测试".into())],
            },
            t3,
        )
        .unwrap();
    let aid3 = run_one(&store, &gw, t3).action.unwrap();
    let b0 = store
        .claim_outbound_for_origin(&origin2, t3)
        .unwrap()
        .unwrap();
    let be0 = format!("ob-2-{aid3}-p0-1");
    store
        .prepare_outbound_part_for_origin(&origin2, &aid3, Some(0), b0.number, &be0, t3)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &be0,
            OutboundReceipt::Confirmed {
                platform_msg_id: "s3-p0".into(),
                status: "ok".into(),
                retcode: 0,
            },
            t3,
        )
        .unwrap();
    let s3_p1_due: i64 = scalar(
        &store,
        &format!("select not_before_ms from delivery_parts where action='{aid3}' and part_index=1"),
    );
    let b1 = store
        .claim_outbound_for_origin(&origin2, s3_p1_due)
        .unwrap()
        .unwrap();
    let be1 = format!("ob-2-{aid3}-p1-1");
    store
        .prepare_outbound_part_for_origin(&origin2, &aid3, Some(1), b1.number, &be1, s3_p1_due)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin2,
            &be1,
            OutboundReceipt::Unknown {
                status: "timeout".into(),
                retcode: -3,
                detail: "action_response_timeout".into(),
            },
            s3_p1_due + 5_000,
        )
        .unwrap();
    // Part 2 must NOT be claimed out of order!
    assert!(
        store
            .claim_outbound_for_origin(&origin2, s3_p1_due + 60_000)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        scalar::<String>(
            &store,
            &format!("select state from delivery where action='{aid3}'")
        ),
        "unknown"
    );
    assert_eq!(
        scalar::<String>(
            &store,
            &format!("select state from delivery_parts where action='{aid3}' and part_index=2")
        ),
        "pending"
    );
}

/// SR-06: Disabling a group or forgetting a cited private memory mid-sequence suppresses all remaining parts.
#[test]
fn sr_06_mid_sequence_group_disable_and_memory_forget_suppress_remaining() {
    let dir = TempDir::new("sr06");
    let seg_cfg = SegmentedReplyConfig {
        enabled: true,
        min_interval_ms: 1_000,
        max_interval_ms: 2_000,
        log_jitter_ms: 0,
        ..SegmentedReplyConfig::default()
    };
    let (store, origin) = setup_store(dir.path(), Some(seg_cfg));
    let gw =
        CustomReplyGateway::new("第一片先发。第二片要被拦截！第三片也要抑制~").with_recall_all();

    // --- Part A: Group disabled after part 0 confirmed ---
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "sr06-g1".into(),
                occurred_ms: T0 + 100,
                segments: vec![Segment::At("9000".into()), Segment::Text("群聊测试".into())],
            },
            T0 + 100,
        )
        .unwrap();
    let aid_g = run_one(&store, &gw, T0 + 100).action.unwrap();

    // Confirm part 0.
    let g0 = store
        .claim_outbound_for_origin(&origin, T0 + 100)
        .unwrap()
        .unwrap();
    assert_eq!(g0.part_index, Some(0));
    let ge0 = format!("ob-1-{aid_g}-p0-1");
    store
        .prepare_outbound_part_for_origin(&origin, &aid_g, Some(0), g0.number, &ge0, T0 + 100)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            &ge0,
            OutboundReceipt::Confirmed {
                platform_msg_id: "sr06-gp0".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 100,
        )
        .unwrap();

    // Disable group 2001 BEFORE part 1 becomes due!
    store.admin_remove_group_allow("2001", T0 + 200).unwrap();

    // Advance past part 1's not_before_ms: claim must suppress parts 1 & 2 and return None!
    let g1_due: i64 = scalar(
        &store,
        &format!(
            "select not_before_ms from delivery_parts where action='{aid_g}' and part_index=1"
        ),
    );
    assert!(
        store
            .claim_outbound_for_origin(&origin, g1_due + 100)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!("select count(*) from delivery_part_attempts where action='{aid_g}'")
        ),
        1,
        "zero unauthorized frames sent after group disable"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!(
                "select count(*) from delivery_parts where action='{aid_g}' and state='suppressed'"
            )
        ),
        2
    );
    assert_eq!(
        scalar::<String>(
            &store,
            &format!("select state from delivery where action='{aid_g}'")
        ),
        "suppressed"
    );

    // --- Part B: Private cited memory forgotten after part 0 confirmed ---
    let t_seed = g1_due + 1_000;
    // Turn 1: seed a private memory message from user 1001.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "sr06-p-mem".into(),
                occurred_ms: t_seed,
                segments: vec![Segment::Text("我最喜欢喝乌龙拿铁".into())],
            },
            t_seed,
        )
        .unwrap();
    let gw_short = CustomReplyGateway::new("记住啦");
    let cr_seed = run_one(&store, &gw_short, t_seed);
    let seed_aid = cr_seed.action.unwrap();
    let s0 = store
        .claim_outbound_for_origin(&origin, t_seed)
        .unwrap()
        .unwrap();
    store
        .prepare_outbound_part_for_origin(
            &origin,
            &seed_aid,
            None,
            s0.number,
            "ob-1-seed-1",
            t_seed,
        )
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            "ob-1-seed-1",
            OutboundReceipt::Confirmed {
                platform_msg_id: "sr06-seed-ok".into(),
                status: "ok".into(),
                retcode: 0,
            },
            t_seed,
        )
        .unwrap();

    // Find the adopted memory_sources row for the user's message.
    let (mem_inst, mem_id): (String, String) = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select instance, id from memory_sources where kind='message' and state='active' and text like '%乌龙拿铁%' limit 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };

    // Turn 2: recall cites mem_id and produces 3-part reply.
    let t_turn2 = t_seed + 500;
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "sr06-p-ask".into(),
                occurred_ms: t_turn2,
                segments: vec![Segment::Text("我之前说喜欢喝什么？".into())],
            },
            t_turn2,
        )
        .unwrap();
    let aid_p = run_one(&store, &gw, t_turn2).action.unwrap();
    assert!(
        scalar::<i64>(
            &store,
            &format!(
                "select count(*) from memory_dependencies where action='{aid_p}' and id='{mem_id}'"
            )
        ) >= 1,
        "reply must record memory dependency on cited private source"
    );

    // Confirm part 0.
    let p0 = store
        .claim_outbound_for_origin(&origin, t_turn2)
        .unwrap()
        .unwrap();
    assert_eq!(p0.action, aid_p);
    assert_eq!(p0.part_index, Some(0));
    let pe0 = format!("ob-1-{aid_p}-p0-1");
    store
        .prepare_outbound_part_for_origin(&origin, &aid_p, Some(0), p0.number, &pe0, t_turn2)
        .unwrap()
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            &pe0,
            OutboundReceipt::Confirmed {
                platform_msg_id: "sr06-pp0".into(),
                status: "ok".into(),
                retcode: 0,
            },
            t_turn2,
        )
        .unwrap();

    // Forget the cited memory BEFORE part 1 becomes due!
    store
        .admin_memory_forget(
            &AdminMemoryForgetReq {
                instance: mem_inst,
                kind: "message".into(),
                id: mem_id,
            },
            t_turn2 + 200,
        )
        .unwrap();

    let p1_due: i64 = scalar(
        &store,
        &format!(
            "select not_before_ms from delivery_parts where action='{aid_p}' and part_index=1"
        ),
    );
    assert!(
        store
            .claim_outbound_for_origin(&origin, p1_due + 100)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!("select count(*) from delivery_part_attempts where action='{aid_p}'")
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!(
                "select count(*) from delivery_parts where action='{aid_p}' and state='suppressed'"
            )
        ),
        2
    );
    assert_eq!(
        scalar::<String>(
            &store,
            &format!("select state from delivery where action='{aid_p}'")
        ),
        "suppressed"
    );
}

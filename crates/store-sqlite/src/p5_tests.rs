use super::test_support::{ScriptedTestGateway, seed_test_photo_activity};
use super::*;
use silian_kernel::{DecisionStore, DeliveryStore};

const T0: i64 = 1_794_790_800_000; // 2026-11-16 09:00:00 Asia/Shanghai

fn test_route() -> Route {
    Route {
        instance: "qq-test".into(),
        self_id: "9000".into(),
    }
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    let c = store.db.lock().unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn run_one(store: &Store, model: &ScriptedTestGateway, at: i64) -> silian_kernel::CommitRef {
    let view = store
        .begin_attempt(at)
        .unwrap()
        .expect("expected pending turn");
    silian_kernel::run_turn(store, model, &view, || Ok(at)).unwrap()
}

fn setup_onebot_store(dir: &Path, require_mention: bool) -> (Store, Origin) {
    let store = Store::open(dir).unwrap();
    let route = test_route();
    store
        .configure_onebot_route(
            route.clone(),
            &["1001".into(), "1002".into()],
            &["2001".into()],
            require_mention,
            0,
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
            &["1001".into(), "1002".into(), "9000".into()],
            T0,
        )
        .unwrap();
    (store, origin)
}

#[test]
fn p5_02_03_stable_keys_segments_reply_and_recall() {
    let dir = std::env::temp_dir().join(format!("silian-p5-02-03-{}", uid()));
    let (store, origin) = setup_onebot_store(&dir, false);
    let model = ScriptedTestGateway::new();

    // P5-02: Frame 11 (private 1001), duplicate 11, group 12, group 13 (reply 12 + at/9000).
    let m11 = PlatformMessage {
        peer: Peer::Private("1001".into()),
        sender: "1001".into(),
        sender_nick: None,
        sender_card: None,
        sender_role: None,
        message_id: "11".into(),
        occurred_ms: 100_000, // time=100 -> 100000ms
        segments: vec![Segment::Text("你好".into())],
    };
    let in11 = match store
        .receive_platform(&origin, m11.clone(), T0 + 100)
        .unwrap()
    {
        Ingress::Accepted(id) => id,
        other => panic!("expected Accepted, got {other:?}"),
    };
    assert_eq!(
        store
            .receive_platform(&origin, m11.clone(), T0 + 101)
            .unwrap(),
        Ingress::Duplicate(in11.clone())
    );
    // occurred_at is 100000, known_at is NULL before presentation.
    let (occ, known): (i64, Option<i64>) = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select e.occurred_at, i.known_at from inbox i join events e on e.input_id=i.input_id where i.input_id=?1",
            [&in11.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(occ, 100_000);
    assert!(known.is_none());

    // Mutate content on same platform key -> Conflict preserving original row.
    let mut m11_bad = m11.clone();
    m11_bad.segments = vec![Segment::Text("改写正文".into())];
    assert_eq!(
        store.receive_platform(&origin, m11_bad, T0 + 102),
        Err(Error::Conflict)
    );
    let body_after: String = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select payload from inbox where input_id=?1",
            [&in11.0],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(body_after, "你好");

    // Process 11 -> known_at stamped at presentation.
    run_one(&store, &model, T0 + 200);
    let known_after: Option<i64> = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select known_at from inbox where input_id=?1",
            [&in11.0],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(known_after, Some(T0 + 200));

    // Group 12 ("大家好") by 1002.
    let m12 = PlatformMessage {
        peer: Peer::Group("2001".into()),
        sender: "1002".into(),
        sender_nick: None,
        sender_card: None,
        sender_role: None,
        message_id: "12".into(),
        occurred_ms: 101_000,
        segments: vec![Segment::Text("大家好".into())],
    };
    assert!(matches!(
        store.receive_platform(&origin, m12, T0 + 300).unwrap(),
        Ingress::Accepted(_)
    ));
    // Same group + same message_id + different sender -> Conflict!
    let m12_spoof = PlatformMessage {
        peer: Peer::Group("2001".into()),
        sender: "1001".into(),
        sender_nick: None,
        sender_card: None,
        sender_role: None,
        message_id: "12".into(),
        occurred_ms: 101_000,
        segments: vec![Segment::Text("大家好".into())],
    };
    assert_eq!(
        store.receive_platform(&origin, m12_spoof, T0 + 305),
        Err(Error::Conflict)
    );
    run_one(&store, &model, T0 + 350);

    // Same message_id "11" in another conversation (private 1002) and another route instance -> independent domains!
    let m11_peer2 = PlatformMessage {
        peer: Peer::Private("1002".into()),
        sender: "1002".into(),
        sender_nick: None,
        sender_card: None,
        sender_role: None,
        message_id: "11".into(),
        occurred_ms: 101_500,
        segments: vec![Segment::Text("乙的11号".into())],
    };
    assert!(matches!(
        store
            .receive_platform(&origin, m11_peer2, T0 + 360)
            .unwrap(),
        Ingress::Accepted(_)
    ));
    run_one(&store, &model, T0 + 370);

    let route2 = Route {
        instance: "qq-other".into(),
        self_id: "9000".into(),
    };
    store
        .configure_onebot_route(route2.clone(), &["1001".into()], &[], false, 0)
        .unwrap();
    let origin2 = Origin {
        route: route2,
        generation: 1,
    };
    store.on_connection_ready(&origin2, T0 + 375).unwrap();
    assert!(matches!(
        store
            .receive_platform(&origin2, m11.clone(), T0 + 380)
            .unwrap(),
        Ingress::Accepted(_)
    ));
    run_one(&store, &model, T0 + 390);

    // P5-03: Frame 13 in group 2001 quoting 12 + At("9000") + Text("继续").
    let m13 = PlatformMessage {
        peer: Peer::Group("2001".into()),
        sender: "1001".into(),
        sender_nick: None,
        sender_card: None,
        sender_role: None,
        message_id: "13".into(),
        occurred_ms: 102_000,
        segments: vec![
            Segment::Reply("12".into()),
            Segment::At("9000".into()),
            Segment::Text("继续".into()),
        ],
    };
    let in13 = match store.receive_platform(&origin, m13, T0 + 400).unwrap() {
        Ingress::Accepted(id) => id,
        other => panic!("expected Accepted for 13, got {other:?}"),
    };
    // Verify preserved segment order & mention_self=1.
    let (seg_json, mention): (String, i64) = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select pm.segments_json, coalesce(im.mention_self,0)
             from platform_messages pm left join inbox_meta im on im.input_id=pm.input_id
             where pm.input_id=?1",
            [&in13.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(mention, 1);
    let parsed_segs: Vec<Segment> = serde_json::from_str(&seg_json).unwrap();
    assert_eq!(
        parsed_segs,
        vec![
            Segment::Reply("12".into()),
            Segment::At("9000".into()),
            Segment::Text("继续".into()),
        ]
    );
    // Open turn for 13: quote of 12 MUST expand "大家好"!
    let v13 = store.begin_attempt(T0 + 410).unwrap().unwrap();
    assert!(
        v13.public_facts.iter().any(|f| f.contains("大家好")),
        "expected expanded quote of 12 in public_facts: {:?}",
        v13.public_facts
    );
    silian_kernel::run_turn(&store, &model, &v13, || Ok(T0 + 410)).unwrap();

    // P5-03: at/all and literal [CQ:at,qq=9000] MUST NOT set mention_self!
    let group_conv = origin.route.conversation_id(&Peer::Group("2001".into())).0;
    store.set_group_policy(&group_conv, true, true, 0).unwrap();
    for (mid, segs) in [
        (
            "14",
            vec![Segment::At("all".into()), Segment::Text("全体注意".into())],
        ),
        ("15", vec![Segment::Text("[CQ:at,qq=9000] 假冒提及".into())]),
    ] {
        let inp = match store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group("2001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: mid.into(),
                    occurred_ms: 103_000,
                    segments: segs,
                },
                T0 + 500,
            )
            .unwrap()
        {
            Ingress::Accepted(id) => id,
            _ => panic!("expected Accepted"),
        };
        assert!(store.begin_attempt(T0 + 510).unwrap().is_none());
        let disp: String = {
            let c = store.db.lock().unwrap();
            c.query_row(
                "select disposition from inbox where input_id=?1",
                [&inp.0],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(disp, "silent", "msg {mid} should not trigger mention_self");
    }

    // P5-03: image-only & unsupported-only messages -> skipped, known_at NULL, 0 model calls.
    for (mid, segs) in [
        ("16", vec![Segment::ImageRef("img-hash-1".into())]),
        ("17", vec![Segment::Unsupported("poke".into())]),
    ] {
        let inp = match store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Group("2001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: mid.into(),
                    occurred_ms: 104_000,
                    segments: segs,
                },
                T0 + 600,
            )
            .unwrap()
        {
            Ingress::Accepted(id) => id,
            _ => panic!("expected Accepted"),
        };
        let (disp, k): (String, Option<i64>) = {
            let c = store.db.lock().unwrap();
            c.query_row(
                "select disposition,known_at from inbox where input_id=?1",
                [&inp.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(disp, "skipped");
        assert!(k.is_none());
    }

    // P5-03: Recall 12 -> quoting 12 afterwards MUST NOT expand "大家好" or leak IDs!
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::MessageRecalled {
                peer: Peer::Group("2001".into()),
                message_id: "12".into(),
                occurred_ms: T0 + 700,
            },
            T0 + 700,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "18".into(),
                occurred_ms: T0 + 710,
                segments: vec![
                    Segment::Reply("12".into()),
                    Segment::At("9000".into()),
                    Segment::Text("再看那句".into()),
                ],
            },
            T0 + 710,
        )
        .unwrap();
    let v18 = store.begin_attempt(T0 + 720).unwrap().unwrap();
    assert!(!v18.public_facts.iter().any(|f| f.contains("大家好")));
    assert!(v18.public_facts.iter().any(|f| f == "[引用不可展开]"));
    silian_kernel::run_turn(&store, &model, &v18, || Ok(T0 + 720)).unwrap();

    // P5-03: Recall arriving BEFORE original message (msg 19) -> tombstone persists and blocks quote.
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::MessageRecalled {
                peer: Peer::Group("2001".into()),
                message_id: "19".into(),
                occurred_ms: T0 + 800,
            },
            T0 + 800,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "19".into(),
                occurred_ms: T0 + 790,
                segments: vec![Segment::Text("已撤回秘文-Z9".into())],
            },
            T0 + 810,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "20".into(),
                occurred_ms: T0 + 820,
                segments: vec![
                    Segment::Reply("19".into()),
                    Segment::At("9000".into()),
                    Segment::Text("引19".into()),
                ],
            },
            T0 + 820,
        )
        .unwrap();
    let v20 = store.begin_attempt(T0 + 830).unwrap().unwrap();
    assert!(!v20.public_facts.iter().any(|f| f.contains("Z9")));
    assert!(v20.public_facts.iter().any(|f| f == "[引用不可展开]"));
    silian_kernel::run_turn(&store, &model, &v20, || Ok(T0 + 830)).unwrap();

    // P5-03: Cross-conversation reply (group 2001 quoting private message_id 11) -> unexpandable!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "21".into(),
                occurred_ms: T0 + 900,
                segments: vec![
                    Segment::Reply("11".into()),
                    Segment::At("9000".into()),
                    Segment::Text("跨会话引11".into()),
                ],
            },
            T0 + 900,
        )
        .unwrap();
    let v21 = store.begin_attempt(T0 + 910).unwrap().unwrap();
    assert!(!v21.public_facts.iter().any(|f| f.contains("你好")));
    assert!(v21.public_facts.iter().any(|f| f == "[引用不可展开]"));
    silian_kernel::run_turn(&store, &model, &v21, || Ok(T0 + 910)).unwrap();

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn p5_04_same_nickname_membership_leave_rejoin_and_timeout() {
    let dir = std::env::temp_dir().join(format!("silian-p5-04-{}", uid()));
    let (store, origin) = setup_onebot_store(&dir, false);
    let model = ScriptedTestGateway::new();

    // 1001 sends private secret A17.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "101".into(),
                occurred_ms: T0 + 100,
                segments: vec![Segment::Text("合成私密标记-A17".into())],
            },
            T0 + 100,
        )
        .unwrap();
    run_one(&store, &model, T0 + 110);

    // Local identity 'a' cannot read QQ 1001 private conversation.
    let local_tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let qq_dm_1001 = origin.route.conversation_id(&Peer::Private("1001".into()));
    assert!(matches!(
        store.events(&local_tok_a, &qq_dm_1001, 0, T0 + 120),
        Err(Error::Missing)
    ));

    // Same-nickname 1002 asks in group 2001 -> zero A17 in public_facts & reply!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "102".into(),
                occurred_ms: T0 + 200,
                segments: vec![Segment::Text("今天怎么安排？".into())],
            },
            T0 + 200,
        )
        .unwrap();
    let vg = store.begin_attempt(T0 + 210).unwrap().unwrap();
    assert!(!vg.public_facts.iter().any(|f| f.contains("A17")));
    assert!(!vg.private_context.iter().any(|f| f.contains("A17")));
    let c_group = silian_kernel::run_turn(&store, &model, &vg, || Ok(T0 + 210)).unwrap();
    let act_group = c_group.action.unwrap();

    // 1002 leaves group BEFORE handoff -> membership refreshes, and already-committed group reply
    // is NOT suppressed solely due to group member churn (Plan B).
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::GroupMemberLeft {
                group_id: "2001".into(),
                user_id: "1002".into(),
                occurred_ms: T0 + 300,
            },
            T0 + 300,
        )
        .unwrap();
    // Refresh group list reflecting 1002 departed.
    store
        .sync_group_members(&origin, "2001", &["1001".into(), "9000".into()], T0 + 310)
        .unwrap();
    // Claiming & preparing should deliver the already-committed group action cleanly.
    let mut delivered_group = false;
    while let Some(att) = store.claim_outbound_for_origin(&origin, T0 + 320).unwrap() {
        let echo = format!("e-{}", att.action);
        if let Some(dispatch) = store
            .prepare_outbound_for_origin(&origin, &att.action, att.number, &echo, T0 + 320)
            .unwrap()
        {
            if att.action == act_group {
                delivered_group = true;
            }
            store
                .settle_outbound_by_echo(
                    &origin,
                    &dispatch.echo,
                    OutboundReceipt::Confirmed {
                        platform_msg_id: format!("out-{}", att.action),
                        status: "ok".into(),
                        retcode: 0,
                    },
                    T0 + 325,
                )
                .unwrap();
        }
    }
    assert!(
        delivered_group,
        "already-committed group action must still deliver after bystander member leave"
    );
    let st: String = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select state from delivery where action=?1",
            [&act_group],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(st, "confirmed");

    // 1001 posts a group message while 1002 is absent ("仅甲可见群消息-G1").
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "103".into(),
                occurred_ms: T0 + 400,
                segments: vec![Segment::Text("仅甲可见群消息-G1".into())],
            },
            T0 + 400,
        )
        .unwrap();
    run_one(&store, &model, T0 + 410);

    // 1002 rejoins group 2001 -> must NOT see G1 because 1002 wasn't an original reader!
    store
        .sync_group_members(
            &origin,
            "2001",
            &["1001".into(), "1002".into(), "9000".into()],
            T0 + 500,
        )
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "104".into(),
                occurred_ms: T0 + 510,
                segments: vec![Segment::Text("我回来了，刚才聊了啥？".into())],
            },
            T0 + 510,
        )
        .unwrap();
    let vg2 = store.begin_attempt(T0 + 520).unwrap().unwrap();
    assert!(
        !vg2.public_facts.iter().any(|f| f.contains("G1")),
        "rejoined 1002 must not read G1"
    );
    silian_kernel::run_turn(&store, &model, &vg2, || Ok(T0 + 520)).unwrap();

    // Simulate get_group_member_list timeout (invalidate_group_members):
    // Group 2001 is blocked while independent private 1001 continues normally!
    store
        .invalidate_group_members(&origin, "2001", T0 + 600)
        .unwrap();
    assert_eq!(
        store.receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "105".into(),
                occurred_ms: T0 + 610,
                segments: vec![Segment::Text("群查询超时期间".into())],
            },
            T0 + 610,
        ),
        Err(Error::Unavailable)
    );
    // Private 1001 still works!
    assert!(matches!(
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: "106".into(),
                    occurred_ms: T0 + 620,
                    segments: vec![Segment::Text("私聊照常".into())],
                },
                T0 + 620,
            )
            .unwrap(),
        Ingress::Accepted(_)
    ));
    let vp = store.begin_attempt(T0 + 630).unwrap().unwrap();
    assert_eq!(vp.audience, qq_dm_1001.0);
    silian_kernel::run_turn(&store, &model, &vp, || Ok(T0 + 630)).unwrap();

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn p5_05_06_07_routing_out_of_order_receipts_disconnect_late_and_gaps() {
    let dir = std::env::temp_dir().join(format!("silian-p5-05-07-{}", uid()));
    let (store, origin) = setup_onebot_store(&dir, false);
    let model = ScriptedTestGateway::new();

    // Seed a LOCAL pending action first to prove OneBot NEVER claims local pending actions!
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    store
        .receive(
            &tok_a,
            ConversationId("dm-a".into()),
            Message {
                client_message_id: "local-1".into(),
                text: "本地消息".into(),
                mention_self: false,
                reply_to: None,
            },
            T0 + 10,
        )
        .unwrap();
    let local_commit = run_one(&store, &model, T0 + 20);
    let local_action = local_commit.action.unwrap();

    // Commit one OneBot private (1001) and one OneBot group (2001) action.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "11".into(),
                occurred_ms: T0 + 30,
                segments: vec![Segment::Text("你好".into())],
            },
            T0 + 30,
        )
        .unwrap();
    let priv_act = run_one(&store, &model, T0 + 40).action.unwrap();

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "12".into(),
                occurred_ms: T0 + 50,
                segments: vec![Segment::Text("大家好".into())],
            },
            T0 + 50,
        )
        .unwrap();
    let grp_act = run_one(&store, &model, T0 + 60).action.unwrap();

    // Claim & prepare BOTH OneBot actions concurrently; third claim returns None (local action untouched!).
    let a1 = store
        .claim_outbound_for_origin(&origin, T0 + 70)
        .unwrap()
        .unwrap();
    assert_eq!(a1.action, priv_act);
    let d1 = store
        .prepare_outbound_for_origin(&origin, &a1.action, a1.number, "try-a", T0 + 70)
        .unwrap()
        .unwrap();
    assert_eq!(d1.peer, Peer::Private("1001".into()));

    let a2 = store
        .claim_outbound_for_origin(&origin, T0 + 71)
        .unwrap()
        .unwrap();
    assert_eq!(a2.action, grp_act);
    let d2 = store
        .prepare_outbound_for_origin(&origin, &a2.action, a2.number, "try-g", T0 + 71)
        .unwrap()
        .unwrap();
    assert_eq!(d2.peer, Peer::Group("2001".into()));

    assert!(
        store
            .claim_outbound_for_origin(&origin, T0 + 72)
            .unwrap()
            .is_none()
    );
    let local_state: String = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select state from delivery where action=?1",
            [&local_action],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(local_state, "pending", "local action must remain pending");

    // Out-of-order receipts: try-g -> 202 first, then try-a -> 201!
    store
        .settle_outbound_by_echo(
            &origin,
            "try-g",
            OutboundReceipt::Confirmed {
                platform_msg_id: "202".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 80,
        )
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            "try-a",
            OutboundReceipt::Confirmed {
                platform_msg_id: "201".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 81,
        )
        .unwrap();
    // Duplicate confirm is idempotent; wrong echo -> anomaly; conflicting ID -> delivery_conflicts!
    store
        .settle_outbound_by_echo(
            &origin,
            "try-a",
            OutboundReceipt::Confirmed {
                platform_msg_id: "201".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 82,
        )
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            "nonexistent-echo",
            OutboundReceipt::Confirmed {
                platform_msg_id: "999".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 83,
        )
        .unwrap();
    store
        .settle_outbound_by_echo(
            &origin,
            "try-a",
            OutboundReceipt::Confirmed {
                platform_msg_id: "9999".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 84,
        )
        .unwrap();
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from platform_receipts"),
        2
    );
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from delivery_conflicts"),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from channel_anomalies where kind='unmatched_echo'"
        ),
        1
    );

    // P5-06: Proven retryable NotExecuted -> retries up to 3 then fails; timeout -> unknown -> late confirm!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "30".into(),
                occurred_ms: T0 + 100,
                segments: vec![Segment::Text("测试超时迟到".into())],
            },
            T0 + 100,
        )
        .unwrap();
    let act30 = run_one(&store, &model, T0 + 110).action.unwrap();
    let att30 = store
        .claim_outbound_for_origin(&origin, T0 + 120)
        .unwrap()
        .unwrap();
    store
        .prepare_outbound_for_origin(&origin, &att30.action, att30.number, "try-30-1", T0 + 120)
        .unwrap()
        .unwrap();
    // Retryable NotExecuted puts it back to pending.
    store
        .settle_outbound_by_echo(
            &origin,
            "try-30-1",
            OutboundReceipt::NotExecuted {
                retryable: true,
                status: "failed".into(),
                retcode: 102,
                detail: "temp_reject".into(),
            },
            T0 + 125,
        )
        .unwrap();
    let att30_2 = store
        .claim_outbound_for_origin(&origin, T0 + 130)
        .unwrap()
        .unwrap();
    assert_eq!(att30_2.action, act30);
    assert_eq!(att30_2.number, 2);
    store
        .prepare_outbound_for_origin(
            &origin,
            &att30_2.action,
            att30_2.number,
            "try-30-2",
            T0 + 130,
        )
        .unwrap()
        .unwrap();
    // Timeout -> unknown.
    store
        .settle_outbound_by_echo(
            &origin,
            "try-30-2",
            OutboundReceipt::Unknown {
                status: "timeout".into(),
                retcode: -3,
                detail: "timeout".into(),
            },
            T0 + 140,
        )
        .unwrap();
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from delivery where state='unknown'"
        ),
        1
    );
    // Cross-generation spoofing of try-30-2 MUST be rejected!
    let spoof_origin = Origin {
        route: origin.route.clone(),
        generation: 99,
    };
    store
        .settle_outbound_by_echo(
            &spoof_origin,
            "try-30-2",
            OutboundReceipt::Confirmed {
                platform_msg_id: "777".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 145,
        )
        .unwrap();
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from channel_anomalies where kind='cross_generation_echo'"
        ),
        1
    );
    // Legitimate late receipt on original generation settles unknown -> confirmed!
    store
        .settle_outbound_by_echo(
            &origin,
            "try-30-2",
            OutboundReceipt::Confirmed {
                platform_msg_id: "301".into(),
                status: "ok".into(),
                retcode: 0,
            },
            T0 + 150,
        )
        .unwrap();
    let st30: (String, Option<String>) = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select state,receipt from delivery where action=?1",
            [&act30],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(st30, ("confirmed".into(), Some("301".into())));

    // P5-06 & P5-07: Sending action on disconnect -> unknown across restart, gap recorded & closed on reconnect.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "31".into(),
                occurred_ms: T0 + 200,
                segments: vec![Segment::Text("断线未知".into())],
            },
            T0 + 200,
        )
        .unwrap();
    let act31 = run_one(&store, &model, T0 + 210).action.unwrap();
    let att31 = store
        .claim_outbound_for_origin(&origin, T0 + 220)
        .unwrap()
        .unwrap();
    store
        .prepare_outbound_for_origin(&origin, &att31.action, att31.number, "try-31", T0 + 220)
        .unwrap()
        .unwrap();
    store
        .on_connection_closed(&origin, T0 + 230, "socket_drop")
        .unwrap();
    let st31: String = {
        let c = store.db.lock().unwrap();
        c.query_row(
            "select state from delivery where action=?1",
            [&act31],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(st31, "unknown");
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from connection_gaps where kind='disconnect' and coverage='unknown' and reconnected_at is null"
        ),
        1
    );

    // Reopen store (restart) & reconnect with generation 2:
    drop(store);
    let store = Store::open(&dir).unwrap();
    store
        .configure_onebot_route(
            origin.route.clone(),
            &["1001".into(), "1002".into()],
            &["2001".into()],
            false,
            0,
        )
        .unwrap();
    let origin_g2 = Origin {
        route: origin.route.clone(),
        generation: 2,
    };
    store.on_connection_ready(&origin_g2, T0 + 300).unwrap();
    // Stale generation 1 cannot submit messages after gen 2 is active!
    assert_eq!(
        store.receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "32".into(),
                occurred_ms: T0 + 250,
                segments: vec![Segment::Text("旧代次消息".into())],
            },
            T0 + 305,
        ),
        Err(Error::Conflict)
    );
    // Re-deliver known msg 11 on gen 2 -> duplicate (0 new); deliver offline msg 33 (occurred during gap 230..300) -> recorded in connection_gap_keys!
    assert!(matches!(
        store
            .receive_platform(
                &origin_g2,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: "11".into(),
                    occurred_ms: T0 + 30,
                    segments: vec![Segment::Text("你好".into())],
                },
                T0 + 310,
            )
            .unwrap(),
        Ingress::Duplicate(_)
    ));
    assert!(matches!(
        store
            .receive_platform(
                &origin_g2,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: "33".into(),
                    occurred_ms: T0 + 260,
                    segments: vec![Segment::Text("离线可补收".into())],
                },
                T0 + 315,
            )
            .unwrap(),
        Ingress::Accepted(_)
    ));
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from connection_gap_keys where platform_msg_id='33'"
        ),
        1
    );
    // Unknown act31 is NEVER auto-resent!
    assert!(
        store
            .claim_outbound_for_origin(&origin_g2, T0 + 320)
            .unwrap()
            .is_none()
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn p5_08_v4_to_v5_upgrade_route_isolation_and_cross_version_restore() {
    let base = std::env::temp_dir().join(format!("silian-p5-08-{}", uid()));
    let live = base.join("live");
    let backup_v4 = base.join("backup-v4");
    let tail_file = base.join("tail-v4-v5.json");
    let seal_file = base.join("seal.json");
    let restored = base.join("restored");
    std::fs::create_dir_all(&live).unwrap();

    // Synthesize a pristine v4 database with:
    // - local pending action, local unknown action, P4 proactive event (input_id IS NULL), forgotten memory tombstone.
    {
        let mut conn = Connection::open(live.join("silian.db")).unwrap();
        conn.execute_batch("pragma foreign_keys=off;").unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute_batch(include_str!("schema.sql")).unwrap();
        tx.execute_batch(include_str!("v2.sql")).unwrap();
        history::baseline(&tx).unwrap();
        tx.execute_batch(include_str!("v3.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":3,"instance":"v4-test"})).unwrap();
        tx.execute_batch(include_str!("v4.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":4,"instance":"v4-test"})).unwrap();
        history::track(&tx).unwrap();
        world::ensure_genesis(&tx).unwrap();

        let digest = Sha256::digest(b"tok-v4").to_vec();
        tx.execute(
            "insert into credentials(digest,actor,revoked) values(?,'a',0)",
            [digest],
        )
        .unwrap();
        tx.execute(
            "insert into inbox(input_id,instance,actor,conversation,client_key,payload,received_at,known_at,disposition)
             values('in-v4','local:dev','a','dm-a','k-v4','旧本地消息',100,100,'replied')",
            [],
        )
        .unwrap();
        tx.execute("update conversations set head=3 where id='dm-a'", [])
            .unwrap();
        tx.execute(
            "insert into events values('m-u4','dm-a',1,'in-v4','user_message','旧本地消息',100,1,1)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into events values('m-a4','dm-a',2,'in-v4','assistant_message','旧本地回复',101,1,1)",
            [],
        )
        .unwrap();
        // P4 proactive event with NULL input_id!
        tx.execute(
            "insert into events values('m-p4','dm-a',3,null,'assistant_message','主动分享旧照片',102,1,1)",
            [],
        )
        .unwrap();
        for mid in ["m-u4", "m-a4", "m-p4"] {
            tx.execute("insert into event_readers values(?,'a')", [mid])
                .unwrap();
        }
        tx.execute(
            "insert into delivery values('act-local-pending','m-a4','pending',0,null)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into delivery values('act-local-unknown','m-p4','unknown',1,null)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into memory_sources values('local:dev','message','m-forgotten',2,'private','dm-a','a','person:a',100,'deleted',null)",
            [],
        )
        .unwrap();
        history::flush(&tx).unwrap();
        tx.commit().unwrap();
    }

    // Snapshot v4 backup BEFORE v5 upgrade!
    std::fs::create_dir_all(&backup_v4).unwrap();
    std::fs::copy(live.join("silian.db"), backup_v4.join("silian.db")).unwrap();

    // Open with v5 code -> atomic v4 -> v5 upgrade, reopen twice!
    let route = test_route();
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    for run in 0..2 {
        let store = Store::open(&live).unwrap();
        assert_eq!(
            scalar::<i64>(&store, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
        // Legacy token, proactive NULL input_id event, and local deliveries preserved.
        let evs = store
            .events("tok-v4", &ConversationId("dm-a".into()), 0, 500)
            .unwrap();
        assert_eq!(evs.len(), 3);
        assert!(evs[2].input_id.is_none());
        store
            .configure_onebot_route(route.clone(), &["1001".into()], &["2001".into()], false, 0)
            .unwrap();
        store.on_connection_ready(&origin, T0 + run * 10).unwrap();
        // Crucial: legacy local pending/unknown actions MUST NOT be claimed by OneBot!
        assert!(
            store
                .claim_outbound_for_origin(&origin, T0 + 20)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.unresolved_for(&route, None, 10).unwrap().len(), 0);
        assert_eq!(
            store
                .unresolved_for(&Route::local(), None, 10)
                .unwrap()
                .len(),
            1
        );
    }

    // Now perform OneBot activity on v5, seal tail, delete live, and restore from v4 backup + tail!
    {
        let store = Store::open(&live).unwrap();
        let model = ScriptedTestGateway::new();
        store
            .configure_onebot_route(route.clone(), &["1001".into()], &[], false, 0)
            .unwrap();
        store.on_connection_ready(&origin, T0 + 100).unwrap();
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: "501".into(),
                    occurred_ms: T0 + 100,
                    segments: vec![Segment::Text("恢复测试".into())],
                },
                T0 + 100,
            )
            .unwrap();
        run_one(&store, &model, T0 + 110);
        let att = store
            .claim_outbound_for_origin(&origin, T0 + 120)
            .unwrap()
            .unwrap();
        store
            .prepare_outbound_for_origin(&origin, &att.action, att.number, "try-501", T0 + 120)
            .unwrap()
            .unwrap();
        store
            .settle_outbound_by_echo(
                &origin,
                "try-501",
                OutboundReceipt::Confirmed {
                    platform_msg_id: "601".into(),
                    status: "ok".into(),
                    retcode: 0,
                },
                T0 + 130,
            )
            .unwrap();
    }

    let seal_json = Store::seal_memory(&live, Some(&tail_file)).unwrap();
    std::fs::write(&seal_file, &seal_json).unwrap();
    std::fs::remove_dir_all(&live).unwrap();

    // Cross-version restore: v4 backup + v4->v5 sealed tail -> restored v5 directory!
    Store::restore_memory(&restored, &backup_v4, &tail_file, &seal_file).unwrap();
    let rstore = Store::open(&restored).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from platform_receipts where platform_msg_id='601'"
        ),
        1
    );
    // Deduplication preserved after restore!
    rstore
        .configure_onebot_route(route.clone(), &["1001".into()], &[], false, 0)
        .unwrap();
    let origin2 = Origin {
        route,
        generation: 2,
    };
    rstore.on_connection_ready(&origin2, T0 + 200).unwrap();
    assert!(matches!(
        rstore
            .receive_platform(
                &origin2,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: "501".into(),
                    occurred_ms: T0 + 100,
                    segments: vec![Segment::Text("恢复测试".into())],
                },
                T0 + 210,
            )
            .unwrap(),
        Ingress::Duplicate(_)
    ));

    // Truncated tail rejected without creating target dir.
    let bad_tail = base.join("bad-tail.json");
    std::fs::write(&bad_tail, br#"{"format":1,"end":[1,"00"],"entries":[]}"#).unwrap();
    let bad_target = base.join("bad-restored");
    assert!(Store::restore_memory(&bad_target, &backup_v4, &bad_tail, &seal_file).is_err());
    assert!(!bad_target.exists());

    drop(rstore);
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn p5_09_dual_channel_equivalence_and_proactive_inbound_merge() {
    let base = std::env::temp_dir().join(format!("silian-p5-09-{}", uid()));
    let dir_local = base.join("local");
    let dir_qq = base.join("qq");

    let s_local = Store::open(&dir_local).unwrap();
    let m_local = ScriptedTestGateway::new();
    let tok_a = s_local.issue(ActorId("a".into())).unwrap().token;
    let tok_b = s_local.issue(ActorId("b".into())).unwrap().token;
    s_local.set_group_policy("g", true, false, 0).unwrap();

    let (s_qq, origin) = setup_onebot_store(&dir_qq, false);
    seed_test_photo_activity(&s_local);
    seed_test_photo_activity(&s_qq);
    let m_qq = ScriptedTestGateway::new();

    // 1. Frame 11: private A/1001 -> "你好"
    s_local
        .receive(
            &tok_a,
            ConversationId("dm-a".into()),
            Message {
                client_message_id: "11".into(),
                text: "你好".into(),
                mention_self: false,
                reply_to: None,
            },
            T0,
        )
        .unwrap();
    let r_l1 = run_one(&s_local, &m_local, T0 + 10);

    s_qq.receive_platform(
        &origin,
        PlatformMessage {
            peer: Peer::Private("1001".into()),
            sender: "1001".into(),
            sender_nick: None,
            sender_card: None,
            sender_role: None,
            message_id: "11".into(),
            occurred_ms: T0,
            segments: vec![Segment::Text("你好".into())],
        },
        T0,
    )
    .unwrap();
    let r_q1 = run_one(&s_qq, &m_qq, T0 + 10);

    // 2. Frame 12: group B/1002 -> "大家好"
    s_local
        .receive(
            &tok_b,
            ConversationId("g".into()),
            Message {
                client_message_id: "12".into(),
                text: "大家好".into(),
                mention_self: false,
                reply_to: None,
            },
            T0 + 20,
        )
        .unwrap();
    let l12_mid: String = {
        let c = s_local.db.lock().unwrap();
        c.query_row(
            "select message_id from events where conversation='g' and kind='user_message' order by seq desc limit 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let r_l2 = run_one(&s_local, &m_local, T0 + 30);

    s_qq.receive_platform(
        &origin,
        PlatformMessage {
            peer: Peer::Group("2001".into()),
            sender: "1002".into(),
            sender_nick: None,
            sender_card: None,
            sender_role: None,
            message_id: "12".into(),
            occurred_ms: T0 + 20,
            segments: vec![Segment::Text("大家好".into())],
        },
        T0 + 20,
    )
    .unwrap();
    let r_q2 = run_one(&s_qq, &m_qq, T0 + 30);

    // 3. Frame 13: group A/1001 quoting 12 + mention_self + "继续"
    s_local
        .receive(
            &tok_a,
            ConversationId("g".into()),
            Message {
                client_message_id: "13".into(),
                text: "继续".into(),
                mention_self: true,
                reply_to: Some(l12_mid),
            },
            T0 + 40,
        )
        .unwrap();
    let vl3 = s_local.begin_attempt(T0 + 50).unwrap().unwrap();

    s_qq.receive_platform(
        &origin,
        PlatformMessage {
            peer: Peer::Group("2001".into()),
            sender: "1001".into(),
            sender_nick: None,
            sender_card: None,
            sender_role: None,
            message_id: "13".into(),
            occurred_ms: T0 + 40,
            segments: vec![
                Segment::Reply("12".into()),
                Segment::At("9000".into()),
                Segment::Text("继续".into()),
            ],
        },
        T0 + 40,
    )
    .unwrap();
    let vq3 = s_qq.begin_attempt(T0 + 50).unwrap().unwrap();

    // Equivalent presented inputs & authorized facts (both expand quote "大家好" with speaker attribution)!
    assert_eq!(vl3.presented, vq3.presented);
    let norm_local: Vec<String> = vl3
        .public_facts
        .iter()
        .map(|s| s.replace("u:b", "u:PEER"))
        .collect();
    let norm_qq: Vec<String> = vq3
        .public_facts
        .iter()
        .map(|s| s.replace("u:1002", "u:PEER"))
        .collect();
    assert_eq!(norm_local, norm_qq);
    let r_l3 = silian_kernel::run_turn(&s_local, &m_local, &vl3, || Ok(T0 + 50)).unwrap();
    let r_q3 = silian_kernel::run_turn(&s_qq, &m_qq, &vq3, || Ok(T0 + 50)).unwrap();

    // Compare assistant reply texts across all 3 turns!
    let reply_text = |s: &Store, mid: &Option<String>| -> String {
        let c = s.db.lock().unwrap();
        c.query_row(
            "select body from events where message_id=?1",
            [mid.as_deref().unwrap()],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        reply_text(&s_local, &r_l1.message),
        reply_text(&s_qq, &r_q1.message)
    );
    assert_eq!(
        reply_text(&s_local, &r_l2.message),
        reply_text(&s_qq, &r_q2.message)
    );
    assert_eq!(
        reply_text(&s_local, &r_l3.message).replace("u:b", "u:PEER"),
        reply_text(&s_qq, &r_q3.message).replace("u:1002", "u:PEER")
    );

    // 4. P4 Life completion proactive wake + same-topic private inbound merge on BOTH channels!
    let qq_dm = origin
        .route
        .conversation_id(&Peer::Private("1001".into()))
        .0;
    let qq_a = origin.route.actor_id("1001").0;
    s_local
        .set_proactive_config(&silian_world::ProactiveConfig {
            mode: silian_world::ProactiveMode::Send,
            target_conversation: Some(ConversationId("dm-a".into())),
            target_actor: Some("a".into()),
            quiet_start_hour: 23,
            quiet_end_hour: 8,
            min_interval_ms: 0,
            daily_budget: 2,
            tz_offset_ms: 8 * 3600 * 1000,
        })
        .unwrap();
    s_qq.set_proactive_config(&silian_world::ProactiveConfig {
        mode: silian_world::ProactiveMode::Send,
        target_conversation: Some(ConversationId(qq_dm)),
        target_actor: Some(qq_a),
        quiet_start_hour: 23,
        quiet_end_hour: 8,
        min_interval_ms: 0,
        daily_budget: 2,
        tz_offset_ms: 8 * 3600 * 1000,
    })
    .unwrap();
    // Start act:photo at T0+1000 on both stores.
    for s in [&s_local, &s_qq] {
        s.advance_virtual_clock(T0 + 1_000).unwrap();
    }
    let t_done = T0 + 1_000 + 20 * 60_000;
    // Complete act:photo at +20m (creating the pending proactive reason), WITHOUT firing proactive send yet.
    for s in [&s_local, &s_qq] {
        s.settle_running_activity(t_done).unwrap();
    }
    // Concurrent same-topic private message arrives right as photo completes -> absorbed into AT MOST 1 reply action!
    s_local
        .receive(
            &tok_a,
            ConversationId("dm-a".into()),
            Message {
                client_message_id: "photo-ask".into(),
                text: "照片整理得怎么样了？".into(),
                mention_self: false,
                reply_to: None,
            },
            t_done,
        )
        .unwrap();
    s_qq.receive_platform(
        &origin,
        PlatformMessage {
            peer: Peer::Private("1001".into()),
            sender: "1001".into(),
            sender_nick: None,
            sender_card: None,
            sender_role: None,
            message_id: "photo-ask".into(),
            occurred_ms: t_done,
            segments: vec![Segment::Text("照片整理得怎么样了？".into())],
        },
        t_done,
    )
    .unwrap();

    run_one(&s_local, &m_local, t_done + 10);
    run_one(&s_qq, &m_qq, t_done + 10);
    // Settling due wakes afterwards MUST emit 0 additional proactive actions (consumed_by_inbound = 1)!
    let _ = s_local.settle_due(t_done + 20).unwrap();
    let _ = s_qq.settle_due(t_done + 20).unwrap();
    assert_eq!(
        scalar::<i64>(
            &s_local,
            "select count(*) from proactive_reasons where state='consumed_by_inbound'"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &s_qq,
            "select count(*) from proactive_reasons where state='consumed_by_inbound'"
        ),
        1
    );
    // Total delivery rows on both stores: 3 (from frames 11-13) + 1 (merged photo reply) = 4!
    assert_eq!(scalar::<i64>(&s_local, "select count(*) from delivery"), 4);
    assert_eq!(scalar::<i64>(&s_qq, "select count(*) from delivery"), 4);

    drop(s_local);
    drop(s_qq);
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn minimal_rpc_incremental_group_churn_p5_04_isolation_passive_role_and_enabled_groups() {
    let dir = std::env::temp_dir().join(format!("silian-min-rpc-churn-{}", uid()));
    let (store, origin) = setup_onebot_store(&dir, false);
    let model = ScriptedTestGateway::new();
    let group_conv = origin.route.conversation_id(&Peer::Group("2001".into())).0;

    // Seed initial roles via detailed sync (1x initial sync for generation 1).
    store
        .sync_group_members_detailed(
            &origin,
            "2001",
            &[
                silian_protocol::GroupMemberInfo {
                    user_id: "9000".into(),
                    role: silian_protocol::GroupRole::Admin,
                    nick: "Bot".into(),
                    card: String::new(),
                },
                silian_protocol::GroupMemberInfo {
                    user_id: "1001".into(),
                    role: silian_protocol::GroupRole::Owner,
                    nick: "Alice".into(),
                    card: String::new(),
                },
                silian_protocol::GroupMemberInfo {
                    user_id: "1002".into(),
                    role: silian_protocol::GroupRole::Member,
                    nick: "Bob".into(),
                    card: String::new(),
                },
            ],
            T0 + 10,
        )
        .unwrap();

    // 1. Member 1002 leaves via GroupMemberLeft -> group_sync stays valid (0 refetch), role removed.
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::GroupMemberLeft {
                group_id: "2001".into(),
                user_id: "1002".into(),
                occurred_ms: T0 + 100,
            },
            T0 + 100,
        )
        .unwrap();
    assert!(
        store.is_group_membership_ready(&origin.route, "2001"),
        "regular member leave must keep active generation group_sync valid without refetch"
    );
    assert!(
        store
            .get_group_member_role(&group_conv, "1002")
            .unwrap()
            .is_none()
    );

    // 2. While 1002 is absent, 1001 posts message G1.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "mr-g1".into(),
                occurred_ms: T0 + 200,
                segments: vec![Segment::Text("缺席期间秘密消息-G1".into())],
            },
            T0 + 200,
        )
        .unwrap();
    run_one(&store, &model, T0 + 210);

    // 3. Out-of-order stale join notice (occurred_ms < departure at T0+100) MUST be ignored!
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::GroupMemberJoined {
                group_id: "2001".into(),
                user_id: "1002".into(),
                occurred_ms: T0 + 50,
            },
            T0 + 250,
        )
        .unwrap();
    assert!(
        store
            .get_group_member_role(&group_conv, "1002")
            .unwrap()
            .is_none(),
        "stale out-of-order join notice must be ignored"
    );

    // 4. Genuine rejoin via GroupMemberJoined ONLY (ZERO sync_group_members refetch!):
    //    1002 can immediately speak, gets default role 'member', and MUST STILL NOT see G1 (P5-04)!
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::GroupMemberJoined {
                group_id: "2001".into(),
                user_id: "1002".into(),
                occurred_ms: T0 + 300,
            },
            T0 + 300,
        )
        .unwrap();
    assert!(store.is_group_membership_ready(&origin.route, "2001"));
    assert_eq!(
        store
            .get_group_member_role(&group_conv, "1002")
            .unwrap()
            .unwrap()
            .role,
        silian_protocol::GroupRole::Member
    );

    // 1002 speaks with promoted Admin role -> bidirectional passive role sync upgrades to Admin,
    // and G1 is strictly isolated from public_facts!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: Some("Bob".into()),
                sender_card: Some("小博".into()),
                sender_role: Some(silian_protocol::GroupRole::Admin),
                message_id: "mr-rejoin-1".into(),
                occurred_ms: T0 + 310,
                segments: vec![Segment::Text("我回来了，刚才聊了啥？".into())],
            },
            T0 + 310,
        )
        .unwrap();
    assert_eq!(
        store
            .get_group_member_role(&group_conv, "1002")
            .unwrap()
            .unwrap()
            .role,
        silian_protocol::GroupRole::Admin
    );
    let vg = store.begin_attempt(T0 + 320).unwrap().unwrap();
    assert!(
        !vg.public_facts.iter().any(|f| f.contains("G1")),
        "rejoined 1002 via incremental GroupMemberJoined must NEVER read absent-period message G1"
    );
    silian_kernel::run_turn(&store, &model, &vg, || Ok(T0 + 320)).unwrap();

    // 5. Bidirectional passive role demotion: 1002 speaks with Member role -> role demotes back to Member (0 RPC).
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: Some(silian_protocol::GroupRole::Member),
                message_id: "mr-demote-1".into(),
                occurred_ms: T0 + 400,
                segments: vec![Segment::Text("我被取消管理员了".into())],
            },
            T0 + 400,
        )
        .unwrap();
    assert_eq!(
        store
            .get_group_member_role(&group_conv, "1002")
            .unwrap()
            .unwrap()
            .role,
        silian_protocol::GroupRole::Member
    );

    // 6. Unverified group safety: invalidate_group_members -> GroupMemberJoined MUST NOT flip ok=true!
    store
        .invalidate_group_members(&origin, "2001", T0 + 500)
        .unwrap();
    assert!(!store.is_group_membership_ready(&origin.route, "2001"));
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::GroupMemberJoined {
                group_id: "2001".into(),
                user_id: "1009".into(),
                occurred_ms: T0 + 510,
            },
            T0 + 510,
        )
        .unwrap();
    assert!(
        !store.is_group_membership_ready(&origin.route, "2001"),
        "GroupMemberJoined must never mark an unverified group as ready"
    );

    // 7. Non-chat plugin feature_gates (e.g. 'hello') MUST NOT enter enabled_groups(&route),
    //    while explicit 'qqadmin' feature_gates DO enter enabled_groups(&route).
    let plugin_only_conv = origin.route.conversation_id(&Peer::Group("3001".into())).0;
    let qqadmin_conv = origin.route.conversation_id(&Peer::Group("3002".into())).0;
    store
        .set_feature_gate_for_conv(&plugin_only_conv, "hello", true, T0 + 600)
        .unwrap();
    store
        .set_feature_gate_for_conv(&qqadmin_conv, "qqadmin", true, T0 + 600)
        .unwrap();
    let enabled = store.enabled_groups(&origin.route).unwrap();
    assert!(enabled.contains(&"2001".to_owned()));
    assert!(
        !enabled.contains(&"3001".to_owned()),
        "non-chat plugin group 3001 must not trigger connect-time get_group_member_list"
    );
    assert!(
        enabled.contains(&"3002".to_owned()),
        "explicit qqadmin group 3002 should still sync initial roles"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stab_04_06_recall_gate_heartbeat_throttle_and_revoked_group_inbox() {
    let dir = std::env::temp_dir().join(format!("silian-stab0406-{}", uid()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir).unwrap();
    let route = Route {
        instance: "qq-stab".into(),
        self_id: "9000".into(),
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["1000".into()],
            true,
            &["1001".into()],
            &["2001".into()],
            true,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    store.on_connection_ready(&origin, T0).unwrap();

    // STAB-06: unauthorized group recall must NOT write to platform_recalls.
    store
        .handle_platform_notice(
            &origin,
            PlatformNotice::MessageRecalled {
                peer: Peer::Group("999999".into()),
                message_id: "m-unauth-1".into(),
                occurred_ms: T0 + 100,
            },
            T0 + 100,
        )
        .unwrap();
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from platform_recalls"),
        0
    );

    // STAB-04: heartbeat writes are throttled within 60s, persisted after 60s.
    store.on_heartbeat(&origin, T0 + 1_000).unwrap();
    let j1 = scalar::<i64>(&store, "select count(*) from journal");
    store.on_heartbeat(&origin, T0 + 10_000).unwrap();
    let j2 = scalar::<i64>(&store, "select count(*) from journal");
    assert_eq!(j1, j2, "heartbeat within 60s must not write journal delta");
    store.on_heartbeat(&origin, T0 + 62_000).unwrap();
    let j3 = scalar::<i64>(&store, "select count(*) from journal");
    assert!(j3 > j2, "heartbeat after 60s must persist last_seen_at");

    // STAB-04: revoked group pending inbox item is skipped instead of deferring forever.
    store
        .sync_group_members(&origin, "2001", &["1001".into()], T0 + 1_000)
        .unwrap();
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1001".into(),
                sender_nick: Some("小明".into()),
                sender_card: None,
                sender_role: Some(silian_protocol::GroupRole::Member),
                message_id: "gm-1".into(),
                occurred_ms: T0 + 2_000,
                segments: vec![Segment::Text("你好".into())],
            },
            T0 + 2_000,
        )
        .unwrap();
    store.admin_remove_group_allow("2001", T0 + 3_000).unwrap();
    assert!(store.begin_attempt(T0 + 4_000).unwrap().is_none());
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from inbox where disposition='skipped' and wake_at is null"
        ),
        1
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cap_01_life_and_reset_commands_truncate_hot_history_preserve_memory() {
    let dir = std::env::temp_dir().join(format!("silian-cap01-{}", uid()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir).unwrap();
    let route = Route {
        instance: "qq-cap01".into(),
        self_id: "9000".into(),
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["1000".into()],
            true,
            &["1001".into()],
            &[],
            false,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    store.on_connection_ready(&origin, T0).unwrap();

    let model = ScriptedTestGateway::new();

    // 1. Authorized non-owner sends `/life` -> read-only status reply, zero LLM calls.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: Some("朋友".into()),
                sender_card: None,
                sender_role: None,
                message_id: "m-life-1".into(),
                occurred_ms: T0 + 1_000,
                segments: vec![Segment::Text("/life".into())],
            },
            T0 + 1_000,
        )
        .unwrap();
    let cr_life = run_one(&store, &model, T0 + 1_100);
    let aid_life = cr_life.action.expect("/life must emit a command reply");
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from call_audits"),
        0,
        "/life must consume zero LLM calls"
    );
    let life_reply: String = scalar(
        &store,
        &format!(
            "select e.body from delivery d join events e on e.message_id=d.message where d.action='{aid_life}'"
        ),
    );
    assert!(
        life_reply.contains("生活状态") || life_reply.contains("身份："),
        "unexpected /life reply: {life_reply}"
    );

    // 2. Owner has a normal conversation (persisted in events & memory_sources).
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1000".into()),
                sender: "1000".into(),
                sender_nick: Some("主人".into()),
                sender_card: None,
                sender_role: None,
                message_id: "m-old-1".into(),
                occurred_ms: T0 + 2_000,
                segments: vec![Segment::Text("旧对话内容：我最喜欢喝乌龙茶".into())],
            },
            T0 + 2_000,
        )
        .unwrap();
    let _ = run_one(&store, &model, T0 + 2_500);
    let mem_count_before: i64 = scalar(
        &store,
        "select count(*) from memory_sources where state='active'",
    );
    let events_count_before: i64 = scalar(&store, "select count(*) from events");
    assert!(events_count_before >= 1);
    let llm_calls_before_reset: i64 = scalar(&store, "select count(*) from call_audits");

    // 3. Non-owner sends `/reset` -> silently ignored on OneBot, zero checkpoints written, zero LLM calls.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: Some("朋友".into()),
                sender_card: None,
                sender_role: None,
                message_id: "m-reset-unauth".into(),
                occurred_ms: T0 + 3_000,
                segments: vec![Segment::Text("/reset".into())],
            },
            T0 + 3_000,
        )
        .unwrap();
    let cr_unauth = run_one(&store, &model, T0 + 3_100);
    assert!(
        cr_unauth.action.is_none(),
        "non-owner /reset must stay silent on OneBot"
    );
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from call_audits"),
        llm_calls_before_reset
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from history_checkpoints where reason='user_reset'"
        ),
        0,
        "non-owner /reset must not write checkpoint"
    );

    // 4. Owner sends `/重置` -> writes `user_reset` checkpoint and replies confirmation with zero LLM calls.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1000".into()),
                sender: "1000".into(),
                sender_nick: Some("主人".into()),
                sender_card: None,
                sender_role: None,
                message_id: "m-reset-owner".into(),
                occurred_ms: T0 + 4_000,
                segments: vec![Segment::Text("/重置".into())],
            },
            T0 + 4_000,
        )
        .unwrap();
    let cr_reset = run_one(&store, &model, T0 + 4_100);
    let aid_reset = cr_reset.action.expect("owner /重置 must emit confirmation");
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from call_audits"),
        llm_calls_before_reset,
        "owner /重置 must consume zero LLM calls"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from history_checkpoints where status='anchored' and reason='user_reset'"
        ),
        1
    );
    let reset_reply: String = scalar(
        &store,
        &format!(
            "select e.body from delivery d join events e on e.message_id=d.message where d.action='{aid_reset}'"
        ),
    );
    assert!(
        reset_reply.contains("已重置当前对话的热上下文"),
        "unexpected /重置 reply: {reset_reply}"
    );

    // 5. Next owner message gets clean hot history while long-term memories stay intact.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1000".into()),
                sender: "1000".into(),
                sender_nick: Some("主人".into()),
                sender_card: None,
                sender_role: None,
                message_id: "m-new-1".into(),
                occurred_ms: T0 + 5_000,
                segments: vec![Segment::Text("新话题：今晚吃什么？".into())],
            },
            T0 + 5_000,
        )
        .unwrap();
    let view = store
        .begin_attempt(T0 + 5_100)
        .unwrap()
        .expect("expected normal turn after /reset");
    assert!(
        view.history_rounds.is_empty(),
        "hot history must be truncated after /reset, got: {:?}",
        view.history_rounds
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_sources where state='active'"
        ),
        mem_count_before,
        "long-term memory_sources must remain untouched by /reset"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

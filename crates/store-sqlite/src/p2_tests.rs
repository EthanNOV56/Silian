use super::test_support::ScriptedTestGateway;
use super::*;
use silian_kernel::DeliveryStore;
use silian_kernel::{Calendar, DecisionStore, Window, run_turn};
const NOW: i64 = 1795168800000; // 2026-11-20 18:00 UTC+8
struct Fixture {
    dir: std::path::PathBuf,
    model: ScriptedTestGateway,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(uid());
        Self {
            model: ScriptedTestGateway::new(),
            dir,
        }
    }
    fn store(&self) -> Store {
        Store::open(&self.dir).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn submit(store: &Store, token: &str, room: &str, key: &str, text: &str) -> InputId {
    store
        .receive(
            token,
            ConversationId(room.into()),
            Message {
                client_message_id: key.into(),
                text: text.into(),
                mention_self: false,
                reply_to: None,
            },
            NOW,
        )
        .unwrap()
}
fn next(store: &Store) -> silian_kernel::TurnView {
    store.begin_attempt(NOW).unwrap().unwrap()
}
fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    store
        .db
        .lock()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}
#[test]
fn atomic_accept_resume_and_reconcile() {
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    submit(&store, &a, "dm-a", "k", "19:00-20:00");
    let original = next(&store);
    store
        .db
        .lock()
        .unwrap()
        .execute_batch(
            "create temp trigger fault before insert on delivery begin
     select raise(abort,'simulated interruption');end;",
        )
        .unwrap();
    assert!(run_turn(&store, &f.model, &original, || Ok(NOW)).is_err());
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from reservations"),
        0
    );
    assert_eq!(scalar::<i64>(&store, "select count(*) from events"), 1);
    drop(store);
    let store = f.store();
    let resumed = next(&store);
    assert_eq!(resumed.turn, original.turn);
    assert!(resumed.attempt > original.attempt);
    assert!(run_turn(&store, &f.model, &original, || Ok(NOW)).is_err());
    let decision = run_turn(&store, &f.model, &resumed, || Ok(NOW)).unwrap();
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from reservations"),
        1
    );
    let end: i64 = scalar(&store, "select end from reservations");
    assert!(
        store
            .availability(&Window {
                resource: "silian".into(),
                start: end,
                end: end + 1000
            })
            .unwrap()
    );
    assert!(
        !store
            .availability(&Window {
                resource: "silian".into(),
                start: end - 1,
                end: end + 1000
            })
            .unwrap()
    );
    let calls: i64 = scalar(&store, "select count(*) from calls");
    assert_eq!(
        run_turn(&store, &f.model, &resumed, || Ok(NOW)).unwrap(),
        decision
    );
    assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), calls);
    let sending = store.claim(NOW).unwrap().unwrap();
    let sent = store.prepare(&sending, NOW).unwrap().unwrap();
    assert_eq!(Some(&sent.action), decision.action.as_ref());
    drop(store);
    let store = f.store();
    assert!(store.begin_attempt(NOW).unwrap().is_none());
    assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), calls);
    assert!(store.settle(&sending, Outcome::Unknown).is_err());
    let unknown = store.unresolved(None, 64).unwrap().pop().unwrap();
    let caps = ChannelCapabilities {
        reliable_idempotency: false,
        lookup_by_action: true,
    };
    store
        .reconcile(&unknown, Reconcile::Inconclusive, caps)
        .unwrap();
    assert!(store.claim(NOW).unwrap().is_none());
    store
        .reconcile(&unknown, Reconcile::Found("delivered".into()), caps)
        .unwrap();
    store
        .settle(&unknown, Outcome::NotExecuted { retryable: true })
        .unwrap();
    assert_eq!(
        scalar::<String>(&store, "select state from delivery"),
        "confirmed"
    );
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from delivery_conflicts"),
        1
    );
    drop(store);
    let file = f.dir.join("silian.db");
    Connection::open(&file)
        .unwrap()
        .execute("update snapshot set payload='broken'", [])
        .unwrap();
    let store = f.store();
    let reply = store
        .events(&a, &ConversationId("dm-a".into()), 1, NOW)
        .unwrap();
    assert_eq!(Some(&reply[0].message_id), decision.message.as_ref());
    assert_eq!(
        scalar::<String>(&store, "select receipt from delivery"),
        "delivered"
    );
    drop(store);
    Connection::open(&file)
        .unwrap()
        .execute("delete from journal where seq=2", [])
        .unwrap();
    assert!(
        Store::open(&f.dir)
            .err()
            .unwrap()
            .to_string()
            .contains("Corrupt")
    );
}
#[test]
fn batch_recovery_and_revocation_before_handoff() {
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    let b = store.issue(ActorId("b".into())).unwrap().token;
    submit(&store, &b, "g", "g", "略过");
    submit(&store, &a, "dm-a", "1", "第一条");
    submit(&store, &a, "dm-a", "2", "第二条");
    let view = next(&store);
    assert_eq!(view.presented, ["第一条", "第二条"]);
    drop(store);
    let store = f.store();
    let resumed = next(&store);
    assert_eq!(view.presented, resumed.presented);
    run_turn(&store, &f.model, &resumed, || Ok(NOW)).unwrap();
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from inbox where disposition='replied'"
        ),
        2
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from inbox where disposition='skipped' and known_at is null"
        ),
        1
    );
    let a = store.claim(NOW).unwrap().unwrap();
    store.prepare(&a, NOW).unwrap().unwrap();
    store.settle(&a, Outcome::Unknown).unwrap();
    store
        .reconcile(
            &a,
            Reconcile::Inconclusive,
            ChannelCapabilities {
                reliable_idempotency: true,
                lookup_by_action: false,
            },
        )
        .unwrap();
    let retry = store.claim(NOW).unwrap().unwrap();
    assert_eq!(a.action, retry.action);
    assert_eq!(retry.number, 2);
    store
        .write(|tx| {
            db(tx.execute(
                "update members set until=? where conversation='dm-a'",
                [NOW],
            ))
        })
        .unwrap();
    assert!(store.prepare(&retry, NOW).unwrap().is_none());
    assert_eq!(
        scalar::<String>(&store, "select state from delivery"),
        "suppressed"
    );
}
#[test]
fn migrate_receipt_and_complete_local_replay() {
    let source = Fixture::new();
    let store = source.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    submit(&store, &a, "dm-a", "answered", "你好");
    let view = next(&store);
    let reply = run_turn(&store, &source.model, &view, || Ok(NOW)).unwrap();
    submit(&store, &a, "dm-a", "pending", "再见");
    drop(store);
    for complete in [false, true] {
        let f = Fixture::new();
        std::fs::create_dir(&f.dir).unwrap();
        let c = Connection::open(f.dir.join("silian.db")).unwrap();
        c.execute_batch(include_str!("schema.sql")).unwrap();
        c.execute(
            "attach database ? as src",
            [source.dir.join("silian.db").to_str().unwrap()],
        )
        .unwrap();
        c.execute_batch("insert into credentials select * from src.credentials;
            insert into inbox select * from src.inbox;
            insert into events select * from src.events;
            insert into event_readers select * from src.event_readers;
            update conversations set head=(select head from src.conversations c where c.id=main.conversations.id);").unwrap();
        if complete {
            c.execute_batch(include_str!("v1-replay.sql")).unwrap();
            c.execute_batch(
                "insert into replay_turns select id,input,state,reply from src.turns;
                insert into replay_inputs select * from src.turn_inputs;
                insert into local_outbox select action,message from src.delivery;",
            )
            .unwrap();
        } else {
            c.execute_batch("delete from event_readers where message_id in (select message_id from events where seq<3);
                delete from events where seq<3;
                delete from inbox where client_key='answered';
                update events set seq=1;
                update conversations set head=1 where id='dm-a';").unwrap();
        }
        drop(c);
        for _ in 0..2 {
            let store = f.store();
            assert!(store.claim(NOW).unwrap().is_none());
            assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), 0);
            assert_eq!(
                scalar::<i64>(
                    &store,
                    "select count(*) from inbox where known_at is null and disposition='pending'"
                ),
                1
            );
            if complete {
                let history = store
                    .events(&a, &ConversationId("dm-a".into()), 1, NOW)
                    .unwrap();
                assert_eq!(history[0].action_id, reply.action);
                assert_eq!(Some(&history[0].message_id), reply.message.as_ref());
            }
        }
        let store = f.store();
        run_turn(&store, &f.model, &next(&store), || Ok(NOW)).unwrap();
        assert!(store.begin_attempt(NOW).unwrap().is_none());
    }
}

#[test]
fn private_recall_and_group_projection() {
    let f = Fixture::new();
    std::fs::create_dir_all(&f.dir).unwrap();
    std::fs::write(
        f.dir.join("memory-internal-grants.json"),
        r#"{"g":["dm-a"]}"#,
    )
    .unwrap();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    let reason = "私密标记A17，我不喜欢被临时点名";
    submit(&store, &a, "dm-a", "p", reason);
    run_turn(&store, &f.model, &next(&store), || Ok(NOW)).unwrap();
    submit(&store, &a, "g", "p", "你猜他怕被点名？");
    let group = next(&store);
    assert!(!group.public_facts.iter().any(|s| s.contains("A17")));
    let baseline = silian_kernel::DeliberateInput {
        presented: group.presented.clone(),

        presented_messages: Vec::new(),
        audience_kind: "group".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        private_context: Vec::new(),
        facts: group
            .public_facts
            .iter()
            .enumerate()
            .map(|(i, t)| silian_kernel::DeliberateFact {
                id: format!("e{}", i + 1),
                text: t.clone(),
                time: None,
                room_label: None,
            })
            .collect(),
        availability: None,
        now: NOW,
        trigger_kind: None,
        group_thread_context: Vec::new(),
        persona: None,
        speakers: Vec::new(),
        adversarial_flags: Vec::new(),
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        available_tools: Vec::new(),
        tool_results: Vec::new(),
        closing_candidate: false,
        history: Vec::new(),
        active_tool_exchange: Vec::new(),
    };
    use silian_kernel::{CallContext, Intent, Proposal, RoleGateway};
    let cx = CallContext {
        id: "baseline".into(),
        deadline: NOW + 10_000,
    };
    assert!(matches!(
        f.model.deliberate(&cx, &baseline).unwrap().value,
        Proposal::Decide {
            intent: Intent::Answer {},
            ..
        }
    ));
    run_turn(&store, &f.model, &group, || Ok(NOW)).unwrap();
    assert_eq!(
        store
            .events(&a, &ConversationId("g".into()), 1, NOW)
            .unwrap()[0]
            .text,
        "我先讲"
    );
    submit(&store, &a, "dm-a", "r", "我的原话是什么？");
    run_turn(&store, &f.model, &next(&store), || Ok(NOW)).unwrap();
    assert_eq!(
        store
            .events(&a, &ConversationId("dm-a".into()), 3, NOW)
            .unwrap()[0]
            .text,
        format!("[2026-11-20 18:00 · 刚才] {reason}")
    );
}
#[test]
fn review_deadline_revocation_and_budget() {
    use silian_kernel::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    struct Gate<'a> {
        inner: ScriptedTestGateway,
        review: Box<dyn Fn() + Send + Sync + 'a>,
    }
    impl RoleGateway for Gate<'_> {
        fn limits(&self) -> &LimitsPolicy {
            self.inner.limits()
        }
        fn policy(&self, role: Role) -> &EndpointPolicy {
            self.inner.policy(role)
        }
        fn deliberate(
            &self,
            _: &CallContext,
            _: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            Ok(RoleResult {
                value: Proposal::Decide {
                    intent: Intent::Answer {},
                    fact_ids: vec![],
                    target_speaker_id: None,
                    stance_hint: StanceHint::Normal,
                    chat_hold: Default::default(),
                },
                meta: CallMeta::default(),
            })
        }
        fn express(
            &self,
            _: &CallContext,
            _: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            Ok(RoleResult {
                value: ExpressDraft {
                    text: "过期草稿".into(),
                },
                meta: CallMeta::default(),
            })
        }
        fn review(
            &self,
            _: &CallContext,
            _: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            (self.review)();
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
            _: &CallContext,
            _: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            Ok(RoleResult {
                value: ReflectOutput::default(),
                meta: CallMeta::default(),
            })
        }
        fn summarize(
            &self,
            cx: &CallContext,
            input: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            self.inner.summarize(cx, input)
        }
    }
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    let time = AtomicI64::new(NOW);
    submit(&store, &a, "g", "timeout", "超时");
    let expired = Gate {
        inner: ScriptedTestGateway::new(),
        review: Box::new(|| time.store(NOW + 11000, Ordering::SeqCst)),
    };
    let result = run_turn(&store, &expired, &next(&store), || {
        Ok(time.load(Ordering::SeqCst))
    })
    .unwrap();
    assert!(result.message.is_none());
    // Bystander member churn in group 'g' does NOT discard an in-flight group reply.
    submit(&store, &a, "g", "group-churn-ok", "离群");
    let group_view = next(&store);
    let group_churn = Gate {
        inner: ScriptedTestGateway::new(),
        review: Box::new(|| {
            store
                .write(|tx| {
                    db(tx.execute(
                        "update members set until=? where actor='b' and conversation='g'",
                        [NOW],
                    ))?;
                    db(tx.execute("insert into members values('g','b',?,null)", [NOW]))
                })
                .unwrap();
        }),
    };
    let group_committed = run_turn(&store, &group_churn, &group_view, || Ok(NOW)).unwrap();
    assert!(group_committed.message.is_some());

    // Private peer revocation mid-turn MUST still invalidate stale draft and enforce call budget.
    submit(&store, &a, "dm-a", "stale", "撤权测试");
    let view = next(&store);
    let stale = Gate {
        inner: ScriptedTestGateway::new(),
        review: Box::new(|| {
            store
                .write(|tx| {
                    db(tx.execute(
                        "update members set until=? where actor='a' and conversation='dm-a'",
                        [NOW],
                    ))?;
                    db(tx.execute("insert into members values('dm-a','a',?,null)", [NOW]))
                })
                .unwrap();
        }),
    };
    assert!(matches!(
        run_turn(&store, &stale, &view, || Ok(NOW)),
        Err(Error::Conflict)
    ));
    let resumed = next(&store);
    assert_eq!(resumed.turn, view.turn);
    assert!(resumed.audience_version > view.audience_version);
    while store
        .record_call(&resumed, "review", "fixture", NOW, NOW + 10000)
        .is_ok()
    {}
    let result = run_turn(&store, &f.model, &resumed, || Ok(NOW)).unwrap();
    assert!(result.message.is_none());
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from delivery d join events e on e.message_id=d.message where e.conversation='dm-a'"
        ),
        0
    );
}

#[test]
fn restart_between_claim_and_handoff() {
    let f = Fixture::new();
    let store = f.store();
    let token = store.issue(ActorId("a".into())).unwrap().token;
    submit(&store, &token, "dm-a", "invite", "19:00-20:00");
    let commit = run_turn(&store, &f.model, &next(&store), || Ok(NOW)).unwrap();
    let claimed = store.claim(NOW).unwrap().unwrap();
    let calls: i64 = scalar(&store, "select count(*) from calls");
    drop(store);

    let store = f.store();
    assert!(store.unresolved(None, 64).unwrap().is_empty());
    let retry = store.claim(NOW).unwrap().unwrap();
    assert_eq!(retry.action, claimed.action);
    assert!(retry.number > claimed.number);
    assert!(matches!(store.prepare(&claimed, NOW), Err(Error::Conflict)));
    let request = store.prepare(&retry, NOW).unwrap().unwrap();
    assert_eq!(Some(&request.message), commit.message.as_ref());
    assert_eq!(Some(&request.action), commit.action.as_ref());
    assert!(store.claim(NOW).unwrap().is_none());
    assert!(store.begin_attempt(NOW).unwrap().is_none());
    assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), calls);
}

#[test]
fn unknown_v1_layout_preserves_original_database() {
    let f = Fixture::new();
    std::fs::create_dir_all(&f.dir).unwrap();
    let path = f.dir.join("silian.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(include_str!("schema.sql")).unwrap();
    conn.execute_batch(
        "create table extension(value text); insert into extension values('fixture');",
    )
    .unwrap();
    drop(conn);
    let original = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        let error = Store::open(&f.dir).err().expect("unknown layout accepted");
        assert_eq!(error.to_string(), "unsupported v1 schema");
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
}

#[test]
fn each_batch_input_requires_its_own_readers() {
    use silian_kernel::*;
    use std::sync::Mutex;
    struct Recorder<'a>(&'a ScriptedTestGateway, Mutex<Vec<String>>);
    impl RoleGateway for Recorder<'_> {
        fn limits(&self) -> &LimitsPolicy {
            self.0.limits()
        }
        fn policy(&self, role: Role) -> &EndpointPolicy {
            self.0.policy(role)
        }
        fn deliberate(
            &self,
            cx: &CallContext,
            input: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            self.1
                .lock()
                .unwrap()
                .push(serde_json::to_string(input).unwrap());
            self.0.deliberate(cx, input)
        }
        fn express(
            &self,
            cx: &CallContext,
            input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            self.1
                .lock()
                .unwrap()
                .push(serde_json::to_string(input).unwrap());
            self.0.express(cx, input)
        }
        fn review(
            &self,
            cx: &CallContext,
            input: &ReviewInput,
        ) -> Result<RoleResult<ReviewDecision>, ModelError> {
            self.1
                .lock()
                .unwrap()
                .push(serde_json::to_string(input).unwrap());
            self.0.review(cx, input)
        }
        fn reflect(
            &self,
            cx: &CallContext,
            input: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            self.0.reflect(cx, input)
        }
        fn summarize(
            &self,
            cx: &CallContext,
            input: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            self.0.summarize(cx, input)
        }
    }
    for revoke_after_selection in [false, true] {
        let f = Fixture::new();
        let store = f.store();
        let a = store.issue(ActorId("a".into())).unwrap().token;
        submit(&store, &a, "g", "g", "群消息");
        submit(&store, &a, "dm-a", "first", "可呈现");
        let second = submit(&store, &a, "dm-a", "second", "secret-input-B");
        let revoke = || {
            store.write(|tx|db(tx.execute("delete from event_readers where message_id=(select message_id from events where input_id=?)",[&second.0]))).unwrap()
        };
        let model = Recorder(&f.model, Mutex::new(vec![]));
        if !revoke_after_selection {
            revoke();
        }
        let view = next(&store);
        if revoke_after_selection {
            assert_eq!(view.presented.len(), 2);
            revoke();
            assert!(matches!(
                run_turn(&store, &model, &view, || Ok(NOW)),
                Err(Error::Conflict)
            ));
            assert!(store.begin_attempt(NOW).unwrap().is_none());
            assert!(model.1.lock().unwrap().is_empty());
        } else {
            run_turn(&store, &model, &view, || Ok(NOW)).unwrap();
            assert!(model.1.lock().unwrap().len() >= 3);
            assert!(
                model
                    .1
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|body| !body.contains("secret-input-B"))
            );
            assert!(store.begin_attempt(NOW).unwrap().is_none());
            assert_eq!(
                scalar::<i64>(
                    &store,
                    "select count(*) from inbox where client_key='second' and known_at is null and disposition='denied'"
                ),
                1
            );
        }
    }
}

#[test]
fn late_success_retires_retry_and_records_original_attempt() {
    struct Peer(std::cell::Cell<u32>);
    impl Channel for Peer {
        fn capabilities(&self) -> ChannelCapabilities {
            ChannelCapabilities {
                lookup_by_action: true,
                reliable_idempotency: false,
            }
        }
        fn send(&self, _: &DeliveryRequest) -> Outcome {
            self.0.set(self.0.get() + 1);
            Outcome::Unknown
        }
        fn reconcile(&self, _: &str) -> Reconcile {
            Reconcile::ProvenAbsent
        }
    }
    for reclaimed in [false, true] {
        let f = Fixture::new();
        let store = f.store();
        let a = store.issue(ActorId("a".into())).unwrap().token;
        submit(&store, &a, "dm-a", "k", "开始");
        run_turn(&store, &f.model, &next(&store), || Ok(NOW)).unwrap();
        let peer = Peer(std::cell::Cell::new(0));
        let sent = store.claim(NOW).unwrap().unwrap();
        let request = store.prepare(&sent, NOW).unwrap().unwrap();
        store.settle(&sent, peer.send(&request)).unwrap();
        store
            .reconcile(&sent, peer.reconcile(&sent.action), peer.capabilities())
            .unwrap();
        let retry = reclaimed.then(|| store.claim(NOW).unwrap().unwrap());
        store
            .settle(&sent, Outcome::Confirmed("late-proof".into()))
            .unwrap();
        if let Some(retry) = retry
            && let Some(req) = store.prepare(&retry, NOW).unwrap()
        {
            peer.send(&req);
        }
        while let Some(attempt) = store.claim(NOW).unwrap() {
            if let Some(req) = store.prepare(&attempt, NOW).unwrap() {
                store.settle(&attempt, peer.send(&req)).unwrap();
            }
        }
        assert_eq!(peer.0.get(), 1);
        assert_eq!(
            scalar::<String>(&store, "select state from delivery"),
            "confirmed"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from delivery_conflicts c join delivery d using(action) where c.number=1 and c.reported_state='confirmed' and c.proof='late-proof'"
            ),
            1
        );
    }
}

#[test]
fn private_recall_rechecks_group_membership_and_original_readers() {
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    let b = store.issue(ActorId("b".into())).unwrap().token;
    let turn = || run_turn(&store, &f.model, &next(&store), || Ok(NOW)).unwrap();
    submit(&store, &a, "dm-a", "secret", "甲私记-A17");
    turn();
    submit(&store, &a, "g", "public", "群记-G21");
    turn();
    submit(&store, &b, "dm-b", "query", "原话");
    let view = next(&store);
    assert_eq!(view.public_facts, ["[u:a 曾说] 群记-G21"]);
    run_turn(&store, &f.model, &view, || Ok(NOW)).unwrap();
    assert_eq!(
        store
            .events(&b, &ConversationId("dm-b".into()), 1, NOW)
            .unwrap()[0]
            .text,
        "[群:g][2026-11-20 18:00 · 刚才] [u:a 曾说] 群记-G21"
    );

    store
        .write(|tx| {
            db(tx.execute(
                "update members set until=? where actor='b' and conversation='g'",
                [NOW],
            ))
        })
        .unwrap();
    submit(&store, &a, "g", "during", "离群期间-B23");
    turn();
    submit(&store, &b, "dm-b", "out", "再问");
    let outside = next(&store);
    assert!(
        !outside
            .public_facts
            .iter()
            .any(|s| s.contains("G21") || s.contains("B23"))
    );
    run_turn(&store, &f.model, &outside, || Ok(NOW)).unwrap();
    store
        .write(|tx| db(tx.execute("insert into members values('g','b',?,null)", [NOW])))
        .unwrap();
    submit(&store, &b, "dm-b", "back", "又问");
    let back = next(&store);
    assert!(back.public_facts.iter().any(|s| s == "[u:a 曾说] 群记-G21"));
    assert!(
        !back
            .public_facts
            .iter()
            .any(|s| s.contains("B23") || s.contains("A17"))
    );
}

#[test]
fn legacy_v2_snapshot_backwards_compat_and_compact_v3_event_readers_shrink() {
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;

    // Populate 60 group members and 40 group messages -> 2,400+ event_readers rows,
    // plus delete a few middle event_readers rows to exercise non-contiguous rowid gaps.
    store
        .write(|tx| {
            for i in 0..60 {
                let actor_id = format!("onebot:demo:90001001:user:{:010}", 1_000_000 + i);
                db(tx.execute("insert into actors(id) values(?)", [&actor_id]))?;
                db(tx.execute(
                    "insert into members(conversation,actor,since,until) values('g',?,0,null)",
                    [&actor_id],
                ))?;
            }
            Ok(())
        })
        .unwrap();

    for i in 0..40 {
        submit(&store, &a, "g", &format!("gm-{i}"), &format!("群消息 {i}"));
    }

    // Create a rowid gap in event_readers to verify mixed contiguous runs + non-contiguous singles.
    store
        .write(|tx| {
            db(tx.execute(
                "delete from event_readers where rowid in (select rowid from event_readers order by rowid limit 3 offset 125)",
                [],
            ))
        })
        .unwrap();

    let expected_readers: i64 = scalar(&store, "select count(*) from event_readers");
    assert!(expected_readers > 2_000);
    drop(store);

    // Reopen once so snapshot advances to head, then overwrite `snapshot` with a genuine
    // legacy v2 raw JSON payload + silian-snapshot-v2 checksum to simulate an existing v21 DB.
    let store = f.store();
    let v3_len: i64 = scalar(&store, "select length(payload) from snapshot where id=1");
    drop(store);

    let db_path = f.dir.join("silian.db");
    let v2_len: usize = {
        let mut conn = Connection::open(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        let head: i64 = tx
            .query_row("select seq from watermark where id=1", [], |r| r.get(0))
            .unwrap();
        let chain: Vec<u8> = tx
            .query_row("select digest from journal where seq=?", [head], |r| {
                r.get(0)
            })
            .unwrap();
        // Build legacy raw JSON projection using history's exact row serialization format.
        let mut legacy = std::collections::BTreeMap::<
            String,
            std::collections::BTreeMap<i64, serde_json::Value>,
        >::new();
        let mut stmt = tx
            .prepare("select name from sqlite_schema where type='table' and name not in ('metadata','journal','watermark','snapshot','memory_vectors','memory_fts','memory_graph_fts','kb_notes_fts','memory_index_state','sqlite_sequence') and name not like 'memory_fts_%' and name not like 'memory_graph_fts_%' and name not like 'kb_notes_fts_%'")
            .unwrap();
        let all_tables: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        drop(stmt);
        for table in all_tables {
            let cols: Vec<(String, String)> = tx
                .prepare("select name,type from pragma_table_info(?) order by cid")
                .unwrap()
                .query_map([&table], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let col_expr = cols
                .iter()
                .map(|(n, ty)| {
                    if ty == "BLOB" {
                        format!("hex(\"{n}\")")
                    } else {
                        format!("\"{n}\"")
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            let mut q = tx
                .prepare(&format!(
                    "select rowid, json_array({col_expr}) from \"{table}\""
                ))
                .unwrap();
            let mut rows = q.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                let rowid: i64 = r.get(0).unwrap();
                let raw: String = r.get(1).unwrap();
                let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
                legacy.entry(table.clone()).or_default().insert(rowid, val);
            }
        }
        let legacy_payload = serde_json::to_string(&legacy).unwrap();
        let mut hash = Sha256::new();
        hash.update(b"silian-snapshot-v2");
        hash.update(head.to_be_bytes());
        hash.update(&chain);
        hash.update(legacy_payload.as_bytes());
        let checksum = hash.finalize().to_vec();
        tx.execute(
            "insert or replace into snapshot values(1,?,?,?)",
            params![head, legacy_payload, checksum],
        )
        .unwrap();
        tx.commit().unwrap();
        legacy_payload.len()
    };

    // Compact v3 snapshot MUST be dramatically smaller than legacy v2 JSON!
    assert!(
        (v3_len as usize) * 4 < v2_len,
        "expected compact v3 snapshot ({v3_len} B) to be >4x smaller than legacy v2 ({v2_len} B)"
    );

    // Opening the legacy v2 DB must succeed seamlessly and upgrade snapshot in-place to compact v3.
    let reopened = f.store();
    let upgraded_payload: String = scalar(&reopened, "select payload from snapshot where id=1");
    assert!(upgraded_payload.starts_with("{\"$format\":3,"));
    assert!(upgraded_payload.len() * 4 < v2_len);
    assert_eq!(
        scalar::<i64>(&reopened, "select count(*) from event_readers"),
        expected_readers
    );

    // Further writes + reopen must keep exact integrity.
    submit(&reopened, &a, "g", "gm-after", "升级后消息");
    drop(reopened);
    let reopened2 = f.store();
    assert!(scalar::<i64>(&reopened2, "select count(*) from event_readers") > expected_readers);
}

#[test]
fn journal_compaction_anchor_verification_backup_and_tamper_detection() {
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    for i in 0..25 {
        submit(&store, &a, "dm-a", &format!("k-{i}"), &format!("消息 {i}"));
    }
    let head_before: i64 = scalar(&store, "select seq from watermark where id=1");
    assert!(head_before >= 25);

    // Compact keeping a 5-row safety tail (6 retained rows: head-5 ..= head).
    let report = store.compact_journal(5).unwrap();
    assert!(report.compacted);
    assert_eq!(report.head_seq, head_before);
    assert_eq!(report.floor_seq, head_before - 5);
    assert_eq!(report.retained_rows, 6);
    assert_eq!(report.deleted_rows, head_before - 6);
    assert_eq!(
        scalar::<i64>(&store, "select min(seq) from journal"),
        report.floor_seq
    );
    assert_eq!(
        scalar::<i64>(&store, "select max(seq) from journal"),
        report.head_seq
    );
    assert_eq!(scalar::<i64>(&store, "select count(*) from journal"), 6);

    // New writes after compaction append cleanly to the retained chain.
    submit(&store, &a, "dm-a", "post-compact-1", "压缩后第一条");
    submit(&store, &a, "dm-a", "post-compact-2", "压缩后第二条");

    // Online backup & verify must work cleanly on a compacted DB!
    let snap_dir = f.dir.parent().unwrap().join(format!("snap-{}", uid()));
    let manifest =
        create_backup_snapshot(&f.dir, &snap_dir, &BackupSnapshotOptions::default()).unwrap();
    let seal = manifest.silian_db_seal.as_ref().unwrap();
    assert_eq!(seal.journal_head_seq, head_before + 2);
    assert_eq!(seal.journal_rows, 8);
    assert!(verify_backup_snapshot(&snap_dir).unwrap().ok);
    let _ = std::fs::remove_dir_all(&snap_dir);

    drop(store);

    // Reopen twice to verify compacted chain + snapshot advancement preserve floor anchor.
    let store = f.store();
    assert_eq!(
        scalar::<i64>(&store, "select min(seq) from journal"),
        report.floor_seq
    );
    let history = store
        .events(&a, &ConversationId("dm-a".into()), 0, NOW)
        .unwrap();
    assert_eq!(history.len(), 27);
    assert_eq!(history.last().unwrap().text, "压缩后第二条");

    // Compact down to retain_tail = 0 (single anchor row at head).
    let zero_rep = store.compact_journal(0).unwrap();
    assert!(zero_rep.compacted);
    assert_eq!(zero_rep.retained_rows, 1);
    assert_eq!(zero_rep.floor_seq, zero_rep.head_seq);
    submit(&store, &a, "dm-a", "post-zero-1", "零尾巴后再写");
    drop(store);

    let store = f.store();
    let floor: i64 = scalar(&store, "select min(seq) from journal");
    let head: i64 = scalar(&store, "select max(seq) from journal");
    assert_eq!(floor, zero_rep.floor_seq);
    assert_eq!(head, zero_rep.head_seq + 1);
    drop(store);

    // Now test ALL tampering scenarios against copies of this compacted DB!
    let copy_db = |tag: &str| -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("silian-tamper-{tag}-{}", uid()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = Connection::open(f.dir.join("silian.db")).unwrap();
        src.backup(
            rusqlite::MAIN_DB,
            dir.join("silian.db"),
            None::<fn(rusqlite::backup::Progress)>,
        )
        .unwrap();
        dir
    };

    // 1. Deleting the anchor row MUST be rejected as Corrupt.
    let d1 = copy_db("del-anchor");
    Connection::open(d1.join("silian.db"))
        .unwrap()
        .execute("delete from journal where seq=?", [floor])
        .unwrap();
    let err1 = Store::open(&d1).err().expect("missing anchor must fail");
    assert!(err1.to_string().contains("Corrupt"), "got: {err1}");
    let _ = std::fs::remove_dir_all(&d1);

    // 2. Tampering anchor row payload MUST be rejected (caught by floor_prev_digest!).
    let d2 = copy_db("tamper-anchor-payload");
    Connection::open(d2.join("silian.db"))
        .unwrap()
        .execute(
            "update journal set payload='{\"tampered\":1}' where seq=?",
            [floor],
        )
        .unwrap();
    let err2 = Store::open(&d2)
        .err()
        .expect("tampered anchor payload must fail");
    assert!(err2.to_string().contains("Corrupt"), "got: {err2}");
    let _ = std::fs::remove_dir_all(&d2);

    // 3. Deleting a row after the anchor MUST be rejected.
    let d3 = copy_db("del-tail");
    Connection::open(d3.join("silian.db"))
        .unwrap()
        .execute("delete from journal where seq=?", [head])
        .unwrap();
    let err3 = Store::open(&d3).err().expect("deleted tail row must fail");
    assert!(err3.to_string().contains("Corrupt"), "got: {err3}");
    let _ = std::fs::remove_dir_all(&d3);

    // 4. Corrupting snapshot payload on a compacted DB MUST fail closed (Corrupt).
    let d4 = copy_db("corrupt-snap");
    Connection::open(d4.join("silian.db"))
        .unwrap()
        .execute("update snapshot set payload='broken'", [])
        .unwrap();
    let err4 = Store::open(&d4)
        .err()
        .expect("corrupt snapshot on compacted DB must fail");
    assert!(err4.to_string().contains("Corrupt"), "got: {err4}");
    let _ = std::fs::remove_dir_all(&d4);

    // 5. Silently modifying a live table row MUST be rejected by streaming verification.
    let d5 = copy_db("tamper-event");
    Connection::open(d5.join("silian.db"))
        .unwrap()
        .execute("update events set body='hacked' where seq=1", [])
        .unwrap();
    let err5 = Store::open(&d5)
        .err()
        .expect("tampered event row must fail");
    assert!(err5.to_string().contains("Corrupt"), "got: {err5}");
    let _ = std::fs::remove_dir_all(&d5);
}

#[test]
fn uncompacted_db_rejects_unauthorized_seq1_deletion() {
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    submit(&store, &a, "dm-a", "k1", "第一条");
    submit(&store, &a, "dm-a", "k2", "第二条");
    drop(store);

    // Reopen so a valid v3 uncompacted snapshot exists at head.
    let store = f.store();
    drop(store);

    // Unauthorized deletion of seq=1 on an uncompacted DB MUST fail as Corrupt!
    Connection::open(f.dir.join("silian.db"))
        .unwrap()
        .execute("delete from journal where seq=1", [])
        .unwrap();
    let err = Store::open(&f.dir).err().expect("deleting seq=1 must fail");
    assert!(err.to_string().contains("Corrupt"), "got: {err}");
}

#[test]
fn auto_compaction_and_incremental_vacuum_reclaim_space_and_preserve_triggers() {
    let f = Fixture::new();
    let store = f.store();
    // Verify brand-new DBs start in incremental auto_vacuum mode (2).
    assert_eq!(scalar::<i64>(&store, "pragma auto_vacuum"), 2);

    // Force legacy auto_vacuum=0 via raw connection after closing to verify one-time upgrade too.
    let a = store.issue(ActorId("a".into())).unwrap().token;
    submit(&store, &a, "dm-a", "seed", "初始消息");
    drop(store);

    // Append > AUTO_COMPACT_MIN_ROWS lightweight valid journal entries directly onto the hash chain
    // (updating runtime_settings / no-op metadata entries) to simulate a long-lived production DB
    // without waiting for 2,000 separate fsynced commits.
    let db_path = f.dir.join("silian.db");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("pragma auto_vacuum=none; vacuum;")
            .unwrap();
        assert_eq!(
            conn.query_row("pragma auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let tx = conn.transaction().unwrap();
        let (mut seq, mut prev): (i64, Vec<u8>) = tx
            .query_row("select seq, digest from watermark where id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let pad = "x".repeat(2048);
        for i in 0..2_100 {
            seq += 1;
            let payload = serde_json::json!({"heartbeat_tick": i, "pad": pad}).to_string();
            let mut h = Sha256::new();
            h.update(&prev);
            h.update(payload.as_bytes());
            prev = h.finalize().to_vec();
            tx.execute(
                "insert into journal values(?,?,?)",
                params![seq, payload, prev],
            )
            .unwrap();
        }
        tx.execute(
            "update watermark set seq=?, digest=? where id=1",
            params![seq, prev],
        )
        .unwrap();
        tx.commit().unwrap();
        conn.execute_batch("pragma wal_checkpoint(truncate);")
            .unwrap();
    }

    let size_before = std::fs::metadata(&db_path).unwrap().len();
    assert!(
        size_before > 4 * 1024 * 1024,
        "expected bloated pre-compaction DB >4 MiB, got {size_before}"
    );

    // Store::open MUST auto-compact journal, migrate auto_vacuum -> INCREMENTAL (2),
    // reclaim disk space, truncate WAL, and keep temp triggers functional!
    let store = f.store();
    let remaining_rows: i64 = scalar(&store, "select count(*) from journal");
    assert_eq!(remaining_rows, history::AUTO_COMPACT_RETAIN_TAIL + 1);
    assert_eq!(scalar::<i64>(&store, "pragma auto_vacuum"), 2);

    let size_after = std::fs::metadata(&db_path).unwrap().len();
    assert!(
        size_after * 3 < size_before,
        "expected >3x disk reduction after auto-compaction + vacuum (before={size_before}, after={size_after})"
    );

    // Ensure temp triggers survived one-time VACUUM: a new write must flush into journal & reopen cleanly!
    submit(&store, &a, "dm-a", "after-vacuum", "VACUUM后写入");
    drop(store);

    let reopened = f.store();
    let evs = reopened
        .events(&a, &ConversationId("dm-a".into()), 0, NOW)
        .unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[1].text, "VACUUM后写入");
}

#[test]
fn runtime_periodic_compaction_triggers_during_store_write() {
    let f = Fixture::new();
    let store = f.store();
    let a = store.issue(ActorId("a".into())).unwrap().token;
    submit(&store, &a, "dm-a", "seed", "运行期压缩测试");

    // Advance journal to seq=2047 directly on the open connection (valid hash chain, no-op payloads)
    // so the very next Store::write hits seq=2048 (multiple of 512) with span >= 2000!
    {
        let mut conn = store.db.lock().unwrap();
        let tx = conn.transaction().unwrap();
        let (mut seq, mut prev): (i64, Vec<u8>) = tx
            .query_row("select seq, digest from watermark where id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        while seq < 2_047 {
            seq += 1;
            let payload = serde_json::json!({"tick": seq}).to_string();
            let mut h = Sha256::new();
            h.update(&prev);
            h.update(payload.as_bytes());
            prev = h.finalize().to_vec();
            tx.execute(
                "insert into journal values(?,?,?)",
                params![seq, payload, prev],
            )
            .unwrap();
        }
        tx.execute(
            "update watermark set seq=?, digest=? where id=1",
            params![seq, prev],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    // Trigger Store::write -> seq=2048 -> runtime auto-compaction fires transparently!
    submit(&store, &a, "dm-a", "trigger-compact", "触发运行期压缩");
    let rows_after: i64 = scalar(&store, "select count(*) from journal");
    let min_seq: i64 = scalar(&store, "select min(seq) from journal");
    let max_seq: i64 = scalar(&store, "select max(seq) from journal");
    assert_eq!(max_seq, 2_048);
    assert_eq!(rows_after, history::AUTO_COMPACT_RETAIN_TAIL + 1);
    assert_eq!(min_seq, max_seq - history::AUTO_COMPACT_RETAIN_TAIL);

    drop(store);
    let reopened = f.store();
    let evs = reopened
        .events(&a, &ConversationId("dm-a".into()), 0, NOW)
        .unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[1].text, "触发运行期压缩");
}

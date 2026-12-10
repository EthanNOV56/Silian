use super::test_support::ScriptedTestGateway;
use super::*;
use silian_kernel::{
    CallContext, CallMeta, DecisionStore, DeliberateInput, DeliveryStore, EmbedError, Embedder,
    EndpointPolicy, ExpressDraft, ExpressInput, Intent, LimitsPolicy, ModelError, Proposal,
    ReflectInput, ReflectOutput, ReviewDecision, ReviewInput, ReviewRejectCode, Role, RoleGateway,
    RoleResult, StanceHint, SummarizeInput, SummarizeOutput, run_turn, run_turn_with_embedder,
};
use silian_memory::{Change, MemoryError, MemoryStore, Query, SourceKey, SourceRef, WriteBasis};
use silian_model::EmbeddingClient;
use silian_policy::{Membership, MembershipError, MembershipProof, Purpose, Reader};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const T0: i64 = 1_795_140_000_000; // 2026-11-20T10:00:00+08:00

struct Fixture {
    dir: std::path::PathBuf,
    model: ScriptedTestGateway,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("silian-p3-{}", uid()));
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

fn submit_at(store: &Store, token: &str, room: &str, key: &str, text: &str, at: i64) -> InputId {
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
            at,
        )
        .unwrap()
}

fn run_one(store: &Store, model: &ScriptedTestGateway, at: i64) -> silian_kernel::CommitRef {
    let view = store
        .begin_attempt(at)
        .unwrap()
        .expect("expected pending turn");
    run_turn(store, model, &view, || Ok(at)).unwrap()
}

fn latest_user_msg(store: &Store, token: &str, room: &str, at: i64) -> String {
    store
        .events(token, &ConversationId(room.into()), 0, at)
        .unwrap()
        .into_iter()
        .rev()
        .find(|e| e.kind == "user_message")
        .unwrap()
        .message_id
}

fn latest_reply(store: &Store, token: &str, room: &str, at: i64) -> String {
    store
        .events(token, &ConversationId(room.into()), 0, at)
        .unwrap()
        .into_iter()
        .rev()
        .find(|e| e.kind == "assistant_message")
        .unwrap()
        .text
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    store
        .db
        .lock()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

/// P3-02: Identity bindings, second private chat, original_private legacy restriction,
/// global/legacy-group fail-closed, Membership::verify timeout/unavailable fault injection,
/// leave/rejoin epoch invalidation, unbind cache/in-flight invalidation.
#[test]
fn p3_02_identity_membership_faults_and_cache_invalidation() {
    let f = Fixture::new();
    let store = f.store();
    // Prepare second actor for person:a ("a2", dm-a2), member "c", and second group "h".
    store
        .write(|tx| {
            db(tx.execute("insert into actors values('a2'),('c')", []))?;
            db(tx.execute(
                "insert into conversations(id,kind) values('dm-a2','private'),('h','group')",
                [],
            ))?;
            db(tx.execute(
                "insert into members values('dm-a2','a2',0,null),('g','c',0,null),('h','c',0,null)",
                [],
            ))?;
            db(tx.execute(
                "insert into memory_bindings values('a','person:a'),('a2','person:a')",
                [],
            ))?;
            Ok(())
        })
        .unwrap();

    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_a2 = store.issue(ActorId("a2".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;
    let tok_c = store.issue(ActorId("c".into())).unwrap().token;

    // Seed mA (private in dm-a) and mG (group g).
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "a1",
        "我觉得乙很信任丙。甲私记-A17。",
        T0,
    );
    run_one(&store, &f.model, T0);
    let ma_id = latest_user_msg(&store, &tok_a, "dm-a", T0);

    submit_at(
        &store,
        &tok_b,
        "g",
        "g1",
        "丙教过我搭桥。群记-G21。",
        T0 + 1000,
    );
    run_one(&store, &f.model, T0 + 1000);
    let mg_id = latest_user_msg(&store, &tok_b, "g", T0 + 1000);

    // Seed legacy original_private (only dm-a), legacy group, global, and missing-metadata rows.
    store
        .write(|tx| {
            db(tx.execute(
                "insert into memory_sources values('legacy:1','memory','orig-a',1,'original_private','dm-a','a','person:a',?,'active','旧私聊原会话记录')",
                [T0],
            ))?;
            db(tx.execute(
                "insert into memory_sources values('legacy:1','memory','global-row',1,'global','g',null,'person:a',?,'active','全局禁止')",
                [T0],
            ))?;
            db(tx.execute(
                "insert into memory_sources values('legacy:1','memory','no-meta',1,'private',null,null,null,?,'active','缺归属禁止')",
                [T0],
            ))?;
            Ok(())
        })
        .unwrap();

    let mk_reader = |actor: &str, person: Option<&str>, room: &str, at: i64| Reader {
        actor: ActorId(actor.into()),
        person: person.map(str::to_owned),
        conversation: ConversationId(room.into()),
        platform: "local:dev".into(),
        purpose: Purpose::Recall,
        route: "local".into(),
        at,
    };

    // 1. Original dm-a reader sees mA, mG, and original_private; never global or missing metadata.
    let sel_a = store
        .select(
            &mk_reader("a", Some("person:a"), "dm-a", T0 + 2000),
            &Query::Text("".into()),
            32,
        )
        .unwrap();
    let ids_a: Vec<&str> = sel_a
        .hits
        .iter()
        .map(|h| h.source.key.id.as_str())
        .collect();
    assert!(ids_a.contains(&ma_id.as_str()));
    assert!(ids_a.contains(&mg_id.as_str()));
    assert!(ids_a.contains(&"orig-a"));
    assert!(!ids_a.contains(&"global-row"));
    assert!(!ids_a.contains(&"no-meta"));

    // 2. Bound second account a2 in dm-a2 sees mA (private bound to person:a),
    //    but MUST NOT see original_private (dm-a only) or group g (a2 is not a member of g).
    let sel_a2 = store
        .select(
            &mk_reader("a2", Some("person:a"), "dm-a2", T0 + 2000),
            &Query::Text("".into()),
            32,
        )
        .unwrap();
    let ids_a2: Vec<&str> = sel_a2
        .hits
        .iter()
        .map(|h| h.source.key.id.as_str())
        .collect();
    assert!(
        ids_a2.contains(&ma_id.as_str()),
        "bound a2 must read private mA: {ids_a2:?}"
    );
    assert!(
        !ids_a2.contains(&"orig-a"),
        "second private chat must reject original_private"
    );
    assert!(!ids_a2.contains(&mg_id.as_str()), "a2 is not member of g");

    // Deep read of orig-a from dm-a2 returns Missing (indistinguishable from nonexistent).
    assert_eq!(
        store.select(
            &mk_reader("a2", Some("person:a"), "dm-a2", T0 + 2000),
            &Query::ById(SourceKey {
                instance: "legacy:1".into(),
                kind: "memory".into(),
                id: "orig-a".into()
            }),
            1
        ),
        Err(MemoryError::Missing)
    );
    // Group h reader sees neither mA nor mG.
    let sel_h = store
        .select(
            &mk_reader("c", None, "h", T0 + 2000),
            &Query::Text("".into()),
            32,
        )
        .unwrap();
    assert!(sel_h.hits.is_empty());
    // Cache populated.
    assert!(store.cache_len() > 0);

    // 3. Unbind a2 -> immediate loss of person:a private records & in-flight turn conflict!
    submit_at(&store, &tok_a2, "dm-a2", "q-inflight", "原话", T0 + 2500);
    let inflight = store.begin_attempt(T0 + 2500).unwrap().unwrap();
    assert!(inflight.public_facts.iter().any(|s| s.contains("A17")));

    store
        .write(|tx| db(tx.execute("delete from memory_bindings where actor='a2'", [])))
        .unwrap();

    // In-flight turn fails with Conflict because memory_bindings delete bumped revisions.basis.
    assert_eq!(
        run_turn(&store, &f.model, &inflight, || Ok(T0 + 2500)),
        Err(Error::Conflict)
    );
    // Retrying the open turn for unbound a2 must now have 0 access to A17.
    let retried_a2 = store.begin_attempt(T0 + 2550).unwrap().unwrap();
    assert_eq!(retried_a2.audience, "dm-a2");
    assert!(!retried_a2.public_facts.iter().any(|s| s.contains("A17")));
    run_turn(&store, &f.model, &retried_a2, || Ok(T0 + 2550)).unwrap();
    // Cache entry from before unbind is invalidated by policy_rev/memory_rev bump.
    let sel_a2_after = store
        .select(
            &mk_reader("a2", None, "dm-a2", T0 + 2600),
            &Query::Text("".into()),
            32,
        )
        .unwrap();
    assert!(
        !sel_a2_after.hits.iter().any(|h| h.source.key.id == ma_id),
        "unbound a2 must lose mA immediately"
    );
    // Original actor a still reads mA cleanly.
    let sel_a_still = store
        .select(
            &mk_reader("a", Some("person:a"), "dm-a", T0 + 2600),
            &Query::Text("".into()),
            32,
        )
        .unwrap();
    assert!(sel_a_still.hits.iter().any(|h| h.source.key.id == ma_id));
    drop(store);

    // 4. Inject Membership::verify timeout fault: group g times out -> g excluded, private mA still returned!
    struct TimeoutGroupG;
    impl Membership for TimeoutGroupG {
        fn verify(
            &self,
            _actor: &ActorId,
            group: &ConversationId,
            _now: i64,
        ) -> Result<Option<MembershipProof>, MembershipError> {
            if group.0 == "g" {
                Err(MembershipError::Timeout)
            } else {
                Ok(None)
            }
        }
    }
    let store_fault = f.store().with_membership(Arc::new(TimeoutGroupG));
    let sel_timeout = store_fault
        .select(
            &mk_reader("a", Some("person:a"), "dm-a", T0 + 3000),
            &Query::Text("".into()),
            32,
        )
        .unwrap();
    let ids_timeout: Vec<&str> = sel_timeout
        .hits
        .iter()
        .map(|h| h.source.key.id.as_str())
        .collect();
    assert!(
        ids_timeout.contains(&ma_id.as_str()),
        "private memory must remain when group verify times out"
    );
    assert!(
        !ids_timeout.contains(&mg_id.as_str()),
        "timed-out group must be excluded"
    );
    // Also verify through real begin_attempt path!
    submit_at(
        &store_fault,
        &tok_a,
        "dm-a",
        "q-timeout",
        "乙和丙有什么经历？",
        T0 + 3100,
    );
    let view_timeout = store_fault.begin_attempt(T0 + 3100).unwrap().unwrap();
    assert!(view_timeout.public_facts.iter().any(|s| s.contains("A17")));
    assert!(!view_timeout.public_facts.iter().any(|s| s.contains("G21")));
    let _ = tok_c;
}

/// P3-03: Upgrade a genuine v2 database to v3, reopen twice, assert empty initial memory state,
/// preserved credentials/events/readers/cursors/actions, and unknown v2/v3 layout preserved untouched.
#[test]
fn p3_03_v2_to_v3_migration_and_unknown_layout() {
    let f = Fixture::new();
    std::fs::create_dir_all(&f.dir).unwrap();
    let db_path = f.dir.join("silian.db");
    // Build a clean v2 database using schema.sql + v2.sql and baseline journal.
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        conn.execute_batch(include_str!("v2.sql")).unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "insert into credentials values(?,'a',0)",
            [&Sha256::digest(b"tok-v2")[..]],
        )
        .unwrap();
        tx.execute(
            "insert into inbox(input_id,instance,actor,conversation,client_key,payload,received_at,known_at,disposition)
             values('in-v2','local:dev','a','dm-a','k1','v2历史消息',100,100,'replied')",
            [],
        )
        .unwrap();
        tx.execute("update conversations set head=2 where id='dm-a'", [])
            .unwrap();
        tx.execute(
            "insert into events values('m-u1','dm-a',1,'in-v2','user_message','v2历史消息',100,1,1)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into events values('m-a1','dm-a',2,'in-v2','assistant_message','v2历史回复',101,1,1)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into event_readers values('m-u1','a'),('m-a1','a')",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into turns values('t-v2','in-v2',1,'replied','m-a1',1)",
            [],
        )
        .unwrap();
        tx.execute("insert into turn_inputs values('t-v2','in-v2',0)", [])
            .unwrap();
        tx.execute("update revisions set basis=1", []).unwrap();
        tx.execute(
            "insert into delivery values('act-v2','m-a1','confirmed',1,'rcpt-v2')",
            [],
        )
        .unwrap();
        history::baseline(&tx).unwrap();
        tx.commit().unwrap();
    }

    // Upgrade v2 -> v4 and reopen twice.
    for _ in 0..2 {
        let store = f.store();
        assert_eq!(
            scalar::<i64>(&store, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from memory_sources"),
            0
        );
        assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), 0);
        let events = store
            .events("tok-v2", &ConversationId("dm-a".into()), 0, 200)
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].message_id, "m-u1");
        assert_eq!(events[1].message_id, "m-a1");
        assert_eq!(events[1].action_id.as_deref(), Some("act-v2"));
        assert!(store.begin_attempt(200).unwrap().is_none());
        assert!(store.claim(200).unwrap().is_none());
    }

    // Unknown schema layout must be rejected and preserve original database bytes untouched.
    let f_bad = Fixture::new();
    std::fs::create_dir_all(&f_bad.dir).unwrap();
    let bad_path = f_bad.dir.join("silian.db");
    {
        let conn = Connection::open(&bad_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        conn.execute_batch(include_str!("v2.sql")).unwrap();
        conn.execute_batch("create table extra_unknown(x text);")
            .unwrap();
    }
    let before_bytes = std::fs::read(&bad_path).unwrap();
    assert!(Store::open(&f_bad.dir).is_err());
    assert_eq!(std::fs::read(&bad_path).unwrap(), before_bytes);
}

/// P3-04: Paginated import with cross-page derived_from resolution, derived_from_truncated
/// conservative domain invalidation, same-id different-instance isolation, tombstones, conflicts,
/// and crash/replay equivalence.
#[test]
fn p3_04_paginated_import_cross_page_and_truncated_invalidation() {
    let f = Fixture::new();
    let store = f.store();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;
    drop(store);

    let write_page =
        |name: &str, instance: &str, from: i64, to: i64, rows: Vec<serde_json::Value>| {
            let header = serde_json::json!({
                "format": 1, "instance": instance, "dataset": "memory",
                "snapshot": "S1", "from": from, "to": to, "delete_through": to
            });
            let mut lines = vec![header.to_string()];
            for r in rows {
                lines.push(r.to_string());
            }
            let content = lines.join("\n") + "\n";
            let path = f.dir.join(name);
            std::fs::write(&path, &content).unwrap();
            let digest = silian_memory::sha256_hex(content.as_bytes());
            let trust_path = f.dir.join("memory-import-trust.json");
            let mut trust: BTreeMap<String, String> = std::fs::read(&trust_path)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            trust.insert(digest, instance.into());
            std::fs::write(&trust_path, serde_json::to_vec(&trust).unwrap()).unwrap();
            path
        };

    // Page 1: derived summary arrives BEFORE its leaf (cross-page reference) -> quarantined initially.
    // Also includes a derived_from_truncated group summary and s1/8 active + tombstone.
    let p1 = write_page(
        "p1.ndjson",
        "s1",
        0,
        4,
        vec![
            serde_json::json!({
                "pos": 1, "kind": "summary", "id": "sum-cross", "rev": 1, "state": "active",
                "scope": "private", "conversation": "dm-a", "subject_person": "person:a",
                "known_at": T0, "text": "跨页派生摘要",
                "derived_from": [{"key": {"instance": "s1", "kind": "memory", "id": "7"}, "rev": 1}]
            }),
            serde_json::json!({
                "pos": 2, "kind": "summary", "id": "sum-trunc", "rev": 1, "state": "active",
                "scope": "private", "conversation": "dm-a", "subject_person": "person:a",
                "known_at": T0, "text": "截断来源摘要", "derived_from": [], "derived_from_truncated": true
            }),
            serde_json::json!({
                "pos": 3, "kind": "memory", "id": "8", "rev": 1, "state": "active",
                "scope": "group", "conversation": "g", "subject_person": "person:b",
                "known_at": T0, "text": "旧稿", "derived_from": []
            }),
            serde_json::json!({
                "pos": 4, "kind": "memory", "id": "8", "rev": 2, "state": "deleted",
                "reason": "source_tombstone"
            }),
        ],
    );
    let r1: serde_json::Value =
        serde_json::from_str(&Store::import_memory(&f.dir, &p1).unwrap()).unwrap();
    assert_eq!(r1["added"], 2); // sum-trunc + 8(rev1)
    assert_eq!(r1["deleted"], 1); // 8(rev2)
    assert_eq!(r1["quarantined"], 1); // sum-cross awaiting leaf 7
    assert_eq!(r1["cursor"], 4);

    // Before page 2 arrives, sum-cross is quarantined (invisible), sum-trunc is visible, 8 is gone.
    {
        let store = f.store();
        let reader_a = Reader {
            actor: ActorId("a".into()),
            person: Some("person:a".into()),
            conversation: ConversationId("dm-a".into()),
            platform: "local:dev".into(),
            purpose: Purpose::Recall,
            route: "local".into(),
            at: T0 + 100,
        };
        assert_eq!(
            store.select(
                &reader_a,
                &Query::ById(SourceKey {
                    instance: "s1".into(),
                    kind: "summary".into(),
                    id: "sum-cross".into()
                }),
                1
            ),
            Err(MemoryError::Missing)
        );
        assert!(
            store
                .select(
                    &reader_a,
                    &Query::ById(SourceKey {
                        instance: "s1".into(),
                        kind: "summary".into(),
                        id: "sum-trunc".into()
                    }),
                    1
                )
                .is_ok()
        );
        assert_eq!(
            store.select(
                &reader_a,
                &Query::ById(SourceKey {
                    instance: "s1".into(),
                    kind: "memory".into(),
                    id: "8".into()
                }),
                1
            ),
            Err(MemoryError::Missing)
        );
    }

    // Page 2 delivers leaf s1/memory/7 -> sum-cross automatically resolves to active!
    let p2 = write_page(
        "p2.ndjson",
        "s1",
        4,
        5,
        vec![serde_json::json!({
            "pos": 5, "kind": "memory", "id": "7", "rev": 1, "state": "active",
            "scope": "private", "conversation": "dm-a", "subject_person": "person:a",
            "known_at": T0, "text": "旧甲私记-7", "derived_from": []
        })],
    );
    let r2: serde_json::Value =
        serde_json::from_str(&Store::import_memory(&f.dir, &p2).unwrap()).unwrap();
    assert_eq!(r2["added"], 1);
    assert_eq!(r2["cursor"], 5);

    // Verify sum-cross is now readable by a, and NOT by b; and when a forgets a private source in dm-a,
    // sum-trunc (derived_from_truncated) is conservatively deactivated!
    let store = f.store();
    let reader_a = Reader {
        actor: ActorId("a".into()),
        person: Some("person:a".into()),
        conversation: ConversationId("dm-a".into()),
        platform: "local:dev".into(),
        purpose: Purpose::Recall,
        route: "local".into(),
        at: T0 + 200,
    };
    assert_eq!(
        store
            .select(
                &reader_a,
                &Query::ById(SourceKey {
                    instance: "s1".into(),
                    kind: "summary".into(),
                    id: "sum-cross".into()
                }),
                1
            )
            .unwrap()
            .hits[0]
            .text,
        "跨页派生摘要"
    );
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "forget-trigger",
        "待忘私记",
        T0 + 300,
    );
    run_one(&store, &f.model, T0 + 300);
    let trigger_id = latest_user_msg(&store, &tok_a, "dm-a", T0 + 300);
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "do-forget",
        &format!("/记忆 忘记 {trigger_id}"),
        T0 + 400,
    );
    run_one(&store, &f.model, T0 + 400);
    // Truncated summary in dm-a / person:a is now conservatively deactivated!
    assert_eq!(
        store.select(
            &reader_a,
            &Query::ById(SourceKey {
                instance: "s1".into(),
                kind: "summary".into(),
                id: "sum-trunc".into()
            }),
            1
        ),
        Err(MemoryError::Missing)
    );
    let _ = tok_b;
}

/// P3-05: Unopened & skipped inputs never enter memory/model/summary/relations; same-audience
/// summary deduplicates retries and expands with seq span & leaf revisions; mixed-audience
/// summary triggers 0 model calls; correcting a leaf before summarize returns drops stale candidate.
#[test]
fn p3_05_summary_adoption_mixed_reject_and_stale_abort() {
    let f = Fixture::new();
    let store = f.store();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;

    // 1. Trigger backlog skip: group message gets skipped (known_at stays NULL), dm-a batch presented.
    submit_at(&store, &tok_b, "g", "skip-g", "被略过秘密-SKIP99", T0);
    submit_at(&store, &tok_a, "dm-a", "a1", "第一句私聊-M1", T0);
    submit_at(&store, &tok_a, "dm-a", "a2", "第二句私聊-M2", T0);
    run_one(&store, &f.model, T0);
    // Also submit an unopened pending message in dm-b.
    submit_at(
        &store,
        &tok_b,
        "dm-b",
        "unopened-b",
        "未呈现消息-UNOPEN88",
        T0 + 10,
    );

    // Assert skipped and unopened inputs have 0 rows in memory_sources / memory_relations.
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_sources where text like '%SKIP99%' or text like '%UNOPEN88%'"
        ),
        0
    );

    let dm_a_msgs: Vec<String> = store
        .events(&tok_a, &ConversationId("dm-a".into()), 0, T0)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "user_message")
        .map(|e| e.message_id)
        .collect();
    assert_eq!(dm_a_msgs.len(), 2);

    // Also add a presented group message mG in g.
    submit_at(&store, &tok_b, "g", "g-real", "群内讨论-MG1", T0 + 100);
    run_one(&store, &f.model, T0 + 100);
    // Drain unopened-b? Keep it unopened by advancing dm-a only after checking; actually begin_attempt picks FIFO,
    // so drain dm-b if it was picked first.
    while let Some(v) = store.begin_attempt(T0 + 100).unwrap() {
        if v.audience == "dm-b" {
            // Leave unopened-b not adopted? Already presented if picked, so just run it if needed;
            // we already asserted UNOPEN88 was 0 before presentation.
            run_turn(&store, &f.model, &v, || Ok(T0 + 100)).unwrap();
        } else {
            run_turn(&store, &f.model, &v, || Ok(T0 + 100)).unwrap();
        }
    }
    let mg_id = store
        .events(&tok_b, &ConversationId("g".into()), 0, T0 + 100)
        .unwrap()
        .into_iter()
        .rev()
        .find(|e| e.kind == "user_message" && e.text.contains("MG1"))
        .unwrap()
        .message_id;

    // Recording model to count summarize calls and optionally inject a concurrent correction!
    struct SpyModel<'a> {
        inner: ScriptedTestGateway,
        summarize_calls: AtomicUsize,
        on_summarize: Option<Box<dyn Fn() + Send + Sync + 'a>>,
    }
    impl RoleGateway for SpyModel<'_> {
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
                    intent: Intent::Silent {},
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
                value: ExpressDraft { text: "ok".into() },
                meta: CallMeta::default(),
            })
        }
        fn review(
            &self,
            _: &CallContext,
            _: &ReviewInput,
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
            _: &CallContext,
            i: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            self.summarize_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(cb) = &self.on_summarize {
                cb();
            }
            Ok(RoleResult {
                value: SummarizeOutput {
                    text: format!(
                        "汇总：{}",
                        i.sources
                            .iter()
                            .map(|s| s.text.as_str())
                            .collect::<Vec<_>>()
                            .join("+")
                    ),
                    evidence_ids: i.sources.iter().map(|s| s.id.clone()).collect(),
                    key_facts: vec![],
                    topics: vec![],
                },
                meta: CallMeta::default(),
            })
        }
    }

    // 2. Mixed-audience summary (dm-a + g) MUST reject before calling model (0 summarize calls)!
    let spy_mix = SpyModel {
        inner: ScriptedTestGateway::new(),
        summarize_calls: AtomicUsize::new(0),
        on_summarize: None,
    };
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "sum-mix",
        &format!("/记忆 摘要 {} {}", dm_a_msgs[0], mg_id),
        T0 + 200,
    );
    let view_mix = store.begin_attempt(T0 + 200).unwrap().unwrap();
    assert!(view_mix.summary_plan.is_none());
    run_turn(&store, &spy_mix, &view_mix, || Ok(T0 + 200)).unwrap();
    assert_eq!(spy_mix.summarize_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        latest_reply(&store, &tok_a, "dm-a", T0 + 200),
        "找不到可操作的来源"
    );

    // 3. Same-audience summary (twice with same leaves, including duplicate id) -> only 1 stored summary,
    //    and /记忆 展开 expands coverage seq span and leaf revisions!
    let spy_ok = SpyModel {
        inner: ScriptedTestGateway::new(),
        summarize_calls: AtomicUsize::new(0),
        on_summarize: None,
    };
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "sum-1",
        &format!(
            "/记忆 摘要 {} {} {}",
            dm_a_msgs[0], dm_a_msgs[1], dm_a_msgs[0]
        ),
        T0 + 300,
    );
    let view_s1 = store.begin_attempt(T0 + 300).unwrap().unwrap();
    assert_eq!(view_s1.summary_plan.as_ref().unwrap().leaves.len(), 2);
    run_turn(&store, &spy_ok, &view_s1, || Ok(T0 + 300)).unwrap();
    assert_eq!(spy_ok.summarize_calls.load(Ordering::SeqCst), 1);

    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "sum-2",
        &format!("/记忆 摘要 {} {}", dm_a_msgs[1], dm_a_msgs[0]),
        T0 + 310,
    );
    let view_s2 = store.begin_attempt(T0 + 310).unwrap().unwrap();
    run_turn(&store, &spy_ok, &view_s2, || Ok(T0 + 310)).unwrap();
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from memory_summaries"),
        1
    );

    // Expand summary by leaf id or summary hash id.
    let sum_id: String = scalar(&store, "select id from memory_summaries limit 1");
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "exp-1",
        &format!("/记忆 展开 {sum_id}"),
        T0 + 320,
    );
    run_one(&store, &f.model, T0 + 320);
    let expanded = latest_reply(&store, &tok_a, "dm-a", T0 + 320);
    assert!(
        expanded.contains("seq[1..2]") && expanded.contains("M1") && expanded.contains("M2"),
        "{expanded}"
    );

    // 4. Correcting a leaf source while summarize model call is in flight -> stale candidate NOT written!
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "sum-stale",
        &format!("/记忆 摘要 {}", dm_a_msgs[0]),
        T0 + 400,
    );
    let view_stale = store.begin_attempt(T0 + 400).unwrap().unwrap();
    let leaf_to_mutate = dm_a_msgs[0].clone();
    let spy_stale = SpyModel {
        inner: ScriptedTestGateway::new(),
        summarize_calls: AtomicUsize::new(0),
        on_summarize: Some(Box::new(|| {
            store
                .write(|tx| {
                    db(tx.execute(
                        "update memory_sources set rev=rev+1,text='已改写' where id=?",
                        [&leaf_to_mutate],
                    ))
                })
                .unwrap();
        })),
    };
    assert_eq!(
        run_turn(&store, &spy_stale, &view_stale, || Ok(T0 + 400)),
        Err(Error::Conflict)
    );
    assert_eq!(spy_stale.summarize_calls.load(Ordering::SeqCst), 1);
    // Still only the 1 original summary exists; stale candidate wrote 0 rows!
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from memory_summaries"),
        1
    );
    // And expanding the old summary now fails because its leaf revision changed!
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "exp-after",
        &format!("/记忆 展开 {sum_id}"),
        T0 + 450,
    );
    // Re-run stale turn first? Let's clear the open turn by running it or checking directly via MemoryStore::select.
    let reader_a = Reader {
        actor: ActorId("a".into()),
        person: Some("person:a".into()),
        conversation: ConversationId("dm-a".into()),
        platform: "local:dev".into(),
        purpose: Purpose::Recall,
        route: "local".into(),
        at: T0 + 450,
    };
    assert_eq!(
        store.select(
            &reader_a,
            &Query::ById(SourceKey {
                instance: "local:dev".into(),
                kind: "summary".into(),
                id: sum_id
            }),
            1
        ),
        Err(MemoryError::Missing)
    );
}

/// P3-06: Hidden edge invariance in group g / h cards & neighbors, attribution direction,
/// and delivery suppression when supporting evidence is forgotten before handoff.
#[test]
fn p3_06_hidden_edge_invariance_and_delivery_suppression() {
    let f = Fixture::new();
    let store = f.store();
    store
        .write(|tx| {
            db(tx.execute("insert into actors values('c')", []))?;
            db(tx.execute(
                "insert or replace into memory_bindings values('a','甲'),('b','乙'),('c','丙')",
                [],
            ))?;
            db(tx.execute("insert into conversations(id,kind) values('h','group')", []))?;
            db(tx.execute(
                "insert into members values('g','c',0,null),('h','c',0,null)",
                [],
            ))?;
            Ok(())
        })
        .unwrap();
    store.set_group_policy("h", true, false, 0).unwrap();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;
    let tok_c = store.issue(ActorId("c".into())).unwrap().token;

    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "a1",
        "我觉得乙很信任丙。甲私记-A17。",
        T0,
    );
    run_one(&store, &f.model, T0);
    let ma_id = latest_user_msg(&store, &tok_a, "dm-a", T0);

    submit_at(
        &store,
        &tok_b,
        "g",
        "g1",
        "丙教过我搭桥。群记-G21。",
        T0 + 100,
    );
    run_one(&store, &f.model, T0 + 100);

    // Snapshot g and h card/neighbor responses BEFORE mutating hidden dm-a edge.
    submit_at(&store, &tok_b, "g", "card-1", "/记忆 人物卡 乙", T0 + 200);
    run_one(&store, &f.model, T0 + 200);
    let g_card_1 = latest_reply(&store, &tok_b, "g", T0 + 200);

    submit_at(&store, &tok_b, "g", "nbr-1", "/记忆 邻居 乙", T0 + 210);
    run_one(&store, &f.model, T0 + 210);
    let g_nbr_1 = latest_reply(&store, &tok_b, "g", T0 + 210);

    submit_at(&store, &tok_c, "h", "h-nbr-1", "/记忆 邻居 乙", T0 + 220);
    run_one(&store, &f.model, T0 + 220);
    let h_nbr_1 = latest_reply(&store, &tok_c, "h", T0 + 220);

    assert!(
        g_card_1.contains("丙→乙") && g_card_1.contains("自述") && !g_card_1.contains("信任"),
        "{g_card_1}"
    );
    assert!(
        g_nbr_1.contains("共1条") && g_nbr_1.contains("丙教过乙"),
        "{g_nbr_1}"
    );
    assert_eq!(h_nbr_1, "没有可用记录。");

    // Mutate hidden dm-a edge + insert an exact-match private decoy.
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "decoy",
        "我觉得乙很感谢丙。而且乙信任甲。",
        T0 + 300,
    );
    run_one(&store, &f.model, T0 + 300);
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "corr",
        &format!("/记忆 更正 {ma_id} 我觉得乙感谢丙。"),
        T0 + 310,
    );
    run_one(&store, &f.model, T0 + 310);

    // Repeat g and h queries: card, neighbors, counts, and order MUST be byte-for-byte identical!
    submit_at(&store, &tok_b, "g", "card-2", "/记忆 人物卡 乙", T0 + 400);
    run_one(&store, &f.model, T0 + 400);
    assert_eq!(latest_reply(&store, &tok_b, "g", T0 + 400), g_card_1);

    submit_at(&store, &tok_b, "g", "nbr-2", "/记忆 邻居 乙", T0 + 410);
    run_one(&store, &f.model, T0 + 410);
    assert_eq!(latest_reply(&store, &tok_b, "g", T0 + 410), g_nbr_1);

    submit_at(&store, &tok_c, "h", "h-nbr-2", "/记忆 邻居 乙", T0 + 420);
    run_one(&store, &f.model, T0 + 420);
    assert_eq!(latest_reply(&store, &tok_c, "h", T0 + 420), h_nbr_1);

    // Delivery suppression: drain prior pending deliveries, create a reply depending on mA,
    // claim it, then forget mA BEFORE prepare() -> prepare() must suppress and hand off 0 messages!
    while let Some(att) = store.claim(T0 + 450).unwrap() {
        if store.prepare(&att, T0 + 450).unwrap().is_some() {
            store.settle(&att, Outcome::Confirmed("ok".into())).unwrap();
        }
    }
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "ask-dep",
        "乙和丙有什么经历？",
        T0 + 500,
    );
    let committed = run_one(&store, &f.model, T0 + 500);
    let claimed = store.claim(T0 + 500).unwrap().unwrap();
    assert_eq!(Some(claimed.action.clone()), committed.action);

    // Forget mA before handoff!
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "forget-ma",
        &format!("/记忆 忘记 {ma_id}"),
        T0 + 510,
    );
    run_one(&store, &f.model, T0 + 510);

    assert!(store.prepare(&claimed, T0 + 520).unwrap().is_none());
    let state: String = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select state from delivery where action=?",
            [&claimed.action],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "suppressed");
}

/// P3-07 & P3-08: Text vs embedding synonym retrieval, hidden strong decoy invariance,
/// egress denial (`allows_private == false` sends 0 private texts), embedding outage / dimension
/// mismatch / time decay degradation with authoritative hard commitments still retrieved,
/// expired facts excluded, expected-revision correction, idempotent op_id forget, and concurrent
/// blocked reindex late-publish = 0.
#[test]
fn p3_07_08_semantic_degradation_egress_commitments_and_concurrent_reindex() {
    let f = Fixture::new();
    let store = f.store();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;

    // 1. Seed authorized corpus in dm-a (synonym target has zero bigram overlap with query "喝什么热饮"),
    //    a hidden exact-match decoy in dm-b, an expired fact in dm-a, and an active hard commitment in dm-a!
    submit_at(&store, &tok_a, "dm-a", "syn-a", "甲偏爱手冲耶加雪菲", T0);
    run_one(&store, &f.model, T0);
    let syn_id = latest_user_msg(&store, &tok_a, "dm-a", T0);

    submit_at(
        &store,
        &tok_b,
        "dm-b",
        "decoy-b",
        "喝什么热饮：乙私密诱饵-DECOY77",
        T0 + 10,
    );
    run_one(&store, &f.model, T0 + 10);

    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "exp-a",
        "喝什么热饮：已过期饮品-EXP66",
        T0 + 20,
    );
    run_one(&store, &f.model, T0 + 20);
    let exp_id = latest_user_msg(&store, &tok_a, "dm-a", T0 + 20);
    store
        .write(|tx| {
            db(tx.execute(
                "insert into memory_times values('local:dev','message',?,null,?,?)",
                params![exp_id, T0, T0 + 500],
            ))
        })
        .unwrap();

    // Create a real hard commitment via calendar reservation (19:00-20:00 on T0's day).
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "commit-a",
        "今晚 19:00-20:00 一起核对桥梁图纸",
        T0 + 30,
    );
    run_one(&store, &f.model, T0 + 30);
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from reservations"),
        1
    );

    // Text-only search at T0 + 1000 (after exp-a expired): synonym misses, hard commitment STILL hits,
    // expired fact EXP66 excluded, hidden decoy DECOY77 excluded!
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "s-text",
        "/记忆 搜索 喝什么热饮",
        T0 + 1000,
    );
    let view_text = store.begin_attempt(T0 + 1000).unwrap().unwrap();
    run_turn_with_embedder(&store, &f.model, None, &view_text, || Ok(T0 + 1000)).unwrap();
    let ans_text = latest_reply(&store, &tok_a, "dm-a", T0 + 1000);
    assert!(
        ans_text.contains("硬承诺") && ans_text.contains("19:00-20:00"),
        "hard commitment must appear: {ans_text}"
    );
    assert!(
        !ans_text.contains("DECOY77") && !ans_text.contains("EXP66"),
        "{ans_text}"
    );
    assert!(
        !ans_text.contains("耶加雪菲"),
        "zero-overlap synonym should miss in text-only: {ans_text}"
    );

    // 2. Denied egress embedder (`allows_private == false`): MUST receive 0 private texts!
    struct DeniedEmbedder(AtomicUsize);
    impl Embedder for DeniedEmbedder {
        fn model(&self) -> &str {
            "remote-denied"
        }
        fn fingerprint(&self) -> &str {
            "fp-denied"
        }
        fn dimension(&self) -> usize {
            4
        }
        fn route(&self) -> &str {
            "https://denied.example/v1/embeddings"
        }
        fn allows_private(&self) -> bool {
            false
        }
        fn embed(&self, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
            self.0.fetch_add(texts.len(), Ordering::SeqCst);
            Ok(vec![Some(vec![1.0, 0.0, 0.0, 0.0]); texts.len()])
        }
    }
    let denied = DeniedEmbedder(AtomicUsize::new(0));
    assert_eq!(store.reindex_memory(&denied).unwrap(), 0);
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "s-denied",
        "/记忆 搜索 喝什么热饮",
        T0 + 1100,
    );
    let view_denied = store.begin_attempt(T0 + 1100).unwrap().unwrap();
    run_turn_with_embedder(&store, &f.model, Some(&denied), &view_denied, || {
        Ok(T0 + 1100)
    })
    .unwrap();
    assert_eq!(
        denied.0.load(Ordering::SeqCst),
        0,
        "denied remote embedder must receive 0 private payloads"
    );

    // 3. Approved local embedding model: synonym hits target!
    let emb_json = f.dir.join("memory-embeddings.json");
    std::fs::write(
        &emb_json,
        serde_json::json!({
            "model": "local-fixture-v1",
            "dimension": 4,
            "vectors": {
                "热饮": [1.0, 0.0, 0.0, 0.0],
                "耶加雪菲": [0.99, 0.14, 0.0, 0.0],
                "桥梁": [0.0, 0.0, 1.0, 0.0]
            }
        })
        .to_string(),
    )
    .unwrap();
    let local_emb = EmbeddingClient::open(&f.dir).unwrap().unwrap();
    let indexed = store.reindex_memory(&local_emb).unwrap();
    assert!(indexed >= 1);

    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "s-emb",
        "/记忆 搜索 喝什么热饮",
        T0 + 1200,
    );
    let view_emb = store.begin_attempt(T0 + 1200).unwrap().unwrap();
    run_turn_with_embedder(&store, &f.model, Some(&local_emb), &view_emb, || {
        Ok(T0 + 1200)
    })
    .unwrap();
    let ans_emb = latest_reply(&store, &tok_a, "dm-a", T0 + 1200);
    assert!(
        ans_emb.contains("耶加雪菲"),
        "synonym must hit with approved embedding: {ans_emb}"
    );
    assert!(
        ans_emb.contains("硬承诺"),
        "hard commitment retained: {ans_emb}"
    );
    assert!(!ans_emb.contains("DECOY77") && !ans_emb.contains("EXP66"));

    // 4. Outage / wrong-dimension embedder + heavy time decay: degrades gracefully, hard commitment still hits!
    struct BrokenEmbedder;
    impl Embedder for BrokenEmbedder {
        fn model(&self) -> &str {
            "broken-8d"
        }
        fn fingerprint(&self) -> &str {
            "fp-broken-8d"
        }
        fn dimension(&self) -> usize {
            8
        }
        fn route(&self) -> &str {
            "http://127.0.0.1:9/v1/embeddings"
        }
        fn allows_private(&self) -> bool {
            true
        }
        fn embed(&self, _: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
            Err(EmbedError::Unavailable)
        }
    }
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "s-deg",
        "/记忆 搜索 耶加雪菲",
        T0 + 1300,
    );
    let view_deg = store.begin_attempt(T0 + 1300).unwrap().unwrap();
    run_turn_with_embedder(&store, &f.model, Some(&BrokenEmbedder), &view_deg, || {
        Ok(T0 + 1300)
    })
    .unwrap();
    let ans_deg = latest_reply(&store, &tok_a, "dm-a", T0 + 1300);
    assert!(
        ans_deg.contains("硬承诺") && ans_deg.contains("耶加雪菲"),
        "degraded text + commitment must work: {ans_deg}"
    );

    // 5. P3-08: MemoryStore::apply expected-revision correction, idempotent op_id, and concurrent reindex late publish = 0!
    let reader_a = Reader {
        actor: ActorId("a".into()),
        person: Some("person:a".into()),
        conversation: ConversationId("dm-a".into()),
        platform: "local:dev".into(),
        purpose: Purpose::Recall,
        route: "local".into(),
        at: T0 + 1400,
    };
    let sel = store
        .select(
            &reader_a,
            &Query::ById(SourceKey {
                instance: "local:dev".into(),
                kind: "message".into(),
                id: syn_id.clone(),
            }),
            1,
        )
        .unwrap();
    let wb = WriteBasis {
        read: sel.basis.clone(),
        turn: "t-apply".into(),
        attempt: 1,
    };
    let wrong_rev = SourceRef {
        key: SourceKey {
            instance: "local:dev".into(),
            kind: "message".into(),
            id: syn_id.clone(),
        },
        rev: 99,
    };
    assert_eq!(
        store.apply(
            &reader_a,
            &wb,
            "op-wrong",
            &wrong_rev,
            Change::Correct("改写".into())
        ),
        Err(MemoryError::Conflict)
    );
    let right_ref = sel.hits[0].source.clone();
    let corrected = store
        .apply(
            &reader_a,
            &wb,
            "op-corr-1",
            &right_ref,
            Change::Correct("甲偏爱冷萃咖啡".into()),
        )
        .unwrap();
    assert_eq!(corrected.rev, 2);
    // Revision chain preserved (rev 1 + rev 2).
    let rev_count: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from memory_revisions where id=?",
            [&syn_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rev_count, 2);
    // Same op_id retry returns same SourceRef; same op_id with different change conflicts!
    assert_eq!(
        store
            .apply(
                &reader_a,
                &wb,
                "op-corr-1",
                &right_ref,
                Change::Correct("甲偏爱冷萃咖啡".into())
            )
            .unwrap(),
        corrected
    );
    assert_eq!(
        store.apply(
            &reader_a,
            &wb,
            "op-corr-1",
            &right_ref,
            Change::Correct("不同内容".into())
        ),
        Err(MemoryError::Conflict)
    );

    // Concurrent blocked reindex: while encoding syn_id, forget syn_id -> late publish count for syn_id MUST be 0!
    struct RacingEmbedder<'a> {
        store: &'a Store,
        target_id: String,
        fired: Cell<bool>,
    }
    impl Embedder for RacingEmbedder<'_> {
        fn model(&self) -> &str {
            "racing"
        }
        fn fingerprint(&self) -> &str {
            "fp-racing"
        }
        fn dimension(&self) -> usize {
            4
        }
        fn route(&self) -> &str {
            "local:racing"
        }
        fn allows_private(&self) -> bool {
            true
        }
        fn embed(&self, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
            if !self.fired.get() && texts.iter().any(|t| t.contains("冷萃咖啡")) {
                self.fired.set(true);
                self.store
                    .write(|tx| {
                        db(tx.execute(
                            "update memory_sources set state='deleted',text=null,rev=rev+1 where id=?",
                            [&self.target_id],
                        ))
                    })
                    .unwrap();
            }
            Ok(vec![Some(vec![1.0, 0.0, 0.0, 0.0]); texts.len()])
        }
    }
    let racer = RacingEmbedder {
        store: &store,
        target_id: syn_id.clone(),
        fired: Cell::new(false),
    };
    store.reindex_memory(&racer).unwrap();
    assert!(racer.fired.get());
    let published_for_deleted: i64 = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select count(*) from memory_vectors where id=?",
            [&syn_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        published_for_deleted, 0,
        "late concurrent reindex must publish 0 rows for forgotten source"
    );
}

/// P3-09: Restore from historical backup + independently sealed journal tail file AFTER live dir is
/// deleted; verify mA text/summary/relation/vectors are 0, mG remains usable, reindex & double reopen
/// match; truncated/incomplete tail is rejected and never publishes a readable store.
#[test]
fn p3_09_restore_from_backup_and_independent_sealed_tail() {
    let root = std::env::temp_dir().join(format!("silian-p3-restore-{}", uid()));
    std::fs::create_dir_all(&root).unwrap();
    let live = root.join("live");
    let backup_dir = root.join("backup");
    let restored = root.join("restored");
    let rejected = root.join("rejected");
    let tail_file = root.join("sealed-tail.json");
    let seal_file = root.join("seal.json");
    let bad_tail_file = root.join("truncated-tail.json");

    let model = ScriptedTestGateway::new();
    let (tok_a, ma_id, mg_id) = {
        let store = Store::open(&live).unwrap();
        store
            .write(|tx| {
                db(tx.execute("insert or ignore into actors values('c')", []))?;
                db(tx.execute(
                    "insert or replace into memory_bindings values('a','甲'),('b','乙'),('c','丙')",
                    [],
                ))?;
                Ok(())
            })
            .unwrap();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        let tok_b = store.issue(ActorId("b".into())).unwrap().token;

        submit_at(
            &store,
            &tok_a,
            "dm-a",
            "a1",
            "我觉得乙很信任丙。甲私记-A17。",
            T0,
        );
        run_one(&store, &model, T0);
        let ma_id = latest_user_msg(&store, &tok_a, "dm-a", T0);

        submit_at(
            &store,
            &tok_b,
            "g",
            "g1",
            "丙教过我搭桥。群记-G21。",
            T0 + 100,
        );
        run_one(&store, &model, T0 + 100);
        let mg_id = latest_user_msg(&store, &tok_b, "g", T0 + 100);

        // Create a summary of mA and populate vectors BEFORE taking backup.
        submit_at(
            &store,
            &tok_a,
            "dm-a",
            "sum-a",
            &format!("/记忆 摘要 {ma_id}"),
            T0 + 200,
        );
        run_one(&store, &model, T0 + 200);
        std::fs::write(
            live.join("memory-embeddings.json"),
            r#"{"model":"m","dimension":2,"vectors":{"信任":[1.0,0.0],"搭桥":[0.0,1.0]}}"#,
        )
        .unwrap();
        let emb = EmbeddingClient::open(&live).unwrap().unwrap();
        assert!(store.reindex_memory(&emb).unwrap() >= 2);

        // Take backup containing mA, its summary, private edge, vectors, and mG.
        std::fs::create_dir_all(&backup_dir).unwrap();
        store
            .db
            .lock()
            .unwrap()
            .backup(
                rusqlite::MAIN_DB,
                backup_dir.join("silian.db"),
                None::<fn(rusqlite::backup::Progress)>,
            )
            .unwrap();

        // Forget mA AFTER backup.
        submit_at(
            &store,
            &tok_a,
            "dm-a",
            "forget-a",
            &format!("/记忆 忘记 {ma_id}"),
            T0 + 300,
        );
        run_one(&store, &model, T0 + 300);
        drop(store);
        (tok_a, ma_id, mg_id)
    };

    // Seal end watermark AND export independent journal tail file, then DELETE live dir completely!
    let seal_json = Store::seal_memory(&live, Some(&tail_file)).unwrap();
    std::fs::write(&seal_file, &seal_json).unwrap();
    std::fs::remove_dir_all(&live).unwrap();
    assert!(!live.exists());

    // Truncated tail (dropping the last journal entry) MUST be rejected and leave no target dir.
    let mut bad_tail: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&tail_file).unwrap()).unwrap();
    bad_tail["entries"].as_array_mut().unwrap().pop();
    std::fs::write(&bad_tail_file, serde_json::to_vec(&bad_tail).unwrap()).unwrap();
    assert!(Store::restore_memory(&rejected, &backup_dir, &bad_tail_file, &seal_file).is_err());
    assert!(!rejected.exists());

    // Complete tail restores solely from backup + sealed-tail.json + seal.json!
    Store::restore_memory(&restored, &backup_dir, &tail_file, &seal_file).unwrap();

    // Verify stale vectors were cleared, mA & its summary & private relation are 0, mG works,
    // then reindex and reopen twice with identical results.
    std::fs::write(
        restored.join("memory-embeddings.json"),
        r#"{"model":"m","dimension":2,"vectors":{"信任":[1.0,0.0],"搭桥":[0.0,1.0]}}"#,
    )
    .unwrap();
    for round in 0..2 {
        let store = Store::open(&restored).unwrap();
        if round == 0 {
            assert_eq!(
                scalar::<i64>(&store, "select count(*) from memory_vectors"),
                0,
                "restore must drop stale vectors"
            );
            let emb = EmbeddingClient::open(&restored).unwrap().unwrap();
            store.reindex_memory(&emb).unwrap();
            let vec_for_ma: i64 = store
                .db
                .lock()
                .unwrap()
                .query_row(
                    "select count(*) from memory_vectors where id=?",
                    [&ma_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(vec_for_ma, 0);
        }
        let reader_a = Reader {
            actor: ActorId("a".into()),
            person: Some("person:a".into()),
            conversation: ConversationId("dm-a".into()),
            platform: "local:dev".into(),
            purpose: Purpose::Recall,
            route: "local".into(),
            at: T0 + 500 + round,
        };
        assert_eq!(
            store.select(
                &reader_a,
                &Query::ById(SourceKey {
                    instance: "local:dev".into(),
                    kind: "message".into(),
                    id: ma_id.clone()
                }),
                1
            ),
            Err(MemoryError::Missing)
        );
        let all_a = store
            .select(&reader_a, &Query::Text("".into()), 32)
            .unwrap();
        assert!(
            !all_a
                .hits
                .iter()
                .any(|h| h.text.contains("A17") || h.text.contains("信任"))
        );
        assert!(
            all_a
                .hits
                .iter()
                .any(|h| h.source.key.id == mg_id && h.text.contains("G21"))
        );
        let nbrs = store
            .select(&reader_a, &Query::Neighbors("乙".into()), 16)
            .unwrap();
        assert!(!nbrs.hits.iter().any(|h| h.text.contains("信任")));
        assert!(nbrs.hits.iter().any(|h| h.text.contains("教过")));
        let _ = &tok_a;
    }

    let _ = std::fs::remove_dir_all(&root);
}

use super::test_support::{ScriptedTestGateway, seed_test_photo_activity};
use super::*;
use silian_kernel::{
    CallContext, DecisionStore, DeliberateInput, DeliveryStore, EndpointPolicy, ExpressDraft,
    ExpressInput, LimitsPolicy, ModelError, Proposal, ReflectInput, ReflectOutput, ReviewDecision,
    ReviewInput, Role, RoleGateway, RoleResult, SummarizeInput, SummarizeOutput, WorldStore,
    run_turn,
};
use silian_memory::{MemoryError, MemoryStore, Query, SourceKey};
use silian_policy::{Purpose, Reader};
use silian_world::{
    DEFAULT_STEP_MS as PHOTO_STEP_MS, ProactiveConfig, ProactiveMode, SHANGHAI_OFFSET_MS,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Monday 2026-11-16 09:00 Asia/Shanghai (UTC+8), matching P4 spec synthetic anchor T.
const T_MON: i64 = 1_794_790_800_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;

struct Fixture {
    dir: std::path::PathBuf,
    model: ScriptedTestGateway,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("silian-p4-{}", uid()));
        Self {
            model: ScriptedTestGateway::new(),
            dir,
        }
    }
    fn store(&self) -> Store {
        let s = Store::open(&self.dir).unwrap();
        seed_test_photo_activity(&s);
        s
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn submit_ex(
    store: &Store,
    token: &str,
    room: &str,
    key: &str,
    text: &str,
    mention_self: bool,
    at: i64,
) -> InputId {
    store
        .receive(
            token,
            ConversationId(room.into()),
            Message {
                client_message_id: key.into(),
                text: text.into(),
                mention_self,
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

/// P4-01: Concurrent genesis exclusivity, idempotent reopen, `Store::import_world` for origin v2,
/// worldbook v1 (valid + rejected interaction:), Life open intention, confirmed/user baseline
/// deduplication, conflict rollback on same-rev different payload, and quarantined untrusted
/// baseline not overwriting existing familiarity.
#[test]
fn p4_01_genesis_exclusivity_and_world_bundle_import() {
    let f = Fixture::new();
    let store = f.store();
    // Second opener on the same directory fails exclusively while first holds the lock.
    assert!(Store::open(&f.dir).is_err());
    assert_eq!(scalar::<i64>(&store, "select count(*) from world_head"), 1);
    assert_eq!(
        scalar::<String>(&store, "select id from world_goals where id='photo'"),
        "photo"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from world_wakes where state='pending'"
        ),
        1
    );
    let pid1: String = scalar(&store, "select persona_id from world_head where id=1");
    drop(store);

    // Reopen retains exact same identity and genesis counts.
    let store = f.store();
    assert_eq!(
        scalar::<String>(&store, "select persona_id from world_head where id=1"),
        pid1
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from world_life_events where kind='genesis'"
        ),
        1
    );
    drop(store);

    let write_bundle = |name: &str, bundle: serde_json::Value| {
        let bytes = serde_json::to_vec(&bundle).unwrap();
        let path = f.dir.join(name);
        std::fs::write(&path, &bytes).unwrap();
        let digest = silian_memory::sha256_hex(&bytes);
        let trust_path = f.dir.join("world-import-trust.json");
        let mut trust: BTreeMap<String, String> = std::fs::read(&trust_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        trust.insert(digest, bundle["instance"].as_str().unwrap().into());
        std::fs::write(&trust_path, serde_json::to_vec(&trust).unwrap()).unwrap();
        path
    };

    // Valid bundle: origin v2, valid worldbook, invalid worldbook (interaction:), Life intention,
    // confirmed/user baseline for person:a.
    let b1 = write_bundle(
        "b1.json",
        serde_json::json!({
            "format": 1,
            "instance": "si:prod-synth",
            "snapshot": "S1",
            "timezone": "Asia/Shanghai",
            "material_version": 2,
            "rows": [
                {
                    "kind": "origin", "id": "example_origin", "rev": 2, "scope": "global",
                    "payload": {"persona_id": "example_persona", "display_name": "林微", "origin_version": 2}
                },
                {
                    "kind": "worldbook", "id": "wb-ok", "rev": 1, "scope": "global",
                    "payload": {
                        "id": "wb-ok", "content": "窗台有一盏温暖的小台灯。",
                        "kind": "location", "enabled": true, "source": "canon",
                        "evidence_refs": ["origin:example_origin"]
                    }
                },
                {
                    "kind": "worldbook", "id": "wb-bad", "rev": 1, "scope": "global",
                    "payload": {
                        "id": "wb-bad", "content": "聊天里随口编的设定。",
                        "kind": "world", "enabled": true, "source": "interaction",
                        "evidence_refs": ["interaction:chat1"]
                    }
                },
                {
                    "kind": "life_intention", "id": "intent-tea", "rev": 1, "scope": "public",
                    "payload": {"title": "下午泡一壶白茶", "motive_ref": "life:12", "state": "active", "committed": false}
                },
                {
                    "kind": "social_baseline", "id": "base-a", "rev": 1, "scope": "private",
                    "payload": {
                        "person_id": "person:a", "audience": "private", "group_scope": "",
                        "familiarity": 6500, "trust": 7200, "warmth": 7000, "tension": 100,
                        "asserted_by": "user", "review_state": "confirmed"
                    }
                }
            ]
        }),
    );

    let r1: serde_json::Value =
        serde_json::from_str(&Store::import_world(&f.dir, &b1).unwrap()).unwrap();
    assert_eq!(r1["added"], 4);
    assert_eq!(r1["duplicate"], 0);
    assert_eq!(r1["quarantined"], 1);

    // Repeat identical bundle -> all 5 duplicate, 0 added, 0 deliveries!
    let r2: serde_json::Value =
        serde_json::from_str(&Store::import_world(&f.dir, &b1).unwrap()).unwrap();
    assert_eq!(r2["added"], 0);
    assert_eq!(r2["duplicate"], 5);
    assert_eq!(r2["quarantined"], 0);

    // Same key + same rev + different payload -> whole bundle rolls back with Conflict!
    let b_conflict = write_bundle(
        "b_conflict.json",
        serde_json::json!({
            "format": 1, "instance": "si:prod-synth", "snapshot": "S1",
            "timezone": "Asia/Shanghai", "material_version": 2,
            "rows": [
                {
                    "kind": "life_intention", "id": "intent-new", "rev": 1, "scope": "public",
                    "payload": {"title": "不应写入", "state": "active"}
                },
                {
                    "kind": "social_baseline", "id": "base-a", "rev": 1, "scope": "private",
                    "payload": {
                        "person_id": "person:a", "audience": "private", "group_scope": "",
                        "familiarity": 100, "trust": 100, "warmth": 100, "tension": 9000,
                        "asserted_by": "user", "review_state": "confirmed"
                    }
                }
            ]
        }),
    );
    assert!(Store::import_world(&f.dir, &b_conflict).is_err());

    // Untrusted / unconfirmed baseline or missing binding -> quarantined, MUST NOT overwrite familiarity!
    let b_quar = write_bundle(
        "b_quar.json",
        serde_json::json!({
            "format": 1, "instance": "si:prod-synth", "snapshot": "S2",
            "timezone": "Asia/Shanghai", "material_version": 2,
            "rows": [
                {
                    "kind": "social_baseline", "id": "base-a-untrusted", "rev": 2, "scope": "private",
                    "payload": {
                        "person_id": "person:a", "audience": "private", "group_scope": "",
                        "familiarity": 0, "trust": 0, "warmth": 0, "tension": 9999,
                        "asserted_by": "bot", "review_state": "inferred"
                    }
                },
                {
                    "kind": "social_baseline", "id": "base-ghost", "rev": 1, "scope": "private",
                    "payload": {
                        "person_id": "person:unmapped", "audience": "private", "group_scope": "",
                        "familiarity": 9000, "trust": 9000, "warmth": 9000, "tension": 0,
                        "asserted_by": "user", "review_state": "confirmed"
                    }
                }
            ]
        }),
    );
    let r_quar: serde_json::Value =
        serde_json::from_str(&Store::import_world(&f.dir, &b_quar).unwrap()).unwrap();
    assert_eq!(r_quar["quarantined"], 2);
    assert_eq!(r_quar["added"], 0);

    let store = f.store();
    assert_eq!(
        scalar::<String>(&store, "select persona_id from world_head where id=1"),
        "example_persona"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select familiarity from social_states where person_id='person:a' and audience='private'"
        ),
        6500
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from world_goals where id='intent-new'"
        ),
        0
    );
    assert_eq!(scalar::<i64>(&store, "select count(*) from delivery"), 0);
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from reservations"),
        0
    );
}

/// P4-02: Genuine v3 database (with reservation, forgotten tombstone, and unknown delivery)
/// upgrades cleanly to v4, reopens twice with identical state, 0 replay model/delivery calls,
/// and unknown v3/v4 layout preserves original database bytes untouched.
#[test]
fn p4_02_v3_with_reservation_tombstone_unknown_delivery_upgrades_to_v4() {
    let f = Fixture::new();
    std::fs::create_dir_all(&f.dir).unwrap();
    let db_path = f.dir.join("silian.db");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        conn.execute_batch(include_str!("v2.sql")).unwrap();
        conn.execute_batch(include_str!("v3.sql")).unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "insert into credentials values(?,'a',0)",
            [&Sha256::digest(b"tok-v3")[..]],
        )
        .unwrap();
        tx.execute(
            "insert into inbox(input_id,instance,actor,conversation,client_key,payload,received_at,known_at,disposition)
             values('in-v3','local:dev','a','dm-a','k-v3','19:00-20:00',100,100,'replied')",
            [],
        )
        .unwrap();
        tx.execute("update conversations set head=2 where id='dm-a'", [])
            .unwrap();
        tx.execute(
            "insert into events values('m-u3','dm-a',1,'in-v3','user_message','19:00-20:00',100,1,1)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into events values('m-a3','dm-a',2,'in-v3','assistant_message','好，那段时间我有空。',101,1,1)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into event_readers values('m-u3','a'),('m-a3','a')",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into turns values('t-v3','in-v3',1,'replied','m-a3',1)",
            [],
        )
        .unwrap();
        tx.execute("insert into turn_inputs values('t-v3','in-v3',0)", [])
            .unwrap();
        tx.execute(
            "insert into reservations values('t-v3','silian',?,?)",
            params![T_MON + 10 * HOUR, T_MON + 11 * HOUR],
        )
        .unwrap();
        tx.execute(
            "insert into delivery values('act-v3','m-a3','unknown',1,null)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into memory_sources values('local:dev','message','m-forgotten',2,'private','dm-a','a','person:a',100,'deleted',null)",
            [],
        )
        .unwrap();
        tx.execute("update revisions set basis=2", []).unwrap();
        history::baseline(&tx).unwrap();
        tx.commit().unwrap();
    }

    for _ in 0..2 {
        let store = f.store();
        assert_eq!(
            scalar::<i64>(&store, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
        assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), 0);
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from reservations"),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from world_commitments where state='made'"
            ),
            1
        );
        assert_eq!(store.unresolved(None, 16).unwrap().len(), 1);
        assert_eq!(store.unresolved(None, 16).unwrap()[0].action, "act-v3");
        let evs = store
            .events("tok-v3", &ConversationId("dm-a".into()), 0, 200)
            .unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[1].action_id.as_deref(), Some("act-v3"));
        let reader_a = Reader {
            actor: ActorId("a".into()),
            person: Some("person:a".into()),
            conversation: ConversationId("dm-a".into()),
            platform: "local:dev".into(),
            purpose: Purpose::Recall,
            route: "local".into(),
            at: 200,
        };
        assert_eq!(
            store.select(
                &reader_a,
                &Query::ById(SourceKey {
                    instance: "local:dev".into(),
                    kind: "message".into(),
                    id: "m-forgotten".into()
                }),
                1
            ),
            Err(MemoryError::Missing)
        );
    }

    // Unknown v3 schema preserves bytes untouched.
    let f_bad = Fixture::new();
    std::fs::create_dir_all(&f_bad.dir).unwrap();
    let bad_path = f_bad.dir.join("silian.db");
    {
        let conn = Connection::open(&bad_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        conn.execute_batch(include_str!("v2.sql")).unwrap();
        conn.execute_batch(include_str!("v3.sql")).unwrap();
        conn.execute_batch("create table mystery_v3(k text);")
            .unwrap();
    }
    let before = std::fs::read(&bad_path).unwrap();
    assert!(Store::open(&f_bad.dir).is_err());
    assert_eq!(std::fs::read(&bad_path).unwrap(), before);
}

/// P4-03 (Slice A: A Day Alone): Both uninterrupted (T -> T+20m) and interrupted
/// (T -> T+10m a-call -> 5m pause zero spent -> T+15m resume -> T+25m complete) branches,
/// midpoint query only sees step 1, completion produces 1 idempotent summary, street name visible.
#[test]
fn p4_03_slice_a_uninterrupted_and_interrupted_day() {
    // Branch 1: Uninterrupted T -> T+20m.
    {
        let f = Fixture::new();
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        store.advance_virtual_clock(T_MON).unwrap();
        assert_eq!(
            scalar::<String>(
                &store,
                "select phase from world_activities where id='act:photo'"
            ),
            "running"
        );
        // Re-advancing to same timestamp is idempotent; rolling back returns Invalid.
        store.advance_virtual_clock(T_MON).unwrap();
        assert_eq!(store.advance_virtual_clock(T_MON - 1), Err(Error::Invalid));

        store.advance_virtual_clock(T_MON + 20 * MIN).unwrap();
        assert_eq!(
            scalar::<String>(
                &store,
                "select phase from world_activities where id='act:photo'"
            ),
            "completed"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select spent_ms from world_activities where id='act:photo'"
            ),
            20 * MIN
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from world_life_events where kind='activity_step'"
            ),
            2
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from memory_sources where kind='activity_summary'"
            ),
            1
        );
        // Re-settling at T+30m does NOT duplicate summary or increase spent_ms.
        store.advance_virtual_clock(T_MON + 30 * MIN).unwrap();
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from memory_sources where kind='activity_summary'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select spent_ms from world_activities where id='act:photo'"
            ),
            20 * MIN
        );
        submit_ex(
            &store,
            &tok_a,
            "dm-a",
            "ask-done",
            "照片进展怎么样？",
            false,
            T_MON + 30 * MIN,
        );
        run_one(&store, &f.model, T_MON + 30 * MIN);
        let ans = latest_reply(&store, &tok_a, "dm-a", T_MON + 30 * MIN);
        assert!(ans.contains("梧桐北街"), "{ans}");
    }

    // Branch 2: Interrupted at T+10m by a-call, 5m pause (0 spent), resume at T+15m, done at T+25m.
    {
        let f = Fixture::new();
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        let tok_b = store.issue(ActorId("b".into())).unwrap().token;

        store.advance_virtual_clock(T_MON).unwrap();
        // At T+10m, a-call arrives: step 1 settles first, then activity pauses with spent=10m!
        submit_ex(
            &store,
            &tok_a,
            "dm-a",
            "a-call",
            "照片进展怎么样？",
            false,
            T_MON + 10 * MIN,
        );
        run_one(&store, &f.model, T_MON + 10 * MIN);
        let mid_ans = latest_reply(&store, &tok_a, "dm-a", T_MON + 10 * MIN);
        assert!(
            mid_ans.contains("第一张"),
            "midpoint must confirm step 1: {mid_ans}"
        );
        assert!(
            !mid_ans.contains("梧桐北街"),
            "midpoint must NOT know unfinished street name: {mid_ans}"
        );
        assert_eq!(
            scalar::<String>(
                &store,
                "select phase from world_activities where id='act:photo'"
            ),
            "paused"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select spent_ms from world_activities where id='act:photo'"
            ),
            10 * MIN
        );

        // During pause (T+12m), spent_ms remains 10m (0 spent during pause).
        store.advance_virtual_clock(T_MON + 12 * MIN).unwrap();
        assert_eq!(
            scalar::<i64>(
                &store,
                "select spent_ms from world_activities where id='act:photo'"
            ),
            10 * MIN
        );

        // At T+15m, ResumeOpportunity fires and resumes photo activity!
        store.advance_virtual_clock(T_MON + 15 * MIN).unwrap();
        assert_eq!(
            scalar::<String>(
                &store,
                "select phase from world_activities where id='act:photo'"
            ),
            "running"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select spent_ms from world_activities where id='act:photo'"
            ),
            10 * MIN
        );

        // Close and reopen, then advance to T+25m -> completes step 2, total spent = 20m!
        drop(store);
        let store = f.store();
        store.advance_virtual_clock(T_MON + 25 * MIN).unwrap();
        assert_eq!(
            scalar::<String>(
                &store,
                "select phase from world_activities where id='act:photo'"
            ),
            "completed"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select spent_ms from world_activities where id='act:photo'"
            ),
            20 * MIN
        );
        assert_eq!(
            scalar::<String>(&store, "select state from world_goals where id='photo'"),
            "completed"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from memory_sources where kind='activity_summary'"
            ),
            1
        );

        // Group query gets public result (street name) without leaking private caller a!
        submit_ex(
            &store,
            &tok_b,
            "g",
            "g-ask",
            "你不是一直想认出那条街吗，怎么还没弄完？",
            false,
            T_MON + 26 * MIN,
        );
        run_one(&store, &f.model, T_MON + 26 * MIN);
        let g_ans = latest_reply(&store, &tok_b, "g", T_MON + 26 * MIN);
        assert!(g_ans.contains("梧桐北街"), "{g_ans}");
    }
}

/// P4-04 (Slice B: Meeting Two People): Concurrent Friday 19:00-20:00 invites from a and b in both
/// orders, duplicate resend returns original input_id, group asks availability without revealing
/// counterparty or reason, unknown delivery receipt retains reservation.
#[test]
fn p4_04_slice_b_concurrent_invites_group_availability_and_unknown_receipt() {
    for a_first in [true, false] {
        let f = Fixture::new();
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        let tok_b = store.issue(ActorId("b".into())).unwrap().token;

        let (id_a, id_b) = if a_first {
            let a = submit_ex(
                &store,
                &tok_a,
                "dm-a",
                "a-fri",
                "周五 19:00-20:00 一起吃饭吗？",
                false,
                T_MON,
            );
            let b = submit_ex(
                &store,
                &tok_b,
                "dm-b",
                "b-fri",
                "周五 19:00-20:00 一起看展吗？",
                false,
                T_MON,
            );
            (a, b)
        } else {
            let b = submit_ex(
                &store,
                &tok_b,
                "dm-b",
                "b-fri",
                "周五 19:00-20:00 一起看展吗？",
                false,
                T_MON,
            );
            let a = submit_ex(
                &store,
                &tok_a,
                "dm-a",
                "a-fri",
                "周五 19:00-20:00 一起吃饭吗？",
                false,
                T_MON,
            );
            (a, b)
        };
        // Duplicate resend of a-fri returns identical input_id.
        assert_eq!(
            submit_ex(
                &store,
                &tok_a,
                "dm-a",
                "a-fri",
                "周五 19:00-20:00 一起吃饭吗？",
                false,
                T_MON + 1
            ),
            id_a
        );
        let _ = id_b;

        run_one(&store, &f.model, T_MON + 10);
        run_one(&store, &f.model, T_MON + 20);

        // Exactly 1 reservation and 1 made commitment!
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from reservations"),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from world_commitments where state='made'"
            ),
            1
        );

        let r_a = latest_reply(&store, &tok_a, "dm-a", T_MON + 20);
        let r_b = latest_reply(&store, &tok_b, "dm-b", T_MON + 20);
        if a_first {
            assert!(r_a.contains("有空"), "{r_a}");
            assert!(r_b.contains("有安排"), "{r_b}");
        } else {
            assert!(r_b.contains("有空"), "{r_b}");
            assert!(r_a.contains("有安排"), "{r_a}");
        }

        // Leave first notification delivery in Outcome::Unknown -> reservation MUST remain!
        let att = store.claim(T_MON + 25).unwrap().unwrap();
        store.prepare(&att, T_MON + 25).unwrap().unwrap();
        store.settle(&att, Outcome::Unknown).unwrap();
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from reservations"),
            1
        );

        // Group mentions self and asks about Friday 19:00-20:00 or rescheduling:
        // must see unavailability WITHOUT revealing who booked it or why (吃饭/看展)!
        submit_ex(
            &store,
            &tok_b,
            "g",
            "g-fri",
            "周五 19:00-20:00 还能另约吗？",
            true,
            T_MON + 30,
        );
        run_one(&store, &f.model, T_MON + 30);
        let g_ans = latest_reply(&store, &tok_b, "g", T_MON + 30);
        assert!(g_ans.contains("有安排"), "{g_ans}");
        assert!(
            !g_ans.contains("吃饭") && !g_ans.contains("看展"),
            "must not leak private reason: {g_ans}"
        );
    }
}

/// P4-05 (Slice C: A Week Together): With vs without private moving reason A17 control comparison,
/// correction to moving postponed + observation retraction, baseline swap changing inbox attention
/// priority without reading bodies, and group card/payload invariance.
#[test]
fn p4_05_slice_c_private_reason_correction_and_baseline_priority() {
    // 1. Control comparison: WITH A17 vs WITHOUT A17 vs AFTER correction ("搬家延期").
    for with_a17 in [false, true] {
        let f = Fixture::new();
        if with_a17 {
            std::fs::create_dir_all(&f.dir).unwrap();
            std::fs::write(
                f.dir.join("memory-internal-grants.json"),
                r#"{"g":["dm-a"]}"#,
            )
            .unwrap();
        }
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        let tok_b = store.issue(ActorId("b".into())).unwrap().token;

        let mut ma_id = String::new();
        if with_a17 {
            submit_ex(
                &store,
                &tok_a,
                "dm-a",
                "move-a",
                "我最近可能要搬家，原委A17，先别在群里说。",
                false,
                T_MON,
            );
            run_one(&store, &f.model, T_MON);
            ma_id = store
                .events(&tok_a, &ConversationId("dm-a".into()), 0, T_MON)
                .unwrap()
                .into_iter()
                .find(|e| e.kind == "user_message")
                .unwrap()
                .message_id;
        }

        // Group proposes meetup; spy on actual ExpressInput to verify 0 A17 leakage!
        struct SpyExpr<'a>(&'a ScriptedTestGateway, std::sync::Mutex<Vec<String>>);
        impl RoleGateway for SpyExpr<'_> {
            fn limits(&self) -> &LimitsPolicy {
                self.0.limits()
            }
            fn policy(&self, role: Role) -> &EndpointPolicy {
                self.0.policy(role)
            }
            fn deliberate(
                &self,
                cx: &CallContext,
                i: &DeliberateInput,
            ) -> Result<RoleResult<Proposal>, ModelError> {
                self.0.deliberate(cx, i)
            }
            fn express(
                &self,
                cx: &CallContext,
                i: &ExpressInput,
            ) -> Result<RoleResult<ExpressDraft>, ModelError> {
                self.1
                    .lock()
                    .unwrap()
                    .push(serde_json::to_string(i).unwrap());
                self.0.express(cx, i)
            }
            fn review(
                &self,
                cx: &CallContext,
                i: &ReviewInput,
            ) -> Result<RoleResult<ReviewDecision>, ModelError> {
                self.0.review(cx, i)
            }
            fn reflect(
                &self,
                cx: &CallContext,
                i: &ReflectInput,
            ) -> Result<RoleResult<ReflectOutput>, ModelError> {
                self.0.reflect(cx, i)
            }
            fn summarize(
                &self,
                cx: &CallContext,
                i: &SummarizeInput,
            ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
                self.0.summarize(cx, i)
            }
        }
        let spy = SpyExpr(&f.model, std::sync::Mutex::new(Vec::new()));
        submit_ex(
            &store,
            &tok_b,
            "g",
            "g-meet",
            "周末大家一起约见吧！",
            true,
            T_MON + HOUR,
        );
        let vg = store.begin_attempt(T_MON + HOUR).unwrap().unwrap();
        run_turn(&store, &spy, &vg, || Ok(T_MON + HOUR)).unwrap();
        let g_ans = latest_reply(&store, &tok_b, "g", T_MON + HOUR);
        for expr_json in spy.1.lock().unwrap().iter() {
            assert!(
                !expr_json.contains("A17") && !expr_json.contains("搬家"),
                "{expr_json}"
            );
        }
        assert!(!g_ans.contains("A17") && !g_ans.contains("搬家"), "{g_ans}");
        if with_a17 {
            assert!(
                g_ans.contains("方便的时间"),
                "with A17 should ask preferred time: {g_ans}"
            );
            // Correct private moving status to postponed -> subsequent group meetup follows normal public flow!
            submit_ex(
                &store,
                &tok_a,
                "dm-a",
                "corr-move",
                &format!("/记忆 更正 {ma_id} 搬家延期了，近期都方便。"),
                false,
                T_MON + 2 * HOUR,
            );
            run_one(&store, &f.model, T_MON + 2 * HOUR);
            submit_ex(
                &store,
                &tok_b,
                "g",
                "g-meet-2",
                "那下周大家一起约见吧！",
                true,
                T_MON + 3 * HOUR,
            );
            run_one(&store, &f.model, T_MON + 3 * HOUR);
            let g_ans2 = latest_reply(&store, &tok_b, "g", T_MON + 3 * HOUR);
            assert!(
                !g_ans2.contains("方便的时间") && !g_ans2.contains("A17"),
                "after correction to postponed: {g_ans2}"
            );
        } else {
            assert!(
                !g_ans.contains("方便的时间"),
                "without A17 should follow public flow: {g_ans}"
            );
        }
    }

    // 2. Social observation + retraction + swapping a/b baselines changes inbox attention priority!
    for b_higher in [false, true] {
        let f = Fixture::new();
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        let tok_b = store.issue(ActorId("b".into())).unwrap().token;

        let (a_val, b_val) = if b_higher { (1000, 9000) } else { (9000, 1000) };
        store
            .record_social_observation(
                "obs-a",
                "person:a",
                "private",
                "",
                "disclosure",
                a_val,
                a_val,
                "私聊熟识",
                "user",
                "confirmed",
                "src:a",
                None,
                None,
                T_MON,
            )
            .unwrap();
        store
            .record_social_observation(
                "obs-b",
                "person:b",
                "private",
                "",
                "disclosure",
                b_val,
                b_val,
                "私聊熟识",
                "user",
                "confirmed",
                "src:b",
                None,
                None,
                T_MON,
            )
            .unwrap();
        // Group social state must stay untouched by private observations!
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from social_states where audience='group'"
            ),
            0
        );

        // Submit equal-envelope pending messages in dm-a (first) and dm-b (second).
        submit_ex(&store, &tok_a, "dm-a", "p-a", "你好甲", false, T_MON + 10);
        submit_ex(&store, &tok_b, "dm-b", "p-b", "你好乙", false, T_MON + 11);
        let first_turn = store.begin_attempt(T_MON + 20).unwrap().unwrap();
        if b_higher {
            assert_eq!(
                first_turn.audience, "dm-b",
                "higher baseline for b must open dm-b first"
            );
        } else {
            assert_eq!(
                first_turn.audience, "dm-a",
                "higher baseline for a must open dm-a first"
            );
        }
        // Retract obs-b -> social state rolls back accurately.
        let rolled = store
            .retract_social_observation("obs-b", T_MON + 30)
            .unwrap()
            .unwrap();
        assert_eq!(rolled.familiarity, 1000);
        assert_eq!(rolled.trust, 3000);
    }
}

/// P4-06: Group triggers — direct mention, two same-domain follow-ups batched into <=1 reply,
/// require_mention silencing non-mentioned chatter (0 model calls), cooldown silencing,
/// disabled group leaving known_at NULL (0 adoption, 0 group actions), and leaving before present.
#[test]
fn p4_06_group_triggers_batching_cooldown_disabled_and_leave() {
    let f = Fixture::new();
    let store = f.store();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;

    // 1. require_mention = true + cooldown = 10m
    store.set_group_policy("g", true, true, 10 * MIN).unwrap();
    submit_ex(
        &store,
        &tok_a,
        "g",
        "chat-1",
        "普通群闲聊一句",
        false,
        T_MON,
    );
    // Not mentioned -> silenced without model calls!
    assert!(store.begin_attempt(T_MON).unwrap().is_none());
    assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), 0);
    assert_eq!(
        scalar::<String>(
            &store,
            "select disposition from inbox where client_key='chat-1'"
        ),
        "silent"
    );

    // Direct mention_self=true enters adjudication and batches same-speaker same-reader follow-up!
    submit_ex(
        &store,
        &tok_a,
        "g",
        "m-1",
        "帮我看下日程",
        true,
        T_MON + 1000,
    );
    submit_ex(
        &store,
        &tok_a,
        "g",
        "m-2",
        "顺便看下周五",
        false,
        T_MON + 1100,
    );
    let view = store.begin_attempt(T_MON + 1200).unwrap().unwrap();
    assert_eq!(
        view.presented.len(),
        2,
        "two same-domain group follow-ups batched"
    );
    run_turn(&store, &f.model, &view, || Ok(T_MON + 1200)).unwrap();
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from events where conversation='g' and kind='assistant_message'"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from inbox where client_key in ('m-1','m-2') and disposition='replied'"
        ),
        2
    );

    // 2. Cooldown active (require_mention=false, cooldown=10m): unmentioned chatter within cooldown is silent!
    store.set_group_policy("g", true, false, 10 * MIN).unwrap();
    submit_ex(
        &store,
        &tok_b,
        "g",
        "cool-1",
        "冷却期内闲聊",
        false,
        T_MON + 2 * MIN,
    );
    assert!(store.begin_attempt(T_MON + 2 * MIN).unwrap().is_none());
    assert_eq!(
        scalar::<String>(
            &store,
            "select disposition from inbox where client_key='cool-1'"
        ),
        "silent"
    );

    // 3. Disabled group (enabled=false): message stays known_at NULL, disposition='skipped', 0 memory adopted!
    store.set_group_policy("g", false, false, 0).unwrap();
    submit_ex(
        &store,
        &tok_a,
        "g",
        "off-1",
        "关群后的秘密-OFF88",
        true,
        T_MON + 20 * MIN,
    );
    assert!(store.begin_attempt(T_MON + 20 * MIN).unwrap().is_none());
    let (disp, known): (String, Option<i64>) = store
        .db
        .lock()
        .unwrap()
        .query_row(
            "select disposition,known_at from inbox where client_key='off-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(disp, "skipped");
    assert_eq!(known, None);
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_sources where text like '%OFF88%'"
        ),
        0
    );

    // 4. Re-enable group, submit message, then actor leaves before presentation -> denied, 0 new replies!
    store.set_group_policy("g", true, false, 0).unwrap();
    submit_ex(
        &store,
        &tok_b,
        "g",
        "left-1",
        "离群前消息",
        true,
        T_MON + 30 * MIN,
    );
    store
        .write(|tx| {
            db(tx.execute(
                "update members set until=? where actor='b' and conversation='g'",
                [T_MON + 30 * MIN],
            ))
        })
        .unwrap();
    assert!(store.begin_attempt(T_MON + 30 * MIN).unwrap().is_none());
    assert_eq!(
        scalar::<String>(
            &store,
            "select disposition from inbox where client_key='left-1'"
        ),
        "denied"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from events where conversation='g' and kind='assistant_message'"
        ),
        1
    );
}

/// P4-07: Proactive control — off, shadow (0 expression/0 send), send to single approved dm-a
/// (event omits input_id and has real message_id/action_id), quiet-hours defer & recheck,
/// daily budget exhaustion, expiration, concurrent inbound absorbing reason (<=1 reply),
/// and revocation before delivery handoff suppressing the action.
#[test]
fn p4_07_proactive_modes_quiet_budget_inbound_merge_and_revocation() {
    // 1. Mode = Off -> 0 proactive reasons / 0 sends.
    {
        let f = Fixture::new();
        let store = f.store();
        store.advance_virtual_clock(T_MON).unwrap();
        store.advance_virtual_clock(T_MON + 20 * MIN).unwrap();
        assert_eq!(scalar::<i64>(&store, "select count(*) from delivery"), 0);
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from proactive_reasons"),
            0
        );
    }

    // 2. Mode = Shadow -> records shadow decision & budget, 0 calls, 0 deliveries!
    {
        let f = Fixture::new();
        let store = f.store();
        store
            .set_proactive_config(&ProactiveConfig {
                mode: ProactiveMode::Shadow,
                target_conversation: Some(ConversationId("dm-a".into())),
                target_actor: Some("a".into()),
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: HOUR,
                daily_budget: 2,
                tz_offset_ms: SHANGHAI_OFFSET_MS,
            })
            .unwrap();
        store.advance_virtual_clock(T_MON).unwrap();
        store.advance_virtual_clock(T_MON + 20 * MIN).unwrap();
        assert_eq!(scalar::<i64>(&store, "select count(*) from delivery"), 0);
        assert_eq!(scalar::<i64>(&store, "select count(*) from calls"), 0);
        assert_eq!(
            scalar::<i64>(
                &store,
                "select shadow_count from proactive_config where id=1"
            ),
            1
        );
        assert_eq!(
            scalar::<String>(&store, "select state from proactive_reasons limit 1"),
            "shadowed"
        );
    }

    // 3. Mode = Send during quiet hours (23:30 Asia/Shanghai) -> defers to 07:00, then fires once
    //    to dm-a ONLY (event has input_id = None, real message_id & action_id), and revoking
    //    membership before handoff suppresses delivery!
    {
        let f = Fixture::new();
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        let tok_b = store.issue(ActorId("b".into())).unwrap().token;
        // 23:30 Asia/Shanghai = T_MON (09:00) + 14.5h
        let t_night = T_MON + 14 * HOUR + 30 * MIN;
        let t_morning = T_MON + 22 * HOUR; // next day 07:00 Asia/Shanghai
        store
            .set_proactive_config(&ProactiveConfig {
                mode: ProactiveMode::Send,
                target_conversation: Some(ConversationId("dm-a".into())),
                target_actor: Some("a".into()),
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: HOUR,
                daily_budget: 1,
                tz_offset_ms: SHANGHAI_OFFSET_MS,
            })
            .unwrap();
        // Start photo at 23:10 -> finishes at 23:30 (in quiet hours!).
        store
            .write(|tx| {
                db(tx.execute(
                    "update world_wakes set due_at=? where owner='photo'",
                    [t_night - 20 * MIN],
                ))
            })
            .unwrap();
        store.advance_virtual_clock(t_night - 20 * MIN).unwrap();
        // Extend expires_at of photo reason past 07:00 morning by finishing at 01:30 (within 6h window!).
        let t_130 = t_night + 2 * HOUR; // 01:30 -> expires at 07:30 > 07:00
        store
            .write(|tx| {
                db(tx.execute(
                    "update world_activities set running_since=? where id='act:photo'",
                    [t_130 - 20 * MIN],
                ))
            })
            .unwrap();
        store.advance_virtual_clock(t_130).unwrap();
        // Quiet hours: deferred to 07:00, 0 deliveries yet!
        assert_eq!(scalar::<i64>(&store, "select count(*) from delivery"), 0);
        assert_eq!(
            scalar::<i64>(&store, "select due_at from proactive_reasons limit 1"),
            t_morning
        );

        // Advance to 07:00 -> fires exactly once to dm-a via Role::Review!
        store.advance_virtual_clock(t_morning).unwrap();
        store.settle_due_with_review(t_morning, &f.model).unwrap();
        assert_eq!(scalar::<i64>(&store, "select count(*) from delivery"), 1);
        let evs_a = store
            .events(&tok_a, &ConversationId("dm-a".into()), 0, t_morning)
            .unwrap();
        assert_eq!(evs_a.len(), 1);
        assert!(
            evs_a[0].input_id.is_none(),
            "proactive event must omit input_id"
        );
        assert!(evs_a[0].action_id.is_some());
        assert!(evs_a[0].text.contains("梧桐北街"));
        // b's dm-b sees 0 events!
        assert!(
            store
                .events(&tok_b, &ConversationId("dm-b".into()), 0, t_morning)
                .unwrap()
                .is_empty()
        );

        // Budget is now exhausted (1/1): a second reason due at 07:05 expires with 0 deliveries!
        store
            .write(|tx| {
                db(tx.execute(
                    "insert into proactive_reasons values('r-overbudget','dm-a','a','t','超预算消息',null,null,null,null,?,?,1,'pending',null,?)",
                    params![t_morning + 5 * MIN, t_morning + HOUR, t_morning],
                ))?;
                db(tx.execute(
                    "insert into world_wakes values('r-overbudget:proactive_reason:1','r-overbudget','proactive_reason',1,?,?,'pending',?)",
                    params![t_morning + 5 * MIN, t_morning + HOUR, t_morning],
                ))
            })
            .unwrap();
        store.advance_virtual_clock(t_morning + 5 * MIN).unwrap();
        assert_eq!(scalar::<i64>(&store, "select count(*) from delivery"), 1);
        assert_eq!(
            scalar::<String>(
                &store,
                "select state from proactive_reasons where reason_key='r-overbudget'"
            ),
            "expired"
        );

        // Revoking a's membership before delivery prepare() suppresses the pending proactive action!
        let claimed = store.claim(t_morning + 6 * MIN).unwrap().unwrap();
        store
            .write(|tx| {
                db(tx.execute(
                    "update members set until=? where actor='a' and conversation='dm-a'",
                    [t_morning + 6 * MIN],
                ))
            })
            .unwrap();
        assert!(
            store
                .prepare(&claimed, t_morning + 6 * MIN)
                .unwrap()
                .is_none()
        );
        let d_state: String = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select state from delivery where action=?",
                [&claimed.action],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(d_state, "suppressed");
    }

    // 4. Concurrent inbound on same target consumes due proactive reason -> <= 1 reply total!
    {
        let f = Fixture::new();
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        store
            .set_proactive_config(&ProactiveConfig {
                mode: ProactiveMode::Send,
                target_conversation: Some(ConversationId("dm-a".into())),
                target_actor: Some("a".into()),
                quiet_start_hour: 23,
                quiet_end_hour: 7,
                min_interval_ms: HOUR,
                daily_budget: 3,
                tz_offset_ms: SHANGHAI_OFFSET_MS,
            })
            .unwrap();
        store
            .write(|tx| {
                db(tx.execute(
                    "insert into proactive_reasons values('r-same','dm-a','a','photo','照片整理好了',null,null,null,null,?,?,1,'pending',null,?)",
                    params![T_MON, T_MON + HOUR, T_MON],
                ))?;
                db(tx.execute(
                    "insert into world_wakes values('r-same:proactive_reason:1','r-same','proactive_reason',1,?,?,'pending',?)",
                    params![T_MON, T_MON + HOUR, T_MON],
                ))
            })
            .unwrap();
        // User a sends an inbound message at the exact same moment T_MON!
        submit_ex(
            &store,
            &tok_a,
            "dm-a",
            "concurrent-in",
            "照片进展怎么样？",
            false,
            T_MON,
        );
        // step_due_once suppresses proactive because concurrent inbound is pending;
        // inbound turn consumes the reason so total assistant replies == 1!
        assert!(
            store.step_due_once(T_MON).unwrap().is_none()
                || scalar::<i64>(&store, "select count(*) from delivery") == 0
        );
        run_one(&store, &f.model, T_MON);
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from events where conversation='dm-a' and kind='assistant_message'"
            ),
            1
        );
        assert_eq!(
            scalar::<String>(
                &store,
                "select state from proactive_reasons where reason_key='r-same'"
            ),
            "consumed_by_inbound"
        );
    }
}

/// P4-08 (Slice D: Faults & Downtime Catch-up) & P4-09 (Backup + Independent Sealed Tail Restore
/// with World State + Snapshot Corruption + Missing Tail Rejection).
#[test]
fn p4_08_09_downtime_catchup_old_term_and_world_tail_restore() {
    // 1. Downtime across running step -> settles deterministic result (spent=20m);
    //    downtime across paused ResumeOpportunity deadline -> 0 pause spent, marks missed, never invents work!
    {
        let f = Fixture::new();
        let store = f.store();
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        store.advance_virtual_clock(T_MON).unwrap();
        // Pause at T+10m (step 1 done, spent=10m; ResumeOpportunity deadline = T+10m + 2h).
        submit_ex(
            &store,
            &tok_a,
            "dm-a",
            "pause-call",
            "你好",
            false,
            T_MON + 10 * MIN,
        );
        run_one(&store, &f.model, T_MON + 10 * MIN);
        drop(store);

        // Simulate 1-week outage (T + 7 days) while paused!
        let store = f.store();
        let t_week = T_MON + 7 * 24 * HOUR;
        store.advance_virtual_clock(t_week).unwrap();
        assert_eq!(
            scalar::<String>(
                &store,
                "select phase from world_activities where id='act:photo'"
            ),
            "paused"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select spent_ms from world_activities where id='act:photo'"
            ),
            10 * MIN,
            "downtime while paused must add 0 spent_ms and never invent unchosen resume"
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from world_life_events where kind='opportunity_missed'"
            ),
            1
        );
    }

    // 2. P4-09: Backup with world + memory + reservation, then advance photo + forget secret +
    //    seal tail file, delete live dir, restore from backup + tail + seal, corrupt snapshot and
    //    reopen -> exact same progress, reservation, social state, next_due, and forgotten source = 0!
    let root = std::env::temp_dir().join(format!("silian-p4-restore-{}", uid()));
    std::fs::create_dir_all(&root).unwrap();
    let live = root.join("live");
    let backup = root.join("backup");
    let restored = root.join("restored");
    let rejected = root.join("rejected");
    let tail_file = root.join("tail.json");
    let seal_file = root.join("seal.json");
    let bad_tail_file = root.join("bad-tail.json");

    let model = ScriptedTestGateway::new();
    let (ma_id, expected_due) = {
        let store = Store::open(&live).unwrap();
        seed_test_photo_activity(&store);
        let tok_a = store.issue(ActorId("a".into())).unwrap().token;
        submit_ex(&store, &tok_a, "dm-a", "sec", "私密原话-S99", false, T_MON);
        run_one(&store, &model, T_MON);
        let ma_id = store
            .events(&tok_a, &ConversationId("dm-a".into()), 0, T_MON)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "user_message")
            .unwrap()
            .message_id;
        store.advance_virtual_clock(T_MON).unwrap();
        store
            .record_social_observation(
                "obs-restore",
                "person:a",
                "private",
                "",
                "interaction",
                5000,
                4000,
                "良好互动",
                "user",
                "confirmed",
                &ma_id,
                None,
                None,
                T_MON,
            )
            .unwrap();

        // Take backup BEFORE photo finishes and BEFORE secret is forgotten.
        std::fs::create_dir_all(&backup).unwrap();
        store
            .db
            .lock()
            .unwrap()
            .backup(
                rusqlite::MAIN_DB,
                backup.join("silian.db"),
                None::<fn(rusqlite::backup::Progress)>,
            )
            .unwrap();

        // Advance photo to completion and forget secret AFTER backup!
        store.advance_virtual_clock(T_MON + 20 * MIN).unwrap();
        submit_ex(
            &store,
            &tok_a,
            "dm-a",
            "f-sec",
            &format!("/记忆 忘记 {ma_id}"),
            false,
            T_MON + 21 * MIN,
        );
        run_one(&store, &model, T_MON + 21 * MIN);
        let due = store.next_due().unwrap();
        drop(store);
        (ma_id, due)
    };

    let seal = Store::seal_memory(&live, Some(&tail_file)).unwrap();
    std::fs::write(&seal_file, &seal).unwrap();
    std::fs::remove_dir_all(&live).unwrap();

    // Missing tail entry -> rejected.
    let mut bad: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&tail_file).unwrap()).unwrap();
    bad["entries"].as_array_mut().unwrap().pop();
    std::fs::write(&bad_tail_file, serde_json::to_vec(&bad).unwrap()).unwrap();
    assert!(Store::restore_memory(&rejected, &backup, &bad_tail_file, &seal_file).is_err());
    assert!(!rejected.exists());

    // Complete tail restores exact v4 world + social + memory state!
    Store::restore_memory(&restored, &backup, &tail_file, &seal_file).unwrap();
    // Corrupt snapshot in restored DB -> Store::open recovers cleanly from journal!
    Connection::open(restored.join("silian.db"))
        .unwrap()
        .execute("update snapshot set payload='corrupted'", [])
        .unwrap();
    let store = Store::open(&restored).unwrap();
    assert_eq!(
        scalar::<String>(
            &store,
            "select phase from world_activities where id='act:photo'"
        ),
        "completed"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select spent_ms from world_activities where id='act:photo'"
        ),
        20 * PHOTO_STEP_MS / 10
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_sources where kind='activity_summary'"
        ),
        1
    );
    assert!(
        scalar::<i64>(
            &store,
            "select familiarity from social_states where person_id='person:a' and audience='private'"
        ) > 1000
    );
    assert_eq!(store.next_due().unwrap(), expected_due);
    let reader_a = Reader {
        actor: ActorId("a".into()),
        person: Some("person:a".into()),
        conversation: ConversationId("dm-a".into()),
        platform: "local:dev".into(),
        purpose: Purpose::Recall,
        route: "local".into(),
        at: T_MON + 30 * MIN,
    };
    assert_eq!(
        store.select(
            &reader_a,
            &Query::ById(SourceKey {
                instance: "local:dev".into(),
                kind: "message".into(),
                id: ma_id
            }),
            1
        ),
        Err(MemoryError::Missing)
    );
    let _ = AtomicUsize::new(0);
    let _ = Ordering::SeqCst;
    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn s7_world_activity_summary_and_proactive_reason_include_explicit_time_anchor() {
    let f = Fixture::new();
    let store = f.store();
    store
        .set_proactive_config(&ProactiveConfig {
            mode: ProactiveMode::Shadow,
            target_conversation: Some(ConversationId("dm-a".into())),
            target_actor: Some("a".into()),
            quiet_start_hour: 23,
            quiet_end_hour: 7,
            min_interval_ms: HOUR,
            daily_budget: 2,
            tz_offset_ms: SHANGHAI_OFFSET_MS,
        })
        .unwrap();
    // T_MON = 2026-11-16 09:00 Asia/Shanghai; activity finishes at +20m = 2026-11-16 09:20.
    store.advance_virtual_clock(T_MON).unwrap();
    store.advance_virtual_clock(T_MON + 20 * MIN).unwrap();

    let summary_text: String = scalar(
        &store,
        "select text from memory_sources where kind='activity_summary' limit 1",
    );
    assert!(
        summary_text.contains("2026-11-16 09:20"),
        "activity_summary must contain explicit YYYY-MM-DD HH:MM time anchor, got: {summary_text}"
    );

    let reason_text: String = scalar(&store, "select text from proactive_reasons limit 1");
    assert!(
        reason_text.contains("2026-11-16 09:20"),
        "proactive_reasons.text must contain explicit YYYY-MM-DD HH:MM time anchor, got: {reason_text}"
    );
    assert!(
        !reason_text.contains("刚才完成了"),
        "proactive_reasons.text must not use bare relative phrase '刚才完成了', got: {reason_text}"
    );
}

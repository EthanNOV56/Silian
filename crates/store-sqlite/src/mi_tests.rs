//! Offline acceptance test suite covering MI-01 through MI-09 from
//! `docs/algo/memory-infra-algorithms.md`. Zero external model/network calls.
use super::test_support::ScriptedTestGateway;
use super::*;
use silian_kernel::{
    CallContext, CallMeta, DecisionStore, DeliberateInput, EmbedError, Embedder, EndpointPolicy,
    ExpressDraft, ExpressInput, ExtractedAtom, Intent, LimitsPolicy, MemorizeProposal, ModelError,
    Proposal, ReflectInput, ReflectOutput, RerankError, Reranker, ReviewDecision, ReviewInput,
    ReviewRejectCode, Role, RoleGateway, RoleResult, StanceHint, SummarizeInput, SummarizeOutput,
    ToolCallProposal, run_turn, run_turn_with_embedder, run_turn_with_options,
};
use silian_memory::{AtomType, DecayType, encode_vector_f32_le};
use std::collections::BTreeMap;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

const T0: i64 = 1_795_140_000_000; // 2026-11-20T10:00:00+08:00
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 86_400_000;

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("silian-mi-{tag}-{}", uid()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    store
        .db
        .lock()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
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

/// Build an authentic legacy database at schema version `target_ver` (`1`, `3`, `5`, or `8`)
/// with valid journal chain, optionally seeding an active memory row for v3+.
fn create_legacy_db(dir: &std::path::Path, target_ver: i64, seed_text: Option<&str>) {
    std::fs::create_dir_all(dir).unwrap();
    let mut conn = Connection::open(dir.join("silian.db")).unwrap();
    conn.execute_batch("pragma foreign_keys=off;").unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute_batch(include_str!("schema.sql")).unwrap();
    if target_ver >= 2 {
        tx.execute_batch(include_str!("v2.sql")).unwrap();
        history::baseline(&tx).unwrap();
    }
    if target_ver >= 3 {
        tx.execute_batch(include_str!("v3.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":3,"instance":uid()})).unwrap();
    }
    if target_ver >= 4 {
        tx.execute_batch(include_str!("v4.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":4,"instance":uid()})).unwrap();
    }
    if target_ver >= 5 {
        tx.execute_batch(include_str!("v5.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":5,"instance":uid()})).unwrap();
    }
    if target_ver >= 6 {
        tx.execute_batch(include_str!("v6.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":6,"instance":uid()})).unwrap();
    }
    if target_ver >= 7 {
        tx.execute_batch(include_str!("v7.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":7,"instance":uid()})).unwrap();
    }
    if target_ver >= 8 {
        tx.execute_batch(include_str!("v8.sql")).unwrap();
        decision::append(&tx, serde_json::json!({"migration":8,"instance":uid()})).unwrap();
    }
    if target_ver >= 3
        && let Some(txt) = seed_text
    {
        history::track(&tx).unwrap();
        tx.execute(
            "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
             values('local:dev','message','legacy-m1',1,'private','dm-a','a','person:a',?1,'active',?2)",
            params![T0, txt],
        )
        .unwrap();
        history::flush(&tx).unwrap();
    }
    tx.commit().unwrap();
}

/// MI-01: Upgrade independent v1, v3, v5, v8 databases to v9 with automatic FTS5 backfill,
/// plus cross-version `restore_memory` from a v8 backup + sealed tail containing a forgotten
/// private secret (zero FTS/vector/graph_fts residue, unforgotten row immediately searchable).
#[test]
fn mi_01_v1_v3_v5_v8_to_v9_upgrade_fts_sync_and_cross_version_restore() {
    // 1. Lossless upgrade from v1, v3, v5, v8 -> v9
    for ver in [1i64, 3, 5, 8] {
        let d = TempDir::new(&format!("up-v{ver}"));
        let seed = (ver >= 3).then_some("旧库遗留的红茶偏好记录");
        create_legacy_db(d.path(), ver, seed);
        let store = Store::open(d.path()).unwrap();
        assert_eq!(
            scalar::<i64>(&store, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
        assert!(
            !scalar::<bool>(
                &store,
                "select exists(select 1 from pragma_foreign_key_check)"
            ),
            "v{ver} -> v9 FK check failed"
        );
        if ver >= 3 {
            let fts_hits: i64 = scalar(
                &store,
                "select count(*) from memory_fts where memory_fts match '\"红茶\"'",
            );
            assert_eq!(
                fts_hits, 1,
                "v{ver} active memory must be backfilled into memory_fts"
            );
        }
        drop(store);
        // Re-open must pass full journal projection verification.
        let reopened = Store::open(d.path()).unwrap();
        assert_eq!(
            scalar::<i64>(&reopened, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // 2. Cross-version restore from a v8 backup + sealed tail with a forgotten secret
    let live = TempDir::new("live-v8");
    let backup = TempDir::new("backup-v8");
    let tail_dir = TempDir::new("tail-v8");
    let restored_parent = TempDir::new("restored-parent");
    let restored_target = restored_parent.path().join("restored-v9");

    // Seed v8 database with 2 private messages: keep-m1 & secret-m2.
    create_legacy_db(live.path(), 8, None);
    {
        let mut conn = Connection::open(live.path().join("silian.db")).unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        history::track(&tx).unwrap();
        tx.execute(
            "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
             values('local:dev','message','keep-m1',1,'private','dm-a','a','person:a',?1,'active','甲保留的蓝山咖啡笔记'),
                   ('local:dev','message','secret-m2',1,'private','dm-a','a','person:a',?2,'active','甲绝密口令Z9988')",
            params![T0, T0 + MIN],
        )
        .unwrap();
        tx.execute(
            "insert into memory_relations values('local:dev','message','secret-m2',1,'甲','持有','绝密口令Z9988','a','self_report')",
            [],
        )
        .unwrap();
        history::flush(&tx).unwrap();
        tx.commit().unwrap();
    }
    // Snapshot v8 backup BEFORE opening with v9 & forgetting secret-m2.
    std::fs::copy(
        live.path().join("silian.db"),
        backup.path().join("silian.db"),
    )
    .unwrap();

    // Open live with v9 (triggers v8->v9 migration + FTS backfill), then forget secret-m2.
    {
        let store = Store::open(live.path()).unwrap();
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from memory_fts where memory_fts match '\"绝密\"'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &store,
                "select count(*) from memory_graph_fts where memory_graph_fts match '\"绝密\"'"
            ),
            1
        );
        store
            .admin_memory_forget(
                &AdminMemoryForgetReq {
                    instance: "local:dev".into(),
                    kind: "message".into(),
                    id: "secret-m2".into(),
                },
                T0 + 2 * MIN,
            )
            .unwrap();
    }

    let tail_file = tail_dir.path().join("sealed-tail.json");
    let seal_file = tail_dir.path().join("seal.json");
    let seal_json = Store::seal_memory(live.path(), Some(&tail_file)).unwrap();
    std::fs::write(&seal_file, seal_json).unwrap();

    // Execute restore_memory into a fresh directory.
    Store::restore_memory(&restored_target, backup.path(), &tail_file, &seal_file).unwrap();
    let rstore = Store::open(&restored_target).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    // Forgotten secret has 0 hits in all authoritative and derived tables!
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from memory_sources where id='secret-m2' and (state='active' or text is not null)"
        ),
        0
    );
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from memory_fts where memory_fts match '\"绝密\"'"
        ),
        0
    );
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from memory_vectors where id='secret-m2'"
        ),
        0
    );
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from memory_graph_fts where memory_graph_fts match '\"绝密\"'"
        ),
        0
    );
    // Unforgotten row is immediately searchable via FTS5!
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from memory_fts where memory_fts match '\"蓝山\"'"
        ),
        1
    );
}

/// Deterministic mock embedder for MI-02 / MI-03 / MI-09.
struct SemanticMockEmbedder {
    fp: String,
    allows_private: bool,
}
impl Embedder for SemanticMockEmbedder {
    fn model(&self) -> &str {
        "mock-sem"
    }
    fn fingerprint(&self) -> &str {
        &self.fp
    }
    fn dimension(&self) -> usize {
        4
    }
    fn route(&self) -> &str {
        "mock://embed"
    }
    fn allows_private(&self) -> bool {
        self.allows_private
    }
    fn embed(&self, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
        Ok(texts
            .iter()
            .map(|t| {
                // Map both "耶加雪菲" and synonymous "非洲单品豆" (zero lexical overlap!) to axis 0.
                if t.contains("耶加雪菲") || t.contains("非洲单品豆") {
                    Some(vec![1.0, 0.0, 0.0, 0.0])
                } else if t.contains("新架构评审") {
                    Some(vec![0.0, 1.0, 0.0, 0.0])
                } else {
                    Some(vec![0.0, 0.0, 1.0, 0.0])
                }
            })
            .collect())
    }
}

/// Capturing gateway that records exact RecallInput candidates offered to `Role::Recall`.
struct RecallCaptureGateway {
    inner: ScriptedTestGateway,
    captured: Mutex<Vec<DeliberateInput>>,
}
impl RecallCaptureGateway {
    fn new() -> Self {
        Self {
            inner: ScriptedTestGateway::new(),
            captured: Mutex::new(Vec::new()),
        }
    }
    fn take_last_recall_texts(&self) -> Vec<String> {
        self.captured
            .lock()
            .unwrap()
            .pop()
            .map(|d| d.facts.iter().map(|c| c.text.clone()).collect())
            .unwrap_or_default()
    }
    fn clear_captured(&self) {
        self.captured.lock().unwrap().clear();
    }
}
impl RoleGateway for RecallCaptureGateway {
    fn limits(&self) -> &LimitsPolicy {
        self.inner.limits()
    }
    fn policy(&self, role: Role) -> &EndpointPolicy {
        self.inner.policy(role)
    }
    fn deliberate(
        &self,
        _cx: &CallContext,
        input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        self.captured.lock().unwrap().push(input.clone());
        Ok(RoleResult {
            value: Proposal::Decide {
                intent: Intent::Answer {},
                fact_ids: input.facts.iter().take(3).map(|f| f.id.clone()).collect(),
                target_speaker_id: None,
                stance_hint: StanceHint::Normal,
                chat_hold: Default::default(),
            },
            meta: CallMeta::default(),
        })
    }
    fn express(
        &self,
        _cx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        Ok(RoleResult {
            value: ExpressDraft {
                text: input.facts.join("；").if_empty_then("收到"),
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
                reject_code: ReviewRejectCode::None,
                reason: None,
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
    fn summarize(
        &self,
        cx: &CallContext,
        input: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        self.inner.summarize(cx, input)
    }
}

trait StrExt {
    fn if_empty_then(self, fallback: &str) -> String;
}
impl StrExt for String {
    fn if_empty_then(self, fallback: &str) -> String {
        if self.trim().is_empty() {
            fallback.to_owned()
        } else {
            self
        }
    }
}

/// MI-02: Break 256-row hard cap via FTS5 & packed f32 `vec_blob` vector pool, plus strict
/// zero cross-domain leakage and denied-domain score/order invariance.
#[test]
fn mi_02_exceed_256_cap_binary_vectors_and_zero_cross_domain_leak() {
    let dir = TempDir::new("mi02");
    let store = Store::open(dir.path()).unwrap();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;

    // Seed 400 private messages for person:a (row #1 is target fact, #2..#400 are noise)
    // plus B's private secret carrying the same keyword.
    store
        .write(|tx| {
            let target = "甲喜欢手冲埃塞俄比亚耶加雪菲";
            db(tx.execute(
                "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values('local:dev','message','a-msg-000',1,'private','dm-a','a','person:a',?1,'active',?2)",
                params![T0, target],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 values('a-msg-000','dm-a',1,null,'user_message',?1,?2,0)",
                params![target, T0],
            ))?;
            db(tx.execute(
                "insert into event_readers values('a-msg-000','a')",
                [],
            ))?;
            for i in 1..400i64 {
                let mid = format!("a-msg-{i:03}");
                let txt = format!("日常流水杂项记录编号{i}");
                let ts = T0 + i * 1_000;
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','message',?1,1,'private','dm-a','a','person:a',?2,'active',?3)",
                    params![mid, ts, txt],
                ))?;
                db(tx.execute(
                    "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                     values(?1,'dm-a',?2,null,'user_message',?3,?4,0)",
                    params![mid, i + 1, txt, ts],
                ))?;
                db(tx.execute("insert into event_readers values(?1,'a')", [&mid]))?;
            }
            db(tx.execute("update conversations set head=400 where id='dm-a'", []))?;
            // B's private secret with same keywords!
            let b_sec = "乙私域绝密：乙也在喝耶加雪菲非洲单品豆SECRET_B77";
            db(tx.execute(
                "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values('local:dev','message','b-sec-1',1,'private','dm-b','b','person:b',?1,'active',?2)",
                params![T0 + 500, b_sec],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 values('b-sec-1','dm-b',1,null,'user_message',?1,?2,0)",
                params![b_sec, T0 + 500],
            ))?;
            db(tx.execute("insert into event_readers values('b-sec-1','b')", []))?;
            db(tx.execute("update conversations set head=1 where id='dm-b'", []))?;
            Ok(())
        })
        .unwrap();

    // Rebuild FTS5 + binary vectors via resumable batched reindex.
    let (fts_rows, _) = store.rebuild_fts_all(T0 + 500_000).unwrap();
    assert_eq!(fts_rows, 401);
    let embedder = SemanticMockEmbedder {
        fp: "mock:sem:4".into(),
        allows_private: true,
    };
    let indexed = store
        .reindex_memory_resumable(&embedder, 32, false, T0 + 500_000)
        .unwrap();
    assert_eq!(indexed, 401);
    // Verify packed f32 `vec_blob` is populated and JSON `vector` column is compact empty string.
    let blob_count: i64 = scalar(
        &store,
        "select count(*) from memory_vectors where vec_blob is not null and length(vec_blob)=16 and vector=''",
    );
    assert_eq!(blob_count, 401);

    let gw = RecallCaptureGateway::new();
    // 1. Keyword path (FTS5): row #1 out of 400 recalled into Top-K!
    let t_q1 = T0 + 2 * HOUR;
    submit_at(&store, &tok_a, "dm-a", "q-kw", "耶加雪菲", t_q1);
    let v1 = store.begin_attempt(t_q1).unwrap().unwrap();
    gw.clear_captured();
    run_turn_with_embedder(&store, &gw, Some(&embedder), &v1, || Ok(t_q1)).unwrap();
    let cand1 = gw.take_last_recall_texts();
    assert!(
        cand1
            .iter()
            .any(|t| t.contains("甲喜欢手冲埃塞俄比亚耶加雪菲")),
        "FTS5 path must recall row #1 past 256 cap: {cand1:?}"
    );
    assert!(
        cand1.iter().all(|t| !t.contains("SECRET_B77")),
        "zero cross-domain leakage into A"
    );

    // 2. Pure vector path (zero lexical overlap with row #1): binary vector pool surfaces row #1!
    let t_q2 = T0 + 3 * HOUR;
    submit_at(&store, &tok_a, "dm-a", "q-vec", "爱喝哪种非洲单品豆", t_q2);
    let v2 = store.begin_attempt(t_q2).unwrap().unwrap();
    gw.clear_captured();
    run_turn_with_embedder(&store, &gw, Some(&embedder), &v2, || Ok(t_q2)).unwrap();
    let cand2_before = gw.take_last_recall_texts();
    assert!(
        cand2_before
            .iter()
            .any(|t| t.contains("甲喜欢手冲埃塞俄比亚耶加雪菲")),
        "binary vector pool must recall row #1 with zero lexical overlap: {cand2_before:?}"
    );
    assert!(cand2_before.iter().all(|t| !t.contains("SECRET_B77")));

    // 3. B in dm-b and in group g sees 0 of A's private secret (and group g sees 0 private facts at all)!
    let t_b = T0 + 4 * HOUR;
    submit_at(&store, &tok_b, "dm-b", "q-b", "耶加雪菲", t_b);
    let vb = store.begin_attempt(t_b).unwrap().unwrap();
    gw.clear_captured();
    run_turn_with_embedder(&store, &gw, Some(&embedder), &vb, || Ok(t_b)).unwrap();
    let cand_b = gw.take_last_recall_texts();
    assert!(
        cand_b.iter().all(|t| !t.contains("甲喜欢手冲")),
        "B must not see A's private fact"
    );
    assert!(
        cand_b.iter().any(|t| t.contains("SECRET_B77")),
        "B should still see own private fact"
    );

    let t_g = T0 + 5 * HOUR;
    submit_at(&store, &tok_b, "g", "q-g", "耶加雪菲", t_g);
    let vg = store.begin_attempt(t_g).unwrap().unwrap();
    assert!(
        vg.candidate_facts
            .iter()
            .all(|f| !f.text.contains("甲喜欢手冲") && !f.text.contains("SECRET_B77")),
        "group g TurnView must contain 0 private facts"
    );
    gw.clear_captured();
    run_turn_with_embedder(&store, &gw, Some(&embedder), &vg, || Ok(t_g)).unwrap();
    let cand_g = gw.take_last_recall_texts();
    assert!(
        cand_g
            .iter()
            .all(|t| !t.contains("甲喜欢手冲") && !t.contains("SECRET_B77")),
        "group g must see 0 private facts: {cand_g:?}"
    );

    // 4. Denied-domain differential invariance: snapshot the store, mutate B's private domain heavily
    // (FTS5 + binary vectors) on the clone only, submit the exact same query to both stores at t_q3,
    // and verify A's ranked candidate list is bit-for-bit identical.
    let d_clone = TempDir::new("mi02-diff");
    let clone_db = d_clone.path().join("silian.db");
    store
        .db
        .lock()
        .unwrap()
        .execute("vacuum into ?1", [clone_db.to_str().unwrap()])
        .unwrap();
    let store_clone = Store::open(d_clone.path()).unwrap();
    store_clone
        .write(|tx| {
            let blob = encode_vector_f32_le(&[1.0, 0.0, 0.0, 0.0]);
            for k in 0..20i64 {
                let id = format!("b-flood-{k}");
                let txt = "耶加雪菲 非洲单品豆 手冲 埃塞俄比亚 极度高频词污染测试";
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','message',?1,1,'private','dm-b','b','person:b',?2,'active',?3)",
                    params![id, T0 + 600 + k, txt],
                ))?;
                memory_infra::sync_memory_fts_in_tx(tx, "local:dev", "message", &id, txt)?;
                db(tx.execute(
                    "insert or replace into memory_vectors(instance,kind,id,rev,model,dimension,vector,vec_blob)
                     values('local:dev','message',?1,1,'mock:sem:4',4,'',?2)",
                    params![id, blob],
                ))?;
            }
            Ok(())
        })
        .unwrap();
    let t_q3 = T0 + 6 * HOUR;
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "q-vec-2",
        "爱喝哪种非洲单品豆",
        t_q3,
    );
    let v3_clean = store.begin_attempt(t_q3).unwrap().unwrap();
    gw.clear_captured();
    run_turn_with_embedder(&store, &gw, Some(&embedder), &v3_clean, || Ok(t_q3)).unwrap();
    let cand_clean = gw.take_last_recall_texts();

    submit_at(
        &store_clone,
        &tok_a,
        "dm-a",
        "q-vec-2",
        "爱喝哪种非洲单品豆",
        t_q3,
    );
    let v3_flooded = store_clone.begin_attempt(t_q3).unwrap().unwrap();
    gw.clear_captured();
    run_turn_with_embedder(&store_clone, &gw, Some(&embedder), &v3_flooded, || Ok(t_q3)).unwrap();
    let cand_flooded = gw.take_last_recall_texts();
    assert!(
        cand_clean
            .iter()
            .any(|t| t.contains("甲喜欢手冲埃塞俄比亚耶加雪菲")),
        "clean run must still recall row #1"
    );
    assert_eq!(
        cand_clean, cand_flooded,
        "denied domain mutations must not perturb authorized candidate set or ranking order"
    );
}

struct MockReranker {
    allow_private: bool,
    fail_err: Option<RerankError>,
    calls: AtomicUsize,
}
impl Reranker for MockReranker {
    fn model(&self) -> &str {
        "mock-rerank"
    }
    fn route(&self) -> &str {
        "mock://rerank"
    }
    fn allows_private(&self) -> bool {
        self.allow_private
    }
    fn rerank(
        &self,
        _query: &str,
        documents: &[&str],
        top_n: usize,
    ) -> Result<Vec<(usize, f32)>, RerankError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(e) = self.fail_err {
            return Err(e);
        }
        // Promote documents mentioning "新架构评审" or "关键背景" to top.
        let mut out: Vec<(usize, f32)> = documents
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let s = if d.contains("新架构评审") || d.contains("关键背景") {
                    0.99
                } else {
                    0.10
                };
                (i, s)
            })
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(top_n);
        Ok(out)
    }
}

/// MI-03: Query context expansion, MMR near-duplicate suppression, Reranker `allow_private=false`
/// zero-egress privacy gate, and graceful degradation on Rerank 500/timeout.
#[test]
fn mi_03_context_expansion_mmr_and_rerank_privacy_gate_fallback() {
    let dir = TempDir::new("mi03");
    let store = Store::open(dir.path()).unwrap();
    let mut cfg = store.memory_config();
    cfg.hybrid_prefilter_k = 4;
    cfg.recency_reserve = 1;
    cfg.mmr_lambda = 0.55;
    cfg.query_context_turns = 2;
    cfg.query_context_window_ms = 600_000;
    store.set_memory_config(cfg);

    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let gw = RecallCaptureGateway::new();

    // Seed 6 near-duplicate "明天开会" rows + 1 distinct critical context row + 1 "新架构评审" row.
    let seeds = [
        "新架构评审背景：重点核对数据库分片方案与回滚路径",
        "明天开会讨论项目进度安排",
        "明天开会讨论项目进度细节",
        "明天开会讨论项目进度分工",
        "明天开会讨论项目进度材料",
        "明天开会讨论项目进度时间",
        "明天开会讨论项目进度提醒",
        "关键背景：明天开会必须同步客户验收标准与风控清单",
    ];
    for (idx, txt) in seeds.iter().enumerate() {
        let ts = T0 + (idx as i64) * 5_000;
        submit_at(&store, &tok_a, "dm-a", &format!("s{idx}"), txt, ts);
        let v = store.begin_attempt(ts).unwrap().unwrap();
        run_turn(&store, &gw, &v, || Ok(ts)).unwrap();
    }

    // 1. MMR suppresses duplicate "明天开会" and frees slot for "关键背景".
    let t_mmr = T0 + 2 * HOUR;
    submit_at(&store, &tok_a, "dm-a", "q-mmr", "明天开会", t_mmr);
    let v_mmr = store.begin_attempt(t_mmr).unwrap().unwrap();
    run_turn(&store, &gw, &v_mmr, || Ok(t_mmr)).unwrap();
    let mmr_cands = gw.take_last_recall_texts();
    assert!(
        mmr_cands.iter().any(|t| t.contains("关键背景")),
        "MMR should reserve slot for distinct critical context: {mmr_cands:?}"
    );

    // 2. Previous turn mentions "新架构评审", follow-up turn asks elliptical "那件事进度如何".
    // Query context expansion within 10m window must recall "新架构评审背景".
    let t_ctx1 = T0 + 3 * HOUR;
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "ctx-1",
        "顺便提一下新架构评审",
        t_ctx1,
    );
    let vc1 = store.begin_attempt(t_ctx1).unwrap().unwrap();
    run_turn(&store, &gw, &vc1, || Ok(t_ctx1)).unwrap();

    let t_ctx2 = t_ctx1 + 2 * MIN;
    submit_at(&store, &tok_a, "dm-a", "ctx-2", "那件事进度如何", t_ctx2);
    let vc2 = store.begin_attempt(t_ctx2).unwrap().unwrap();
    assert!(
        vc2.recall_prefilter
            .as_ref()
            .and_then(|p| p.expanded_query.as_deref())
            .is_some_and(|q| q.contains("新架构评审")),
        "expanded_query must include recent same-room user utterance"
    );

    // 3. `allow_private = false` reranker receives ZERO requests for private conversation!
    let rr_no_priv = MockReranker {
        allow_private: false,
        fail_err: None,
        calls: AtomicUsize::new(0),
    };
    run_turn_with_options(&store, &gw, None, Some(&rr_no_priv), &vc2, || Ok(t_ctx2)).unwrap();
    assert_eq!(
        rr_no_priv.calls.load(Ordering::SeqCst),
        0,
        "allow_private=false reranker must receive 0 private requests"
    );
    let ctx_cands = gw.take_last_recall_texts();
    assert!(
        ctx_cands.iter().any(|t| t.contains("新架构评审背景")),
        "context-expanded query should recall target fact: {ctx_cands:?}"
    );

    // 4. Failing / timing-out reranker (`allow_private = true`) degrades gracefully without blocking reply.
    let rr_fail = MockReranker {
        allow_private: true,
        fail_err: Some(RerankError::Timeout),
        calls: AtomicUsize::new(0),
    };
    let t_ctx3 = t_ctx2 + MIN;
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "ctx-3",
        "新架构评审进度如何",
        t_ctx3,
    );
    let vc3 = store.begin_attempt(t_ctx3).unwrap().unwrap();
    let committed =
        run_turn_with_options(&store, &gw, None, Some(&rr_fail), &vc3, || Ok(t_ctx3)).unwrap();
    assert_eq!(rr_fail.calls.load(Ordering::SeqCst), 1);
    assert!(committed.message.is_some());
    assert!(
        gw.take_last_recall_texts()
            .iter()
            .any(|t| t.contains("新架构评审背景")),
        "reranker timeout must degrade cleanly to dual-path ranking"
    );
}

/// MI-04: Typed atom TTL & decay curves (`Planned` 2d step, `Episodic` 7d exp, `Factual` 180d exp,
/// `pinned=1`), debounced access reinforcement, auto-archival of low-value old memories,
/// and Admin restore returning the memory to `memory_fts`.
#[test]
fn mi_04_atom_ttl_decay_reinforcement_and_archive_restore() {
    let dir = TempDir::new("mi04");
    let store = Store::open(dir.path()).unwrap();
    let mut cfg = store.memory_config();
    cfg.daily_decay_rate = 0.05; // accelerate for deterministic 40d archival test
    cfg.archive_importance_bp = 2000;
    cfg.archive_min_age_days = 30;
    cfg.protect_importance_bp = 8000;
    store.set_memory_config(cfg);

    let tok_a = store.issue(ActorId("a".into())).unwrap().token;

    // Seed 5 atoms: Planned(2d), Episodic-recalled(7d), Episodic-cold(7d), Factual(180d), Pinned(1).
    let rows = [
        (
            "at-plan",
            AtomType::Planned,
            5000,
            DecayType::Step,
            2,
            0,
            "后天下午提交周报",
        ),
        (
            "at-epi-hot",
            AtomType::Episodic,
            5000,
            DecayType::Exponential,
            7,
            0,
            "周二晚上去喝手冲冰美式",
        ),
        (
            "at-epi-cold",
            AtomType::Episodic,
            5000,
            DecayType::Exponential,
            7,
            0,
            "周二顺路买了一本杂志",
        ),
        (
            "at-fact",
            AtomType::Factual,
            6000,
            DecayType::Exponential,
            180,
            0,
            "甲常驻杭州西湖区",
        ),
        (
            "at-pin",
            AtomType::Episodic,
            3000,
            DecayType::Exponential,
            7,
            1,
            "核心置顶档案永不自动归档",
        ),
    ];
    store
        .write(|tx| {
            for (id, at, imp, dt, ttl, pin, txt) in rows {
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','atom',?1,1,'private','dm-a','a','person:a',?2,'active',?3)",
                    params![id, T0, txt],
                ))?;
                db(tx.execute(
                    "insert into memory_meta(
                        instance,kind,id,atom_type,importance_bp,confidence_bp,decay_type,ttl_days,
                        status,reinforcement_count,last_accessed_at,last_reinforced_at,last_decayed_at,pinned
                     ) values('local:dev','atom',?1,?2,?3,8000,?4,?5,'active',0,?6,null,?6,?7)",
                    params![id, at.as_str(), imp, dt.as_str(), ttl, T0, pin],
                ))?;
                memory_infra::sync_memory_fts_in_tx(tx, "local:dev", "atom", id, txt)?;
                memory_infra::write_vector_in_tx(
                    tx,
                    "local:dev",
                    "atom",
                    id,
                    1,
                    "mock:fp",
                    4,
                    &[1.0, 0.0, 0.0, 0.0],
                )?;
            }
            Ok(())
        })
        .unwrap();

    // 1. Advance 3 days -> Planned (2d Step) expires and is purged from FTS + vectors.
    let t_d3 = T0 + 3 * DAY;
    let st3 = store.run_memory_decay_maintenance(t_d3).unwrap();
    assert_eq!(st3.expired, 1);
    let plan_status: String = scalar(&store, "select status from memory_meta where id='at-plan'");
    assert_eq!(plan_status, "expired");
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from memory_fts where id='at-plan'"),
        0
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_vectors where id='at-plan'"
        ),
        0
    );

    // 2. Repeatedly recall `at-epi-hot` (spaced >60s debounce) -> reinforcement_count increments!
    let gw = RecallCaptureGateway::new();
    for step in 0..3i64 {
        let t_hit = t_d3 + (step + 1) * 2 * MIN;
        submit_at(
            &store,
            &tok_a,
            "dm-a",
            &format!("hit-{step}"),
            "手冲冰美式",
            t_hit,
        );
        let v = store.begin_attempt(t_hit).unwrap().unwrap();
        run_turn(&store, &gw, &v, || Ok(t_hit)).unwrap();
    }
    let hot_reinf: i64 = scalar(
        &store,
        "select reinforcement_count from memory_meta where id='at-epi-hot'",
    );
    assert!(
        hot_reinf >= 2,
        "expected debounced reinforcement >= 2, got {hot_reinf}"
    );

    // 3. Advance 40 days -> unreinforced cold episodic decays below archive threshold and archives;
    // reinforced hot episodic decays much slower; pinned stays active and untouched!
    let t_d40 = T0 + 40 * DAY;
    let st40 = store.run_memory_decay_maintenance(t_d40).unwrap();
    assert!(st40.archived >= 1);
    let cold_status: String = scalar(
        &store,
        "select status from memory_meta where id='at-epi-cold'",
    );
    let cold_imp: i64 = scalar(
        &store,
        "select importance_bp from memory_meta where id='at-epi-cold'",
    );
    let hot_imp: i64 = scalar(
        &store,
        "select importance_bp from memory_meta where id='at-epi-hot'",
    );
    let pin_status: String = scalar(&store, "select status from memory_meta where id='at-pin'");
    let pin_imp: i64 = scalar(
        &store,
        "select importance_bp from memory_meta where id='at-pin'",
    );
    assert_eq!(cold_status, "archived");
    assert!(
        hot_imp > cold_imp,
        "reinforced episodic ({hot_imp}) must decay slower than unreinforced ({cold_imp})"
    );
    assert_eq!(pin_status, "active");
    assert_eq!(
        pin_imp, 3000,
        "pinned memory must be exempt from daily decay"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_fts where id='at-epi-cold'"
        ),
        0
    );

    // 4. Restore archived memory via Admin API -> returns to `active` and `memory_fts`.
    store
        .admin_memory_restore(
            &AdminMemoryTargetReq {
                instance: "local:dev".into(),
                kind: "atom".into(),
                id: "at-epi-cold".into(),
            },
            t_d40 + MIN,
        )
        .unwrap();
    assert_eq!(
        scalar::<String>(
            &store,
            "select status from memory_meta where id='at-epi-cold'"
        ),
        "active"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_fts where id='at-epi-cold'"
        ),
        1
    );
}

/// MI-05: Day-boundary & 180-minute idle-gap windowed reflection with `key_facts` atom extraction,
/// plus atomic leaf-lineage invalidation & derived index zero-residue cleanup upon `/记忆 忘记`.
#[test]
fn mi_05_day_and_idle_window_reflection_atoms_and_leaf_cascade_forget() {
    let dir = TempDir::new("mi05");
    let store = Store::open(dir.path()).unwrap();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let gw = ScriptedTestGateway::new();

    // Day 1: 5 messages (first mentions "用户每周三夜跑").
    let mut day1_mids = Vec::new();
    for i in 0..5i64 {
        let ts = T0 + i * MIN;
        let txt = if i == 0 {
            "用户每周三夜跑五公里"
        } else {
            "第一天日常聊天内容"
        };
        submit_at(&store, &tok_a, "dm-a", &format!("d1-{i}"), txt, ts);
        let v = store.begin_attempt(ts).unwrap().unwrap();
        run_turn(&store, &gw, &v, || Ok(ts)).unwrap();
        day1_mids.push(latest_user_msg(&store, &tok_a, "dm-a", ts));
    }
    // Gap > 180 min (4 hours) + next day: 5 messages.
    let day2_base = T0 + DAY + 4 * HOUR;
    for i in 0..5i64 {
        let ts = day2_base + i * MIN;
        submit_at(
            &store,
            &tok_a,
            "dm-a",
            &format!("d2-{i}"),
            &format!("第二天新主题讨论{i}"),
            ts,
        );
        let v = store.begin_attempt(ts).unwrap().unwrap();
        run_turn(&store, &gw, &v, || Ok(ts)).unwrap();
    }

    // Window 1 must be cut cleanly at the day/idle boundary (exact 5 leaves from Day 1, zero Day 2 mix!).
    let (inst1, kind1, spk1, plan1) = store
        .find_auto_summary_candidate_windowed(5, 180 * MIN, true, true)
        .unwrap()
        .expect("expected Day 1 closed window");
    assert_eq!(plan1.leaves.len(), 5);
    assert!(plan1.texts.iter().all(|t| !t.contains("第二天")));
    let day1_atoms = vec![ExtractedAtom {
        text: "用户习惯每周三夜跑".into(),
        atom_type: AtomType::Preference,
        importance_bp: 7500,
        valid_until_ms: None,
        entities: vec!["夜跑".into()],
        disclosure_level: None,
        profile_category: None,
    }];
    assert!(
        store
            .commit_auto_summary_with_atoms(
                &inst1,
                &kind1,
                &spk1,
                &plan1,
                "第一天反思摘要：聊到每周三夜跑习惯",
                &day1_atoms,
                &["运动".into()],
                day2_base + 10 * MIN,
            )
            .unwrap()
    );

    // Window 2 picks up the 5 Day 2 messages cleanly.
    let (inst2, kind2, spk2, plan2) = store
        .find_auto_summary_candidate_windowed(5, 180 * MIN, true, true)
        .unwrap()
        .expect("expected Day 2 window");
    assert_eq!(plan2.leaves.len(), 5);
    assert!(plan2.texts.iter().all(|t| t.contains("第二天")));
    let day2_atoms = vec![ExtractedAtom {
        text: "第二天计划整理摄影素材".into(),
        atom_type: AtomType::Episodic,
        importance_bp: 6000,
        valid_until_ms: None,
        entities: vec!["摄影".into()],
        disclosure_level: None,
        profile_category: None,
    }];
    assert!(
        store
            .commit_auto_summary_with_atoms(
                &inst2,
                &kind2,
                &spk2,
                &plan2,
                "第二天反思摘要：新主题讨论",
                &day2_atoms,
                &["日常".into()],
                day2_base + 11 * MIN,
            )
            .unwrap()
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_sources where kind='summary'"
        ),
        2
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_sources where kind='atom'"
        ),
        2
    );

    // Attach vectors to Day 1 summary & atom to verify forget wipes them too.
    store
        .write(|tx| {
            let mut st = db(tx.prepare(
                "select instance,kind,id,rev from memory_sources where kind in ('summary','atom')",
            ))?;
            let rows: Vec<(String, String, String, i64)> = db(db(
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            )?
            .collect())?;
            drop(st);
            for (i, k, id, rev) in rows {
                memory_infra::write_vector_in_tx(
                    tx,
                    &i,
                    &k,
                    &id,
                    rev,
                    "mock:v",
                    4,
                    &[1.0, 0.0, 0.0, 0.0],
                )?;
            }
            Ok(())
        })
        .unwrap();

    // Execute `/记忆 忘记 <day1_leaf_0>` -> Day 1 summary & atom must exit recall and have 0 FTS/vector residue!
    let t_f = day2_base + 20 * MIN;
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "forget-d1",
        &format!("/记忆 忘记 {}", day1_mids[0]),
        t_f,
    );
    let vf = store.begin_attempt(t_f).unwrap().unwrap();
    run_turn(&store, &gw, &vf, || Ok(t_f)).unwrap();

    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_fts where memory_fts match '\"夜跑\"'"
        ),
        0,
        "forgotten Day 1 leaf + summary + atom must leave 0 FTS rows"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!(
                "select count(*) from memory_vectors where id='{}'",
                plan1.key
            )
        ),
        0
    );
    // Day 2 summary and atom remain intact and searchable!
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_fts where memory_fts match '\"摄影\"'"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!("select count(*) from memory_fts where id='{}'", plan2.key)
        ),
        1
    );
}

/// MI-06: Same-domain old low-importance semantic clustering consolidation with strict domain isolation
/// (4 private summaries merged into 1 inheriting all leaves, originals archived & removed from FTS;
/// 2 group summaries NEVER merged with private bucket).
#[test]
fn mi_06_same_domain_semantic_consolidation_zero_cross_domain_merge() {
    let dir = TempDir::new("mi06");
    let store = Store::open(dir.path()).unwrap();
    let old_ts = T0;
    let now = T0 + 12 * DAY;
    let v_same = encode_vector_f32_le(&[0.99, 0.14, 0.0, 0.0]);

    store
        .write(|tx| {
            // Seed 4 old low-importance private summaries with leaf messages + similar vectors (>0.8 cosine).
            for i in 0..4i64 {
                let leaf_id = format!("p-leaf-{i}");
                let sum_id = format!("p-sum-{i}");
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','message',?1,1,'private','dm-a','a','person:a',?2,'active',?3)",
                    params![leaf_id, old_ts + i * 1000, format!("私聊原始咖啡记录{i}")],
                ))?;
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','summary',?1,1,'private','dm-a','a','person:a',?2,'active',?3)",
                    params![sum_id, old_ts + i * 1000, format!("旧私聊咖啡摘要{i}")],
                ))?;
                db(tx.execute(
                    "insert into memory_supports values('local:dev','summary',?1,1,'local:dev','message',?2,1)",
                    params![sum_id, leaf_id],
                ))?;
                db(tx.execute(
                    "insert into memory_meta(instance,kind,id,atom_type,importance_bp,status,last_accessed_at,pinned)
                     values('local:dev','summary',?1,'summary',4000,'active',?2,0)",
                    params![sum_id, old_ts],
                ))?;
                db(tx.execute(
                    "insert into memory_vectors(instance,kind,id,rev,model,dimension,vector,vec_blob)
                     values('local:dev','summary',?1,1,'mock:m',4,'',?2)",
                    params![sum_id, v_same],
                ))?;
                memory_infra::sync_memory_fts_in_tx(
                    tx,
                    "local:dev",
                    "summary",
                    &sum_id,
                    &format!("旧私聊咖啡摘要{i}"),
                )?;
            }
            // Seed 2 old group summaries with identical vector — must NOT merge with private!
            for i in 0..2i64 {
                let g_id = format!("g-sum-{i}");
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','summary',?1,1,'group','g','a',null,?2,'active',?3)",
                    params![g_id, old_ts + i * 1000, format!("群聊咖啡摘要{i}")],
                ))?;
                db(tx.execute(
                    "insert into memory_meta(instance,kind,id,atom_type,importance_bp,status,last_accessed_at,pinned)
                     values('local:dev','summary',?1,'summary',4000,'active',?2,0)",
                    params![g_id, old_ts],
                ))?;
                db(tx.execute(
                    "insert into memory_vectors(instance,kind,id,rev,model,dimension,vector,vec_blob)
                     values('local:dev','summary',?1,1,'mock:m',4,'',?2)",
                    params![g_id, v_same],
                ))?;
            }
            Ok(())
        })
        .unwrap();

    let cand = store
        .find_consolidation_candidate(now, true)
        .unwrap()
        .expect("expected private consolidation cluster");
    assert_eq!(cand.scope, "private");
    assert_eq!(cand.room, "dm-a");
    assert_eq!(cand.member_refs.len(), 4);
    assert_eq!(cand.expanded_leaves.len(), 4);
    assert!(
        cand.member_refs
            .iter()
            .all(|r| r.key.id.starts_with("p-sum-"))
    );

    let merged_id = store
        .commit_consolidation(
            &cand,
            "整合摘要：甲长期手冲咖啡心得合集",
            &["咖啡".into()],
            now,
        )
        .unwrap()
        .expect("expected merged summary id");
    // All 4 original private summaries are archived (not deleted) and removed from FTS & vectors.
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_meta where id like 'p-sum-%' and status='archived'"
        ),
        4
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_fts where id like 'p-sum-%'"
        ),
        0
    );
    // Merged summary inherits all 4 underlying leaves and is searchable in FTS.
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!("select count(*) from memory_supports where id='{merged_id}'")
        ),
        4
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            &format!("select count(*) from memory_fts where id='{merged_id}'")
        ),
        1
    );
    // Group summaries untouched (still active, 0 cross-domain merge).
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_meta where id like 'g-sum-%' and status='active'"
        ),
        2
    );
    assert!(
        store
            .find_consolidation_candidate(now, true)
            .unwrap()
            .is_none(),
        "2-item group cluster is below consolidation_min_group=3"
    );
}

/// MI-07: Normalized 2-hop graph retrieval in group chat ("乙认识丙" + "丙住在成都" -> "乙的朋友住在哪？"),
/// invariance against hidden private edge ("丙讨厌香菜"), and zero orphan graph nodes after forgetting.
#[test]
fn mi_07_normalized_graph_two_hop_recall_and_orphan_node_cleanup() {
    let dir = TempDir::new("mi07");
    let store = Store::open(dir.path()).unwrap();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token;
    let tok_b = store.issue(ActorId("b".into())).unwrap().token;

    store
        .write(|tx| {
            // Group g: two 1-hop edges forming a 2-hop chain 乙 -> 丙 -> 成都.
            for (mid, seq, txt, s, p, o) in [
                ("g-rel-1", 1i64, "乙认识丙很多年了", "乙", "认识", "丙"),
                ("g-rel-2", 2, "丙住在成都高新区", "丙", "住在", "成都"),
            ] {
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','message',?1,1,'group','g','b','person:b',?2,'active',?3)",
                    params![mid, T0 + seq * 1000, txt],
                ))?;
                db(tx.execute(
                    "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                     values(?1,'g',?2,null,'user_message',?3,?4,0)",
                    params![mid, seq, txt, T0 + seq * 1000],
                ))?;
                db(tx.execute(
                    "insert into event_readers values(?1,'a'),(?1,'b')",
                    [mid],
                ))?;
                db(tx.execute(
                    "insert into memory_relations values('local:dev','message',?1,1,?2,?3,?4,'b','observation')",
                    params![mid, s, p, o],
                ))?;
                memory_infra::sync_memory_fts_in_tx(tx, "local:dev", "message", mid, txt)?;
                memory_infra::upsert_relation_graph_in_tx(
                    tx,
                    "local:dev",
                    "message",
                    mid,
                    1,
                    s,
                    p,
                    o,
                    T0 + seq * 1000,
                )?;
            }
            db(tx.execute("update conversations set head=2 where id='g'", []))?;

            // Private dm-a: hidden edge "丙 讨厌 香菜".
            db(tx.execute(
                "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values('local:dev','message','priv-cilantro',1,'private','dm-a','a','person:a',?1,'active','丙讨厌香菜')",
                params![T0 + 3000],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 values('priv-cilantro','dm-a',1,null,'user_message','丙讨厌香菜',?1,0)",
                params![T0 + 3000],
            ))?;
            db(tx.execute("insert into event_readers values('priv-cilantro','a')", []))?;
            db(tx.execute("update conversations set head=1 where id='dm-a'", []))?;
            db(tx.execute(
                "insert into memory_relations values('local:dev','message','priv-cilantro',1,'丙','讨厌','香菜','a','self_report')",
                [],
            ))?;
            memory_infra::sync_memory_fts_in_tx(
                tx,
                "local:dev",
                "message",
                "priv-cilantro",
                "丙讨厌香菜",
            )?;
            memory_infra::upsert_relation_graph_in_tx(
                tx,
                "local:dev",
                "message",
                "priv-cilantro",
                1,
                "丙",
                "讨厌",
                "香菜",
                T0 + 3000,
            )?;
            Ok(())
        })
        .unwrap();

    // 1. Group query "乙的朋友住在哪？": 2-hop graph path surfaces "丙住在成都" and excludes private "香菜"!
    let gw = RecallCaptureGateway::new();
    let t_q = T0 + HOUR;
    submit_at(&store, &tok_b, "g", "q-graph", "乙的朋友住在哪？", t_q);
    let vg = store.begin_attempt(t_q).unwrap().unwrap();
    let hints = &vg.recall_prefilter.as_ref().unwrap().graph_hints;
    assert!(
        hints.iter().any(|h| h.contains("丙") && h.contains("成都")),
        "2-hop graph expansion must include 丙 住在 成都: {hints:?}"
    );
    assert!(
        hints.iter().all(|h| !h.contains("香菜")),
        "hidden private edge must never enter group graph hints: {hints:?}"
    );
    run_turn(&store, &gw, &vg, || Ok(t_q)).unwrap();
    let offered = gw.take_last_recall_texts();
    assert!(
        offered.iter().any(|t| t.contains("丙住在成都")),
        "group recall must surface 2-hop target source: {offered:?}"
    );
    assert!(offered.iter().all(|t| !t.contains("香菜")));

    // 2. Forget A's private record -> orphan node "香菜" is completely wiped from graph tables!
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_graph_nodes where display_value='香菜'"
        ),
        1
    );
    let t_f = t_q + MIN;
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "f-cil",
        "/记忆 忘记 priv-cilantro",
        t_f,
    );
    let vf = store.begin_attempt(t_f).unwrap().unwrap();
    run_turn(&store, &gw, &vf, || Ok(t_f)).unwrap();

    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_graph_nodes where display_value='香菜'"
        ),
        0,
        "orphan private graph node must be purged on forget"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_graph_fts where memory_graph_fts match '\"香菜\"'"
        ),
        0
    );
    // Shared node "丙" is still referenced by active group edges so it stays!
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_graph_nodes where display_value='丙'"
        ),
        1
    );
}

/// MI-08: Bounded agentic recall (`follow_up` sub-queries within step budget & strict authorization),
/// reviewed `memorize` proposal atomically persisted with leaf lineage, over-budget & cross-domain
/// fail-closed checks, and leaf-forget cascading invalidation.
#[test]
fn mi_08_bounded_agentic_recall_memorize_and_fail_closed_guards() {
    let dir = TempDir::new("mi08");
    let store = Store::open(dir.path()).unwrap();
    let mut cfg = store.memory_config();
    cfg.agentic_recall_max_steps = 2;
    cfg.agentic_memorize_enabled = true;
    cfg.hybrid_prefilter_k = 4;
    store.set_memory_config(cfg);

    let tok_a = store.issue(ActorId("a".into())).unwrap().token;

    // Seed an older authorized note for A ("体检记录：对花生轻度敏感") + B's private secret ("乙对海鲜过敏SECRET_B99")
    // plus noise so initial prefilter won't immediately include A's older note when asking "记住我对芒果过敏".
    store
        .write(|tx| {
            let note = "去年体检记录：对花生轻度敏感";
            db(tx.execute(
                "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values('local:dev','message','a-old-allergy',1,'private','dm-a','a','person:a',?1,'active',?2)",
                params![T0, note],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 values('a-old-allergy','dm-a',1,null,'user_message',?1,?2,0)",
                params![note, T0],
            ))?;
            db(tx.execute("insert into event_readers values('a-old-allergy','a')", []))?;
            memory_infra::sync_memory_fts_in_tx(tx, "local:dev", "message", "a-old-allergy", note)?;

            for i in 1..25i64 {
                let id = format!("a-noise-{i}");
                let txt = format!("无关聊天记录{i}");
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','message',?1,1,'private','dm-a','a','person:a',?2,'active',?3)",
                    params![id, T0 + i * 1000, txt],
                ))?;
                db(tx.execute(
                    "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                     values(?1,'dm-a',?2,null,'user_message',?3,?4,0)",
                    params![id, i + 1, txt, T0 + i * 1000],
                ))?;
                db(tx.execute("insert into event_readers values(?1,'a')", [&id]))?;
                memory_infra::sync_memory_fts_in_tx(tx, "local:dev", "message", &id, &txt)?;
            }
            db(tx.execute("update conversations set head=25 where id='dm-a'", []))?;

            let b_txt = "乙对海鲜过敏SECRET_B99";
            db(tx.execute(
                "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                 values('local:dev','message','b-allergy',1,'private','dm-b','b','person:b',?1,'active',?2)",
                params![T0 + 500, b_txt],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version)
                 values('b-allergy','dm-b',1,null,'user_message',?1,?2,0)",
                params![b_txt, T0 + 500],
            ))?;
            db(tx.execute("insert into event_readers values('b-allergy','b')", []))?;
            memory_infra::sync_memory_fts_in_tx(tx, "local:dev", "message", "b-allergy", b_txt)?;
            Ok(())
        })
        .unwrap();

    struct AgenticGateway {
        inner: ScriptedTestGateway,
        recall_step: AtomicUsize,
        mode: Mutex<&'static str>,
        seen_by_recall: Mutex<Vec<Vec<String>>>,
    }
    impl RoleGateway for AgenticGateway {
        fn limits(&self) -> &LimitsPolicy {
            self.inner.limits()
        }
        fn policy(&self, role: Role) -> &EndpointPolicy {
            self.inner.policy(role)
        }
        fn deliberate(
            &self,
            _cx: &CallContext,
            input: &DeliberateInput,
        ) -> Result<RoleResult<Proposal>, ModelError> {
            let step = self.recall_step.fetch_add(1, Ordering::SeqCst);
            self.seen_by_recall
                .lock()
                .unwrap()
                .push(input.facts.iter().map(|c| c.text.clone()).collect());
            let mode = *self.mode.lock().unwrap();
            let proposal = match mode {
                "normal" => {
                    if step == 0 {
                        // Step 0 calls built-in `memory_search` tool for "体检" to dig up peanut allergy.
                        Proposal::ToolCalls {
                            calls: vec![ToolCallProposal {
                                id: Some("mem-s-1".into()),
                                name: "memory_search".into(),
                                arguments: serde_json::json!({ "query": "体检" }),
                            }],
                        }
                    } else {
                        let picked: Vec<String> = input
                            .facts
                            .iter()
                            .filter(|c| c.text.contains("花生"))
                            .map(|c| c.id.clone())
                            .collect();
                        Proposal::Decide {
                            intent: Intent::Answer {},
                            fact_ids: picked,
                            target_speaker_id: None,
                            stance_hint: StanceHint::Normal,
                            chat_hold: Default::default(),
                        }
                    }
                }
                "over_budget_and_cross" => {
                    // Keep issuing memory_search targeting B's secret until step budget removes memory_search!
                    if input
                        .available_tools
                        .iter()
                        .any(|t| t.name == "memory_search")
                    {
                        Proposal::ToolCalls {
                            calls: vec![ToolCallProposal {
                                id: Some(format!("mem-x-{step}")),
                                name: "memory_search".into(),
                                arguments: serde_json::json!({ "query": "海鲜" }),
                            }],
                        }
                    } else {
                        Proposal::Decide {
                            intent: Intent::Answer {},
                            fact_ids: vec![],
                            target_speaker_id: None,
                            stance_hint: StanceHint::Normal,
                            chat_hold: Default::default(),
                        }
                    }
                }
                _ => Proposal::Decide {
                    intent: Intent::Answer {},
                    fact_ids: input.facts.iter().map(|f| f.id.clone()).collect(),
                    target_speaker_id: None,
                    stance_hint: StanceHint::Normal,
                    chat_hold: Default::default(),
                },
            };
            Ok(RoleResult {
                value: proposal,
                meta: CallMeta::default(),
            })
        }
        fn express(
            &self,
            _cx: &CallContext,
            input: &ExpressInput,
        ) -> Result<RoleResult<ExpressDraft>, ModelError> {
            Ok(RoleResult {
                value: ExpressDraft {
                    text: format!("好的我记住了（历史记录：{}）", input.facts.join("；")),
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
                    reject_code: ReviewRejectCode::None,
                    reason: None,
                },
                meta: CallMeta::default(),
            })
        }
        fn reflect(
            &self,
            _cx: &CallContext,
            _input: &ReflectInput,
        ) -> Result<RoleResult<ReflectOutput>, ModelError> {
            let mode = *self.mode.lock().unwrap();
            let memorize = if mode == "normal" {
                vec![MemorizeProposal {
                    text: "甲对芒果过敏".into(),
                    atom_type: AtomType::Factual,
                    importance_bp: 9000,
                    valid_until_ms: None,
                    disclosure_level: None,
                    profile_category: None,
                    subject_speaker: None,
                    evidence_ids: vec!["m1".into()],
                }]
            } else {
                vec![]
            };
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
            cx: &CallContext,
            input: &SummarizeInput,
        ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
            self.inner.summarize(cx, input)
        }
    }

    // 1. Normal private turn: follow-up digs up "花生", memorize persists "甲对芒果过敏" as kind='atom'
    //    with leaf support pointing to this turn's user message!
    let gw = AgenticGateway {
        inner: ScriptedTestGateway::new(),
        recall_step: AtomicUsize::new(0),
        mode: Mutex::new("normal"),
        seen_by_recall: Mutex::new(Vec::new()),
    };
    let t1 = T0 + HOUR;
    submit_at(&store, &tok_a, "dm-a", "mem-1", "记住我对芒果过敏", t1);
    let orig_msg_id = latest_user_msg(&store, &tok_a, "dm-a", t1);
    let v1 = store.begin_attempt(t1).unwrap().unwrap();
    let c1 = run_turn(&store, &gw, &v1, || Ok(t1)).unwrap();
    assert!(c1.message.is_some());
    assert_eq!(gw.recall_step.load(Ordering::SeqCst), 2);
    let reply = store
        .read_event_body(c1.message.as_deref().unwrap())
        .unwrap();
    assert!(
        reply.contains("花生"),
        "agentic follow-up must surface peanut note: {reply}"
    );

    let atom_cnt: i64 = scalar(
        &store,
        "select count(*) from memory_sources where kind='atom' and scope='private' and person='person:a' and text='甲对芒果过敏'",
    );
    assert_eq!(atom_cnt, 1);
    let leaf_bound: i64 = scalar(
        &store,
        &format!(
            "select count(*) from memory_supports where kind='atom' and leaf_kind='message' and leaf_id='{orig_msg_id}'"
        ),
    );
    assert_eq!(
        leaf_bound, 1,
        "memorized atom must bind leaf support to originating user message"
    );

    // 2. Cross-domain & over-step follow_up: converges safely with 0 B leakage and <= 3 recall calls.
    *gw.mode.lock().unwrap() = "over_budget_and_cross";
    gw.recall_step.store(0, Ordering::SeqCst);
    gw.seen_by_recall.lock().unwrap().clear();
    let t2 = t1 + 2 * MIN;
    submit_at(&store, &tok_a, "dm-a", "mem-2", "帮我查查海鲜", t2);
    let v2 = store.begin_attempt(t2).unwrap().unwrap();
    let c2 = run_turn(&store, &gw, &v2, || Ok(t2)).unwrap();
    assert!(
        c2.message.is_some(),
        "over-budget follow-up must converge, never block reply"
    );
    assert!(
        gw.recall_step.load(Ordering::SeqCst) <= 3,
        "step budget must cap recall calls"
    );
    assert!(
        gw.seen_by_recall
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .all(|t| !t.contains("SECRET_B99")),
        "follow-up subquery must never cross into B's private domain"
    );

    // 3. Forget originating user message -> memorized atom cascades out of recall and FTS!
    *gw.mode.lock().unwrap() = "idle";
    let t3 = t2 + 2 * MIN;
    submit_at(
        &store,
        &tok_a,
        "dm-a",
        "forget-mango",
        &format!("/记忆 忘记 {orig_msg_id}"),
        t3,
    );
    let v3 = store.begin_attempt(t3).unwrap().unwrap();
    run_turn(&store, &gw, &v3, || Ok(t3)).unwrap();
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_fts where memory_fts match '\"芒果\"'"
        ),
        0,
        "forgetting originating message must purge memorized atom from FTS"
    );
}

/// MI-09: Resumable batched reindex across a simulated 429 failure on batch 2 (zero duplicate
/// encoding of completed items), followed by automatic fingerprint switch rebuild & old-vector purge.
#[test]
fn mi_09_resumable_batched_reindex_429_interrupt_and_fingerprint_switch() {
    let dir = TempDir::new("mi09");
    let store = Store::open(dir.path()).unwrap();

    // Insert 25 active memories.
    store
        .write(|tx| {
            for i in 0..25i64 {
                let id = format!("r-msg-{i:02}");
                let txt = format!("断点续建测试记录编号{i:02}");
                db(tx.execute(
                    "insert into memory_sources(instance,kind,id,rev,scope,room,speaker,person,known_at,state,text)
                     values('local:dev','message',?1,1,'group','g','a','person:a',?2,'active',?3)",
                    params![id, T0 + i * 1000, txt],
                ))?;
                memory_infra::sync_memory_fts_in_tx(tx, "local:dev", "message", &id, &txt)?;
            }
            Ok(())
        })
        .unwrap();

    struct FlakyBatchEmbedder {
        fp: String,
        fail_on_call: Mutex<Option<usize>>,
        call_count: AtomicUsize,
        encoded_texts: Mutex<BTreeMap<String, usize>>,
    }
    impl Embedder for FlakyBatchEmbedder {
        fn model(&self) -> &str {
            "flaky-v1"
        }
        fn fingerprint(&self) -> &str {
            &self.fp
        }
        fn dimension(&self) -> usize {
            4
        }
        fn route(&self) -> &str {
            "mock://flaky"
        }
        fn allows_private(&self) -> bool {
            true
        }
        fn embed(&self, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
            let n = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
            if *self.fail_on_call.lock().unwrap() == Some(n) {
                return Err(EmbedError::Unavailable); // simulate 429 rate limit
            }
            let mut map = self.encoded_texts.lock().unwrap();
            for t in texts {
                *map.entry((*t).to_owned()).or_default() += 1;
            }
            Ok(texts
                .iter()
                .map(|_| Some(vec![0.5, 0.5, 0.5, 0.5]))
                .collect())
        }
    }

    // 1. Run with batch_size=8; call #2 fails with simulated 429 after batch #1 (8 rows) committed.
    let emb_v1 = FlakyBatchEmbedder {
        fp: "fp:model-v1:4".into(),
        fail_on_call: Mutex::new(Some(2)),
        call_count: AtomicUsize::new(0),
        encoded_texts: Mutex::new(BTreeMap::new()),
    };
    let err = store.reindex_memory_resumable(&emb_v1, 8, false, T0 + 1000);
    assert_eq!(err, Err(Error::Unavailable));
    assert_eq!(
        scalar::<String>(
            &store,
            "select state from memory_index_state where index_name='vector'"
        ),
        "failed"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select processed_count from memory_index_state where index_name='vector'"
        ),
        8
    );

    // 2. Clear fault and resume: remaining 17 rows encoded with ZERO duplicate encoding of the first 8!
    *emb_v1.fail_on_call.lock().unwrap() = None;
    let resumed = store
        .reindex_memory_resumable(&emb_v1, 8, false, T0 + 2000)
        .unwrap();
    assert_eq!(resumed, 17);
    assert_eq!(
        scalar::<String>(
            &store,
            "select state from memory_index_state where index_name='vector'"
        ),
        "completed"
    );
    assert!(
        emb_v1
            .encoded_texts
            .lock()
            .unwrap()
            .values()
            .all(|&c| c == 1),
        "resumed reindex must encode every record exactly once (0 duplicates)"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_vectors where model='fp:model-v1:4'"
        ),
        25
    );

    // 3. Switch embedding fingerprint -> auto-rebuilds all 25 rows & purges old fingerprint (0 residue)!
    let emb_v2 = FlakyBatchEmbedder {
        fp: "fp:model-v2:4".into(),
        fail_on_call: Mutex::new(None),
        call_count: AtomicUsize::new(0),
        encoded_texts: Mutex::new(BTreeMap::new()),
    };
    let rebuilt = store
        .reindex_memory_resumable(&emb_v2, 8, false, T0 + 3000)
        .unwrap();
    assert_eq!(rebuilt, 25);
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_vectors where model='fp:model-v1:4'"
        ),
        0,
        "old fingerprint vectors must be completely purged"
    );
    assert_eq!(
        scalar::<i64>(
            &store,
            "select count(*) from memory_vectors where model='fp:model-v2:4'"
        ),
        25
    );
    let report = store.memory_status_report().unwrap();
    assert_eq!(report["active_sources"], 25);
    assert_eq!(report["active_vectors"], 25);
    assert_eq!(report["fts_rows"], 25);
}

#[test]
fn s5_private_prepare_auto_summary_includes_speaker_prefix() {
    let dir = TempDir::new("s5-private-summary");
    let store = Store::open(dir.path()).unwrap();
    let route = Route {
        instance: "qq".into(),
        self_id: "9000".into(),
    };
    store
        .configure_onebot_route_with_access(
            route.clone(),
            &["1001".to_owned()],
            true,
            &["1001".to_owned()],
            &[],
            false,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    let origin = Origin {
        route,
        generation: 1,
    };
    store.on_connection_ready(&origin, T0).unwrap();
    let actor = "onebot:qq:9000:user:1001";
    let gw = ScriptedTestGateway::new();
    for i in 0..4_i64 {
        let ts = T0 + (i + 1) * MIN;
        store
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer: Peer::Private("1001".into()),
                    sender: "1001".into(),
                    sender_nick: Some("阿明".into()),
                    sender_card: None,
                    sender_role: None,
                    message_id: format!("priv-sum-{i}"),
                    segments: vec![Segment::Text(format!("我今天第{}次练琴", i + 1))],
                    occurred_ms: ts,
                },
                ts,
            )
            .unwrap();
        let v = store.begin_attempt(ts + 5_000).unwrap().unwrap();
        let _ = run_turn(&store, &gw, &v, || Ok(ts + 5_100)).unwrap();
    }
    let prepared = store
        .find_auto_summary_candidate_windowed(4, 0, false, true)
        .unwrap()
        .expect("private summary window must be eligible");
    assert_eq!(prepared.1, "private");
    assert_eq!(prepared.2, actor);
    assert_eq!(prepared.3.texts.len(), 4);
    for (i, line) in prepared.3.texts.iter().enumerate() {
        assert!(
            line.starts_with("阿明(u:1001): "),
            "private summary leaf {i} must include speaker prefix, got: {line}"
        );
        assert!(line.contains(&format!("我今天第{}次练琴", i + 1)));
    }
}

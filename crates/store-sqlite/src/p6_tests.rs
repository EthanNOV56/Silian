use super::test_support::ScriptedTestGateway;
use super::*;
use serde_json::{Value, json};
use silian_kernel::{
    DecisionStore, DeliveryStore,
    migration::{
        ActorMapping, Dataset, Expected, Manifest, MigrationError, MigrationProfile,
        MigrationStore, Row, ScopeMapping,
    },
};
use std::collections::BTreeMap;

const T0: i64 = 1_794_790_800_000; // 2026-11-16 09:00:00 Asia/Shanghai

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    let c = store.db.lock().unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn fixture_profile() -> MigrationProfile {
    let mut scope_map = BTreeMap::new();
    scope_map.insert(
        "dm-a".into(),
        ScopeMapping {
            conversation_id: "onebot:qq-test:9000:private:1001".into(),
            kind: "private".into(),
            peer_kind: Some("private".into()),
            peer_id: Some("1001".into()),
            actor_id: Some("onebot:qq-test:9000:user:1001".into()),
            person_id: Some("person:a".into()),
            members: vec!["onebot:qq-test:9000:user:1001".into()],
        },
    );
    scope_map.insert(
        "dm-b".into(),
        ScopeMapping {
            conversation_id: "onebot:qq-test:9000:private:1002".into(),
            kind: "private".into(),
            peer_kind: Some("private".into()),
            peer_id: Some("1002".into()),
            actor_id: Some("onebot:qq-test:9000:user:1002".into()),
            person_id: Some("person:b".into()),
            members: vec!["onebot:qq-test:9000:user:1002".into()],
        },
    );
    scope_map.insert(
        "g".into(),
        ScopeMapping {
            conversation_id: "onebot:qq-test:9000:group:2001".into(),
            kind: "group".into(),
            peer_kind: Some("group".into()),
            peer_id: Some("2001".into()),
            actor_id: None,
            person_id: None,
            members: vec![
                "onebot:qq-test:9000:user:1001".into(),
                "onebot:qq-test:9000:user:1002".into(),
            ],
        },
    );
    let mut actor_map = BTreeMap::new();
    actor_map.insert(
        "1001".into(),
        ActorMapping {
            actor_id: "onebot:qq-test:9000:user:1001".into(),
            person_id: "person:a".into(),
            is_owner: true,
        },
    );
    actor_map.insert(
        "1002".into(),
        ActorMapping {
            actor_id: "onebot:qq-test:9000:user:1002".into(),
            person_id: "person:b".into(),
            is_owner: false,
        },
    );
    MigrationProfile {
        source_instance: "si-test".into(),
        route_instance: "qq-test".into(),
        self_id: "9000".into(),
        timezone: "Asia/Shanghai".into(),
        tz_offset_ms: 8 * 3600 * 1000,
        scope_map,
        actor_map,
        owner_actors: vec!["onebot:qq-test:9000:user:1001".into()],
        allowed_datasets: Vec::new(),
        require_frozen_boundary: true,
    }
}

fn write_fixture_v1_export_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "create table item(src,kind,pk,rev integer,scope,state,body,primary key(src,kind,pk,rev))",
        [],
    )
    .unwrap();
    type FixtureRow<'a> = (
        &'a str,
        &'a str,
        &'a str,
        i64,
        &'a str,
        &'a str,
        Option<&'a str>,
    );
    let rows: &[FixtureRow<'_>] = &[
        ("s1", "memory", "7", 1, "dm-a", "active", Some("甲的私记")),
        ("s2", "memory", "7", 1, "g", "active", Some("群的约定")),
        ("s1", "memory", "8", 1, "g", "active", Some("旧稿")),
        ("s1", "memory", "8", 2, "g", "deleted", None),
        ("s1", "action", "q1", 1, "dm-a", "pending", None),
        ("s1", "action", "q2", 1, "g", "unknown", None),
    ];
    for (src, kind, pk, rev, scope, state, body) in rows {
        conn.execute(
            "insert into item values(?,?,?,?,?,?,?)",
            params![src, kind, pk, rev, scope, state, body],
        )
        .unwrap();
    }
}

#[test]
fn p6_02_inspect_trust_tamper_unknown_schema_and_unproven_boundary() {
    let base = std::env::temp_dir().join(format!("silian-p6-02-{}", uid()));
    let src = base.join("source");
    let bundle = base.join("bundle");
    let work = base.join("work");
    std::fs::create_dir_all(&src).unwrap();

    let export_path = src.join("export.db");
    write_fixture_v1_export_db(&export_path);
    let before_bytes = std::fs::read(&export_path).unwrap();
    let sha = silian_memory::sha256_hex(&before_bytes);

    let profile_path = base.join("profile.json");
    std::fs::write(
        &profile_path,
        serde_json::to_vec_pretty(&fixture_profile()).unwrap(),
    )
    .unwrap();

    // 1. Tampered digest in archive_manifest.json -> Corrupt!
    std::fs::write(
        src.join("archive_manifest.json"),
        serde_json::to_vec(&json!({
            "snapshot": "fixture-v1",
            "files": [{"path": "export.db", "sha256": "0000", "capture_method": "backup_api"}]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        Store::inspect_source(&src, &profile_path, &bundle),
        Err(MigrationError::Corrupt(_))
    ));

    // 2. Missing archived file -> Incomplete!
    std::fs::write(
        src.join("archive_manifest.json"),
        serde_json::to_vec(&json!({
            "snapshot": "fixture-v1",
            "files": [
                {"path": "export.db", "sha256": sha, "capture_method": "backup_api"},
                {"path": "missing.db", "sha256": "abcd", "capture_method": "backup_api"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        Store::inspect_source(&src, &profile_path, &bundle),
        Err(MigrationError::Incomplete(_))
    ));

    // 3. Unproven copy_with_sidecars boundary -> Incomplete!
    std::fs::write(
        src.join("archive_manifest.json"),
        serde_json::to_vec(&json!({
            "snapshot": "fixture-v1",
            "files": [{"path": "export.db", "sha256": sha, "capture_method": "copy_with_sidecars", "frozen_proof": false}]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        Store::inspect_source(&src, &profile_path, &bundle),
        Err(MigrationError::Incomplete(_))
    ));

    // 4. Unknown SQLite schema -> Unsupported!
    std::fs::write(
        src.join("archive_manifest.json"),
        serde_json::to_vec(&json!({
            "snapshot": "fixture-v1",
            "files": [{"path": "export.db", "sha256": sha, "capture_method": "backup_api"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let mystery = src.join("mystery.db");
    {
        let c = Connection::open(&mystery).unwrap();
        c.execute("create table random_unknown(x int)", []).unwrap();
    }
    assert!(matches!(
        Store::inspect_source(&src, &profile_path, &bundle),
        Err(MigrationError::Unsupported(_))
    ));
    std::fs::remove_file(&mystery).unwrap();

    // 5. Clean inspect succeeds and preserves source bytes identically!
    let inspected = Store::inspect_source(&src, &profile_path, &bundle).unwrap();
    assert_eq!(std::fs::read(&export_path).unwrap(), before_bytes);
    let m_digest = inspected["manifest_digest"].as_str().unwrap().to_owned();

    // 6. Untrusted manifest digest rejected by apply_bundle with Unauthorized!
    let bad_trust = base.join("bad-trust.json");
    std::fs::write(&bad_trust, r#"{"approved_manifests":{}}"#).unwrap();
    assert!(matches!(
        Store::apply_bundle(&bundle, &bad_trust, &work),
        Err(MigrationError::Unauthorized(_))
    ));
    // Mismatched instance in trust -> Unauthorized!
    let wrong_inst_trust = base.join("wrong-inst.json");
    std::fs::write(
        &wrong_inst_trust,
        serde_json::to_vec(&json!({"approved_manifests": {&m_digest: "wrong-instance"}})).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        Store::apply_bundle(&bundle, &wrong_inst_trust, &work),
        Err(MigrationError::Unauthorized(_))
    ));

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn p6_03_fixture_v1_idempotency_conflict_parent_and_resume() {
    let base = std::env::temp_dir().join(format!("silian-p6-03-{}", uid()));
    let src = base.join("source");
    let bundle = base.join("bundle");
    let work = base.join("work");
    std::fs::create_dir_all(&src).unwrap();
    write_fixture_v1_export_db(&src.join("export.db"));
    let profile_path = base.join("profile.json");
    std::fs::write(
        &profile_path,
        serde_json::to_vec_pretty(&fixture_profile()).unwrap(),
    )
    .unwrap();

    let inspected = Store::inspect_source(&src, &profile_path, &bundle).unwrap();
    let m_digest = inspected["manifest_digest"].as_str().unwrap().to_owned();
    let trust = base.join("trust.json");
    std::fs::write(
        &trust,
        serde_json::to_vec(&json!({"approved_manifests": {&m_digest: "si-test"}})).unwrap(),
    )
    .unwrap();

    // First apply: read=6, applied=6 (2 active memories, 1 tombstone, 1 held pending, 1 held unknown).
    let r1 = Store::apply_bundle(&bundle, &trust, &work).unwrap();
    let ds1 = r1["datasets"].as_object().unwrap();
    let total_read: u64 = ds1.values().map(|v| v["read"].as_u64().unwrap()).sum();
    let total_applied: u64 = ds1.values().map(|v| v["applied"].as_u64().unwrap()).sum();
    assert_eq!((total_read, total_applied), (6, 6));

    // Full replay: read=6, duplicate=6, applied=0!
    let r2 = Store::apply_bundle(&bundle, &trust, &work).unwrap();
    let ds2 = r2["datasets"].as_object().unwrap();
    let total_dup: u64 = ds2.values().map(|v| v["duplicate"].as_u64().unwrap()).sum();
    let total_app2: u64 = ds2.values().map(|v| v["applied"].as_u64().unwrap()).sum();
    assert_eq!((total_dup, total_app2), (6, 0));

    // Concurrent writer lock rejection & conflicting payload on same key+rev -> whole page rolled back!
    {
        let store = Store::open_migration(&work).unwrap();
        assert!(matches!(
            Store::open_migration(&work),
            Err(MigrationError::Unavailable(_))
        ));
        // Confirm migration directory does NOT contain local dev genesis ('dm-a', 'act:photo').
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from world_activities"),
            0
        );
        assert_eq!(
            scalar::<i64>(&store, "select count(*) from conversations where id='dm-a'"),
            0
        );
        // Same key+rev with different payload -> Conflict, cursor & rows untouched!
        let mut manifest: Manifest =
            serde_json::from_slice(&std::fs::read(bundle.join("manifest.json")).unwrap()).unwrap();
        manifest.parent_digest = None;
        let ds = Dataset {
            source_instance: "s1".into(),
            dataset: "memory".into(),
            schema_id: "fixture.v1".into(),
            source_file: "export.db".into(),
            file_digest: "x".into(),
            capture_method: "backup_api".into(),
            from: 0,
            to: 3,
            delete_through: 3,
            proof_type: "frozen_snapshot".into(),
            page_file: "p.json".into(),
            page_digest: "p".into(),
        };
        let conflict_rows = vec![Row {
            pos: 1,
            kind: "memory".into(),
            old_id: "7".into(),
            rev: 1,
            state: "active".into(),
            scope: "dm-a".into(),
            payload: Value::String("被篡改的私记".into()),
            refs: vec![],
            occurred_ms: None,
            received_ms: None,
            known_ms: None,
            sent_ms: None,
            speaker: None,
        }];
        assert!(matches!(
            store.apply_page(&manifest, &ds, &conflict_rows),
            Err(MigrationError::Conflict(_))
        ));
        // Discontinuous cursor (from=10 > prev_cursor=3) -> Conflict!
        let mut gap_ds = ds.clone();
        gap_ds.from = 10;
        gap_ds.to = 11;
        assert!(matches!(
            store.apply_page(&manifest, &gap_ds, &[]),
            Err(MigrationError::Conflict(_))
        ));
        // Original s1/7 text preserved untouched.
        let txt: String = scalar(
            &store,
            "select text from memory_sources where instance='s1' and kind='memory' and id='7'",
        );
        assert_eq!(txt, "甲的私记");
    }

    // Wrong parent_digest in a tail bundle -> Conflict!
    let bad_tail = base.join("bad-tail-bundle");
    std::fs::create_dir_all(bad_tail.join("pages")).unwrap();
    let page_bytes = b"[]".to_vec();
    let page_digest = silian_memory::sha256_hex(&page_bytes);
    std::fs::write(bad_tail.join("pages/empty.json"), &page_bytes).unwrap();
    let bad_manifest = Manifest {
        format: 1,
        source_instance: "si-test".into(),
        snapshot: "tail-bad".into(),
        profile_digest: "p".into(),
        parent_digest: Some("nonexistent-parent-digest".into()),
        datasets: vec![Dataset {
            source_instance: "s1".into(),
            dataset: "memory".into(),
            schema_id: "page.v1".into(),
            source_file: "pages/empty.json".into(),
            file_digest: page_digest.clone(),
            capture_method: "backup_api".into(),
            from: 0,
            to: 0,
            delete_through: 0,
            proof_type: "tail_delta".into(),
            page_file: "pages/empty.json".into(),
            page_digest,
        }],
        profile: Some(fixture_profile()),
    };
    let bad_m_digest = {
        let v = json!({
            "format": bad_manifest.format,
            "source_instance": bad_manifest.source_instance,
            "snapshot": bad_manifest.snapshot,
            "profile_digest": bad_manifest.profile_digest,
            "parent_digest": bad_manifest.parent_digest,
            "datasets": bad_manifest.datasets,
        });
        silian_memory::sha256_hex(&(serde_json::to_vec(&v).unwrap()))
    };
    std::fs::write(
        bad_tail.join("manifest.json"),
        serde_json::to_vec(&bad_manifest).unwrap(),
    )
    .unwrap();
    let bad_tail_trust = base.join("bad-tail-trust.json");
    std::fs::write(
        &bad_tail_trust,
        serde_json::to_vec(&json!({"approved_manifests": {bad_m_digest: "si-test"}})).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        Store::apply_bundle(&bad_tail, &bad_tail_trust, &work),
        Err(MigrationError::Conflict(_))
    ));

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn p6_04_05_review_queue_mixed_summary_tail_delete_commitments_and_held_unknown() {
    let base = std::env::temp_dir().join(format!("silian-p6-04-05-{}", uid()));
    let src1 = base.join("src1");
    let src2 = base.join("src2");
    let b1 = base.join("b1");
    let b2 = base.join("b2");
    let work = base.join("work");
    let candidate = base.join("candidate");
    std::fs::create_dir_all(src1.join("pages")).unwrap();
    std::fs::create_dir_all(src2.join("pages")).unwrap();

    write_fixture_v1_export_db(&src1.join("export.db"));
    // Add commitments (c1), life intention (i1), social baseline, learning_pending, mixed summary, history_only_send!
    let fri_start = T0 + 4 * 24 * 3_600_000 + 10 * 3_600_000;
    std::fs::write(
        src1.join("pages/extra.json"),
        serde_json::to_vec_pretty(&json!({
            "source_instance": "si-test",
            "dataset": "life",
            "from": 0,
            "to": 6,
            "delete_through": 6,
            "rows": [
                {"pos":1,"kind":"commitment","old_id":"c1","rev":1,"state":"active","scope":"dm-a","payload":{"resource":"silian","start":fri_start,"end":fri_start+3600000,"summary":"周五晚和甲约饭"},"refs":[]},
                {"pos":2,"kind":"life_intention","old_id":"i1","rev":1,"state":"active","scope":"public","payload":{"title":"本周整理书架","committed":false},"refs":[]},
                {"pos":3,"kind":"social_baseline","old_id":"sb-a","rev":1,"state":"active","scope":"private","payload":{"person_id":"person:a","audience":"private","group_scope":"","familiarity":8000,"trust":8200,"warmth":7900,"tension":50,"asserted_by":"user","review_state":"confirmed"},"refs":[]},
                {"pos":4,"kind":"learning_pending","old_id":"lp-1","rev":1,"state":"pending_review","scope":"dm-a","payload":{"text":"待审核习得-L1"},"refs":[]},
                {"pos":5,"kind":"summary","old_id":"sum-mixed","rev":1,"state":"active","scope":"g","payload":{"text":"混域摘要-M1","scopes":["dm-a","g"]},"refs":[]},
                {"pos":6,"kind":"history_only_send","old_id":"hist-only-1","rev":1,"state":"confirmed","scope":"dm-a","payload":{"text":"仅历史无平台回执"},"refs":[]}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let profile_path = base.join("profile.json");
    std::fs::write(
        &profile_path,
        serde_json::to_vec_pretty(&fixture_profile()).unwrap(),
    )
    .unwrap();

    let ins1 = Store::inspect_source(&src1, &profile_path, &b1).unwrap();
    let d1 = ins1["manifest_digest"].as_str().unwrap().to_owned();
    let trust1 = base.join("t1.json");
    std::fs::write(
        &trust1,
        serde_json::to_vec(&json!({"approved_manifests": {&d1: "si-test"}})).unwrap(),
    )
    .unwrap();
    Store::apply_bundle(&b1, &trust1, &work).unwrap();

    // Tail delta bundle (parent_digest = d1): delete s1/7 and revoke 1002 from group g!
    std::fs::write(
        src2.join("archive_manifest.json"),
        serde_json::to_vec(&json!({"snapshot": "tail-1", "parent_digest": d1, "files": []}))
            .unwrap(),
    )
    .unwrap();
    std::fs::write(
        src2.join("pages/tail_delete.json"),
        serde_json::to_vec_pretty(&json!({
            "source_instance": "s1",
            "dataset": "memory",
            "from": 3,
            "to": 4,
            "delete_through": 4,
            "rows": [
                {"pos":4,"kind":"memory","old_id":"7","rev":2,"state":"deleted","scope":"dm-a","payload":null,"refs":[]}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        src2.join("pages/tail_revoke.json"),
        serde_json::to_vec_pretty(&json!({
            "source_instance": "si-test",
            "dataset": "revocations",
            "from": 0,
            "to": 1,
            "delete_through": 1,
            "rows": [
                {"pos":1,"kind":"member_revoke","old_id":"rev-b","rev":1,"state":"revoked","scope":"g","payload":{"actor_id":"onebot:qq-test:9000:user:1002"},"occurred_ms":T0,"refs":[]}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let ins2 = Store::inspect_source(&src2, &profile_path, &b2).unwrap();
    let d2 = ins2["manifest_digest"].as_str().unwrap().to_owned();
    let trust2 = base.join("t2.json");
    std::fs::write(
        &trust2,
        serde_json::to_vec(&json!({"approved_manifests": {&d2: "si-test"}})).unwrap(),
    )
    .unwrap();
    Store::apply_bundle(&b2, &trust2, &work).unwrap();

    // Verify expected reconciliation & atomic publish!
    let expect_path = base.join("expected.json");
    std::fs::write(
        &expect_path,
        serde_json::to_vec(&Expected {
            manifest_digest: Some(d2.clone()),
            expected_datasets: BTreeMap::from([("s1:memory".into(), 4), ("s2:memory".into(), 1)]),
            expected_active_memories: Some(1), // only s2/7 active; s1/7 and s1/8 deleted!
            expected_deleted_memories: Some(2),
            expected_commitments: Some(1),
            expected_intentions: Some(1),
            expected_held_pending: Some(1), // q1
            expected_held_unknown: Some(2), // q2 + history_only_send!
            expected_divination_records: Some(0),
            expected_divination_pending: Some(0),
            allow_quarantined: true, // sum-mixed intentionally quarantined
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();

    let rec1 = Store::verify_and_publish(&work, &expect_path, &candidate).unwrap();
    assert_eq!(rec1["state"], "verified_shadow");
    assert_eq!(rec1["isolated"], true);
    // Idempotent re-verify on identical candidate returns original receipt!
    let rec2 = Store::verify_and_publish(&work, &expect_path, &candidate).unwrap();
    assert_eq!(rec1["manifest_digest"], rec2["manifest_digest"]);
    // Existing different directory -> Conflict!
    let other = base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    assert!(matches!(
        Store::verify_and_publish(&work, &expect_path, &other),
        Err(MigrationError::Conflict(_))
    ));

    // Inspect published candidate authority:
    let cstore = Store::open(&candidate).unwrap();
    assert!(cstore.is_migration_isolated().unwrap());
    // Pending review item is in review queue, NEVER in memory_sources!
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from migration_review_queue where review_state='pending_review'"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from memory_sources where text like '%L1%' or text like '%M1%'"
        ),
        0
    );
    // History-only send MUST be unknown, NEVER confirmed!
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from delivery where state='confirmed'"
        ),
        0
    );
    // Exactly 1 hard reservation (c1); intention i1 does NOT occupy reservations.
    assert_eq!(
        scalar::<i64>(&cstore, "select count(*) from reservations"),
        1
    );
    // Held actions & isolated state prevent ANY real outbound claim!
    let route = Route {
        instance: "qq-test".into(),
        self_id: "9000".into(),
    };
    assert!(cstore.claim_for(&route, T0 + 100).unwrap().is_none());
    assert!(cstore.claim(T0 + 100).unwrap().is_none());

    drop(cstore);
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn p6_06_business_commands_owner_gate_and_divination_continuation() {
    let dir = std::env::temp_dir().join(format!("silian-p6-06-{}", uid()));
    let store = Store::open(&dir).unwrap();
    let model = ScriptedTestGateway::new();
    let tok_a = store.issue(ActorId("a".into())).unwrap().token; // owner
    let tok_b = store.issue(ActorId("b".into())).unwrap().token; // non-owner

    let send_and_reply = |tok: &str, conv: &str, key: &str, text: &str, at: i64| -> String {
        store
            .receive(
                tok,
                ConversationId(conv.into()),
                Message {
                    client_message_id: key.into(),
                    text: text.into(),
                    mention_self: true,
                    reply_to: None,
                },
                at,
            )
            .unwrap();
        let v = store.begin_attempt(at + 1).unwrap().unwrap();
        let c = silian_kernel::run_turn(&store, &model, &v, || Ok(at + 2)).unwrap();
        store
            .read_event_body(c.message.as_deref().unwrap())
            .unwrap()
    };

    // 1. Non-owner 'b' CANNOT toggle `/占筮 关` or `/聊天 关`!
    let deny = send_and_reply(&tok_b, "g", "k1", "/占筮 关", T0);
    assert!(deny.contains("无权限"), "unexpected: {deny}");
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from feature_gates"),
        0
    );

    // 2. Owner 'a' turns off divination in g -> subsequent divination command refused with 0 records!
    let off = send_and_reply(&tok_a, "g", "k2", "/占筮 关", T0 + 10);
    assert!(off.contains("关闭"), "unexpected: {off}");
    let refused = send_and_reply(&tok_b, "g", "k3", "/占筮 起卦 问晴雨", T0 + 20);
    assert!(refused.contains("已关闭"), "unexpected: {refused}");
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from divination_records"),
        0
    );

    // 3. Owner 'a' re-enables divination in g -> P7 contract returns explicit unconfigured status (0 fake '已解卦' records)!
    let on = send_and_reply(&tok_a, "g", "k4", "/占筮 开", T0 + 30);
    assert!(on.contains("开启"), "unexpected: {on}");
    let uncfg = send_and_reply(&tok_b, "g", "k5", "/占筮 起卦 问晴雨", T0 + 40);
    assert!(
        uncfg.contains("未配置") && !uncfg.contains("已解卦"),
        "unexpected: {uncfg}"
    );
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from divination_records"),
        0
    );
    let stat = send_and_reply(&tok_b, "g", "k6", "/占筮 状态", T0 + 50);
    assert!(
        stat.contains("占筮记录 0 条") && stat.contains("计数 0"),
        "unexpected: {stat}"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn p6_09_v5_to_v6_upgrade_empty_dir_restore_and_rollback_delta() {
    let base = std::env::temp_dir().join(format!("silian-p6-09-{}", uid()));
    let live = base.join("live");
    let backup_v5 = base.join("backup-v5");
    let tail = base.join("tail.json");
    let seal = base.join("seal.json");
    let restored = base.join("restored");
    let delta_file = base.join("rollback-delta.json");
    std::fs::create_dir_all(&live).unwrap();

    // Create a pristine v5 database with platform receipt + unknown delivery + proactive NULL input_id!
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
        decision::append(&tx, json!({"migration": 3, "instance": "v5-base"})).unwrap();
        tx.execute_batch(include_str!("v4.sql")).unwrap();
        decision::append(&tx, json!({"migration": 4, "instance": "v5-base"})).unwrap();
        tx.execute_batch(include_str!("v5.sql")).unwrap();
        decision::append(&tx, json!({"migration": 5, "instance": "v5-base"})).unwrap();
        history::track(&tx).unwrap();
        world::ensure_genesis(&tx).unwrap();

        let digest = Sha256::digest(b"tok-v5").to_vec();
        tx.execute(
            "insert into credentials(digest,actor,revoked) values(?,'a',0)",
            [digest],
        )
        .unwrap();
        tx.execute("update conversations set head=2 where id='dm-a'", [])
            .unwrap();
        tx.execute(
            "insert into events values('m-p5','dm-a',1,null,'assistant_message','旧主动消息',100,1,1)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into events values('m-u5','dm-a',2,null,'assistant_message','旧未知发送',101,1,1)",
            [],
        )
        .unwrap();
        tx.execute("insert into event_readers values('m-p5','a')", [])
            .unwrap();
        tx.execute("insert into event_readers values('m-u5','a')", [])
            .unwrap();
        tx.execute(
            "insert into delivery values('act-v5-ok','m-p5','confirmed',1,'777')",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into delivery values('act-v5-unk','m-u5','unknown',1,null)",
            [],
        )
        .unwrap();
        tx.execute(
            "insert into platform_receipts values('onebot','qq-test','9000','private','1001','777','act-v5-ok','m-p5','dm-a',102)",
            [],
        )
        .unwrap();
        history::flush(&tx).unwrap();
        tx.commit().unwrap();
    }

    std::fs::create_dir_all(&backup_v5).unwrap();
    std::fs::copy(live.join("silian.db"), backup_v5.join("silian.db")).unwrap();

    // Upgrade v5 -> v6 and reopen twice, then mutate a commitment & seal cross-version tail!
    for _ in 0..2 {
        let s = Store::open(&live).unwrap();
        assert_eq!(
            scalar::<i64>(&s, "pragma user_version"),
            CURRENT_SCHEMA_VERSION
        );
        assert_eq!(
            s.events("tok-v5", &ConversationId("dm-a".into()), 0, 500)
                .unwrap()
                .len(),
            2
        );
    }
    let seal_json = Store::seal_memory(&live, Some(&tail)).unwrap();
    std::fs::write(&seal, &seal_json).unwrap();
    let delta = Store::export_rollback_delta(&live, 0, &delta_file).unwrap();
    assert_eq!(delta["confirmed_receipts"].as_array().unwrap().len(), 1);
    assert_eq!(delta["unknown_actions"].as_array().unwrap().len(), 1);
    assert_eq!(delta["unknown_actions"][0]["auto_resend"], false);

    // Delete live dir completely and restore from v5 backup + v5->v6 tail into empty dir!
    std::fs::remove_dir_all(&live).unwrap();
    Store::restore_memory(&restored, &backup_v5, &tail, &seal).unwrap();
    let rstore = Store::open(&restored).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from platform_receipts where platform_msg_id='777'"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &rstore,
            "select count(*) from delivery where action='act-v5-unk' and state='unknown'"
        ),
        1
    );

    drop(rstore);
    let _ = std::fs::remove_dir_all(base);
}

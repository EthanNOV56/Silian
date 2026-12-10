use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use silian_kernel::migration::{
    ActorMapping, Expected, MigrationError, MigrationProfile, MigrationStore, Row, ScopeMapping,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE,
    0x42, 0x60, 0x82,
];

const TINY_JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
];

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("silian-m4-mig-{tag}-{}", uid()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn scalar<T: rusqlite::types::FromSql>(s: &Store, sql: &str) -> T {
    s.db.lock()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn sample_profile() -> MigrationProfile {
    let mut scope_map = BTreeMap::new();
    scope_map.insert(
        "legacy:dm:10001".into(),
        ScopeMapping {
            conversation_id: "onebot:test-route:90001:private:10001".into(),
            kind: "private".into(),
            peer_kind: Some("private".into()),
            peer_id: Some("10001".into()),
            actor_id: Some("onebot:test-route:10001".into()),
            person_id: Some("person:alice".into()),
            members: vec!["onebot:test-route:10001".into()],
        },
    );
    scope_map.insert(
        "legacy:group:20001".into(),
        ScopeMapping {
            conversation_id: "onebot:test-route:90001:group:20001".into(),
            kind: "group".into(),
            peer_kind: Some("group".into()),
            peer_id: Some("20001".into()),
            actor_id: None,
            person_id: None,
            members: vec!["onebot:test-route:10001".into()],
        },
    );
    let mut actor_map = BTreeMap::new();
    actor_map.insert(
        "10001".into(),
        ActorMapping {
            actor_id: "onebot:test-route:10001".into(),
            person_id: "person:alice".into(),
            is_owner: false,
        },
    );
    MigrationProfile {
        source_instance: "inst-alpha".into(),
        route_instance: "test-route".into(),
        self_id: "90001".into(),
        timezone: "Asia/Shanghai".into(),
        tz_offset_ms: 8 * 3600 * 1000,
        scope_map,
        actor_map,
        owner_actors: vec![],
        allowed_datasets: vec![],
        require_frozen_boundary: true,
    }
}

fn write_page(dir: &Path, filename: &str, dataset: &str, rows: &[Row]) {
    let pages_dir = dir.join("pages");
    std::fs::create_dir_all(&pages_dir).unwrap();
    let to = rows.len() as u64;
    let body = json!({
        "source_instance": "inst-alpha",
        "dataset": dataset,
        "schema_id": "m4.page.v1",
        "from": 0,
        "to": to,
        "delete_through": to,
        "proof_type": "frozen_snapshot",
        "rows": rows,
    });
    std::fs::write(
        pages_dir.join(filename),
        serde_json::to_vec_pretty(&body).unwrap(),
    )
    .unwrap();
}

fn make_row(pos: u64, kind: &str, old_id: &str, scope: &str, payload: Value) -> Row {
    Row {
        pos,
        kind: kind.into(),
        old_id: old_id.into(),
        rev: 1,
        state: "active".into(),
        scope: scope.into(),
        payload,
        refs: vec![],
        occurred_ms: Some(1_795_000_000_000 + (pos as i64) * 1000),
        received_ms: None,
        known_ms: Some(1_795_000_000_000 + (pos as i64) * 1000),
        sent_ms: None,
        speaker: None,
    }
}

#[test]
fn m4_p1_all_15_row_kinds_memory_meta_visual_assets_and_idempotent_replay() {
    let base = tmp_dir("all15");
    let src = base.join("source");
    let bundle = base.join("bundle");
    let work = base.join("work");
    let candidate = base.join("candidate");
    std::fs::create_dir_all(src.join("assets/refs")).unwrap();
    std::fs::write(src.join("assets/refs/body_front.png"), TINY_PNG).unwrap();

    let profile_path = base.join("profile.json");
    std::fs::write(
        &profile_path,
        serde_json::to_vec_pretty(&sample_profile()).unwrap(),
    )
    .unwrap();

    // 1. access dataset (rank 0): owner_actor, actor_binding, group_allowlist, private_allowlist, feature_gate
    write_page(
        &src,
        "01_access.json",
        "access",
        &[
            make_row(
                1,
                "owner_actor",
                "owner-1",
                "global",
                json!({"actor_id": "onebot:test-route:10001"}),
            ),
            make_row(
                2,
                "actor_binding",
                "bind-2",
                "global",
                json!({"actor_id": "onebot:test-route:10002", "person_id": "person:bob"}),
            ),
            make_row(
                3,
                "group_allowlist",
                "grp-20001",
                "legacy:group:20001",
                json!({
                    "group_id": "20001",
                    "enabled": 1,
                    "require_mention": 1,
                    "natural_join": 0,
                    "cooldown_ms": 5000,
                    "note": "alpha study group"
                }),
            ),
            make_row(
                4,
                "private_allowlist",
                "priv-10002",
                "global",
                json!({
                    "user_id": "10002",
                    "feature": "chat",
                    "enabled": true,
                    "note": "beta friend"
                }),
            ),
            make_row(
                5,
                "feature_gate",
                "fg-qzone",
                "legacy:group:20001",
                json!({
                    "feature": "search",
                    "enabled": true
                }),
            ),
        ],
    );

    // 2. memory dataset (rank 1): one legacy string payload, one rich object with memory_meta & memory_disclosure
    write_page(
        &src,
        "02_memory.json",
        "memory",
        &[
            make_row(
                1,
                "memory",
                "mem-legacy",
                "legacy:dm:10001",
                Value::String("Alice enjoys oolong tea in the afternoon.".into()),
            ),
            make_row(
                2,
                "memory",
                "mem-rich",
                "legacy:dm:10001",
                json!({
                    "text": "Alice prefers quiet corner desks near windows.",
                    "original_private": true,
                    "atom_type": "preference",
                    "importance_bp": 8800,
                    "confidence_bp": 9200,
                    "decay_type": "linear",
                    "ttl_days": 180,
                    "pinned": true,
                    "entities": ["Alice", "window"],
                    "topics": ["workspace", "preference"],
                    "disclosure_level": "shareable_profile",
                    "disclosure_category": "preference",
                    "classified_by": "admin"
                }),
            ),
        ],
    );

    // 3. graph dataset (rank 2): graph_node + graph_relation (auto-ensuring an uncreated object node!)
    write_page(
        &src,
        "03_graph.json",
        "graph",
        &[
            make_row(
                1,
                "graph_node",
                "gn-alice",
                "global",
                json!({
                    "node_key": "person:alice",
                    "node_type": "person",
                    "canonical_value": "alice",
                    "display_value": "Alice"
                }),
            ),
            make_row(
                2,
                "graph_relation",
                "gr-1",
                "global",
                json!({
                    "subject": "Alice",
                    "predicate": "likes",
                    "object": "Oolong Tea",
                    "subject_node_key": "person:alice",
                    "object_node_key": "entity:oolong tea",
                    "weight_bp": 12000,
                    "confidence_bp": 9100,
                    "asserted_by": "user",
                    "attribution": "private_dm",
                    "status": "active"
                }),
            ),
        ],
    );

    // 4. social dataset (rank 2): social_observation + mood_state
    write_page(
        &src,
        "04_social.json",
        "social",
        &[
            make_row(
                1,
                "social_observation",
                "obs-1",
                "legacy:dm:10001",
                json!({
                    "person_id": "person:alice",
                    "audience": "private",
                    "kind": "warm_exchange",
                    "valence": 1,
                    "intensity": 600,
                    "judgment": "shared favorite book list",
                    "asserted_by": "system",
                    "review_state": "confirmed",
                    "support_ref": "mem-legacy"
                }),
            ),
            make_row(
                2,
                "mood_state",
                "mood-1",
                "global",
                json!({
                    "valence_bp": 15000,
                    "arousal_bp": 5200,
                    "stress_carry_bp": -50,
                    "last_event_tag": "migrated_calm"
                }),
            ),
        ],
    );

    // 5. life dataset (rank 2): life_diary + world_goal + living_self
    write_page(
        &src,
        "05_life.json",
        "life",
        &[
            make_row(
                1,
                "life_diary",
                "diary-1",
                "global",
                json!({
                    "local_date": "2026-11-20",
                    "diary_text": "Read two chapters by the window and sketched notes.",
                    "highlights": ["reading", "sketching"],
                    "used_fallback": false
                }),
            ),
            make_row(
                2,
                "world_goal",
                "goal-1",
                "global",
                json!({
                    "title": "Finish autumn reading list",
                    "motive_ref": "curiosity",
                    "state": "active"
                }),
            ),
            make_row(
                3,
                "world_goal",
                "goal-2",
                "global",
                json!({
                    "title": "Organize desk archive",
                    "state": "completed"
                }),
            ),
            make_row(
                4,
                "living_self",
                "ls-init",
                "global",
                json!({
                    "state": {
                        "recent_interests": ["tea brewing", "botanical sketches"],
                        "current_projects": ["autumn reading log"],
                        "social_notes": ["values calm discussions"],
                        "self_reflections": ["keeps steady pace"]
                    },
                    "pinned_keys": ["recent_interests"],
                    "summary": "migrated baseline state"
                }),
            ),
        ],
    );

    // 6. qzone / qqadmin / visual_assets datasets (rank 3)
    write_page(
        &src,
        "06_qzone.json",
        "qzone",
        &[make_row(
            1,
            "qzone_post_audit",
            "qz-1",
            "global",
            json!({
                "tid": "tid-1001",
                "trigger_kind": "command_direct",
                "status": "published",
                "content_preview": "Autumn afternoon clouds over the courtyard."
            }),
        )],
    );
    write_page(
        &src,
        "07_qqadmin.json",
        "qqadmin",
        &[make_row(
            1,
            "qq_admin_config",
            "qqa-1",
            "global",
            json!({
                "config": {
                    "enabled": true,
                    "default_mute_sec": 300
                },
                "updated_by": "migration"
            }),
        )],
    );
    write_page(
        &src,
        "08_visual_assets.json",
        "visual_assets",
        &[
            make_row(
                1,
                "visual_asset",
                "va-1",
                "global",
                json!({
                    "asset_id": "body_front_v1",
                    "category": "body_3view",
                    "variant": "default",
                    "display_name": "Three-View Reference",
                    "caption_template": "Full-body neutral three-view sheet",
                    "tags": ["three-view", "base"],
                    "priority": 150,
                    "enabled": true,
                    "source_rel_path": "assets/refs/body_front.png"
                }),
            ),
            make_row(
                2,
                "visual_asset",
                "va-2",
                "global",
                json!({
                    "asset_id": "face_sheet_v1",
                    "category": "face_sheet",
                    "variant": "neutral",
                    "display_name": "Expression Sheet",
                    "tags": ["face"],
                    "priority": 120,
                    "enabled": true,
                    "data_base64": format!("data:image/jpeg;base64,{}", BASE64.encode(TINY_JPEG))
                }),
            ),
        ],
    );

    // Step 1: inspect_source ignores assets/ during dataset discovery and copies assets/ into bundle!
    let inspected = Store::inspect_source(&src, &profile_path, &bundle).unwrap();
    let manifest_digest = inspected["manifest_digest"].as_str().unwrap().to_owned();
    assert!(bundle.join("assets/refs/body_front.png").is_file());

    // Verify deterministic dataset ordering priority: access(0) < memory(1) < graph/life/social(2) < qqadmin/qzone/visual_assets(3)
    let ds_order: Vec<&str> = inspected["datasets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["dataset"].as_str().unwrap())
        .collect();
    assert_eq!(ds_order.first().copied(), Some("access"));
    assert_eq!(ds_order.get(1).copied(), Some("memory"));
    let pos_graph = ds_order.iter().position(|d| *d == "graph").unwrap();
    let pos_va = ds_order.iter().position(|d| *d == "visual_assets").unwrap();
    assert!(pos_graph < pos_va);

    let trust_path = base.join("trust.json");
    std::fs::write(
        &trust_path,
        serde_json::to_vec(&json!({
            "approved_manifests": { &manifest_digest: "inst-alpha" }
        }))
        .unwrap(),
    )
    .unwrap();

    // Step 2: apply_bundle
    let apply1 = Store::apply_bundle(&bundle, &trust_path, &work).unwrap();
    assert_eq!(apply1["ok"], true);

    // Verify visual-assets files exist in work_dir with 0600 perms and matching SHA-256!
    let png_disk = work.join("visual-assets/body_front_v1.png");
    let jpg_disk = work.join("visual-assets/face_sheet_v1.jpg");
    assert!(png_disk.is_file());
    assert!(jpg_disk.is_file());
    assert_eq!(std::fs::read(&png_disk).unwrap(), TINY_PNG);
    assert_eq!(std::fs::read(&jpg_disk).unwrap(), TINY_JPEG);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m1 = std::fs::metadata(&png_disk).unwrap().permissions().mode() & 0o777;
        let m2 = std::fs::metadata(&jpg_disk).unwrap().permissions().mode() & 0o777;
        assert_eq!(m1, 0o600);
        assert_eq!(m2, 0o600);
    }

    // Step 3: Idempotent replay of the exact same bundle!
    let apply2 = Store::apply_bundle(&bundle, &trust_path, &work).unwrap();
    assert_eq!(apply2["ok"], true);
    assert_eq!(apply2["datasets"]["inst-alpha:life"]["applied"], 0);
    assert_eq!(apply2["datasets"]["inst-alpha:life"]["duplicate"], 4);

    // Step 4: Verify all counts against Expected!
    let expect_path = base.join("expected.json");
    std::fs::write(
        &expect_path,
        serde_json::to_vec_pretty(&Expected {
            manifest_digest: Some(manifest_digest.clone()),
            expected_datasets: BTreeMap::from([
                ("inst-alpha:access".into(), 5),
                ("inst-alpha:memory".into(), 2),
                ("inst-alpha:graph".into(), 2),
                ("inst-alpha:social".into(), 2),
                ("inst-alpha:life".into(), 4),
                ("inst-alpha:qzone".into(), 1),
                ("inst-alpha:qqadmin".into(), 1),
                ("inst-alpha:visual_assets".into(), 2),
            ]),
            expected_active_memories: Some(2),
            expected_deleted_memories: Some(0),
            expected_intentions: Some(1),
            expected_graph_nodes: Some(2), // person:alice + auto-ensured entity:oolong tea
            expected_graph_relations: Some(1),
            expected_access_entries: Some(4), // 1 group_allowlist + 1 private_allowlist + 1 feature_gate + 1 owner_actor
            expected_social_observations: Some(1),
            expected_life_diaries: Some(1),
            expected_world_goals: Some(2),
            expected_qzone_posts: Some(1),
            expected_visual_assets: Some(2),
            allow_quarantined: false,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();

    let receipt = Store::verify_and_publish(&work, &expect_path, &candidate).unwrap();
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["state"], "verified_shadow");
    assert_eq!(receipt["reconciliation"]["unresolved_quarantined"], 0);
    assert_eq!(receipt["reconciliation"]["graph_nodes"], 2);
    assert_eq!(receipt["reconciliation"]["graph_relations"], 1);
    assert_eq!(receipt["reconciliation"]["access_entries"], 4);
    assert_eq!(receipt["reconciliation"]["social_observations"], 1);
    assert_eq!(receipt["reconciliation"]["life_diaries"], 1);
    assert_eq!(receipt["reconciliation"]["world_goals"], 2);
    assert_eq!(receipt["reconciliation"]["qzone_posts"], 1);
    assert_eq!(receipt["reconciliation"]["visual_assets"], 2);

    // Step 5: Open published candidate, verify schema remains v21, check row values & rebuild_fts_all!
    let cstore = Store::open(&candidate).unwrap();
    assert_eq!(
        scalar::<i64>(&cstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );

    // Verify living_self had ZERO duplicate versions on replay!
    assert_eq!(
        scalar::<i64>(&cstore, "select count(*) from persona_living_self_versions"),
        1
    );
    let ls_overview = cstore.get_living_self_overview().unwrap();
    assert_eq!(ls_overview.active_version, 1);
    assert_eq!(ls_overview.pinned_keys, vec!["recent_interests".to_owned()]);

    // Verify mood_state clamping: valence_bp clamped to 10000, stress_carry_bp clamped to 0!
    let (v_bp, a_bp, s_bp): (i64, i64, i64) = cstore
        .db
        .lock()
        .unwrap()
        .query_row(
            "select valence_bp, arousal_bp, stress_carry_bp from persona_mood_state where id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((v_bp, a_bp, s_bp), (10_000, 5200, 0));

    // Verify group_allowlist synced conversations & group_policies!
    let (gp_en, gp_rm, gp_cd): (i64, i64, i64) = cstore
        .db
        .lock()
        .unwrap()
        .query_row(
            "select enabled, require_mention, cooldown_ms from group_policies where conversation='onebot:test-route:90001:group:20001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((gp_en, gp_rm, gp_cd), (1, 1, 5000));

    // Verify memory_meta & memory_disclosure populated for rich memory, absent for legacy string memory!
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from memory_meta where id='mem-rich' and atom_type='preference' and importance_bp=8800 and pinned=1"
        ),
        1
    );
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from memory_meta where id='mem-legacy'"
        ),
        0
    );
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from memory_disclosure where id='mem-rich' and person_id='person:alice' and disclosure_level='shareable_profile' and category='preference'"
        ),
        1
    );

    // Verify graph_relation weight_bp clamped to 10000 and auto-ensured object node exists!
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select weight_bp from memory_relation_meta where id='gr-1'"
        ),
        10_000
    );
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from memory_graph_nodes where node_key='entity:oolong tea'"
        ),
        1
    );

    // Verify social_observation recomputed global_social_states!
    assert_eq!(
        scalar::<i64>(
            &cstore,
            "select count(*) from global_social_states where person_id='person:alice'"
        ),
        1
    );

    // Verify visual assets readable from published candidate & sha256 matches!
    let expected_png_sha = silian_memory::sha256_hex(TINY_PNG);
    assert_eq!(
        scalar::<String>(
            &cstore,
            "select sha256 from visual_reference_assets where asset_id='body_front_v1'"
        ),
        expected_png_sha
    );
    let va_blob = cstore.get_visual_asset_file("body_front_v1").unwrap();
    assert_eq!(va_blob.bytes, TINY_PNG);
    assert_eq!(cstore.list_enabled_visual_references().unwrap().len(), 2);

    // Verify FTS rebuild (same core operation as `reindex_memory_ex(..., fts_only=true)`).
    let (fts_rows, graph_fts_rows) = cstore.rebuild_fts_all(1_795_100_000_000).unwrap();
    assert_eq!(fts_rows, 2);
    assert_eq!(graph_fts_rows, 1);

    drop(cstore);
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn m4_p1_visual_asset_path_traversal_and_corrupt_inputs_rejected() {
    let base = tmp_dir("traversal");
    let src = base.join("source");
    let bundle = base.join("bundle");
    let work = base.join("work");
    std::fs::create_dir_all(&src).unwrap();
    // Place an outside file that a malicious relative path tries to read!
    std::fs::write(base.join("escape.png"), TINY_PNG).unwrap();

    let profile_path = base.join("profile.json");
    std::fs::write(
        &profile_path,
        serde_json::to_vec_pretty(&sample_profile()).unwrap(),
    )
    .unwrap();

    write_page(
        &src,
        "va_escape.json",
        "visual_assets",
        &[make_row(
            1,
            "visual_asset",
            "va-esc",
            "global",
            json!({
                "asset_id": "escape_ref",
                "category": "body_3view",
                "display_name": "Escape Attempt",
                "source_rel_path": "../escape.png"
            }),
        )],
    );

    let inspected = Store::inspect_source(&src, &profile_path, &bundle).unwrap();
    let d = inspected["manifest_digest"].as_str().unwrap().to_owned();
    let trust_path = base.join("trust.json");
    std::fs::write(
        &trust_path,
        serde_json::to_vec(&json!({"approved_manifests": { &d: "inst-alpha" }})).unwrap(),
    )
    .unwrap();

    let err = Store::apply_bundle(&bundle, &trust_path, &work).unwrap_err();
    assert!(
        matches!(err, MigrationError::Unauthorized(_)),
        "expected Unauthorized for ../escape.png, got {err:?}"
    );
    // Ensure zero files were written into work/visual-assets!
    assert!(!work.join("visual-assets/escape_ref.png").exists());

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn m4_p1_legacy_expected_json_backward_compatibility_and_mismatch_detection() {
    let base = tmp_dir("legacy-expected");
    let src = base.join("source");
    let bundle = base.join("bundle");
    let work = base.join("work");
    std::fs::create_dir_all(&src).unwrap();

    let profile_path = base.join("profile.json");
    std::fs::write(
        &profile_path,
        serde_json::to_vec_pretty(&sample_profile()).unwrap(),
    )
    .unwrap();

    write_page(
        &src,
        "mem.json",
        "memory",
        &[make_row(
            1,
            "memory",
            "m1",
            "legacy:dm:10001",
            Value::String("legacy memory item".into()),
        )],
    );

    let inspected = Store::inspect_source(&src, &profile_path, &bundle).unwrap();
    let d = inspected["manifest_digest"].as_str().unwrap().to_owned();
    let trust_path = base.join("trust.json");
    std::fs::write(
        &trust_path,
        serde_json::to_vec(&json!({"approved_manifests": { &d: "inst-alpha" }})).unwrap(),
    )
    .unwrap();
    Store::apply_bundle(&bundle, &trust_path, &work).unwrap();

    // Legacy expected.json omitting ALL 8 new fields must deserialize cleanly and verify!
    let legacy_json = json!({
        "manifest_digest": d,
        "expected_datasets": { "inst-alpha:memory": 1 },
        "expected_active_memories": 1,
        "allow_quarantined": false
    });
    let parsed: Expected = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(parsed.expected_graph_nodes, None);
    assert_eq!(parsed.expected_visual_assets, None);

    let store = Store::open_migration(&work).unwrap();
    let recon = store.verify_candidate(&parsed).unwrap();
    assert_eq!(recon.active_memories, 1);
    assert_eq!(recon.graph_nodes, 0);
    assert_eq!(recon.visual_assets, 0);

    // Mismatch on any new expected count must fail verification with Incomplete!
    let mut bad_expected = parsed;
    bad_expected.expected_visual_assets = Some(3);
    let err = store.verify_candidate(&bad_expected).unwrap_err();
    assert!(
        matches!(err, MigrationError::Incomplete(ref msg) if msg.contains("visual_assets mismatch")),
        "unexpected error: {err:?}"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn m4_p1_living_self_different_old_id_same_state_does_not_duplicate_version() {
    let base = tmp_dir("ls-dedup");
    let src = base.join("source");
    let bundle = base.join("bundle");
    let work = base.join("work");
    std::fs::create_dir_all(&src).unwrap();

    let profile_path = base.join("profile.json");
    std::fs::write(
        &profile_path,
        serde_json::to_vec_pretty(&sample_profile()).unwrap(),
    )
    .unwrap();

    let payload = json!({
        "state": {
            "recent_interests": ["stargazing"],
            "current_projects": [],
            "social_notes": [],
            "self_reflections": []
        },
        "pinned_keys": ["recent_interests"],
        "summary": "init"
    });
    // Two distinct rows with identical LivingSelfState should only insert 1 version!
    write_page(
        &src,
        "life.json",
        "life",
        &[
            make_row(1, "living_self", "ls-a", "global", payload.clone()),
            make_row(2, "living_self", "ls-b", "global", payload),
        ],
    );

    let inspected = Store::inspect_source(&src, &profile_path, &bundle).unwrap();
    let d = inspected["manifest_digest"].as_str().unwrap().to_owned();
    let trust_path = base.join("trust.json");
    std::fs::write(
        &trust_path,
        serde_json::to_vec(&json!({"approved_manifests": { &d: "inst-alpha" }})).unwrap(),
    )
    .unwrap();
    Store::apply_bundle(&bundle, &trust_path, &work).unwrap();

    let store = Store::open(&work).unwrap();
    assert_eq!(
        scalar::<i64>(&store, "select count(*) from persona_living_self_versions"),
        1
    );
    drop(store);
    let _ = std::fs::remove_dir_all(base);
}

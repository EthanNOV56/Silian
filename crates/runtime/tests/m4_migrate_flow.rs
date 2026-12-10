use serde_json::{Value, json};
use silian_kernel::migration::{Expected, MigrationProfile, ScopeMapping};
use silian_runtime::{migrate_apply, migrate_inspect, migrate_verify, reindex_memory_ex};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE,
    0x42, 0x60, 0x82,
];

#[test]
fn m4_runtime_migrate_inspect_apply_verify_and_fts_reindex() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("silian-m4-rt-{}-{nanos}", std::process::id()));
    let src = base.join("source");
    let bundle = base.join("bundle");
    let work = base.join("work");
    let candidate = base.join("candidate");
    std::fs::create_dir_all(src.join("pages")).unwrap();
    std::fs::create_dir_all(src.join("assets")).unwrap();
    std::fs::write(src.join("assets/ref_a.png"), TINY_PNG).unwrap();

    let mut scope_map = BTreeMap::new();
    scope_map.insert(
        "dm:101".into(),
        ScopeMapping {
            conversation_id: "onebot:rt-test:9001:private:101".into(),
            kind: "private".into(),
            peer_kind: Some("private".into()),
            peer_id: Some("101".into()),
            actor_id: Some("onebot:rt-test:101".into()),
            person_id: Some("person:user101".into()),
            members: vec!["onebot:rt-test:101".into()],
        },
    );
    let profile = MigrationProfile {
        source_instance: "inst-rt".into(),
        route_instance: "rt-test".into(),
        self_id: "9001".into(),
        timezone: "Asia/Shanghai".into(),
        tz_offset_ms: 8 * 3600 * 1000,
        scope_map,
        actor_map: BTreeMap::new(),
        owner_actors: vec![],
        allowed_datasets: vec![],
        require_frozen_boundary: true,
    };
    let profile_path = base.join("profile.json");
    std::fs::write(&profile_path, serde_json::to_vec_pretty(&profile).unwrap()).unwrap();

    std::fs::write(
        src.join("pages/memory.json"),
        serde_json::to_vec_pretty(&json!({
            "source_instance": "inst-rt",
            "dataset": "memory",
            "from": 0,
            "to": 1,
            "delete_through": 1,
            "rows": [{
                "pos": 1,
                "kind": "memory",
                "old_id": "m1",
                "rev": 1,
                "state": "active",
                "scope": "dm:101",
                "payload": {
                    "text": "User enjoys jasmine tea at dawn.",
                    "atom_type": "preference",
                    "importance_bp": 8000,
                    "disclosure_level": "private_strict"
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    std::fs::write(
        src.join("pages/visual.json"),
        serde_json::to_vec_pretty(&json!({
            "source_instance": "inst-rt",
            "dataset": "visual_assets",
            "from": 0,
            "to": 1,
            "delete_through": 1,
            "rows": [{
                "pos": 1,
                "kind": "visual_asset",
                "old_id": "va1",
                "rev": 1,
                "state": "active",
                "scope": "global",
                "payload": {
                    "asset_id": "ref_a",
                    "category": "body_3view",
                    "display_name": "Neutral Ref A",
                    "source_rel_path": "assets/ref_a.png"
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let insp_str = migrate_inspect(&src, &profile_path, &bundle).unwrap();
    let insp: Value = serde_json::from_str(&insp_str).unwrap();
    let digest = insp["manifest_digest"].as_str().unwrap().to_owned();

    let trust_path = base.join("trust.json");
    std::fs::write(
        &trust_path,
        serde_json::to_vec(&json!({"approved_manifests": { &digest: "inst-rt" }})).unwrap(),
    )
    .unwrap();

    let apply_str = migrate_apply(&bundle, &trust_path, &work).unwrap();
    let apply_val: Value = serde_json::from_str(&apply_str).unwrap();
    assert_eq!(apply_val["ok"], true);
    assert!(work.join("visual-assets/ref_a.png").is_file());

    let expect_path = base.join("expected.json");
    std::fs::write(
        &expect_path,
        serde_json::to_vec_pretty(&Expected {
            manifest_digest: Some(digest),
            expected_active_memories: Some(1),
            expected_visual_assets: Some(1),
            allow_quarantined: false,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();

    let verify_str = migrate_verify(&work, &expect_path, &candidate).unwrap();
    let verify_val: Value = serde_json::from_str(&verify_str).unwrap();
    assert_eq!(verify_val["ok"], true);
    assert_eq!(verify_val["reconciliation"]["visual_assets"], 1);
    assert!(candidate.join("visual-assets/ref_a.png").is_file());

    let fts_count = reindex_memory_ex(&candidate, None, true, false).unwrap();
    assert_eq!(fts_count, 1);

    let _ = std::fs::remove_dir_all(base);
}

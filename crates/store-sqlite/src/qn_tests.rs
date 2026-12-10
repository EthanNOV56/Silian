//! Offline acceptance tests for Phase A channel rich-and-native (`v16`):
//! - QN-01: v15 -> v16 additive migration, history/restore roundtrip, zero ALTER TABLE.
//! - QN-02: Rich outbound segments persistence (`outbound_segments`) & `prepare_outbound_for_origin`.
//! - QN-04: Inbound `Segment::Card` parsing & persistence into `events`.
//! - QN-05: Group member role sync (`sync_group_members_detailed`), `group_member_roles` & L4 `group_permission_context`.
//! - QN-06: Owner-only `/群管 开|关|状态` feature gate (`feature_gates(scope, 'qqadmin')`).

use super::*;
use rusqlite::Connection;
use silian_kernel::DecisionStore;
use silian_protocol::{
    CardRefData, ChannelAdminConfig, ChatBatchingConfig, GroupMemberInfo, GroupRole, Origin,
    OutboundSegment, Peer, PlatformMessage, Route, Segment,
};
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-qn-store-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    let c = store.db.lock().unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn route() -> Route {
    Route {
        instance: "qq-qn".into(),
        self_id: "900001".into(),
    }
}

/// QN-01: Existing v15 DB upgrades cleanly to v16 with zero ALTER TABLE, passes history::verify,
/// and survives full backup + restore roundtrip.
#[test]
fn qn_01_v15_to_v16_migration_and_restore_roundtrip() {
    let v16_sql = include_str!("v16.sql");
    assert!(
        !v16_sql.to_ascii_uppercase().contains("ALTER TABLE"),
        "v16.sql must be strictly additive (zero ALTER TABLE)"
    );

    // Build a synthetic v15 SQLite DB using v1..v15 schemas.
    let dir = temp_dir("mig");
    let db_path = dir.join("silian.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        for sql in [
            include_str!("v2.sql"),
            include_str!("v3.sql"),
            include_str!("v4.sql"),
            include_str!("v5.sql"),
            include_str!("v6.sql"),
            include_str!("v7.sql"),
            include_str!("v8.sql"),
            include_str!("v9.sql"),
            include_str!("v10.sql"),
            include_str!("v11.sql"),
            include_str!("v12.sql"),
            include_str!("v13.sql"),
            include_str!("v14.sql"),
            include_str!("v15.sql"),
        ] {
            conn.execute_batch(sql).unwrap();
        }
        let tx = conn.unchecked_transaction().unwrap();
        history::baseline(&tx).unwrap();
        tx.commit().unwrap();
        let ver: i64 = conn
            .query_row("pragma user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 15);
    }

    // Snapshot v15 backup BEFORE upgrading to v16.
    let backup_v15 = temp_dir("backup-v15");
    std::fs::copy(&db_path, backup_v15.join("silian.db")).unwrap();

    // Reopen with Store::open -> upgrades to v16.
    let store = Store::open(&dir).unwrap();
    assert_eq!(
        scalar::<i64>(&store, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    for tbl in [
        "outbound_segments",
        "group_member_roles",
        "qq_admin_config",
        "qq_admin_audits",
        "qzone_config",
        "qzone_posts_audit",
    ] {
        let exists: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select exists(select 1 from sqlite_master where type='table' and name=?1)",
                [tbl],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing v16 table {tbl}");
    }

    // Write v16 state and verify cross-version v15 backup + tail + seal -> restore roundtrip.
    let cfg = ChannelAdminConfig {
        max_mutes_per_window: 4,
        ..ChannelAdminConfig::default()
    };
    store
        .update_channel_admin_config_admin(&cfg, 10_000)
        .unwrap();
    drop(store);

    let tail_dir = temp_dir("tail");
    let tail = tail_dir.join("tail.ndjson");
    let seal = tail_dir.join("seal.json");
    let seal_json = Store::seal_memory(&dir, Some(&tail)).unwrap();
    std::fs::write(&seal, &seal_json).unwrap();

    let restore_dir = temp_dir("restore");
    let _ = std::fs::remove_dir_all(&restore_dir);
    Store::restore_memory(&restore_dir, &backup_v15, &tail, &seal).unwrap();
    let rstore = Store::open(&restore_dir).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    let (loaded, _, by) = rstore.load_channel_admin_config().unwrap();
    assert_eq!(loaded.max_mutes_per_window, 4);
    assert_eq!(by, "admin");

    drop(rstore);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(backup_v15);
    let _ = std::fs::remove_dir_all(tail_dir);
    let _ = std::fs::remove_dir_all(restore_dir);
}

/// QN-02: Rich outbound segments persist in `outbound_segments` and surface in `OutboundDispatch.segments`.
#[test]
fn qn_02_rich_outbound_segments_persist_and_prepare() {
    let dir = temp_dir("outbound");
    let store = Store::open(&dir).unwrap();
    let r = route();
    store
        .configure_onebot_route_with_access(
            r.clone(),
            &["10001".into()],
            true,
            &["10001".into()],
            &[],
            true,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    let origin = Origin {
        route: r.clone(),
        generation: 1,
    };
    store.on_connection_ready(&origin, 1_000).unwrap();
    let conv = r.conversation_id(&Peer::Private("10001".into())).0;

    let segs = vec![
        OutboundSegment::Reply {
            message_id: "12345".into(),
        },
        OutboundSegment::Text {
            text: "看看这张图".into(),
        },
        OutboundSegment::Image {
            local_path: "/tmp/silian-staging/sample.png".into(),
            mime: "image/png".into(),
            alt_text: Some("风景照".into()),
        },
    ];
    let (_mid, aid) = store
        .enqueue_rich_outbound(&conv, None, &segs, 2_000)
        .unwrap();

    let attempt = store
        .claim_outbound_for_origin(&origin, 2_001)
        .unwrap()
        .expect("should claim pending rich outbound");
    assert_eq!(attempt.action, aid);
    let dispatch = store
        .prepare_outbound_for_origin(&origin, &attempt.action, attempt.number, "echo-1", 2_002)
        .unwrap()
        .expect("should prepare dispatch");
    assert_eq!(dispatch.segments, segs);
    assert!(dispatch.text.contains("看看这张图"));
    assert!(dispatch.text.contains("[图片] 风景照"));

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// QN-04: Inbound `Segment::Card` is preserved as clean readable text in `events`.
#[test]
fn qn_04_inbound_card_segment_persisted_cleanly() {
    let dir = temp_dir("card");
    let store = Store::open(&dir).unwrap();
    let r = route();
    store
        .configure_onebot_route_with_access(
            r.clone(),
            &["10001".into()],
            true,
            &["10001".into()],
            &[],
            true,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();
    let origin = Origin {
        route: r.clone(),
        generation: 1,
    };
    store.on_connection_ready(&origin, 1_000).unwrap();

    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-card-1".into(),
                segments: vec![Segment::Card(CardRefData {
                    title: "一篇游记".into(),
                    desc: Some("周末古镇徒步".into()),
                    url: Some("https://example.com/post/42".into()),
                    app: Some("com.tencent.structmsg".into()),
                })],
                occurred_ms: 2_000,
            },
            2_000,
        )
        .unwrap();

    let view = store.begin_attempt(2_100).unwrap().expect("turn view");
    assert_eq!(view.presented.len(), 1);
    assert!(view.presented[0].contains("[分享卡片] 一篇游记"));
    assert!(view.presented[0].contains("https://example.com/post/42"));

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// QN-05 & QN-06: Group member role sync populates `group_member_roles`, projects real role into L4
/// `group_permission_context`, and `/群管 开|关|状态` toggles per-group `qqadmin` gate (owner only).
#[test]
fn qn_05_qn_06_group_role_sync_l4_context_and_qqadmin_command() {
    let dir = temp_dir("roles");
    let store = Store::open(&dir).unwrap();
    let r = route();
    let group_id = "888001";
    store
        .configure_onebot_route_with_access(
            r.clone(),
            &["10001".into()],
            true,
            &[],
            &[group_id.into()],
            false,
            0,
            ChatBatchingConfig::default(),
        )
        .unwrap();

    // Sync minimal neutral persona so `PersonaContext` is projected.
    let profile = silian_world::parse_persona_origin_toml(
        r#"
persona_id = "neutral_test"
display_name = "TestBot"
self_reference = "我"
identity_brief = "测试用中性角色"
[expression]
register = "casual"
max_sentence_chars = 60
max_paragraph_chars = 180
markdown = "none"
emoji = "sparse"
nonverbal_actions = "none"
default_tone = "自然平稳"
"#,
    )
    .unwrap();
    store
        .sync_persona_from_files(&profile, "digest-1", &[], 1_000)
        .unwrap();

    let origin = Origin {
        route: r.clone(),
        generation: 1,
    };
    store.on_connection_ready(&origin, 1_000).unwrap();

    // Sync group members: bot is Admin, 10001 is Owner, 20002 is Member.
    let members = vec![
        GroupMemberInfo {
            user_id: "900001".into(),
            role: GroupRole::Admin,
            nick: "Bot".into(),
            card: String::new(),
        },
        GroupMemberInfo {
            user_id: "10001".into(),
            role: GroupRole::Owner,
            nick: "Owner".into(),
            card: String::new(),
        },
        GroupMemberInfo {
            user_id: "20002".into(),
            role: GroupRole::Member,
            nick: "Member".into(),
            card: String::new(),
        },
    ];
    store
        .sync_group_members_detailed(&origin, group_id, &members, 1_500)
        .unwrap();

    let conv = r.conversation_id(&Peer::Group(group_id.into())).0;
    assert_eq!(
        store
            .get_group_member_role(&conv, "900001")
            .unwrap()
            .unwrap()
            .role,
        GroupRole::Admin
    );
    assert_eq!(
        store
            .get_group_member_role(&conv, "20002")
            .unwrap()
            .unwrap()
            .role,
        GroupRole::Member
    );
    assert!(!store.is_feature_enabled_for_conv(&conv, "qqadmin").unwrap());

    // Normal message from regular member while `qqadmin` gate is OFF: L4 says admin but gate not enabled.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group(group_id.into()),
                sender: "20002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-1".into(),
                segments: vec![Segment::At("900001".into()), Segment::Text("你好".into())],
                occurred_ms: 2_000,
            },
            2_000,
        )
        .unwrap();
    let v1 = store.begin_attempt(2_100).unwrap().expect("turn 1");
    let gperm1 = v1
        .persona
        .as_ref()
        .and_then(|p| p.group_permission_context.as_deref())
        .expect("group_permission_context should be injected");
    assert!(gperm1.contains("管理员"));
    assert!(gperm1.contains("普通成员"));
    assert!(gperm1.contains("尚未开启自动群管"));
    store
        .commit(&v1, &silian_kernel::CheckedDecision::silent(), 2_200)
        .unwrap();

    // Non-owner sending `/群管 开` -> stays silent & gate remains OFF.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group(group_id.into()),
                sender: "20002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-2".into(),
                segments: vec![Segment::Text("/群管 开".into())],
                occurred_ms: 3_000,
            },
            3_000,
        )
        .unwrap();
    if let Some(v_nonowner) = store.begin_attempt(3_100).unwrap() {
        store
            .commit(
                &v_nonowner,
                &silian_kernel::CheckedDecision::silent(),
                3_200,
            )
            .unwrap();
    }
    assert!(!store.is_feature_enabled_for_conv(&conv, "qqadmin").unwrap());

    // Owner sending `/群管 开` -> enables `qqadmin` gate!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group(group_id.into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-3".into(),
                segments: vec![Segment::Text("/群管 开".into())],
                occurred_ms: 4_000,
            },
            4_000,
        )
        .unwrap();
    let v_owner = store.begin_attempt(4_100).unwrap().expect("owner cmd turn");
    let commit_ref = store
        .commit(&v_owner, &silian_kernel::CheckedDecision::silent(), 4_200)
        .unwrap();
    assert!(commit_ref.action.is_some());
    assert!(store.is_feature_enabled_for_conv(&conv, "qqadmin").unwrap());

    // Next message now sees L4 enabled moderation awareness!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group(group_id.into()),
                sender: "20002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-4".into(),
                segments: vec![
                    Segment::At("900001".into()),
                    Segment::Text("再问一下".into()),
                ],
                occurred_ms: 5_000,
            },
            5_000,
        )
        .unwrap();
    let v2 = store.begin_attempt(5_100).unwrap().expect("turn 2");
    let gperm2 = v2
        .persona
        .as_ref()
        .and_then(|p| p.group_permission_context.as_deref())
        .unwrap();
    assert!(gperm2.contains("本群已开启群管"));

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

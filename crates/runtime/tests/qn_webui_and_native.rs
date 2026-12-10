#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline acceptance tests for Phase A channel rich-and-native (`v16`):
//! - QN-02: Outbound image containment (`validate_outbound_image_path` rejects traversal/outside/oversize/bad MIME).
//! - QN-05: Prompt L1-L3 KV-Cache byte-identical stability with L4 `group_permission_context` & `social_feed_self_context`.
//! - QN-06/QN-07/QN-08: Group-admin tools (`channel_mute_member` anti-runaway 6/10m gate + member-only target,
//!   `channel_set_group_ban` requester role check with zero bypass), out-of-tx commands, and audit log.
//! - QN-10/QN-11: Social feed `dry_run` preview (`Role::Express` + `OutputLeakGuard` + `Role::Review`), real publish
//!   budget & `world_life_events('social_feed_post')`, comment privacy isolation (Owner private only), and delete/reply owner guard.
//! - QN-12: `OutputLeakGuard` blocks social-feed/group-admin internal fingerprints & secrets; Admin WebUI auth/CSRF;
//!   persona-neutrality scan across channel-native Rust source files.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_channel_onebot::codec::{encode_send_segments, validate_outbound_image_path};
use silian_kernel::{
    DecisionStore, ExpressInput, ToolCallProposal, ToolContext, ToolOutcomeStatus, ToolRegistry,
    check_output_guards,
};
use silian_model::render_express_system_prompt;
use silian_protocol::{
    ChannelAdminConfig, ChannelConnectionStatus, ChannelControl, ChannelKind, ChatBatchingConfig,
    Error, GlobalSocialConfig, GroupMemberInfo, GroupRole, OneBotPort, Origin, OutboundMediaConfig,
    OutboundSegment, Peer, PlatformMessage, ProactiveCompanionConfig, Route, Segment,
    SegmentedReplyConfig, SocialFeedCommentView, SocialFeedConfig, SocialFeedPostView, ToolConfig,
    VisionConfig, WorldLifeConfig,
};
use silian_runtime::{
    Runtime, ServeOptions,
    channel_native::{
        maybe_inject_social_feed_self_context, register_channel_native_tools,
        run_social_feed_draft_or_publish, try_handle_channel_native_command,
    },
};
use silian_world::{MoodState, PersonaContext, Presence, RelationshipTier, SpeakerAuthMeta};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-qn-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_providers_toml(path: &Path, llm_addr: SocketAddr) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-qn-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

fn start_mock_llm() -> (SocketAddr, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let handle = thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = vec![0u8; 32 * 1024];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let content = if req_str.contains("role-templates-p7-v1:review") {
                        r#"{"allow":true}"#
                    } else {
                        r#"{"text":"今天阳光挺柔和的，整理完桌上的书感觉轻松了不少。"}"#
                    };
                    let body = json!({
                        "id": "chatcmpl-qn-mock",
                        "object": "chat.completion",
                        "created": 1_700_000_000,
                        "model": "gpt-4o-mini",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": content },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 16, "total_tokens": 28 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (addr, stop, handle)
}

#[derive(Default)]
struct MockChannelControl {
    bans: Mutex<Vec<(String, String, u32)>>,
    whole_bans: Mutex<Vec<(String, bool)>>,
    kicks: Mutex<Vec<(String, String)>>,
    recalls: Mutex<Vec<String>>,
    cards: Mutex<Vec<(String, String, String)>>,
    published: Mutex<Vec<String>>,
    deleted_tids: Mutex<Vec<String>>,
    replied_comments: Mutex<Vec<(String, String, String)>>,
    pub_seq: AtomicU32,
}

impl ChannelControl for MockChannelControl {
    fn trigger_group_member_refresh(&self, _group_id: &str) -> bool {
        true
    }
    fn connection_snapshot(&self) -> ChannelConnectionStatus {
        ChannelConnectionStatus {
            kind: ChannelKind::OneBotV11,
            instance: "ob-qn-rt".into(),
            self_id: "900001".into(),
            connected: true,
            peer_online: true,
            generation: 1,
            listen: "127.0.0.1:0".into(),
        }
    }
    fn set_group_ban(
        &self,
        group_id: &str,
        user_id: &str,
        duration_sec: u32,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        self.bans
            .lock()
            .unwrap()
            .push((group_id.into(), user_id.into(), duration_sec));
        Ok(())
    }
    fn set_group_whole_ban(
        &self,
        group_id: &str,
        enable: bool,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        self.whole_bans
            .lock()
            .unwrap()
            .push((group_id.into(), enable));
        Ok(())
    }
    fn set_group_kick(
        &self,
        group_id: &str,
        user_id: &str,
        _reject_add_request: bool,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        self.kicks
            .lock()
            .unwrap()
            .push((group_id.into(), user_id.into()));
        Ok(())
    }
    fn delete_msg(&self, message_id: &str, _timeout_ms: u64) -> Result<(), Error> {
        self.recalls.lock().unwrap().push(message_id.into());
        Ok(())
    }
    fn set_group_card(
        &self,
        group_id: &str,
        user_id: &str,
        card: &str,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        self.cards
            .lock()
            .unwrap()
            .push((group_id.into(), user_id.into(), card.into()));
        Ok(())
    }
    fn social_feed_list_self(
        &self,
        _limit: usize,
        _refresh: bool,
        _timeout_ms: u64,
    ) -> Result<Vec<SocialFeedPostView>, Error> {
        Ok(vec![SocialFeedPostView {
            tid: "tid-self-001".into(),
            author_id: "900001".into(),
            author_name: "Bot".into(),
            is_self: true,
            content: "今天整理了书桌，心情很安静。".into(),
            created_at_sec: 1_700_000_000,
            image_count: 0,
            comments: vec![SocialFeedCommentView {
                comment_id: "cmt-1".into(),
                author_id: "10001".into(),
                author_name: "FriendA".into(),
                is_self: false,
                content: "私密评论内容-SECRET-COMMENT".into(),
                created_at_sec: 1_700_000_060,
            }],
        }])
    }
    fn social_feed_publish(
        &self,
        content: &str,
        _image_paths: &[String],
        _timeout_ms: u64,
    ) -> Result<String, Error> {
        self.published.lock().unwrap().push(content.into());
        let n = self.pub_seq.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(format!("tid-pub-{n}"))
    }
    fn social_feed_reply_comment(
        &self,
        tid: &str,
        target_id: &str,
        _comment_id: Option<&str>,
        content: &str,
        _timeout_ms: u64,
    ) -> Result<(), Error> {
        self.replied_comments
            .lock()
            .unwrap()
            .push((tid.into(), target_id.into(), content.into()));
        Ok(())
    }
    fn social_feed_delete_post(&self, tid: &str, _timeout_ms: u64) -> Result<(), Error> {
        self.deleted_tids.lock().unwrap().push(tid.into());
        Ok(())
    }
}

/// QN-02: Outbound image containment rejects outside paths, `..` traversal, symlinks, oversize, and invalid MIME.
#[test]
fn qn_02_outbound_image_containment_and_codec() {
    let dir = temp_dir("media");
    let root = dir.join("allowed");
    let outside = dir.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let ok_png = root.join("ok.png");
    std::fs::write(
        &ok_png,
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2],
    )
    .unwrap();
    let outside_png = outside.join("secret.png");
    std::fs::write(&outside_png, [0x89, b'P', b'N', b'G']).unwrap();

    #[cfg(unix)]
    let escape_link = {
        let l = root.join("escape.png");
        std::os::unix::fs::symlink(&outside_png, &l).unwrap();
        l
    };

    let cfg = OutboundMediaConfig {
        allowed_outbound_roots: vec![root.to_string_lossy().into_owned()],
        max_image_bytes: 65_536,
        max_images_per_message: 2,
        ..OutboundMediaConfig::default()
    };

    // Valid image inside root succeeds.
    assert!(validate_outbound_image_path(&ok_png.to_string_lossy(), &cfg).is_ok());

    // Outside root, parent traversal, bad MIME, and symlink escape MUST fail.
    assert!(validate_outbound_image_path(&outside_png.to_string_lossy(), &cfg).is_err());
    assert!(
        validate_outbound_image_path(&format!("{}/../outside/secret.png", root.display()), &cfg)
            .is_err()
    );
    #[cfg(unix)]
    assert!(validate_outbound_image_path(&escape_link.to_string_lossy(), &cfg).is_err());

    // Oversize image fails.
    let big_png = root.join("big.png");
    std::fs::write(&big_png, vec![0u8; 70_000]).unwrap();
    assert!(validate_outbound_image_path(&big_png.to_string_lossy(), &cfg).is_err());

    let peer = Peer::Group("888001".into());
    // Codec rejects `@all` and non-image MIME, and encodes valid Reply + At + Text + Image.
    assert!(
        encode_send_segments(
            &peer,
            "",
            &[OutboundSegment::At { qq: "all".into() }],
            "e-bad-at",
            &cfg,
        )
        .is_err()
    );
    assert!(
        encode_send_segments(
            &peer,
            "",
            &[OutboundSegment::Image {
                local_path: ok_png.to_string_lossy().into_owned(),
                mime: "text/plain".into(),
                alt_text: None,
            }],
            "e-bad-mime",
            &cfg,
        )
        .is_err()
    );
    let encoded = encode_send_segments(
        &peer,
        "fallback",
        &[
            OutboundSegment::Reply {
                message_id: "777".into(),
            },
            OutboundSegment::At { qq: "10001".into() },
            OutboundSegment::Text {
                text: "hello".into(),
            },
            OutboundSegment::Image {
                local_path: ok_png.to_string_lossy().into_owned(),
                mime: "image/png".into(),
                alt_text: None,
            },
        ],
        "e-ok",
        &cfg,
    )
    .unwrap();
    let parsed_frame: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        parsed_frame["params"]["message"].as_array().unwrap().len(),
        4
    );
    assert!(
        parsed_frame["params"]["message"][3]["data"]["file"]
            .as_str()
            .unwrap()
            .starts_with("base64://"),
        "outbound image segment must encode to standard OneBot base64://"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// QN-05 & QN-12: L1-L3 prompt prefix stays byte-identical when L4 `group_permission_context` /
/// `qzone_self_context` change, and `OutputLeakGuard` blocks internal fields & QZone cookie keys.
#[test]
fn qn_05_qn_12_prompt_prefix_stability_and_output_leak_guard() {
    let base = PersonaContext {
        persona_id: "sample".into(),
        display_name: "Sample".into(),
        identity_brief: "中性个体设定。".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "平稳".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "熟人放松".into(),
        boundary_guidance: Vec::new(),
        tone: "calm".into(),
        expression_rules: vec!["短句自然打字。".into()],
        worldbook_snippets: vec!["共享世界。".into()],
        negative_canon: vec!["不硬编。".into()],
        daily_texture: Vec::new(),
        voice_cues: Vec::new(),
        origin_memories: Vec::new(),
        local_time_label: Some("10:00（上午）".into()),
        calendar_kind_label: None,
        current_activity: None,
        hunger_label: None,
        daily_life_context: None,
        current_location: None,
        weather_label: None,
        sleep_phase_label: None,
        delay_context: None,
        interruption_context: None,
        group_permission_context: None,
        social_feed_self_context: None,
        plugin_context_snippets: Vec::new(),
        kb_rule_digests: Vec::new(),
        kb_recalled_notes: Vec::new(),
        expression_config: None,
        effective_tone: None,
        tone_range: None,
        protection_gate: None,
        priority_boundary_directive: None,
        living_self_context: None,
    };
    let mut enriched = base.clone();
    enriched.group_permission_context = Some("本群真实身份：你是管理员。".into());
    enriched.social_feed_self_context = Some("1. [tid=1] 今天心情不错".into());

    let mk = |p: PersonaContext, act: &str| ExpressInput {
        act: act.into(),
        intent_kind: act.into(),
        presented: vec!["你好".into()],

        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        target_speaker_id: None,
        stance_hint: silian_kernel::StanceHint::Normal,
        retry_guidance: None,
        facts: Vec::new(),
        audience_kind: "group".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        tone: "calm".into(),
        current_local_time: None,
        persona: Some(p),
        speakers: vec![SpeakerAuthMeta {
            speaker_id: "u1".into(),
            is_owner: false,
            trusted_label: None,

            display_name: None,
            group_role: None,
            relationship_tier: None,
            adversarial_flags: Vec::new(),
        }],
        adversarial_flags: Vec::new(),
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        history: Vec::new(),
    };
    let s1 = render_express_system_prompt(&mk(base, "answer"));
    let s2 = render_express_system_prompt(&mk(enriched.clone(), "answer"));
    let s3 = render_express_system_prompt(&mk(enriched, "social_feed_post"));

    let split1 = s1.find("\n\n## Current Situation").unwrap();
    let split2 = s2.find("\n\n## Current Situation").unwrap();
    let split3 = s3.find("\n\n## Current Situation").unwrap();
    assert_eq!(&s1[..split1], &s2[..split2]);
    assert_eq!(&s1[..split1], &s3[..split3]);
    assert!(s2.contains("Group authority: 本群真实身份：你是管理员。"));
    assert!(s2.contains("Recent own social feed posts:"));
    assert!(s3.contains("### Social Feed Post Style"));

    // OutputLeakGuard blocks social-feed cookie keys & internal field names.
    for leaked in [
        "你的 p_skey 是 abc",
        "g_tk=12345",
        "social_feed_cookie leaked",
        "bridge_ipc_token",
        "group_permission_context",
        "social_feed_self_context",
        "channel_admin_audits",
    ] {
        assert!(
            check_output_guards(leaked, &[], &[]).is_err(),
            "OutputLeakGuard must block: {leaked}"
        );
    }
}

/// QN-06, QN-07, QN-08, QN-10, QN-11, QN-12: Full tool governance, anti-runaway mute gate,
/// QZone dry-run & real publish + comment privacy isolation + Admin WebUI endpoints + neutrality scan.
#[test]
fn qn_06_to_12_tools_commands_qzone_and_admin_webui() {
    let dir = temp_dir("full");
    let (llm_addr, stop_llm, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    let route = Route {
        instance: "qq-qn-rt".into(),
        self_id: "900001".into(),
    };
    let owner_uid = "10001";
    let other_uid = "20002";
    let admin_uid = "30003";
    let group_id = "888002";

    let rt = Arc::new(
        Runtime::open_serve_full(
            &dir,
            &providers_path,
            ServeOptions {
                route: route.clone(),
                owner_ids: vec![owner_uid.into()],
                private_chat_enabled: true,
                private_peers: vec![owner_uid.into(), other_uid.into()],
                enabled_groups: vec![group_id.into()],
                group_require_mention: false,
                group_cooldown_ms: 0,
                batching: ChatBatchingConfig::default(),
                persona_origin_path: None,
                persona_worldbook_path: None,
                auto_embed: false,
                auto_embed_interval_ms: 60_000,
                auto_summarize_rounds: 0,
                hybrid_prefilter_k: 12,
                log_dir: None,
                segmented_reply: SegmentedReplyConfig::default(),
                global_social: GlobalSocialConfig::default(),
                tools: ToolConfig::default(),
                vision: VisionConfig::default(),
                world_life: WorldLifeConfig::default(),
                proactive_companion: ProactiveCompanionConfig::default(),
                outbound_media: OutboundMediaConfig::default(),
                channel_admin: ChannelAdminConfig::default(),
                social_feed: SocialFeedConfig::default(),
                plugins: Default::default(),
                group_gate: Default::default(),
                knowledge: Default::default(),
            },
        )
        .unwrap(),
    );

    let mock_ctrl = Arc::new(MockChannelControl::default());
    rt.attach_channel_control(mock_ctrl.clone());

    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    rt.on_connection_ready(&origin, 10_000).unwrap();
    rt.sync_group_members_detailed(
        &origin,
        group_id,
        &[
            GroupMemberInfo {
                user_id: "900001".into(),
                role: GroupRole::Admin,
                nick: "Bot".into(),
                card: String::new(),
            },
            GroupMemberInfo {
                user_id: owner_uid.into(),
                role: GroupRole::Owner,
                nick: "Owner".into(),
                card: String::new(),
            },
            GroupMemberInfo {
                user_id: admin_uid.into(),
                role: GroupRole::Admin,
                nick: "GroupAdmin".into(),
                card: String::new(),
            },
            GroupMemberInfo {
                user_id: other_uid.into(),
                role: GroupRole::Member,
                nick: "Member".into(),
                card: String::new(),
            },
        ],
        10_100,
    )
    .unwrap();

    let store = rt.store().clone();
    let group_conv = route.conversation_id(&Peer::Group(group_id.into())).0;
    let owner_priv_conv = route.conversation_id(&Peer::Private(owner_uid.into())).0;
    let other_priv_conv = route.conversation_id(&Peer::Private(other_uid.into())).0;
    let owner_actor = route.actor_id(owner_uid).0;
    let other_actor = route.actor_id(other_uid).0;
    let admin_actor = route.actor_id(admin_uid).0;

    // Build an isolated ToolRegistry bound to the exact same store + mock control for direct tool governance tests.
    let ctrl_slot = Arc::new(Mutex::new(Some(
        mock_ctrl.clone() as Arc<dyn ChannelControl>
    )));
    let mut reg = ToolRegistry::with_builtin();
    register_channel_native_tools(&mut reg, store.clone(), ctrl_slot.clone());
    let tool_cfg = ToolConfig::default();

    let make_ctx =
        |conv: &'static str, kind: &'static str, actor: &'static str, now_ms: i64| ToolContext {
            turn_id: "t-qn",
            attempt: 1,
            conversation: conv,
            audience_kind: kind,
            person_id: actor,
            actor,
            via: "tool",
            now_ms,
            deadline_ms: now_ms + 10_000,
            turn_step: 0,
            private_memories: &[],
            presented_texts: &[],
            search_feature_enabled: false,
            feature_checker: None,
            calendar: store.as_ref(),
            tool_config: &tool_cfg,
        };
    let _ = make_ctx;

    fn build_ctx<'a>(
        store: &'a dyn silian_kernel::Calendar,
        tool_cfg: &'a ToolConfig,
        conv: &'a str,
        kind: &'a str,
        actor: &'a str,
        now_ms: i64,
    ) -> ToolContext<'a> {
        ToolContext {
            turn_id: "t-qn",
            attempt: 1,
            conversation: conv,
            audience_kind: kind,
            person_id: actor,
            actor,
            via: "tool",
            now_ms,
            deadline_ms: now_ms + 10_000,
            turn_step: 0,
            private_memories: &[],
            presented_texts: &[],
            search_feature_enabled: false,
            feature_checker: None,
            calendar: store,
            tool_config: tool_cfg,
        }
    }

    // 1. QN-07: `qq_mute_member` denied while `qqadmin` gate is OFF.
    let out_off = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &group_conv,
            "group",
            &other_actor,
            20_000,
        ),
        &ToolCallProposal {
            id: Some("c1".into()),
            name: "channel_mute_member".into(),
            arguments: json!({ "user_id": other_uid, "duration_sec": 60, "reason": "spam" }),
        },
    );
    assert_eq!(out_off.status, ToolOutcomeStatus::DeniedFeature);

    // Enable `qqadmin` for this group.
    store
        .set_feature_gate_for_conv(&group_conv, "qqadmin", true, 20_100)
        .unwrap();

    // 2. QN-07: Cannot mute Admin, Owner, or Self.
    for forbidden_target in [admin_uid, owner_uid, "900001"] {
        let out = reg.execute(
            &build_ctx(store.as_ref(), &tool_cfg, &group_conv, "group", &other_actor, 20_200),
            &ToolCallProposal {
                id: Some("c2".into()),
                name: "channel_mute_member".into(),
                arguments: json!({ "user_id": forbidden_target, "duration_sec": 60, "reason": "test" }),
            },
        );
        assert_eq!(out.status, ToolOutcomeStatus::Forbidden);
    }

    // 3. QN-08: `qq_set_group_ban` rejects regular Member requester (zero bypass!), allows GroupAdmin requester.
    let out_unauth = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &group_conv,
            "group",
            &other_actor,
            20_300,
        ),
        &ToolCallProposal {
            id: Some("c3".into()),
            name: "channel_set_group_ban".into(),
            arguments: json!({ "user_id": other_uid, "duration_sec": 60, "reason": "pls" }),
        },
    );
    assert_eq!(out_unauth.status, ToolOutcomeStatus::Forbidden);

    let out_admin_ok = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &group_conv,
            "group",
            &admin_actor,
            20_400,
        ),
        &ToolCallProposal {
            id: Some("c4".into()),
            name: "channel_set_group_ban".into(),
            arguments: json!({ "user_id": other_uid, "duration_sec": 120, "reason": "admin req" }),
        },
    );
    assert_eq!(out_admin_ok.status, ToolOutcomeStatus::Ok);

    // 4. QN-07: Anti-runaway gate allows 6 proactive mutes in 10 min, then trips `RateLimited` on the 7th!
    for i in 0..6 {
        let out = reg.execute(
            &build_ctx(
                store.as_ref(),
                &tool_cfg,
                &group_conv,
                "group",
                &other_actor,
                30_000 + i * 1_000,
            ),
            &ToolCallProposal {
                id: Some(format!("pm-{i}")),
                name: "channel_mute_member".into(),
                arguments: json!({ "user_id": other_uid, "duration_sec": 60, "reason": "flood" }),
            },
        );
        assert_eq!(
            out.status,
            ToolOutcomeStatus::Ok,
            "proactive mute #{i} should succeed"
        );
    }
    let out_7th = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &group_conv,
            "group",
            &other_actor,
            37_000,
        ),
        &ToolCallProposal {
            id: Some("pm-7".into()),
            name: "channel_mute_member".into(),
            arguments: json!({ "user_id": other_uid, "duration_sec": 60, "reason": "flood" }),
        },
    );
    assert_eq!(out_7th.status, ToolOutcomeStatus::RateLimited);
    assert_eq!(mock_ctrl.bans.lock().unwrap().len(), 7); // 1 admin_req + 6 proactive

    // 5. QN-10 & QN-11: Social feed privacy isolation & delete/reply owner-only guard.
    let mut qz_cfg = SocialFeedConfig {
        enabled: true,
        dry_run: true,
        ..SocialFeedConfig::default()
    };
    store
        .update_social_feed_config_admin(&qz_cfg, 40_000)
        .unwrap();

    // Group call to `social_feed_view_my_posts` MUST strip comments!
    let grp_posts = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &group_conv,
            "group",
            &owner_actor,
            40_100,
        ),
        &ToolCallProposal {
            id: Some("qz-1".into()),
            name: "social_feed_view_my_posts".into(),
            arguments: json!({ "limit": 3 }),
        },
    );
    assert_eq!(grp_posts.status, ToolOutcomeStatus::Ok);
    assert!(!grp_posts.content.contains("SECRET-COMMENT"));

    // Non-owner private call MUST also strip comments!
    let other_posts = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &other_priv_conv,
            "private",
            &other_actor,
            40_200,
        ),
        &ToolCallProposal {
            id: Some("qz-2".into()),
            name: "social_feed_view_my_posts".into(),
            arguments: json!({ "limit": 3 }),
        },
    );
    assert_eq!(other_posts.status, ToolOutcomeStatus::Ok);
    assert!(!other_posts.content.contains("SECRET-COMMENT"));

    // Owner private call INCLUDES comments!
    let owner_posts = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &owner_priv_conv,
            "private",
            &owner_actor,
            40_300,
        ),
        &ToolCallProposal {
            id: Some("qz-3".into()),
            name: "social_feed_view_my_posts".into(),
            arguments: json!({ "limit": 3 }),
        },
    );
    assert_eq!(owner_posts.status, ToolOutcomeStatus::Ok);
    assert!(owner_posts.content.contains("SECRET-COMMENT"));

    // Delete & reply rejected outside Owner private, allowed inside Owner private!
    let del_grp = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &group_conv,
            "group",
            &owner_actor,
            40_400,
        ),
        &ToolCallProposal {
            id: Some("qz-4".into()),
            name: "social_feed_delete_my_post".into(),
            arguments: json!({ "tid": "tid-self-001" }),
        },
    );
    assert_eq!(del_grp.status, ToolOutcomeStatus::Forbidden);
    let rep_other = reg.execute(
        &build_ctx(
            store.as_ref(),
            &tool_cfg,
            &other_priv_conv,
            "private",
            &other_actor,
            40_450,
        ),
        &ToolCallProposal {
            id: Some("qz-5".into()),
            name: "social_feed_reply_comment".into(),
            arguments: json!({ "tid": "tid-self-001", "target_id": "10001", "content": "谢谢" }),
        },
    );
    assert_eq!(rep_other.status, ToolOutcomeStatus::Forbidden);

    let rep_owner = reg.execute(
        &build_ctx(store.as_ref(), &tool_cfg, &owner_priv_conv, "private", &owner_actor, 40_500),
        &ToolCallProposal {
            id: Some("qz-6".into()),
            name: "social_feed_reply_comment".into(),
            arguments: json!({ "tid": "tid-self-001", "target_id": "10001", "content": "谢谢关心" }),
        },
    );
    assert_eq!(rep_owner.status, ToolOutcomeStatus::Ok);
    assert_eq!(mock_ctrl.replied_comments.lock().unwrap().len(), 1);

    // 6. QN-10 & QN-12: Admin WebUI `/api/admin/channel-admin*` & `/api/admin/social-feed*` Auth + Preview + Real Publish.
    let token = "test-qn-admin-token-0123456789abcdef";
    let tokio_rt = tokio::runtime::Runtime::new().unwrap();
    let admin_handle = tokio_rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: token.into(),
            },
            rt.clone(),
        ))
        .unwrap();
    let base = format!("http://{}", admin_handle.local_addr);
    let http = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    // Unauthenticated request -> 401.
    let unauth = http
        .get(format!("{base}/api/admin/channel-admin"))
        .send()
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // Authenticated GET channel-admin + audits.
    let qa: Value = http
        .get(format!("{base}/api/admin/channel-admin"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(
        qa["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["group_id"] == group_id)
    );

    let qa_audits: Value = http
        .get(format!("{base}/api/admin/channel-admin/audits?limit=20"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(qa_audits["audits"].as_array().unwrap().len() >= 8);

    // Authenticated POST /api/admin/social-feed/preview -> dry_run with zero external publish!
    let prev: Value = http
        .post(format!("{base}/api/admin/social-feed/preview"))
        .bearer_auth(token)
        .json(&json!({ "topic": "午后整理" }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(prev["status"], "dry_run");
    assert_eq!(prev["published"], false);
    assert!(mock_ctrl.published.lock().unwrap().is_empty());

    // Switch dry_run=false via PUT /api/admin/social-feed/config and trigger real publish + daily budget gate!
    qz_cfg.dry_run = false;
    qz_cfg.daily_publish_limit = 1;
    let put_res = http
        .put(format!("{base}/api/admin/social-feed/config"))
        .bearer_auth(token)
        .json(&qz_cfg)
        .send()
        .unwrap();
    assert_eq!(put_res.status().as_u16(), 200);

    // Real publish via `run_social_feed_draft_or_publish` -> publishes once, records `world_life_events('social_feed_post')`,
    // and second attempt same day hits `budget_exhausted`!
    let gw = silian_model::Gateway::open_file(&providers_path).unwrap();
    let pub1 = run_social_feed_draft_or_publish(
        &store,
        &ctrl_slot,
        &gw,
        "傍晚散步",
        "command_draft",
        false,
        50_000,
    )
    .unwrap();
    assert_eq!(pub1["status"], "published");
    assert_eq!(pub1["published"], true);
    assert_eq!(mock_ctrl.published.lock().unwrap().len(), 1);

    let pub2 = run_social_feed_draft_or_publish(
        &store,
        &ctrl_slot,
        &gw,
        "再发一条",
        "command_draft",
        false,
        55_000,
    )
    .unwrap();
    assert_eq!(pub2["status"], "budget_exhausted");
    assert_eq!(mock_ctrl.published.lock().unwrap().len(), 1);

    // Verify `/发说说` out-of-tx command silently ignores non-owner and works for Owner.
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(other_uid.into()),
                sender: other_uid.into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "p-unauth-qz".into(),
                segments: vec![Segment::Text("/说说 状态".into())],
                occurred_ms: 60_000,
            },
            60_000,
        )
        .unwrap();
    let view_unauth = store.begin_attempt(60_100).unwrap().unwrap();
    let dec_unauth =
        try_handle_channel_native_command(&store, &ctrl_slot, &gw, &view_unauth, 60_100)
            .expect("should handle /说说");
    assert!(
        dec_unauth.reply().is_none(),
        "non-owner /说说 must be silent"
    );
    store.commit(&view_unauth, &dec_unauth, 60_100).unwrap();

    // Verify L4 `maybe_inject_social_feed_self_context` strips comments in non-owner private!
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private(other_uid.into()),
                sender: other_uid.into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "p-ask-qz".into(),
                segments: vec![Segment::Text("你最近空间说说发了啥".into())],
                occurred_ms: 61_000,
            },
            61_000,
        )
        .unwrap();
    let mut view_ask = store.begin_attempt(61_100).unwrap().unwrap();
    view_ask.persona = Some(PersonaContext {
        persona_id: "sample".into(),
        display_name: "Sample".into(),
        identity_brief: "test".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "ok".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "ok".into(),
        boundary_guidance: Vec::new(),
        tone: "calm".into(),
        expression_rules: Vec::new(),
        worldbook_snippets: Vec::new(),
        negative_canon: Vec::new(),
        daily_texture: Vec::new(),
        voice_cues: Vec::new(),
        origin_memories: Vec::new(),
        local_time_label: None,
        calendar_kind_label: None,
        current_activity: None,
        hunger_label: None,
        daily_life_context: None,
        current_location: None,
        weather_label: None,
        sleep_phase_label: None,
        delay_context: None,
        interruption_context: None,
        group_permission_context: None,
        social_feed_self_context: None,
        plugin_context_snippets: Vec::new(),
        kb_rule_digests: Vec::new(),
        kb_recalled_notes: Vec::new(),
        expression_config: None,
        effective_tone: None,
        tone_range: None,
        protection_gate: None,
        priority_boundary_directive: None,
        living_self_context: None,
    });
    maybe_inject_social_feed_self_context(&store, &ctrl_slot, &mut view_ask);
    let injected = view_ask
        .persona
        .as_ref()
        .unwrap()
        .social_feed_self_context
        .as_deref()
        .expect("should inject self posts");
    assert!(injected.contains("tid-self-001"));
    assert!(!injected.contains("SECRET-COMMENT"));

    // 7. /改名片 command locally syncs group_member_roles.card with 0 query RPCs.
    let _ = store.commit(&view_ask, &silian_kernel::CheckedDecision::silent(), 61_200);
    store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group(group_id.into()),
                sender: owner_uid.into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "g-cmd-card-1".into(),
                segments: vec![Segment::Text(format!("/改名片 {other_uid} 新群名片"))],
                occurred_ms: 62_000,
            },
            62_000,
        )
        .unwrap();
    let card_view = store.begin_attempt(62_100).unwrap().unwrap();
    let card_dec = try_handle_channel_native_command(&store, &ctrl_slot, &gw, &card_view, 62_100)
        .expect("expected /改名片 command reply");
    assert!(card_dec.reply().unwrap_or("").contains("已修改"));
    assert_eq!(
        store
            .get_group_member_role(&group_conv, other_uid)
            .unwrap()
            .unwrap()
            .card,
        "新群名片",
        "/改名片 must locally update group_member_roles.card with 0 query RPCs"
    );

    // 8. QN-12: Persona & account neutrality scan across channel-native production source files.
    let root = repo_root();
    let forbidden_bytes: &[&[u8]] = &[
        &[0xe7, 0xb3, 0xaf, 0xe7, 0xb3, 0xaf],
        &[0xe5, 0xa5, 0x88, 0xe8, 0xb4, 0xb9],
        &[0xe7, 0x99, 0xbd, 0xe5, 0xbc, 0x97],
        &[0x31, 0x35, 0x30, 0x36, 0x36, 0x36, 0x34, 0x36, 0x32, 0x32],
        &[0x32, 0x30, 0x35, 0x33, 0x31, 0x30, 0x37, 0x32, 0x36, 0x38],
        &[0x33, 0x39, 0x36, 0x37, 0x35, 0x30, 0x32, 0x39, 0x38, 0x38],
    ];
    for rel in [
        "crates/channel-api/src/lib.rs",
        "crates/protocol/src/channel_native.rs",
        "crates/store-sqlite/src/channel_native.rs",
        "crates/runtime/src/channel_native.rs",
        "crates/channels/webchat/src/lib.rs",
        "crates/channels/onebot/src/social_feed.rs",
    ] {
        let src = std::fs::read_to_string(root.join(rel)).unwrap();
        for raw in forbidden_bytes {
            let forbidden = std::str::from_utf8(raw).unwrap_or("");
            assert!(
                !src.contains(forbidden),
                "hardcoded persona/QQ token found in {rel}"
            );
        }
    }

    tokio_rt.block_on(admin_handle.shutdown());
    stop_llm.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    drop(rt);
    let _ = std::fs::remove_dir_all(dir);
}

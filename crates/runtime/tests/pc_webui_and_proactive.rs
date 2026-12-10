#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline acceptance tests for Phase 2 `proactive-companion` (`v15`):
//! - PC-04: Express L1-L3 KV-Cache prefix byte-stability for `act == "proactive_share"`
//! - PC-08: Admin WebUI Tab 10 (`/api/admin/proactive-companion*`) Auth/CSRF, config hot update,
//!   candidate creation, loopback mock-LLM Shadow step, cancellation, and zero QQ hardcoding scan.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_kernel::ExpressInput;
use silian_model::render_express_system_prompt;
use silian_protocol::{
    ChannelIngress, GlobalSocialConfig, OneBotPort, Origin, Peer, PlatformMessage,
    ProactiveCompanionConfig, Route, Segment, SegmentedReplyConfig, ToolConfig, VisionConfig,
    WorldLifeConfig,
};
use silian_runtime::{Runtime, ServeOptions};
use silian_world::{MoodState, PersonaContext, Presence, RelationshipTier, SpeakerAuthMeta};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
        "silian-pc-rt-{tag}-{}",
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
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-pc-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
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
                        r#"{"text":"刚把笔记理完，顺口问下你今天忙完没？"}"#
                    };
                    let body = json!({
                        "id": "chatcmpl-pc-mock",
                        "choices": [{
                            "message": { "role": "assistant", "content": content },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 50, "completion_tokens": 20, "total_tokens": 70 }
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

#[test]
fn pc_04_proactive_express_keeps_l1_l3_prefix_byte_identical() {
    let p = PersonaContext {
        persona_id: "neutral_pc".into(),
        display_name: "Neutral".into(),
        identity_brief: "称呼：Neutral".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "平稳".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "熟人放松".into(),
        boundary_guidance: Vec::new(),
        tone: "warm".into(),
        expression_rules: vec!["短句自然打字".into()],
        worldbook_snippets: vec!["共用时钟".into()],
        negative_canon: vec!["不硬编".into()],
        daily_texture: vec!["理笔记".into()],
        voice_cues: vec!["短句".into()],
        origin_memories: vec!["记着承诺".into()],
        local_time_label: Some("14:30（下午）".into()),
        calendar_kind_label: None,
        current_activity: None,
        hunger_label: None,
        daily_life_context: None,
        current_location: Some("家里书房（室内）".into()),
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
    let speakers = vec![SpeakerAuthMeta {
        speaker_id: "u1".into(),
        is_owner: false,
        trusted_label: None,

        display_name: None,
        group_role: None,
        relationship_tier: None,
        adversarial_flags: Vec::new(),
    }];
    let normal = render_express_system_prompt(&ExpressInput {
        act: "answer".into(),
        intent_kind: "answer".into(),
        presented: vec!["在吗".into()],

        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        target_speaker_id: None,
        stance_hint: silian_kernel::StanceHint::Normal,
        retry_guidance: None,
        facts: vec![],
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        tone: "warm".into(),
        current_local_time: None,
        persona: Some(p.clone()),
        speakers: speakers.clone(),
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        history: vec![],
    });
    let proactive = render_express_system_prompt(&ExpressInput {
        act: "proactive_share".into(),
        intent_kind: "follow_up".into(),
        presented: vec!["主动发起主题：关心面试".into()],

        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        target_speaker_id: None,
        stance_hint: silian_kernel::StanceHint::Normal,
        retry_guidance: None,
        facts: vec!["对方昨天说今天面试".into()],
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        tone: "warm".into(),
        current_local_time: None,
        persona: Some(p),
        speakers,
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        history: vec![],
    });
    let i1 = normal.find("\n\n## Current Situation").unwrap();
    let i2 = proactive.find("\n\n## Current Situation").unwrap();
    assert_eq!(&normal[..i1], &proactive[..i2]);
    assert!(proactive.contains("### Proactive Message Style"));
}

#[test]
fn pc_08_admin_webui_proactive_api_shadow_step_and_account_neutrality() {
    let root = repo_root();
    let dir = temp_dir("pc08-webui");
    let (llm_addr, stop_llm, llm_handle) = start_mock_llm();
    let prov_path = dir.join("providers.toml");
    write_providers_toml(&prov_path, llm_addr);

    let route = Route {
        instance: "pc-admin".into(),
        self_id: "90099".into(),
    };
    let runtime = Arc::new(
        Runtime::open_serve_full(
            &dir,
            &prov_path,
            ServeOptions {
                route: route.clone(),
                owner_ids: vec!["10001".into()],
                private_chat_enabled: true,
                private_peers: vec!["10001".into()],
                enabled_groups: vec![],
                group_require_mention: true,
                group_cooldown_ms: 0,
                batching: Default::default(),
                persona_origin_path: Some(root.join("personas/example/persona_origin.toml")),
                persona_worldbook_path: Some(root.join("personas/example/worldbook.toml")),
                auto_embed: false,
                auto_embed_interval_ms: 60_000,
                auto_summarize_rounds: 0,
                hybrid_prefilter_k: 24,
                log_dir: None,
                segmented_reply: SegmentedReplyConfig::default(),
                global_social: GlobalSocialConfig::default(),
                tools: ToolConfig::default(),
                vision: VisionConfig::default(),
                world_life: WorldLifeConfig::default(),
                proactive_companion: ProactiveCompanionConfig::default(),
                outbound_media: Default::default(),
                channel_admin: Default::default(),
                social_feed: Default::default(),
                plugins: Default::default(),
                group_gate: Default::default(),
                knowledge: Default::default(),
            },
        )
        .unwrap(),
    );

    // Seed private conversation for 10001 via OneBotPort.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let orig = Origin {
        route,
        generation: 1,
    };
    runtime
        .on_connection_ready(&orig, now_ms - 3_600_000)
        .unwrap();
    runtime
        .receive_platform(
            &orig,
            PlatformMessage {
                peer: Peer::Private("10001".into()),
                sender: "10001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "seed-1".into(),
                occurred_ms: now_ms - 3_600_000,
                segments: vec![Segment::Text("你好".into())],
            },
        )
        .unwrap();
    // Wait briefly so background worker settles the seed turn (or mark settled via API).
    thread::sleep(Duration::from_millis(250));

    let rt = tokio::runtime::Runtime::new().unwrap();
    let token = "pc-admin-secret-token-0123456789";
    let admin = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: token.into(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let base = format!("http://{}", admin.local_addr);
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    // 1. Unauthenticated -> 401.
    assert_eq!(
        client
            .get(format!("{base}/api/admin/proactive-companion"))
            .send()
            .unwrap()
            .status(),
        401
    );

    // 2. PUT config to enable shadow mode for 10001 (disable quiet hours for deterministic local clock test).
    let cfg = ProactiveCompanionConfig {
        enabled: true,
        mode: "shadow".into(),
        allowed_private_peers: vec!["10001".into()],
        quiet_start_hour: 0,
        quiet_end_hour: 0,
        recent_chat_cooldown_ms: 0,
        ..ProactiveCompanionConfig::default()
    };
    let upd = client
        .put(format!("{base}/api/admin/proactive-companion/config"))
        .bearer_auth(token)
        .json(&cfg)
        .send()
        .unwrap();
    assert_eq!(upd.status(), 200);

    // 3. Create two candidates: cancel one, step the other in Shadow mode.
    let c1: Value = client
        .post(format!("{base}/api/admin/proactive-companion/candidates"))
        .bearer_auth(token)
        .json(&json!({
            "peer_id": "10001",
            "trigger_kind": "follow_up",
            "topic": "会被取消的候选",
            "context_fact": "测试取消流程",
            "due_at_ms": now_ms + 3_600_000,
            "expires_at_ms": now_ms + 7_200_000
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let c1_id = c1["candidate_id"].as_str().unwrap();
    assert_eq!(
        client
            .delete(format!(
                "{base}/api/admin/proactive-companion/candidates/{c1_id}"
            ))
            .bearer_auth(token)
            .send()
            .unwrap()
            .status(),
        200
    );

    let c2 = client
        .post(format!("{base}/api/admin/proactive-companion/candidates"))
        .bearer_auth(token)
        .json(&json!({
            "peer_id": "10001",
            "trigger_kind": "life_spillover",
            "topic": "Shadow 实测",
            "context_fact": "刚整理完书房笔记",
            "due_at_ms": now_ms - 60_000,
            "expires_at_ms": now_ms + 3_600_000
        }))
        .send()
        .unwrap();
    assert_eq!(c2.status(), 200);

    let step_res: Value = client
        .post(format!("{base}/api/admin/proactive-companion/step"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(step_res["processed"], true);
    assert_eq!(step_res["state"], "shadowed");

    // Verify GET overview exposes the shadowed draft text.
    let ov: Value = client
        .get(format!("{base}/api/admin/proactive-companion"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(ov["candidates"].as_array().unwrap().iter().any(
        |c| c["state"] == "shadowed" && c["draft_text"].as_str().is_some_and(|s| !s.is_empty())
    ));

    // 4. Account & persona neutrality scan across Phase 2 production files.
    let forbidden_bytes: &[&[u8]] = &[
        &[0x31, 0x35, 0x30, 0x36, 0x36, 0x36, 0x34, 0x36, 0x32, 0x32],
        &[0x6e, 0x61, 0x69, 0x66, 0x65, 0x69],
        &[0xe5, 0xa5, 0x88, 0xe8, 0xb4, 0xb9],
    ];
    for rel_path in [
        "crates/protocol/src/proactive.rs",
        "crates/world/src/proactive.rs",
        "crates/store-sqlite/src/proactive_companion.rs",
    ] {
        let src = std::fs::read_to_string(root.join(rel_path)).unwrap();
        for raw in forbidden_bytes {
            let forbidden = std::str::from_utf8(raw).unwrap_or("");
            assert!(
                !src.contains(forbidden),
                "core production file {rel_path} must remain persona/account neutral"
            );
        }
    }

    rt.block_on(admin.shutdown());
    drop(runtime);
    stop_llm.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

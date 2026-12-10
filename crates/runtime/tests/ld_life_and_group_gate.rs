#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline integration & security acceptance tests for Phase D `life-parity-and-group-gate` (`v18`):
//! - LD-10: Admin WebUI HTTP endpoints (`/api/admin/group-gate*`, `/api/admin/world-life`,
//!   `/api/admin/world-life/step-daily`) with auth, per-group override CRUD, and 400 validation
//! - LD-11: KV-Cache L1-L3 byte-invariance when `hunger_label` / `daily_life_context` vary,
//!   plus `OutputLeakGuard` fingerprint blocking for new Phase D internals
//! - LD-12: 100% persona, account, city, and personal-path neutrality static scan

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_kernel::{DeliberateInput, ExpressInput, check_output_guards};
use silian_model::{render_deliberate_system_prompt, render_express_system_prompt};
use silian_protocol::{
    GlobalSocialConfig, GroupGateConfig, GroupGateOverride, Route, SegmentedReplyConfig,
    ToolConfig, VisionConfig, WorldLifeConfig,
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
        "silian-ld-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn spawn_mock_llm() -> (SocketAddr, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let content = if req.contains("松散念头") {
                        r#"{"intentions":[{"text":"上午翻翻桌边的书","window":"morning","affordance":"notes"},{"text":"下午下楼散散步","window":"afternoon","affordance":"walk"},{"text":"晚上安静听一会儿歌","window":"evening","affordance":"listen_music"}]}"#
                    } else if req.contains("昨天的日记") {
                        r#"{"diary":"昨天过得很平稳，按自己的节奏做事和休息，没什么特别波折但挺踏实。","highlights":["按自己节奏过了一天"]}"#
                    } else {
                        r#"{"text":"ok"}"#
                    };
                    let body = json!({
                        "id": "chatcmpl-ld-mock",
                        "choices": [{"message": {"role": "assistant", "content": content}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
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
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => break,
            }
        }
    });
    (addr, stop, handle)
}

fn write_providers_toml(path: &Path, llm_addr: SocketAddr) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"mock-model\"\napi_key = \"sk-ld-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 8192\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

/// LD-10: Admin HTTP endpoints for group gate global/per-group CRUD, validation 400,
/// extended world-life overview, and manual `POST /api/admin/world-life/step-daily`.
#[test]
fn ld_10_admin_api_group_gate_overrides_and_world_life_step_daily() {
    let dir = temp_dir("admin");
    let root = repo_root();
    let (llm_addr, llm_stop, llm_handle) = spawn_mock_llm();
    let prov_path = dir.join("providers.toml");
    write_providers_toml(&prov_path, llm_addr);

    let map_path = root
        .join("worlds/example/world_map.toml")
        .to_string_lossy()
        .to_string();
    let prof_path = root
        .join("personas/example/life_profile.toml")
        .to_string_lossy()
        .to_string();

    let runtime = Arc::new(
        Runtime::open_serve_full(
            &dir,
            &prov_path,
            ServeOptions {
                route: Route {
                    instance: "ld-admin".into(),
                    self_id: "90088".into(),
                },
                owner_ids: vec!["10000".into()],
                private_chat_enabled: true,
                private_peers: vec!["10000".into()],
                enabled_groups: vec!["60001".into()],
                group_require_mention: true,
                group_cooldown_ms: 0,
                batching: Default::default(),
                persona_origin_path: None,
                persona_worldbook_path: None,
                auto_embed: false,
                auto_embed_interval_ms: 60_000,
                auto_summarize_rounds: 0,
                hybrid_prefilter_k: 24,
                log_dir: None,
                segmented_reply: SegmentedReplyConfig::default(),
                global_social: GlobalSocialConfig::default(),
                tools: ToolConfig::default(),
                vision: VisionConfig::default(),
                world_life: WorldLifeConfig {
                    enabled: true,
                    world_map_path: Some(map_path),
                    life_profile_path: Some(prof_path),
                    intentions_enabled: true,
                    intentions_trigger_minute: 0, // Always eligible regardless of wall clock
                    diary_enabled: true,
                    meal_planner_enabled: true,
                    ..WorldLifeConfig::default()
                },
                proactive_companion: Default::default(),
                outbound_media: Default::default(),
                channel_admin: Default::default(),
                social_feed: Default::default(),
                plugins: Default::default(),
                group_gate: GroupGateConfig::default(),
                knowledge: Default::default(),
            },
        )
        .unwrap(),
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let token = "ld-admin-secret-token-0123456789";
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

    // 1. Unauthenticated GET /api/admin/group-gate -> 401.
    assert_eq!(
        client
            .get(format!("{base}/api/admin/group-gate"))
            .send()
            .unwrap()
            .status(),
        401
    );

    // 2. Invalid random_reply_prob_bp (> 10000) -> 400 Bad Request.
    let bad_resp = client
        .put(format!("{base}/api/admin/group-gate/config"))
        .bearer_auth(token)
        .json(&json!({
            "enabled": true,
            "keywords": ["测试词"],
            "random_reply_prob_bp": 20000,
            "min_message_chars": 4,
            "prob_max_fatigue_milli": 1500
        }))
        .send()
        .unwrap();
    assert_eq!(bad_resp.status(), 400);

    // 3. Valid global update + per-group override + delete override.
    let ok_cfg: Value = client
        .put(format!("{base}/api/admin/group-gate/config"))
        .bearer_auth(token)
        .json(&GroupGateConfig {
            enabled: true,
            keywords: vec!["暗号甲".into()],
            random_reply_prob_bp: 500,
            ..GroupGateConfig::default()
        })
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ok_cfg["config"]["enabled"], true);
    assert_eq!(ok_cfg["config"]["random_reply_prob_bp"], 500);

    let ok_ov: Value = client
        .put(format!("{base}/api/admin/group-gate/groups/60001"))
        .bearer_auth(token)
        .json(&GroupGateOverride {
            keywords: Some(vec!["暗号乙".into()]),
            random_reply_prob_bp: Some(1500),
            ..Default::default()
        })
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ok_ov["overrides"].as_array().unwrap().len(), 1);
    assert_eq!(
        ok_ov["overrides"][0]["effective"]["random_reply_prob_bp"],
        1500
    );

    let del_ov: Value = client
        .delete(format!("{base}/api/admin/group-gate/groups/60001"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(del_ov["overrides"].as_array().unwrap().len(), 0);

    // 4. Trigger daily life parity step via Admin API and verify extended world-life overview fields.
    let step_res: Value = client
        .post(format!("{base}/api/admin/world-life/step-daily"))
        .bearer_auth(token)
        .json(&json!({}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(step_res.get("daily_life_budget_limit").is_some());
    assert!(step_res.get("meal_budget_limit").is_some());

    let wl_ov: Value = client
        .get(format!("{base}/api/admin/world-life"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(wl_ov.get("meals").unwrap().is_array());
    assert!(wl_ov.get("today_intentions").unwrap().is_array());
    assert!(wl_ov.get("recent_diaries").unwrap().is_array());
    assert!(wl_ov["llm_budgets"].is_object());
    assert!(
        !wl_ov["today_intentions"].as_array().unwrap().is_empty(),
        "expected today_intentions populated after step-daily: {wl_ov}"
    );

    llm_stop.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    drop(admin);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

/// LD-11: KV-Cache L1-L3 prefix remains byte-identical when Phase D L4 fields change,
/// and `OutputLeakGuard` blocks all new Phase D internal field fingerprints.
#[test]
fn ld_11_kv_cache_prefix_invariance_and_output_leak_guard() {
    let base = PersonaContext {
        persona_id: "neutral_one".into(),
        display_name: "Neutral".into(),
        identity_brief: "称呼：Neutral 独立个体".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "平稳".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "熟人放松".into(),
        boundary_guidance: Vec::new(),
        tone: "warm".into(),
        expression_rules: vec!["短句自然打字".into()],
        worldbook_snippets: vec!["共享时钟的世界".into()],
        negative_canon: vec!["不知道不硬编".into()],
        daily_texture: vec!["偶尔看书散步".into()],
        voice_cues: vec!["想到哪说到哪".into()],
        origin_memories: vec!["记住答应过的事".into()],
        local_time_label: Some("12:00（中午）".into()),
        calendar_kind_label: None,
        current_activity: None,
        hunger_label: None,
        daily_life_context: None,
        current_location: Some("家里（室内）".into()),
        weather_label: Some("晴 20°C".into()),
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

    let mut varied = base.clone();
    varied.hunger_label = Some("肚子挺饿了，该找点东西吃了".into());
    varied.daily_life_context =
        Some("今日念头：上午翻翻书；下午出门走一圈 | 昨日印象：昨天安静看了会儿书".into());

    let speakers = vec![SpeakerAuthMeta {
        speaker_id: "user:1".into(),
        is_owner: false,
        trusted_label: None,

        display_name: None,
        group_role: None,
        relationship_tier: None,
        adversarial_flags: Vec::new(),
    }];

    let e1 = render_express_system_prompt(&ExpressInput {
        act: "answer".into(),
        intent_kind: "answer".into(),
        presented: vec!["中午吃啥".into()],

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
        persona: Some(base.clone()),
        speakers: speakers.clone(),
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        history: vec![],
    });
    let e2 = render_express_system_prompt(&ExpressInput {
        act: "answer".into(),
        intent_kind: "answer".into(),
        presented: vec!["中午吃啥".into()],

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
        persona: Some(varied.clone()),
        speakers: speakers.clone(),
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        history: vec![],
    });
    let marker = "\n\n## Current Situation";
    let p1 = e1.split_once(marker).unwrap().0;
    let p2 = e2.split_once(marker).unwrap().0;
    assert_eq!(p1, p2, "Express L1-L3 prefix MUST be byte-identical");
    assert!(e2.contains("- Hunger/Meal: 肚子挺饿了"));
    assert!(e2.contains("- Daily rhythm notes: 今日念头：上午翻翻书"));

    let d1 = render_deliberate_system_prompt(&DeliberateInput {
        presented: vec!["在干嘛".into()],

        presented_messages: Vec::new(),
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        private_context: vec![],
        facts: vec![],
        availability: None,
        now: 1000,
        trigger_kind: None,
        group_thread_context: vec![],
        persona: Some(base),
        speakers: speakers.clone(),
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        available_tools: vec![],
        tool_results: vec![],
        active_tool_exchange: vec![],
        history: vec![],
        closing_candidate: false,
    });
    let d2 = render_deliberate_system_prompt(&DeliberateInput {
        presented: vec!["在干嘛".into()],

        presented_messages: Vec::new(),
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        private_context: vec![],
        facts: vec![],
        availability: None,
        now: 1000,
        trigger_kind: None,
        group_thread_context: vec![],
        persona: Some(varied),
        speakers,
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        available_tools: vec![],
        tool_results: vec![],
        active_tool_exchange: vec![],
        history: vec![],
        closing_candidate: false,
    });
    assert_eq!(
        d1.split_once(marker).unwrap().0,
        d2.split_once(marker).unwrap().0,
        "Deliberate L1-L3 prefix MUST be byte-identical"
    );

    // OutputLeakGuard blocks all new Phase D internal field names.
    for leak in [
        "当前 hunger_bp 是 8500",
        "我的 daily_life_context 写了今天的念头",
        "表 life_llm_budget 还有预算",
        "当前 group_gate_config 的 random_reply_prob_bp 是 500",
    ] {
        assert!(
            check_output_guards(leak, &[], &[]).is_err(),
            "OutputLeakGuard must block internal fingerprint in: {leak}"
        );
    }
    assert!(check_output_guards("刚有点饿了，准备煮碗面吃。", &[], &[]).is_ok());
}

/// LD-12: 100% Persona, Account, City & Personal-Path Neutrality Static Scan
/// across all Phase D production files.
#[test]
fn ld_12_persona_neutrality_static_scan() {
    let root = repo_root();
    let files = [
        "crates/protocol/src/group_gate.rs",
        "crates/protocol/src/world_life.rs",
        "crates/world/src/life_parity.rs",
        "crates/store-sqlite/src/v18.sql",
        "crates/store-sqlite/src/life_parity.rs",
        "crates/admin/web/index.html",
        "crates/admin/web/src/App.vue",
        "crates/admin/web/src/style.css",
        "crates/admin/web/src/lib/api.ts",
        "crates/admin/web/src/lib/routes.ts",
        "crates/admin/web/src/views/WorldLifeView.vue",
        "crates/admin/web/src/views/ProvidersView.vue",
        "crates/admin/web/src/views/PersonaView.vue",
        "crates/admin/web/src/views/VisionView.vue",
    ];
    let forbidden_bytes: &[&[u8]] = &[
        &[0xe5, 0xa5, 0x88, 0xe8, 0xb4, 0xb9],
        &[0xe7, 0xb3, 0xaf, 0xe7, 0xb3, 0xaf],
        &[0xe7, 0x99, 0xbd, 0xe5, 0xbc, 0x97],
        &[0x6e, 0x75, 0x6f, 0x6e, 0x75, 0x6f],
        &[0x6e, 0x61, 0x69, 0x66, 0x65, 0x69],
        &[0x31, 0x35, 0x30, 0x36, 0x36, 0x36, 0x34, 0x36, 0x32, 0x32],
        "上海".as_bytes(),
        "川西".as_bytes(),
        &[
            0x2f, 0x68, 0x6f, 0x6d, 0x65, 0x2f, 0x65, 0x74, 0x68, 0x61, 0x6e,
        ],
    ];
    for rel in files {
        let content = std::fs::read_to_string(root.join(rel))
            .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
        let lower = content.to_lowercase();
        for raw in forbidden_bytes {
            let pat = std::str::from_utf8(raw).unwrap_or("");
            assert!(
                !lower.contains(&pat.to_lowercase()),
                "forbidden persona/account/path literal found in {rel}"
            );
        }
    }
}

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline acceptance tests for Phase 1 `world-life-rhythm` (`v14`):
//! - WL-07: L1-L3 KV-Cache prefix byte-stability & `OutputLeakGuard` fingerprint checks
//! - WL-08: Loopback Open-Meteo weather fetch + offline deterministic fallback
//! - WL-09 / WL-10: Admin WebUI Tab 9 API (Auth/CSRF, locked path/endpoint anti-LFI/SSRF 400,
//!   hot config persistence, external lock, manual wake, shared events) & persona-neutrality scan.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_kernel::{DeliberateInput, ExpressInput, check_output_guards};
use silian_model::{
    fetch_open_meteo_weather, render_deliberate_system_prompt, render_express_system_prompt,
};
use silian_protocol::{
    ExternalAnchorConfig, GlobalSocialConfig, Route, SegmentedReplyConfig, ToolConfig,
    VisionConfig, WorldLifeConfig,
};
use silian_runtime::{Runtime, ServeOptions};
use silian_world::{MoodState, PersonaContext, Presence, RelationshipTier, SpeakerAuthMeta};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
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
        "silian-wl-rt-{tag}-{}",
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
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-wl-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

#[test]
fn wl_07_kv_cache_prefix_stability_and_output_leak_guard() {
    let base_persona = PersonaContext {
        persona_id: "neutral_one".into(),
        display_name: "Neutral".into(),
        identity_brief: "称呼：Neutral 独立个体".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "平稳在线".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "熟人放松".into(),
        boundary_guidance: Vec::new(),
        tone: "warm".into(),
        expression_rules: vec!["短句自然打字".into()],
        worldbook_snippets: vec!["共享时钟的世界".into()],
        negative_canon: vec!["不知道不硬编".into()],
        daily_texture: vec!["平时看看书理理笔记".into()],
        voice_cues: vec!["想到哪说到哪".into()],
        origin_memories: vec!["答应过的话记在心上".into()],
        local_time_label: Some("10:15（上午）".into()),
        calendar_kind_label: None,
        current_activity: None,
        hunger_label: None,
        daily_life_context: None,
        current_location: Some("家里书房（室内）".into()),
        weather_label: Some("本地 · 晴 20°C".into()),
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

    let mut varied = base_persona.clone();
    varied.mood = MoodState::FocusedInterrupted;
    varied.presence = Presence::Sleeping;
    varied.local_time_label = Some("02:18（凌晨）".into());
    varied.current_location = Some("家里卧室（室内）".into());
    varied.weather_label = Some("本地 · 小雨 14°C".into());
    varied.sleep_phase_label = Some("本来已经睡着了".into());
    varied.delay_context = Some("对方最早这条消息是约 35 分钟前发来的，现在才看到".into());
    varied.interruption_context =
        Some("你本来已经睡着了，被对方连续急切消息吵醒看了一眼手机".into());

    let speakers = vec![SpeakerAuthMeta {
        speaker_id: "user:1".into(),
        is_owner: false,
        trusted_label: None,

        display_name: None,
        group_role: None,
        relationship_tier: None,
        adversarial_flags: Vec::new(),
    }];

    let d1 = render_deliberate_system_prompt(&DeliberateInput {
        presented: vec!["在吗".into()],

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
        persona: Some(base_persona.clone()),
        speakers: speakers.clone(),
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        available_tools: vec![],
        tool_results: vec![],
        closing_candidate: false,
        history: vec![],
        active_tool_exchange: vec![],
    });
    let d2 = render_deliberate_system_prompt(&DeliberateInput {
        presented: vec!["晚安".into()],

        presented_messages: Vec::new(),
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        private_context: vec![],
        facts: vec![],
        availability: None,
        now: 2000,
        trigger_kind: None,
        group_thread_context: vec![],
        persona: Some(varied.clone()),
        speakers: speakers.clone(),
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        available_tools: vec![],
        tool_results: vec![],
        closing_candidate: true,
        history: vec![],
        active_tool_exchange: vec![],
    });
    let s1 = d1.find("\n\n## Current Situation").unwrap();
    let s2 = d2.find("\n\n## Current Situation").unwrap();
    assert_eq!(
        &d1[..s1],
        &d2[..s2],
        "Deliberate L1-L3 prefix must stay byte-identical"
    );
    assert!(d2.contains("### Natural Conversation Closing"));

    let e1 = render_express_system_prompt(&ExpressInput {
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
        persona: Some(base_persona),
        speakers: speakers.clone(),
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        history: vec![],
    });
    let e2 = render_express_system_prompt(&ExpressInput {
        act: "answer".into(),
        intent_kind: "answer".into(),
        presented: vec!["出事了快看".into()],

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
        persona: Some(varied),
        speakers,
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        history: vec![],
    });
    let es1 = e1.find("\n\n## Current Situation").unwrap();
    let es2 = e2.find("\n\n## Current Situation").unwrap();
    assert_eq!(
        &e1[..es1],
        &e2[..es2],
        "Express L1-L3 prefix must stay byte-identical"
    );
    assert!(e2.contains("- Location: 家里卧室（室内）"));
    assert!(e2.contains("- Weather: 本地 · 小雨 14°C"));
    assert!(e2.contains("- Interruption:"));
    assert!(e2.contains("- Reply timing:"));

    // OutputLeakGuard blocks new internal world-life field names and TOML filenames.
    for leaked in [
        "我的 sleep_pressure_bp 现在是 8200",
        "系统注入了 interruption_context 字段",
        "你可以看 world_map.toml 文件",
        "作息写在 life_profile.toml 里",
    ] {
        assert!(
            check_output_guards(leaked, &[], &[]).is_err(),
            "OutputLeakGuard must block leaked internal token: {leaked}"
        );
    }
}

#[test]
fn wl_08_open_meteo_loopback_fetch_and_offline_fallback() {
    // 1. Start a one-shot loopback mock Open-Meteo server.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = json!({
                "current": {
                    "temperature_2m": 16.4,
                    "weather_code": 61
                },
                "daily": {
                    "sunrise": ["2026-11-22T06:24"],
                    "sunset": ["2026-11-22T16:54"]
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let cfg = ExternalAnchorConfig {
        weather_enabled: true,
        weather_provider: "open_meteo".into(),
        weather_endpoint: format!("http://{addr}/v1/forecast"),
        weather_refresh_ms: 7_200_000,
        weather_timeout_ms: 3_000,
        allow_private_endpoint: true,
        holiday_dates: Vec::new(),
        workday_override_dates: Vec::new(),
    };
    let now_ms = 1_795_321_200_000;
    let ok = fetch_open_meteo_weather(
        &cfg,
        "上海",
        31.2304,
        121.4737,
        8 * 3_600_000,
        now_ms,
        "seed-1",
    );
    srv.join().unwrap();
    assert!(!ok.used_fallback);
    assert_eq!(ok.snapshot.source, "open_meteo");
    assert!(ok.snapshot.is_rain_or_snow);
    assert_eq!(ok.snapshot.temp_c_tenths, 164);
    assert_eq!(ok.snapshot.format_label(), "上海 · 小雨 16°C");

    // 2. Closed port -> automatic deterministic fallback without error panic.
    let fb1 = fetch_open_meteo_weather(
        &cfg,
        "上海",
        31.2304,
        121.4737,
        8 * 3_600_000,
        now_ms,
        "seed-1",
    );
    let fb2 = fetch_open_meteo_weather(
        &cfg,
        "上海",
        31.2304,
        121.4737,
        8 * 3_600_000,
        now_ms,
        "seed-1",
    );
    assert!(fb1.used_fallback);
    assert_eq!(fb1.snapshot.source, "deterministic_fallback");
    assert_eq!(fb1.snapshot, fb2.snapshot);
}

#[test]
fn wl_09_10_admin_webui_world_life_api_security_example_packs_and_neutrality() {
    let root = repo_root();
    let dir = temp_dir("wl09-webui");
    let prov_path = dir.join("providers.toml");
    // Dummy loopback address (no LLM calls are made during Admin API test).
    write_providers_toml(&prov_path, "127.0.0.1:9".parse().unwrap());

    let map_path = root
        .join("worlds/example/world_map.toml")
        .to_string_lossy()
        .to_string();
    let prof_path = root
        .join("personas/example/life_profile.toml")
        .to_string_lossy()
        .to_string();

    let startup_wl = WorldLifeConfig {
        enabled: true,
        world_map_path: Some(map_path.clone()),
        life_profile_path: Some(prof_path.clone()),
        presence_delay_enabled: true,
        allow_close_urgent_interrupt: true,
        natural_closing_silence: true,
        ..WorldLifeConfig::default()
    };

    let runtime = std::sync::Arc::new(
        Runtime::open_serve_full(
            &dir,
            &prov_path,
            ServeOptions {
                route: Route {
                    instance: "wl-admin".into(),
                    self_id: "90099".into(),
                },
                owner_ids: vec!["10000".into()],
                private_chat_enabled: true,
                private_peers: vec!["10000".into()],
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
                world_life: startup_wl.clone(),
                proactive_companion: Default::default(),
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

    let rt = tokio::runtime::Runtime::new().unwrap();
    let token = "wl-admin-secret-token-0123456789";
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

    // 1. Unauthenticated access -> 401.
    assert_eq!(
        client
            .get(format!("{base}/api/admin/world-life"))
            .send()
            .unwrap()
            .status(),
        401
    );

    // 2. Authenticated GET overview includes example map and live state.
    let ov: Value = client
        .get(format!("{base}/api/admin/world-life"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ov["map"]["world_id"], "example");
    assert_eq!(ov["config"]["enabled"], true);
    assert!(ov["state"]["current_location_id"].is_string());

    // 3. Anti-LFI/SSRF: attempting to alter world_map_path or weather_endpoint via WebUI MUST return 400!
    let mut tamper_lfi = startup_wl.clone();
    tamper_lfi.world_map_path = Some("/etc/passwd".into());
    assert_eq!(
        client
            .put(format!("{base}/api/admin/world-life/config"))
            .bearer_auth(token)
            .json(&tamper_lfi)
            .send()
            .unwrap()
            .status(),
        400
    );

    let mut tamper_ssrf = startup_wl.clone();
    tamper_ssrf.external_anchor.allow_private_endpoint = true;
    tamper_ssrf.external_anchor.weather_endpoint = "http://127.0.0.1:8080/evil".into();
    assert_eq!(
        client
            .put(format!("{base}/api/admin/world-life/config"))
            .bearer_auth(token)
            .json(&tamper_ssrf)
            .send()
            .unwrap()
            .status(),
        400
    );

    // 4. Legitimate hot update of tunable parameter succeeds and persists.
    let mut tuned = startup_wl.clone();
    tuned.urgent_interrupt_min_messages = 4;
    let upd = client
        .put(format!("{base}/api/admin/world-life/config"))
        .bearer_auth(token)
        .json(&tuned)
        .send()
        .unwrap();
    assert_eq!(upd.status(), 200);
    let upd_json: Value = upd.json().unwrap();
    assert_eq!(upd_json["updated_by"], "admin");
    assert_eq!(upd_json["config"]["urgent_interrupt_min_messages"], 4);

    // 5. External activity lock acquire + release via Admin HTTP API.
    let acq = client
        .post(format!("{base}/api/admin/world-life/external-lock"))
        .bearer_auth(token)
        .json(&json!({
            "lock_id": "mc:webui-1",
            "source": "admin",
            "title": "联机测试",
            "location_id": "home:study",
            "interruptibility": "hard_busy",
            "ttl_ms": 600000,
            "share_summary": "正在联机测试"
        }))
        .send()
        .unwrap();
    assert_eq!(acq.status(), 200);

    let rel = client
        .delete(format!(
            "{base}/api/admin/world-life/external-lock/mc:webui-1"
        ))
        .bearer_auth(token)
        .send()
        .unwrap();
    assert_eq!(rel.status(), 200);

    // 6. Manual wake endpoint succeeds.
    let wake_resp = client
        .post(format!("{base}/api/admin/world-life/wake-pending"))
        .bearer_auth(token)
        .json(&json!({}))
        .send()
        .unwrap();
    assert_eq!(wake_resp.status(), 200);

    // 7. WL-10 Persona-neutrality static scan across new core production Rust files.
    let prod_files = [
        "crates/protocol/src/world_life.rs",
        "crates/world/src/map.rs",
        "crates/world/src/sleep.rs",
        "crates/world/src/rhythm.rs",
        "crates/model/src/weather.rs",
        "crates/store-sqlite/src/world_life.rs",
    ];
    let forbidden_bytes: &[&[u8]] = &[
        &[0x6e, 0x61, 0x69, 0x66, 0x65, 0x69],
        &[0xe5, 0xa5, 0x88, 0xe8, 0xb4, 0xb9],
        "上海".as_bytes(),
        "Minecraft".as_bytes(),
        &[0x31, 0x35, 0x30, 0x36, 0x36, 0x36, 0x34, 0x36, 0x32, 0x32],
    ];
    for rel_path in prod_files {
        let src = std::fs::read_to_string(root.join(rel_path)).unwrap();
        for raw in forbidden_bytes {
            let forbidden = std::str::from_utf8(raw).unwrap_or("");
            assert!(
                !src.contains(forbidden),
                "core production file {rel_path} must remain 100% persona-neutral"
            );
        }
    }

    rt.block_on(admin.shutdown());
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

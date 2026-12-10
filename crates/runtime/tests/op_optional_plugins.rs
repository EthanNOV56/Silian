#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Phase C (`optional-plugins`) offline acceptance test suite (`OP-01..OP-12`).
//!
//! Covers all builtin Rust plugins and the reference Extended MCP Sidecar over real `Runtime` +
//! `PluginManager` + `ToolRegistry`:
//! - OP-01 & OP-02: Pure-Rust `plugin-meme` (inbound media save, perceptual dHash dedup, FTS5
//!   Chinese semantic retrieval, strict private/group/public isolation, anti-LFI, outbound sandbox,
//!   legacy marker scrubber).
//! - OP-03 & OP-04: Pure-Rust `plugin-draw` (externalized `draw_profile.toml`, host sub-LLM scene
//!   completion, MiniMax H3-Image `/generations` & reference `/edits`, ZERO auto-retry on 500,
//!   owner/quota/forbidden guards, env-only API key).
//! - OP-05: Reference Python Sidecar `hello-sidecar` (`ManagedStdio`, `feature_gates` enforcement,
//!   zero-LLM `/hello` command, `echo_note` MCP tool, bidirectional `host/presence` callback, L4 hook).
//! - OP-06: `hello-sidecar` `env_allowlist` fail-closed guard (`/secret_check` missing vs allowlisted,
//!   zero secret leakage in replies or `plugin_audits`).
//! - OP-07: `hello-sidecar` host capability gate (`PresenceRead` denied `-32003`), generic `/开启`
//!   & `/关闭` feature toggles, and decoupled command-only group zero-LLM slash bypass.
//! - OP-09 & CAP-03: Pure-Rust `plugin-media-life` (cookie isolation, two-pass annotation + cache,
//!   `ProactiveEnqueue` capability gate).
//! - OP-10, OP-11, OP-12: Hybrid coexistence (`Native` + `ManagedUds`), single-plugin hot restart,
//!   core SQLite schema invariant, and 100% persona-neutrality static scan.

use serde_json::json;
use silian_kernel::{
    DecisionStore, FeatureGateChecker, ToolCallProposal, ToolContext, ToolOutcomeStatus, TurnView,
};
use silian_plugin_meme::strip_legacy_meme_markers;
use silian_protocol::{
    ChannelAdminConfig, ChatBatchingConfig, GlobalSocialConfig, ImageRefData, Origin,
    OutboundMediaConfig, Peer, PlatformMessage, PluginEntryConfig, PluginHostCapability,
    PluginKind, PluginTransport, PluginsConfig, ProactiveCompanionConfig, Route, Segment,
    SegmentedReplyConfig, SocialFeedConfig, ToolConfig, VisionConfig, WorldLifeConfig,
};
use silian_runtime::{Runtime, ServeOptions};
use silian_world::{MoodState, PersonaContext, Presence, RelationshipTier};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

const T0_MS: i64 = 1_795_330_800_000; // 2026-11-22T15:00:00+08:00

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
        "silian-op-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Build a real, valid, minimal uncompressed RGB PNG of size `w x h` in pure Rust (zero extra deps).
fn make_synthetic_png(w: u32, h: u32, pattern: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }
    fn adler32(data: &[u8]) -> u32 {
        let mut s1: u32 = 1;
        let mut s2: u32 = 0;
        for &b in data {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        (s2 << 16) | s1
    }
    fn push_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(ctype);
        out.extend_from_slice(payload);
        let mut crc_buf = Vec::with_capacity(4 + payload.len());
        crc_buf.extend_from_slice(ctype);
        crc_buf.extend_from_slice(payload);
        out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
    }

    let mut raw = Vec::with_capacity((h as usize) * (1 + (w as usize) * 3));
    for y in 0..h {
        raw.push(0); // filter type None
        for x in 0..w {
            raw.extend_from_slice(&pattern(x, y));
        }
    }

    let mut zlib = Vec::new();
    zlib.push(0x78);
    zlib.push(0x01);
    let mut offset = 0usize;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(65_535);
        let is_final = offset + chunk_len == raw.len();
        zlib.push(if is_final { 1 } else { 0 });
        let len16 = chunk_len as u16;
        zlib.extend_from_slice(&len16.to_le_bytes());
        zlib.extend_from_slice(&(!len16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_providers_toml(path: &Path, llm_addr: SocketAddr) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"mock-neutral-llm\"\napi_key = \"sk-op-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 4096\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

fn start_mock_llm() -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_bg = hits.clone();
    let stop_bg = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 16384];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    let content = if req.contains("场景补全器") || req.contains("输入场景")
                    {
                        "温暖台灯照亮木桌，角色在书桌前认真翻开笔记本，自然光影柔和。"
                    } else if req.contains("排盘结果") {
                        "卦象平稳，宜循序渐进，切忌急躁冒进。"
                    } else if req.contains("Pass A") {
                        "前奏舒缓、副歌情绪层层推进，整体氛围安静治愈。"
                    } else {
                        "中性模型回复确认。"
                    };
                    let body = json!({
                        "id": "mock-llm-op",
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20 }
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
    (addr, hits, stop, handle)
}

fn base_serve_opts(
    allowed_local_roots: Vec<String>,
    outbound_roots: Vec<String>,
    plugins: PluginsConfig,
) -> ServeOptions {
    ServeOptions {
        route: Route {
            instance: "qq-op".into(),
            self_id: "9000".into(),
        },
        owner_ids: vec!["1001".into()],
        private_chat_enabled: true,
        private_peers: vec!["1001".into(), "1002".into()],
        enabled_groups: vec!["2001".into()],
        group_require_mention: false,
        group_cooldown_ms: 0,
        batching: ChatBatchingConfig::default(),
        persona_origin_path: None,
        persona_worldbook_path: None,
        auto_embed: false,
        auto_embed_interval_ms: 30_000,
        auto_summarize_rounds: 0,
        hybrid_prefilter_k: 24,
        log_dir: None,
        segmented_reply: SegmentedReplyConfig::default(),
        global_social: GlobalSocialConfig::default(),
        tools: ToolConfig::default(),
        vision: VisionConfig {
            allowed_local_roots,
            ..VisionConfig::default()
        },
        world_life: WorldLifeConfig::default(),
        proactive_companion: ProactiveCompanionConfig::default(),
        outbound_media: OutboundMediaConfig {
            allowed_outbound_roots: outbound_roots,
            max_image_bytes: 5 * 1024 * 1024,
            max_images_per_message: 4,
            ..OutboundMediaConfig::default()
        },
        channel_admin: ChannelAdminConfig::default(),
        social_feed: SocialFeedConfig::default(),
        plugins,
        group_gate: Default::default(),
        knowledge: Default::default(),
    }
}

struct StoreFeatureAdapter<'a>(&'a silian_store_sqlite::Store);

impl FeatureGateChecker for StoreFeatureAdapter<'_> {
    fn is_feature_enabled(&self, scope: &str, feature: &str) -> bool {
        self.0
            .is_plugin_feature_enabled(scope, feature)
            .unwrap_or(false)
    }
}

fn make_neutral_persona() -> PersonaContext {
    PersonaContext {
        persona_id: "neutral".into(),
        display_name: "Neutral".into(),
        identity_brief: "Neutral test persona.".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "平稳".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "熟人".into(),
        boundary_guidance: Vec::new(),
        tone: "calm".into(),
        expression_rules: vec!["短句".into()],
        worldbook_snippets: Vec::new(),
        negative_canon: Vec::new(),
        daily_texture: Vec::new(),
        voice_cues: Vec::new(),
        origin_memories: Vec::new(),
        local_time_label: Some("15:00（下午）".into()),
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
    }
}

fn make_turn_view(
    input_id: &str,
    conv: &str,
    kind: &str,
    actor: &str,
    person: &str,
    text: &str,
) -> TurnView {
    TurnView {
        turn: "turn-op".into(),
        attempt: 1,
        input: input_id.into(),
        audience: conv.into(),
        kind: kind.into(),
        revision: 1,
        valid_until: None,
        term: 1,
        members: Vec::new(),
        audience_version: 1,
        bound_person: Some(person.into()),
        presented: vec![text.into()],
        presented_messages: Vec::new(),
        presented_evidence: Vec::new(),
        public_facts: Vec::new(),
        candidate_facts: Vec::new(),
        private_context: Vec::new(),
        replies: 0,
        protected_sources: Vec::new(),
        sources: Vec::new(),
        recall_rooms: Vec::new(),
        history_rounds: Vec::new(),
        relation_persons: Vec::new(),
        relation_recent_context: Vec::new(),
        existing_relations: Vec::new(),
        tone: "calm".into(),
        summary_plan: None,
        search_plan: None,
        recall_prefilter: None,
        proactive_reason_key: None,
        trigger_kind: "direct".into(),
        group_thread_context: Vec::new(),
        persona: Some(make_neutral_persona()),
        speakers: Vec::new(),
        adversarial_flags: Vec::new(),
        persona_guard_snippets: Vec::new(),
        agentic_recall_max_steps: 0,
        agentic_memorize_enabled: false,
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        search_enabled: false,
        primary_actor: actor.into(),
        primary_person: person.into(),
        direct_addressed_actors: vec![actor.into()],
        private_memory_guard_texts: Vec::new(),
        pending_media: Vec::new(),
        closing_candidate: false,
        tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
        current_group_name: None,
        shared_groups: Vec::new(),
    }
}

struct SeededEnv {
    origin: Origin,
    dm_owner: String,
    dm_other: String,
    grp: String,
    owner_actor: String,
    other_actor: String,
    input_id: String,
}

fn seed_private_and_group_conversations(rt: &Runtime) -> SeededEnv {
    let route = Route {
        instance: "qq-op".into(),
        self_id: "9000".into(),
    };
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    let store = rt.store();
    store.on_connection_ready(&origin, T0_MS - 20_000).unwrap();
    store
        .sync_group_members(
            &origin,
            "2001",
            &["9000".into(), "1001".into(), "1002".into()],
            T0_MS - 20_000,
        )
        .unwrap();
    let input_id = match store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-seed-owner".into(),
                occurred_ms: T0_MS - 10_000,
                segments: vec![Segment::Text("hi".into())],
            },
            T0_MS - 10_000,
        )
        .unwrap()
    {
        silian_protocol::Ingress::Accepted(id) => id.0,
        other => panic!("unexpected ingress: {other:?}"),
    };
    let _ = store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1002".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-seed-other".into(),
                occurred_ms: T0_MS - 9_000,
                segments: vec![Segment::Text("hi".into())],
            },
            T0_MS - 9_000,
        )
        .unwrap();
    let _ = store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-seed-grp".into(),
                occurred_ms: T0_MS - 8_000,
                segments: vec![Segment::Text("hi".into())],
            },
            T0_MS - 8_000,
        )
        .unwrap();

    SeededEnv {
        origin,
        dm_owner: route.conversation_id(&Peer::Private("1001".into())).0,
        dm_other: route.conversation_id(&Peer::Private("1002".into())).0,
        grp: route.conversation_id(&Peer::Group("2001".into())).0,
        owner_actor: route.actor_id("1001").0,
        other_actor: route.actor_id("1002").0,
        input_id,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_tool_ctx<'a>(
    store: &'a silian_store_sqlite::Store,
    fg: &'a StoreFeatureAdapter<'a>,
    tool_cfg: &'a ToolConfig,
    conv: &'a str,
    kind: &'a str,
    actor: &'a str,
    person: &'a str,
    now_ms: i64,
) -> ToolContext<'a> {
    ToolContext {
        turn_id: "t-op",
        attempt: 1,
        conversation: conv,
        audience_kind: kind,
        person_id: person,
        actor,
        via: "tool",
        now_ms,
        deadline_ms: now_ms + 30_000,
        turn_step: 0,
        private_memories: &[],
        presented_texts: &[],
        search_feature_enabled: false,
        feature_checker: Some(fg),
        calendar: store,
        tool_config: tool_cfg,
    }
}

#[test]
fn op_01_and_02_plugin_meme_dhash_fts_privacy_isolation_and_sandbox() {
    let dir = temp_dir("meme");
    let staging = dir.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let meme_assets = dir
        .join("plugins")
        .join("data")
        .join("plugin-meme")
        .join("assets");
    std::fs::create_dir_all(&meme_assets).unwrap();

    // Two visually similar PNGs (different bytes/sha256, near-identical 64-bit dHash) + one distinct PNG.
    let img_a = staging.join("cat_a.png");
    let img_a_near = staging.join("cat_a_near.png");
    let img_b = staging.join("dog_b.png");
    std::fs::write(
        &img_a,
        make_synthetic_png(32, 32, |x, y| {
            [(x * 7) as u8, (y * 7) as u8, ((x + y) * 3) as u8]
        }),
    )
    .unwrap();
    std::fs::write(
        &img_a_near,
        make_synthetic_png(32, 32, |x, y| {
            [
                ((x * 7).saturating_add(1)) as u8,
                (y * 7) as u8,
                ((x + y) * 3) as u8,
            ]
        }),
    )
    .unwrap();
    std::fs::write(
        &img_b,
        make_synthetic_png(32, 32, |x, y| {
            let v = if ((x / 4) + (y / 4)) % 2 == 0 {
                240
            } else {
                15
            };
            [v, 255 - v, v]
        }),
    )
    .unwrap();

    let (llm_addr, _hits, stop, handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    let plugins = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "plugin-meme".into(),
            enabled: true,
            kind: PluginKind::Native,
            transport: PluginTransport::InProcess,
            context_hook_enabled: true,
            allowed_host_caps: vec![
                PluginHostCapability::MediaRead,
                PluginHostCapability::OutboundMedia,
            ],
            settings: json!({ "dhash_max_distance": 6, "send_cooldown_ms": 0 }),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let opts = base_serve_opts(
        vec![staging.to_string_lossy().into_owned()],
        vec![meme_assets.to_string_lossy().into_owned()],
        plugins,
    );
    let rt = Runtime::open_serve_full(&dir, &providers_path, opts).unwrap();
    assert!(rt.plugin_manager().is_plugin_running("plugin-meme"));
    let env = seed_private_and_group_conversations(&rt);

    // Seed an inbound image message in Owner's private chat via OneBot ingest.
    rt.store()
        .receive_platform(
            &env.origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-img-1".into(),
                occurred_ms: T0_MS,
                segments: vec![Segment::Image(ImageRefData {
                    file: "cat_a.png".into(),
                    local_path: Some(img_a.to_string_lossy().into_owned()),
                    sub_type: Some(1),
                    ..ImageRefData::default()
                })],
            },
            T0_MS,
        )
        .unwrap();

    let reg = rt.tool_registry();
    let fg = StoreFeatureAdapter(rt.store().as_ref());
    let tool_cfg = ToolConfig::default();
    let ctx_owner = make_tool_ctx(
        rt.store().as_ref(),
        &fg,
        &tool_cfg,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        T0_MS,
    );

    // 1. Save from recent inbound conversation media via `host/media/recent`.
    let out1 = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("c-save-1".into()),
            name: "meme_save".into(),
            arguments: json!({
                "caption": "橘猫开心打滚表情包",
                "tags": ["橘猫", "打滚"],
                "mood": "开心"
            }),
        },
    );
    assert_eq!(out1.status, ToolOutcomeStatus::Ok, "{:?}", out1);
    let meme_id = out1
        .content
        .split("id=")
        .nth(1)
        .unwrap()
        .split('，')
        .next()
        .unwrap()
        .to_owned();
    assert!(meme_id.starts_with("meme_"));

    // 2. Perceptual dHash deduplication on near-identical image (different sha256).
    let out_dup = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("c-save-dup".into()),
            name: "meme_save".into(),
            arguments: json!({
                "source_path": img_a_near.to_string_lossy(),
                "tags": ["可爱"]
            }),
        },
    );
    assert_eq!(out_dup.status, ToolOutcomeStatus::Ok);
    assert!(out_dup.content.contains("已去重"), "{}", out_dup.content);
    assert!(out_dup.content.contains(&meme_id), "{}", out_dup.content);

    // 3. Anti-LFI: source_path outside allowed_local_roots is rejected with Forbidden.
    let out_lfi = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("c-lfi".into()),
            name: "meme_save".into(),
            arguments: json!({ "source_path": "/etc/hosts" }),
        },
    );
    assert_eq!(out_lfi.status, ToolOutcomeStatus::Forbidden);

    // 4. Semantic FTS5 search in Owner DM finds it; `meme_send` enqueues OutboundSegment::Image.
    let out_search = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("c-search".into()),
            name: "meme_search".into(),
            arguments: json!({ "query": "橘猫", "mood": "开心" }),
        },
    );
    assert_eq!(out_search.status, ToolOutcomeStatus::Ok);
    assert!(
        out_search.content.contains(&meme_id),
        "{}",
        out_search.content
    );

    let out_send = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("c-send".into()),
            name: "meme_send".into(),
            arguments: json!({ "meme_id": meme_id }),
        },
    );
    assert_eq!(out_send.status, ToolOutcomeStatus::Ok, "{:?}", out_send);

    // 5. Privacy domain isolation: Group 2001 & Other DM 1002 get ZERO hits and Forbidden on direct send.
    let ctx_grp = make_tool_ctx(
        rt.store().as_ref(),
        &fg,
        &tool_cfg,
        &env.grp,
        "group",
        &env.other_actor,
        "person-1002",
        T0_MS + 100,
    );
    let grp_search = reg.execute(
        &ctx_grp,
        &ToolCallProposal {
            id: Some("c-grp-search".into()),
            name: "meme_search".into(),
            arguments: json!({ "query": "橘猫" }),
        },
    );
    assert!(
        !grp_search.content.contains(&meme_id),
        "{}",
        grp_search.content
    );
    let grp_send = reg.execute(
        &ctx_grp,
        &ToolCallProposal {
            id: Some("c-grp-send".into()),
            name: "meme_send".into(),
            arguments: json!({ "meme_id": meme_id }),
        },
    );
    assert_eq!(grp_send.status, ToolOutcomeStatus::Forbidden);

    let ctx_other = make_tool_ctx(
        rt.store().as_ref(),
        &fg,
        &tool_cfg,
        &env.dm_other,
        "private",
        &env.other_actor,
        "person-1002",
        T0_MS + 100,
    );
    let other_send = reg.execute(
        &ctx_other,
        &ToolCallProposal {
            id: Some("c-other-send".into()),
            name: "meme_send".into(),
            arguments: json!({ "meme_id": meme_id }),
        },
    );
    assert_eq!(other_send.status, ToolOutcomeStatus::Forbidden);

    // L4 context hook in group does not reveal Owner's private meme count.
    let mut grp_view = make_turn_view(
        &env.input_id,
        &env.grp,
        "group",
        &env.other_actor,
        "person-1002",
        "hi",
    );
    rt.plugin_manager()
        .inject_l4_context(&mut grp_view, T0_MS + 200);
    assert!(
        grp_view
            .persona
            .as_ref()
            .unwrap()
            .plugin_context_snippets
            .is_empty()
    );

    // 6. Owner promotes meme to public via `/表情 公开 <id>` -> now group search succeeds!
    let promote_view = make_turn_view(
        &env.input_id,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        &format!("/表情 公开 {meme_id}"),
    );
    let promote_dec = rt
        .plugin_manager()
        .try_handle_command(&promote_view, T0_MS + 300)
        .unwrap();
    assert!(promote_dec.reply().unwrap_or("").contains("公共可见"));

    let grp_search_after = reg.execute(
        &ctx_grp,
        &ToolCallProposal {
            id: Some("c-grp-search-2".into()),
            name: "meme_search".into(),
            arguments: json!({ "query": "橘猫" }),
        },
    );
    assert!(grp_search_after.content.contains(&meme_id));

    // 7. Distinct image saved into public by non-owner fails with Forbidden.
    let non_owner_pub = reg.execute(
        &ctx_other,
        &ToolCallProposal {
            id: Some("c-non-owner-pub".into()),
            name: "meme_save".into(),
            arguments: json!({
                "source_path": img_b.to_string_lossy(),
                "visibility": "public"
            }),
        },
    );
    assert_eq!(non_owner_pub.status, ToolOutcomeStatus::Forbidden);

    // 8. Legacy marker scrubber check.
    let (cleaned, extracted) = strip_legacy_meme_markers("R&D <TAG:meme:m1> &&meme:m2&& &meme:m3&");
    assert_eq!(cleaned, "R&D");
    assert_eq!(extracted, vec!["m1", "m2", "m3"]);

    rt.plugin_manager().shutdown_all();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn op_03_and_04_plugin_draw_profile_minimax_generations_edits_and_no_retry() {
    let dir = temp_dir("draw");
    let drawings_dir = dir
        .join("plugins")
        .join("data")
        .join("plugin-draw")
        .join("drawings");
    std::fs::create_dir_all(&drawings_dir).unwrap();

    let ref_png_path = dir.join("ref.png");
    let sample_png = make_synthetic_png(16, 16, |x, y| [(x * 15) as u8, (y * 15) as u8, 128]);
    std::fs::write(&ref_png_path, &sample_png).unwrap();
    let profile_path = dir.join("draw_profile.toml");
    std::fs::write(
        &profile_path,
        format!(
            "profile_id = \"op-neutral\"\nlabel = \"Neutral\"\nidentity = \"中性设定角色\"\nstyle = \"清新手绘风格\"\nreference_images = [\"{}\"]\nforbidden_terms = [\"违禁元素\"]\n",
            ref_png_path.display()
        ),
    )
    .unwrap();

    // Local MiniMax HTTP mock server tracking request paths, bodies, and optional 500 mode.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mm_addr = listener.local_addr().unwrap();
    let mm_stop = Arc::new(AtomicBool::new(false));
    let mm_fail_500 = Arc::new(AtomicBool::new(false));
    let mm_reqs: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));

    let mm_stop_bg = mm_stop.clone();
    let mm_fail_bg = mm_fail_500.clone();
    let mm_reqs_bg = mm_reqs.clone();
    let out_png = sample_png.clone();
    let mm_handle = thread::spawn(move || {
        while !mm_stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    let hdrs = String::from_utf8_lossy(&buf[..hdr_end]);
                                    let cl = hdrs
                                        .lines()
                                        .find_map(|l| {
                                            let (k, v) = l.split_once(':')?;
                                            if k.eq_ignore_ascii_case("content-length") {
                                                v.trim().parse::<usize>().ok()
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or(0);
                                    if buf.len() >= hdr_end + 4 + cl {
                                        break;
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let req_str = String::from_utf8_lossy(&buf).into_owned();
                    let first_line = req_str.lines().next().unwrap_or("");
                    let path = first_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_owned();
                    let body_part = req_str.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
                    if path.starts_with("/img/") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            out_png.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(&out_png);
                        continue;
                    }
                    mm_reqs_bg.lock().unwrap().push((path.clone(), body_part));
                    if mm_fail_bg.load(Ordering::Relaxed) {
                        let err = r#"{"error":{"message":"upstream_boom"}}"#;
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            err.len(),
                            err
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let ok = json!({
                            "data": [{
                                "url": format!("http://{mm_addr}/img/generated.png"),
                                "revised_prompt": "revised neutral scene",
                                "size": "1024x1365"
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            ok.len(),
                            ok
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let (llm_addr, llm_hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    let env_key_name = "TEST_OP_DRAW_MINIMAX_KEY";
    unsafe { std::env::remove_var(env_key_name) };

    let plugins = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "plugin-draw".into(),
            enabled: true,
            kind: PluginKind::Native,
            transport: PluginTransport::InProcess,
            allowed_host_caps: vec![
                PluginHostCapability::LlmComplete,
                PluginHostCapability::OutboundMedia,
            ],
            settings: json!({
                "profile_path": profile_path.to_string_lossy(),
                "api_url": format!("http://{mm_addr}/v1/images/generations"),
                "api_key_env": env_key_name,
                "owner_only_default": true,
                "daily_limit": 5,
                "cooldown_ms": 0
            }),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let opts = base_serve_opts(
        Vec::new(),
        vec![drawings_dir.to_string_lossy().into_owned()],
        plugins,
    );
    let rt = Runtime::open_serve_full(&dir, &providers_path, opts).unwrap();
    let env = seed_private_and_group_conversations(&rt);
    let reg = rt.tool_registry();
    let fg = StoreFeatureAdapter(rt.store().as_ref());
    let tool_cfg = ToolConfig::default();
    let ctx_owner = make_tool_ctx(
        rt.store().as_ref(),
        &fg,
        &tool_cfg,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        T0_MS,
    );

    // 1. Missing API key -> Forbidden, 0 MiniMax HTTP hits.
    let no_key = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("d-1".into()),
            name: "draw_image".into(),
            arguments: json!({ "scene": "在窗边看雨", "use_subllm": false }),
        },
    );
    assert_eq!(no_key.status, ToolOutcomeStatus::Forbidden);
    assert_eq!(mm_reqs.lock().unwrap().len(), 0);

    // 2. Forbidden term -> InvalidArgs, 0 MiniMax HTTP hits.
    unsafe { std::env::set_var(env_key_name, "sk-test-minimax-secret") };
    let forbidden = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("d-2".into()),
            name: "draw_image".into(),
            arguments: json!({ "scene": "画面里有违禁元素" }),
        },
    );
    assert_eq!(forbidden.status, ToolOutcomeStatus::InvalidArgs);
    assert_eq!(mm_reqs.lock().unwrap().len(), 0);

    // 3. Text-to-image generation with sub-LLM scene completion -> `/v1/images/generations`.
    let gen_out = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("d-3".into()),
            name: "draw_image".into(),
            arguments: json!({
                "scene": "夜晚书桌前翻看笔记本",
                "use_reference": false,
                "use_subllm": true,
                "aspect_ratio": "16:9"
            }),
        },
    );
    assert_eq!(gen_out.status, ToolOutcomeStatus::Ok, "{:?}", gen_out);
    assert!(llm_hits.load(Ordering::SeqCst) >= 1);
    {
        let reqs = mm_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, "/v1/images/generations");
        assert!(reqs[0].1.contains("MiniMax-H3-Image"));
        assert!(reqs[0].1.contains("清新手绘风格"));
    }

    // 4. Reference-image edit -> switches to `/v1/images/edits` with `data:image/png;base64,...`.
    let edit_out = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("d-4".into()),
            name: "draw_image".into(),
            arguments: json!({
                "scene": "午后咖啡馆喝拿铁",
                "use_reference": true,
                "highspeed": true,
                "use_subllm": false
            }),
        },
    );
    assert_eq!(edit_out.status, ToolOutcomeStatus::Ok, "{:?}", edit_out);
    {
        let reqs = mm_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].0, "/v1/images/edits");
        assert!(reqs[1].1.contains("MiniMax-H3-Image-Highspeed"));
        assert!(reqs[1].1.contains("data:image/png;base64,"));
    }

    // 5. Upstream HTTP 500 -> ZERO auto-retry (count increases by strictly 1).
    mm_fail_500.store(true, Ordering::Relaxed);
    let fail_out = reg.execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("d-5".into()),
            name: "draw_image".into(),
            arguments: json!({ "scene": "阳台晒太阳", "use_reference": false, "use_subllm": false }),
        },
    );
    assert_ne!(fail_out.status, ToolOutcomeStatus::Ok);
    assert_eq!(
        mm_reqs.lock().unwrap().len(),
        3,
        "must NOT auto-retry on HTTP 500"
    );

    // 6. Non-owner denied.
    let ctx_other = make_tool_ctx(
        rt.store().as_ref(),
        &fg,
        &tool_cfg,
        &env.dm_other,
        "private",
        &env.other_actor,
        "person-1002",
        T0_MS + 100,
    );
    let denied = reg.execute(
        &ctx_other,
        &ToolCallProposal {
            id: Some("d-6".into()),
            name: "draw_image".into(),
            arguments: json!({ "scene": "测试画图" }),
        },
    );
    assert_eq!(denied.status, ToolOutcomeStatus::Forbidden);

    // 7. `/画图历史` command shows both ready and failed rows.
    let hist_view = make_turn_view(
        &env.input_id,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        "/画图历史",
    );
    let hist_dec = rt
        .plugin_manager()
        .try_handle_command(&hist_view, T0_MS + 200)
        .unwrap();
    let hist_txt = hist_dec.reply().unwrap_or("");
    assert!(hist_txt.contains("[ready]"), "{hist_txt}");
    assert!(hist_txt.contains("[failed]"), "{hist_txt}");

    unsafe { std::env::remove_var(env_key_name) };
    rt.plugin_manager().shutdown_all();
    mm_stop.store(true, Ordering::Relaxed);
    llm_stop.store(true, Ordering::Relaxed);
    let _ = mm_handle.join();
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn op_05_hello_sidecar_managed_stdio_tools_commands_feature_gate_and_host_callback() {
    let dir = temp_dir("hello-stdio");
    let root = repo_root();
    let server_py = root.join("plugins/examples/hello-sidecar/server.py");
    assert!(server_py.is_file(), "hello-sidecar server.py must exist");

    let (llm_addr, llm_hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    let plugins = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "hello-sidecar".into(),
            enabled: true,
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedStdio,
            command: Some("python3".into()),
            args: vec![server_py.to_string_lossy().into_owned()],
            timeout_ms: 5_000,
            requires_feature: Some("hello".into()),
            context_hook_enabled: true,
            allowed_host_caps: vec![PluginHostCapability::PresenceRead],
            settings: json!({
                "greeting": "Greetings",
                "requires_feature": "hello",
                "context_banner": "Hello sidecar live snippet"
            }),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let opts = base_serve_opts(Vec::new(), Vec::new(), plugins);
    let rt = Runtime::open_serve_full(&dir, &providers_path, opts).unwrap();
    assert!(rt.plugin_manager().is_plugin_running("hello-sidecar"));

    let env = seed_private_and_group_conversations(&rt);
    let fg = StoreFeatureAdapter(rt.store().as_ref());
    let tool_cfg = ToolConfig::default();

    // 1. Before enabling feature_gates(scope, "hello"), BOTH `/hello` command and `echo_note` tool
    //    must stay fail-closed!
    let cmd_view_off = make_turn_view(
        &env.input_id,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        "/hello world",
    );
    let denied_cmd = rt
        .plugin_manager()
        .try_handle_command(&cmd_view_off, T0_MS)
        .expect("/hello must fail-closed with a feature-gate denial while `hello` is disabled");
    let denied_text = denied_cmd.reply().unwrap_or("");
    assert!(
        denied_text.contains("未开启 hello"),
        "expected feature-gate denial notice, got: {denied_text}"
    );
    assert!(
        !denied_text.contains("Greetings"),
        "sidecar command must not execute while feature gate is disabled"
    );
    let denied_audits = rt
        .store()
        .query_plugin_audits(&silian_protocol::AdminPluginAuditsQuery {
            plugin_id: Some("hello-sidecar".into()),
            limit: Some(10),
            ..Default::default()
        })
        .unwrap();
    let denied_items = denied_audits
        .get("audits")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        denied_items.iter().any(|a| {
            a.get("event").and_then(|v| v.as_str()) == Some("command")
                && a.get("status").and_then(|v| v.as_str()) == Some("denied_feature")
        }),
        "feature-gate command denial must be audited, got: {denied_audits}"
    );

    let ctx_owner = make_tool_ctx(
        rt.store().as_ref(),
        &fg,
        &tool_cfg,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        T0_MS,
    );
    let tool_denied = rt.tool_registry().execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("hs-off".into()),
            name: "echo_note".into(),
            arguments: json!({ "text": "blocked note" }),
        },
    );
    assert_eq!(tool_denied.status, ToolOutcomeStatus::DeniedFeature);

    // 2. Enable feature_gates(dm_owner, "hello").
    rt.store()
        .set_feature_gate_for_conv(&env.dm_owner, "hello", true, T0_MS + 100)
        .unwrap();

    // 3. `/hello Silian` executes directly with ZERO LLM calls!
    let hits_before_cmd = llm_hits.load(Ordering::SeqCst);
    let cmd_view_on = make_turn_view(
        &env.input_id,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        "/hello Silian",
    );
    let dec_greet = rt
        .plugin_manager()
        .try_handle_command(&cmd_view_on, T0_MS + 200)
        .expect("expected /hello command to be handled once feature gate enabled");
    let greet_reply = dec_greet.reply().unwrap_or("");
    assert!(greet_reply.contains("Greetings Silian!"), "{greet_reply}");
    assert_eq!(
        llm_hits.load(Ordering::SeqCst),
        hits_before_cmd,
        "/hello slash command must bypass LLM completely"
    );

    // 4. `/hello presence` triggers bidirectional `host/presence` callback!
    let cmd_view_pres = make_turn_view(
        &env.input_id,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        "/hello presence",
    );
    let dec_pres = rt
        .plugin_manager()
        .try_handle_command(&cmd_view_pres, T0_MS + 300)
        .expect("expected /hello presence reply");
    let pres_reply = dec_pres.reply().unwrap_or("");
    assert!(
        pres_reply.contains("Host presence: phase="),
        "expected host/presence callback output, got: {pres_reply}"
    );

    // 5. `echo_note` MCP tool executes with `include_presence = true`, persists notes.json,
    //    and returns structured disclosable_facts.
    let tool_ok = rt.tool_registry().execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("hs-ok".into()),
            name: "echo_note".into(),
            arguments: json!({ "text": "brew oolong tea", "include_presence": true }),
        },
    );
    assert_eq!(tool_ok.status, ToolOutcomeStatus::Ok, "{tool_ok:?}");
    assert!(
        tool_ok.content.contains("brew oolong tea"),
        "{}",
        tool_ok.content
    );
    assert!(tool_ok.content.contains("presence="), "{}", tool_ok.content);
    assert!(
        !tool_ok.disclosable_facts.is_empty(),
        "echo_note should return disclosable_facts"
    );
    let notes_path = dir.join("plugins/data/hello-sidecar/notes.json");
    assert!(
        notes_path.is_file(),
        "notes.json should be persisted in data_dir"
    );

    // 6. L4 context hook injects read-only situational snippet into `plugin_context_snippets`.
    let mut l4_view = make_turn_view(
        &env.input_id,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        "check context",
    );
    rt.plugin_manager()
        .inject_l4_context(&mut l4_view, T0_MS + 400);
    let snips = &l4_view.persona.as_ref().unwrap().plugin_context_snippets;
    assert_eq!(snips.len(), 1, "expected 1 L4 snippet, got: {snips:?}");
    assert!(snips[0].contains("Hello sidecar live snippet"), "{snips:?}");

    rt.plugin_manager().shutdown_all();
    llm_stop.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn op_06_hello_sidecar_env_allowlist_fail_closed_and_secret_redaction() {
    let dir = temp_dir("hello-env-guard");
    let root = repo_root();
    let server_py = root.join("plugins/examples/hello-sidecar/server.py");
    let sentinel_secret = "sk-hello-allowlist-sentinel-88776655";

    let (llm_addr, _llm_hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    // Put sentinel secret into parent process env so we can prove `env_allowlist` truly strips it
    // unless explicitly allowlisted!
    unsafe { std::env::set_var("HELLO_API_KEY", sentinel_secret) };

    // Case A: `env_allowlist` is empty -> sidecar MUST NOT inherit `HELLO_API_KEY` (fail-closed!).
    let plugins_stripped = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "hello-sidecar".into(),
            enabled: true,
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedStdio,
            command: Some("python3".into()),
            args: vec![server_py.to_string_lossy().into_owned()],
            timeout_ms: 5_000,
            requires_feature: Some("hello".into()),
            env_allowlist: Vec::new(),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let rt_stripped = Runtime::open_serve_full(
        &dir.join("stripped"),
        &providers_path,
        base_serve_opts(Vec::new(), Vec::new(), plugins_stripped),
    )
    .unwrap();
    let env_a = seed_private_and_group_conversations(&rt_stripped);
    rt_stripped
        .store()
        .set_feature_gate_for_conv(&env_a.dm_owner, "hello", true, T0_MS)
        .unwrap();
    let sec_miss_view = make_turn_view(
        &env_a.input_id,
        &env_a.dm_owner,
        "private",
        &env_a.owner_actor,
        "person-1001",
        "/secret_check",
    );
    let dec_miss = rt_stripped
        .plugin_manager()
        .try_handle_command(&sec_miss_view, T0_MS + 100)
        .expect("expected /secret_check reply");
    let miss_reply = dec_miss.reply().unwrap_or("");
    assert!(
        miss_reply.contains("Fail-closed guard"),
        "expected fail-closed missing env notice, got: {miss_reply}"
    );
    assert!(!miss_reply.contains(sentinel_secret));
    rt_stripped.plugin_manager().shutdown_all();

    // Case B: `env_allowlist` includes `HELLO_API_KEY` -> sidecar sees it, succeeds, and NEVER echoes it!
    let plugins_allowed = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "hello-sidecar".into(),
            enabled: true,
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedStdio,
            command: Some("python3".into()),
            args: vec![server_py.to_string_lossy().into_owned()],
            timeout_ms: 5_000,
            requires_feature: Some("hello".into()),
            env_allowlist: vec!["HELLO_API_KEY".into()],
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let rt_allowed = Runtime::open_serve_full(
        &dir.join("allowed"),
        &providers_path,
        base_serve_opts(Vec::new(), Vec::new(), plugins_allowed),
    )
    .unwrap();
    let env_b = seed_private_and_group_conversations(&rt_allowed);
    rt_allowed
        .store()
        .set_feature_gate_for_conv(&env_b.dm_owner, "hello", true, T0_MS)
        .unwrap();
    let sec_ok_view = make_turn_view(
        &env_b.input_id,
        &env_b.dm_owner,
        "private",
        &env_b.owner_actor,
        "person-1001",
        "/secret_check",
    );
    let dec_ok = rt_allowed
        .plugin_manager()
        .try_handle_command(&sec_ok_view, T0_MS + 100)
        .expect("expected /secret_check reply");
    let ok_reply = dec_ok.reply().unwrap_or("");
    assert!(
        ok_reply.contains("Env guard OK")
            && ok_reply.contains(&format!("length={}", sentinel_secret.len())),
        "expected redacted env confirmation, got: {ok_reply}"
    );
    assert!(
        !ok_reply.contains(sentinel_secret),
        "secret value must NEVER be echoed in command reply"
    );
    let audits = rt_allowed
        .store()
        .query_plugin_audits(&silian_protocol::AdminPluginAuditsQuery::default())
        .unwrap();
    assert!(
        !audits.to_string().contains(sentinel_secret),
        "secret value must NEVER appear in plugin_audits"
    );

    unsafe { std::env::remove_var("HELLO_API_KEY") };
    rt_allowed.plugin_manager().shutdown_all();
    llm_stop.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn op_07_hello_sidecar_capability_gate_and_slash_bypass_zero_llm() {
    let dir = temp_dir("hello-caps-slash");
    let root = repo_root();
    let server_py = root.join("plugins/examples/hello-sidecar/server.py");

    let (llm_addr, llm_hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    // Mount `hello-sidecar` WITHOUT `PresenceRead` capability to verify strict host callback gate!
    let plugins = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "hello-sidecar".into(),
            enabled: true,
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedStdio,
            command: Some("python3".into()),
            args: vec![server_py.to_string_lossy().into_owned()],
            timeout_ms: 5_000,
            requires_feature: Some("hello".into()),
            allowed_host_caps: Vec::new(),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let mut opts = base_serve_opts(Vec::new(), Vec::new(), plugins);
    // Group 3009 is NOT in enabled_groups -> decoupled command-only group!
    opts.enabled_groups = vec!["2001".into()];
    let rt = Runtime::open_serve_full(&dir, &providers_path, opts).unwrap();

    let route = Route {
        instance: "qq-op".into(),
        self_id: "9000".into(),
    };
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    rt.store().on_connection_ready(&origin, T0_MS).unwrap();

    // 1. Owner enables `hello` in command-only group 3009 using generic `/开启 hello` business command!
    let _ = rt
        .store()
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("3009".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-open-hello".into(),
                occurred_ms: T0_MS + 100,
                segments: vec![Segment::Text("/开启 hello".into())],
            },
            T0_MS + 100,
        )
        .unwrap();
    let v_open = rt
        .store()
        .begin_attempt(T0_MS + 200)
        .unwrap()
        .expect("owner /开启 hello turn");
    let open_ref = rt
        .store()
        .commit(
            &v_open,
            &silian_kernel::CheckedDecision::silent(),
            T0_MS + 250,
        )
        .unwrap();
    assert!(open_ref.action.is_some());
    let grp_3009 = route.conversation_id(&Peer::Group("3009".into())).0;
    assert!(
        rt.store()
            .is_feature_enabled_for_conv(&grp_3009, "hello")
            .unwrap()
    );

    // 2. Non-owner regular member sends `/hello presence` in group 3009:
    //    - Admitted via decoupled group feature gate (even though group chat is OFF)
    //    - Host rejects `host/presence` callback with -32003 because `PresenceRead` is NOT granted!
    //    - ZERO LLM calls!
    let hits_before = llm_hits.load(Ordering::SeqCst);
    let pres_view = make_turn_view(
        "in-g3009-pres",
        &grp_3009,
        "group",
        &route.actor_id("2002").0,
        "person-2002",
        "/hello presence",
    );
    let dec_denied = rt
        .plugin_manager()
        .try_handle_command(&pres_view, T0_MS + 400)
        .expect("expected /hello presence handled with denial notice");
    let denied_txt = dec_denied.reply().unwrap_or("");
    assert!(
        denied_txt.contains("-32003"),
        "missing PresenceRead cap must deny host/presence with -32003, got: {denied_txt}"
    );
    assert_eq!(llm_hits.load(Ordering::SeqCst), hits_before);

    // 3. Owner disables `hello` via `/关闭 hello` -> `/hello` stops matching immediately.
    let _ = rt
        .store()
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Group("3009".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-close-hello".into(),
                occurred_ms: T0_MS + 500,
                segments: vec![Segment::Text("/关闭 hello".into())],
            },
            T0_MS + 500,
        )
        .unwrap();
    let v_close = rt
        .store()
        .begin_attempt(T0_MS + 600)
        .unwrap()
        .expect("owner /关闭 hello turn");
    let _ = rt
        .store()
        .commit(
            &v_close,
            &silian_kernel::CheckedDecision::silent(),
            T0_MS + 650,
        )
        .unwrap();
    assert!(
        !rt.store()
            .is_feature_enabled_for_conv(&grp_3009, "hello")
            .unwrap()
    );
    let closed_cmd = rt
        .plugin_manager()
        .try_handle_command(&pres_view, T0_MS + 700)
        .expect("closed feature must fail-closed with denial notice");
    let closed_text = closed_cmd.reply().unwrap_or("");
    assert!(
        closed_text.contains("未开启 hello"),
        "expected feature-gate denial after `/关闭 hello`, got: {closed_text}"
    );
    assert!(!closed_text.contains("Host presence:"));

    rt.plugin_manager().shutdown_all();
    llm_stop.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn op_09_plugin_media_life_sidecar_cookie_isolation_and_two_pass_annotation() {
    let dir = temp_dir("media-life");
    let sentinel_cookie = "SESSDATA=sentinel_secret_cookie_999";

    let cookie_file = dir.join("cookies.json");
    std::fs::write(
        &cookie_file,
        json!({ "bilibili": { "cookie": sentinel_cookie } }).to_string(),
    )
    .unwrap();

    // Fake Bilibili metadata HTTP server verifying opt-in legacy Cookie header arrives.
    let m_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    m_listener.set_nonblocking(true).unwrap();
    let m_addr = m_listener.local_addr().unwrap();
    let m_stop = Arc::new(AtomicBool::new(false));
    let saw_cookie = Arc::new(AtomicBool::new(false));
    let m_stop_bg = m_stop.clone();
    let saw_cookie_bg = saw_cookie.clone();
    let m_handle = thread::spawn(move || {
        while !m_stop_bg.load(Ordering::Relaxed) {
            match m_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains(sentinel_cookie) {
                        saw_cookie_bg.store(true, Ordering::SeqCst);
                    }
                    let body = json!({
                        "title": "夜雨钢琴独奏现场",
                        "creator": "音乐人样例",
                        "duration_seconds": 245,
                        "transcript": "00:00 钢琴轻起 01:10 弦乐渐入 02:30 尾声渐弱"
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

    let (llm_addr, llm_hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    let plugins = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "plugin-media-life".into(),
            enabled: true,
            kind: PluginKind::Native,
            transport: PluginTransport::InProcess,
            context_hook_enabled: true,
            allowed_host_caps: vec![PluginHostCapability::LlmComplete],
            settings: json!({
                "allow_legacy_cookie_file": true,
                "cookie_file": cookie_file.to_string_lossy(),
                "upstream_base_urls": {
                    "bilibili": format!("http://{m_addr}")
                }
            }),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let opts = base_serve_opts(Vec::new(), Vec::new(), plugins);
    let rt = Runtime::open_serve_full(&dir, &providers_path, opts).unwrap();
    assert!(rt.plugin_manager().is_plugin_running("plugin-media-life"));
    let env = seed_private_and_group_conversations(&rt);
    let fg = StoreFeatureAdapter(rt.store().as_ref());
    let tool_cfg = ToolConfig::default();
    let ctx_owner = make_tool_ctx(
        rt.store().as_ref(),
        &fg,
        &tool_cfg,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        T0_MS,
    );

    // 1. `media_inspect` parses Bilibili BV link, passes Cookie to upstream, never echoes Cookie.
    let insp = rt.tool_registry().execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("ml-1".into()),
            name: "media_inspect".into(),
            arguments: json!({ "url_or_ref": "https://www.bilibili.com/video/BV1xx411c7mD" }),
        },
    );
    assert_eq!(insp.status, ToolOutcomeStatus::Ok, "{:?}", insp);
    assert!(
        saw_cookie.load(Ordering::SeqCst),
        "upstream should receive cookie from read-only file"
    );
    assert!(insp.content.contains("夜雨钢琴独奏现场"));
    assert!(!insp.content.contains(sentinel_cookie));

    // 2. `media_annotate` calls `host/llm/complete` once, then reuses `content_hash` cache!
    let ann1 = rt.tool_registry().execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("ml-2".into()),
            name: "media_annotate".into(),
            arguments: json!({ "source": "bilibili", "item_id": "BV1xx411c7mD" }),
        },
    );
    assert_eq!(ann1.status, ToolOutcomeStatus::Ok, "{:?}", ann1);
    assert!(ann1.content.contains("新生成"), "{}", ann1.content);
    let hits_after_first = llm_hits.load(Ordering::SeqCst);
    assert_eq!(hits_after_first, 1);

    let ann2 = rt.tool_registry().execute(
        &ctx_owner,
        &ToolCallProposal {
            id: Some("ml-3".into()),
            name: "media_annotate".into(),
            arguments: json!({ "source": "bilibili", "item_id": "BV1xx411c7mD" }),
        },
    );
    assert_eq!(ann2.status, ToolOutcomeStatus::Ok);
    assert!(ann2.content.contains("缓存命中"), "{}", ann2.content);
    assert_eq!(
        llm_hits.load(Ordering::SeqCst),
        hits_after_first,
        "cached annotation must not call LLM"
    );

    // 3. L4 hook returns recent media feeling without leaking Cookie.
    let mut l4_view = make_turn_view(
        &env.input_id,
        &env.dm_owner,
        "private",
        &env.owner_actor,
        "person-1001",
        "在听啥",
    );
    rt.plugin_manager()
        .inject_l4_context(&mut l4_view, T0_MS + 500);
    let snips = &l4_view.persona.as_ref().unwrap().plugin_context_snippets;
    assert_eq!(snips.len(), 1);
    assert!(snips[0].contains("夜雨钢琴独奏现场"));
    assert!(!snips[0].contains(sentinel_cookie));

    // 4. Verify `media_life.db` and `plugin_audits` contain ZERO sentinel cookie.
    let db_bytes = std::fs::read(dir.join("plugins/data/plugin-media-life/media_life.db")).unwrap();
    assert!(!String::from_utf8_lossy(&db_bytes).contains(sentinel_cookie));
    let audits = rt
        .store()
        .query_plugin_audits(&silian_protocol::AdminPluginAuditsQuery::default())
        .unwrap();
    assert!(!audits.to_string().contains(sentinel_cookie));

    rt.plugin_manager().shutdown_all();
    m_stop.store(true, Ordering::Relaxed);
    llm_stop.store(true, Ordering::Relaxed);
    let _ = m_handle.join();
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn op_10_11_12_hybrid_coexistence_uds_hot_restart_v17_and_neutrality_scan() {
    let dir = temp_dir("hybrid-uds");
    let root = repo_root();
    let hello_py = root.join("plugins/examples/hello-sidecar/server.py");
    let meme_assets = dir
        .join("plugins")
        .join("data")
        .join("plugin-meme")
        .join("assets");
    std::fs::create_dir_all(&meme_assets).unwrap();

    let (llm_addr, _hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    let plugins = PluginsConfig {
        enabled: true,
        entries: vec![
            PluginEntryConfig {
                id: "plugin-meme".into(),
                enabled: true,
                kind: PluginKind::Native,
                transport: PluginTransport::InProcess,
                allowed_host_caps: vec![
                    PluginHostCapability::MediaRead,
                    PluginHostCapability::OutboundMedia,
                ],
                ..PluginEntryConfig::default()
            },
            PluginEntryConfig {
                id: "hello-sidecar".into(),
                enabled: true,
                kind: PluginKind::Sidecar,
                transport: PluginTransport::ManagedUds,
                command: Some("python3".into()),
                args: vec![hello_py.to_string_lossy().into_owned()],
                allowed_host_caps: vec![PluginHostCapability::PresenceRead],
                ..PluginEntryConfig::default()
            },
        ],
        ..PluginsConfig::default()
    };
    let opts = base_serve_opts(
        Vec::new(),
        vec![meme_assets.to_string_lossy().into_owned()],
        plugins,
    );
    let rt = Runtime::open_serve_full(&dir, &providers_path, opts).unwrap();

    // 1. Both Native (`plugin-meme`) and ManagedUds (`hello-sidecar`) are running together.
    let list_before = rt.plugin_manager().list_plugins_json();
    let items = list_before["plugins"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let sidecar_before = items.iter().find(|p| p["id"] == "hello-sidecar").unwrap();
    assert_eq!(sidecar_before["status"], "running");
    assert_eq!(sidecar_before["transport"], "managed_uds");
    let old_pid = sidecar_before["pid"].as_u64().unwrap();

    // 2. Hot-restart `hello-sidecar` without touching `plugin-meme` or `Runtime`.
    let restarted = rt
        .plugin_manager()
        .admin_restart_plugin("hello-sidecar", T0_MS + 1_000)
        .unwrap();
    assert_eq!(restarted["status"], "running");
    assert_ne!(restarted["pid"].as_u64().unwrap(), old_pid);
    assert!(rt.plugin_manager().is_plugin_running("plugin-meme"));

    // 3. Core SQLite schema MUST match `CURRENT_SCHEMA_VERSION`.
    let uv_out = Command::new("python3")
        .arg("-c")
        .arg(format!(
            "import sqlite3; c=sqlite3.connect({:?}); print(c.execute('PRAGMA user_version').fetchone()[0])",
            dir.join("silian.db").to_string_lossy()
        ))
        .output()
        .unwrap();
    assert!(uv_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&uv_out.stdout).trim(),
        silian_protocol::CURRENT_SCHEMA_VERSION.to_string()
    );

    rt.plugin_manager().shutdown_all();
    llm_stop.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);

    // 4. OP-12: 100% Persona, Account & Path Neutrality Static Scan across builtin plugins,
    //    Python SDK, and reference sidecar!
    let forbidden_bytes: &[&[u8]] = &[
        &[0xe5, 0xa5, 0x88, 0xe8, 0xb4, 0xb9],
        &[0xe7, 0xb3, 0xaf, 0xe7, 0xb3, 0xaf],
        &[0xe7, 0x99, 0xbd, 0xe5, 0xbc, 0x97],
        &[0x6e, 0x75, 0x6f, 0x6e, 0x75, 0x6f],
        &[0x6e, 0x61, 0x69, 0x66, 0x65, 0x69],
        &[0x31, 0x35, 0x30, 0x36, 0x36, 0x36, 0x34, 0x36, 0x32, 0x32],
        "上海".as_bytes(),
        "川西".as_bytes(),
        "千早爱音".as_bytes(),
        &[
            0x2f, 0x68, 0x6f, 0x6d, 0x65, 0x2f, 0x65, 0x74, 0x68, 0x61, 0x6e,
        ],
        &[0x61, 0x73, 0x74, 0x72, 0x62, 0x6f, 0x74],
    ];
    let scan_paths = [
        root.join("plugins/builtin/plugin-meme/src/lib.rs"),
        root.join("plugins/builtin/plugin-draw/src/lib.rs"),
        root.join("plugins/builtin/plugin-media-life/src/lib.rs"),
        root.join("plugins/builtin/plugin-media-life/src/sources.rs"),
        root.join("plugins/builtin/plugin-media-life/src/pipeline.rs"),
        root.join("plugins/builtin/plugin-media-life/src/parser.rs"),
        root.join("plugins/builtin/plugin-media-life/src/http_guard.rs"),
        root.join("personas/example/draw_profile.toml"),
        root.join("sdk/python/silian_mcp/__init__.py"),
        root.join("sdk/python/silian_mcp/silian_mcp.py"),
        root.join("plugins/examples/hello-sidecar/server.py"),
    ];
    for p in &scan_paths {
        let content =
            std::fs::read_to_string(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
        let low = content.to_lowercase();
        for raw in forbidden_bytes {
            let lit = std::str::from_utf8(raw).unwrap_or("");
            assert!(
                !low.contains(&lit.to_lowercase()),
                "persona/account/path literal found in {}",
                p.display()
            );
        }
    }
}

#[test]
fn cap_03_host_proactive_enqueue_capability_gate_and_plugin_media_life_share() {
    let dir = temp_dir("cap03-proactive-share");
    let (llm_addr, _llm_hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr);

    // 1. Plugin WITHOUT ProactiveEnqueue capability: auto_proactive_share fails safely & enqueues 0.
    let plugins_denied = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "plugin-media-life".into(),
            enabled: true,
            kind: PluginKind::Native,
            transport: PluginTransport::InProcess,
            allowed_host_caps: vec![PluginHostCapability::LlmComplete],
            settings: json!({
                "auto_proactive_share": true,
                "share_peer_id": "1001"
            }),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let rt_denied = Runtime::open_serve_full(
        &dir.join("denied"),
        &providers_path,
        base_serve_opts(Vec::new(), Vec::new(), plugins_denied),
    )
    .unwrap();
    let env_d = seed_private_and_group_conversations(&rt_denied);
    let fg_d = StoreFeatureAdapter(rt_denied.store().as_ref());
    let tool_cfg = ToolConfig::default();
    let ctx_d = make_tool_ctx(
        rt_denied.store().as_ref(),
        &fg_d,
        &tool_cfg,
        &env_d.dm_owner,
        "private",
        &env_d.owner_actor,
        "person-1001",
        T0_MS,
    );
    let _ = rt_denied.tool_registry().execute(
        &ctx_d,
        &ToolCallProposal {
            id: Some("cap03-d1".into()),
            name: "media_inspect".into(),
            arguments: json!({
                "source": "netease",
                "item_id": "99001",
                "title": "风起时",
                "transcript": "风起时的温柔"
            }),
        },
    );
    let ann_d = rt_denied.tool_registry().execute(
        &ctx_d,
        &ToolCallProposal {
            id: Some("cap03-d2".into()),
            name: "media_annotate".into(),
            arguments: json!({ "source": "netease", "item_id": "99001" }),
        },
    );
    assert_eq!(ann_d.status, ToolOutcomeStatus::Ok, "{:?}", ann_d);
    assert!(!ann_d.content.contains("已投递主动分享候选"));
    let cands_denied = rt_denied
        .store()
        .admin_proactive_companion_overview(T0_MS)
        .unwrap();
    assert_eq!(
        cands_denied["candidates"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0),
        0,
        "plugin without ProactiveEnqueue cap must not enqueue proactive candidate"
    );
    rt_denied.plugin_manager().shutdown_all();

    // 2. Plugin WITH ProactiveEnqueue capability: fresh annotation enqueues once; cache hit skips.
    let plugins_ok = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "plugin-media-life".into(),
            enabled: true,
            kind: PluginKind::Native,
            transport: PluginTransport::InProcess,
            allowed_host_caps: vec![
                PluginHostCapability::LlmComplete,
                PluginHostCapability::ProactiveEnqueue,
            ],
            settings: json!({
                "auto_proactive_share": true,
                "share_peer_id": "1001"
            }),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    let rt_ok = Runtime::open_serve_full(
        &dir.join("allowed"),
        &providers_path,
        base_serve_opts(Vec::new(), Vec::new(), plugins_ok),
    )
    .unwrap();
    let env_ok = seed_private_and_group_conversations(&rt_ok);
    let fg_ok = StoreFeatureAdapter(rt_ok.store().as_ref());
    let ctx_ok = make_tool_ctx(
        rt_ok.store().as_ref(),
        &fg_ok,
        &tool_cfg,
        &env_ok.dm_owner,
        "private",
        &env_ok.owner_actor,
        "person-1001",
        T0_MS,
    );
    let _ = rt_ok.tool_registry().execute(
        &ctx_ok,
        &ToolCallProposal {
            id: Some("cap03-a1".into()),
            name: "media_inspect".into(),
            arguments: json!({
                "source": "netease",
                "item_id": "99002",
                "title": "山间夜雨",
                "transcript": "细雨落青瓦"
            }),
        },
    );
    let ann_fresh = rt_ok.tool_registry().execute(
        &ctx_ok,
        &ToolCallProposal {
            id: Some("cap03-a2".into()),
            name: "media_annotate".into(),
            arguments: json!({ "source": "netease", "item_id": "99002" }),
        },
    );
    assert_eq!(ann_fresh.status, ToolOutcomeStatus::Ok, "{:?}", ann_fresh);
    assert!(
        ann_fresh.content.contains("已投递主动分享候选"),
        "{}",
        ann_fresh.content
    );
    let cands_after_fresh = rt_ok
        .store()
        .admin_proactive_companion_overview(T0_MS)
        .unwrap();
    let arr1 = cands_after_fresh["candidates"].as_array().unwrap();
    assert_eq!(arr1.len(), 1, "expected 1 proactive candidate: {:?}", arr1);
    assert_eq!(arr1[0]["trigger_kind"], "life_spillover");
    assert_eq!(arr1[0]["source_ref"], "media_life:netease:99002");

    // Second annotate hits cache -> must NOT enqueue another proactive candidate.
    let ann_cached = rt_ok.tool_registry().execute(
        &ctx_ok,
        &ToolCallProposal {
            id: Some("cap03-a3".into()),
            name: "media_annotate".into(),
            arguments: json!({ "source": "netease", "item_id": "99002" }),
        },
    );
    assert!(ann_cached.content.contains("缓存命中"));
    assert!(!ann_cached.content.contains("已投递主动分享候选"));
    let cands_after_cache = rt_ok
        .store()
        .admin_proactive_companion_overview(T0_MS)
        .unwrap();
    assert_eq!(cands_after_cache["candidates"].as_array().unwrap().len(), 1);

    rt_ok.plugin_manager().shutdown_all();
    llm_stop.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

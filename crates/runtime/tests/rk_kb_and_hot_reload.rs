#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Phase 1 offline acceptance test suite (`RK-01`–`RK-08`) for `rust-mc-l1-and-kb` (`v24`):
//! - RK-01: SQLite `v23 -> v24` additive migration, online backup (with `knowledge/**/*.md`), and `seal_memory`/`restore_memory` FTS rebuild.
//! - RK-02: External read-only Markdown `rules.md` hot reload (mtime+size) & illegal namespace / symlink path-escape rejection.
//! - RK-03: Built-in `kb_*` L0 tools Fail-Closed write gate, global + `minecraft` sanitizer zero-write rejection, monotonic revision rollback, and soft-delete FTS cleanup.
//! - RK-04: L4 domain rules digest + active notes recall (excluding deprecated), char budgets, and byte-identical L1–L3 KV-Cache prefix for BOTH Express & Deliberate.
//! - RK-05: Plugin KB least-privilege isolation (`KnowledgeRead` + `allowed_kb_namespaces`) and `/api/admin/kb/*` HTTP API (401 auth, 403 cookie CSRF, full CRUD/revisions/rollback/reload).
//! - RK-06: Generic Rust MCP Sidecar shell (`serve_native_plugin_mcp`) over `ManagedUds` with full-duplex unprompted `host/presence` callback & dynamic `0 -> 2 -> 0` `notifications/tools/list_changed` tool refresh.
//! - RK-07: `InboundChat` end-to-end L0 pipeline, body-free `plugin_audits`, non-UTC+8 timezone check, and `Forbidden` capability gate.
//! - RK-08: Mount-volume atomic binary swap (hidden tmp + `chmod 0755` + `rename`) + `POST /api/admin/plugins/:id/restart` zero-downtime hot swap during concurrent local session & OneBot connection.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start_with_options as start_admin_with_options};
use silian_kernel::{
    DeliberateInput, ExpressInput, ToolCallProposal, ToolContext, ToolOutcomeStatus, TurnView,
};
use silian_model::{render_deliberate_system_prompt, render_express_system_prompt};
use silian_plugin_api::{
    NativePlugin, PluginContextHookRequest, PluginContextHookResponse, PluginError, PluginHost,
    PluginInboundChatReq, PluginManifest, PluginToolCallRequest, PluginToolCallResponse,
    mcp_server::serve_native_plugin_mcp,
};
use silian_protocol::{
    ActorId, AdminPluginAuditsQuery, ChannelAdminConfig, ChannelConnectionStatus, ChannelControl,
    ChannelKind, ChatBatchingConfig, ConversationId, GlobalSocialConfig, KbConfidence, KbUpsertReq,
    KnowledgeConfig, Message, Origin, OutboundMediaConfig, Peer, PlatformMessage,
    PluginEntryConfig, PluginHostCapability, PluginKind, PluginTransport, PluginsConfig,
    ProactiveCompanionConfig, Route, Segment, SegmentedReplyConfig, Sessions, SideEffectClass,
    SocialFeedConfig, ToolConfig, ToolSpec, VisionConfig, WorldLifeConfig,
};
use silian_runtime::{Runtime, ServeOptions};
use silian_store_sqlite::{
    BackupSnapshotOptions, KbStoreError, Store, create_backup_snapshot, verify_backup_snapshot,
};
use silian_world::{MoodState, PersonaContext, Presence, RelationshipTier, SpeakerAuthMeta};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

// §5 Fixed Neutral Synthetic Fixtures
const NOW_MS: i64 = 1_764_600_000_000;
const TZ_UTC8_MS: i64 = 28_800_000;
const TZ_UTC0_MS: i64 = 0;
const TZ_UTC9_MS: i64 = 32_400_000;
const OWNER_ACTOR: &str = "actor:owner_demo";
const OWNER_MC_NAME: &str = "DemoOwner";
const BUDDY_MC_NAME: &str = "DemoBuddy";
const STRANGER_MC_NAME: &str = "StrangerX";
const CONV_PRIVATE_OWNER: &str = "conv:private:owner_demo";
const CONV_GROUP_DEMO: &str = "conv:group:demo_g1";
const SENTINEL_TOKEN: &str = "SENTINEL_MC_TOKEN_99887766";

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(1);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        % 1_000_000_000;
    // Keep path short so Unix domain socket paths stay well under 108 bytes.
    let p = std::env::temp_dir().join(format!("srk-{tag}-{}-{seq}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn query_sqlite_scalar(db_path: &Path, sql: &str) -> String {
    let out = Command::new("python3")
        .arg("-c")
        .arg(
            "import sqlite3, sys; \
             c = sqlite3.connect(sys.argv[1]); \
             row = c.execute(sys.argv[2]).fetchone(); \
             c.close(); \
             print('' if row is None else str(row[0]))",
        )
        .arg(db_path)
        .arg(sql)
        .output()
        .expect("run python3 sqlite3 query");
    assert!(
        out.status.success(),
        "sqlite3 query failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_providers_toml(path: &Path, llm_addr: SocketAddr) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"mock-neutral-llm\"\napi_key = \"sk-rk-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 32768\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

fn read_full_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: usize = 0;

    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = String::from_utf8_lossy(&raw[..end]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && raw.len() >= end + content_length
                {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

struct MockLlmServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockLlmServer {
    fn start(express_reply: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let req = read_full_http_request(&mut stream);
                        let content = if req.contains("recall_task") {
                            r#"{"evidence_ids":[]}"#.to_owned()
                        } else if req.contains("relation_task") {
                            r#"{"kind":"skip"}"#.to_owned()
                        } else if req.contains("deliberate_task") {
                            r#"{"kind":"decide","intent":{"kind":"answer"},"fact_ids":[]}"#
                                .to_owned()
                        } else if req.contains("express_task")
                            || req.contains("role-templates-p7-v1:express")
                        {
                            json!({ "text": express_reply }).to_string()
                        } else if req.contains("review_task") {
                            r#"{"allow":true,"reject_code":"none","reason":null}"#.to_owned()
                        } else if req.contains("reflect_task") {
                            r#"{"relations":[],"memorize":[],"social_grades":[]}"#.to_owned()
                        } else if req.contains("summarize_task") {
                            r#"{"text":"摘要","evidence_ids":["e1"]}"#.to_owned()
                        } else {
                            r#"{"allow":true}"#.to_owned()
                        };
                        let body = json!({
                            "id": "mock-rk-llm",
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
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockLlmServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn base_serve_opts(plugins: PluginsConfig, knowledge: KnowledgeConfig) -> ServeOptions {
    ServeOptions {
        route: Route {
            instance: "rk-test".into(),
            self_id: "9000".into(),
        },
        owner_ids: vec!["owner_demo".into()],
        private_chat_enabled: true,
        private_peers: vec!["owner_demo".into(), "demo_buddy".into()],
        enabled_groups: vec!["demo_g1".into()],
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
        vision: VisionConfig::default(),
        world_life: WorldLifeConfig::default(),
        proactive_companion: ProactiveCompanionConfig::default(),
        outbound_media: OutboundMediaConfig::default(),
        channel_admin: ChannelAdminConfig::default(),
        social_feed: SocialFeedConfig::default(),
        plugins,
        group_gate: Default::default(),
        knowledge,
    }
}

struct DummyChannelControl {
    connected: Arc<AtomicBool>,
}

impl ChannelControl for DummyChannelControl {
    fn trigger_group_member_refresh(&self, _group_id: &str) -> bool {
        true
    }
    fn connection_snapshot(&self) -> ChannelConnectionStatus {
        let connected = self.connected.load(Ordering::SeqCst);
        ChannelConnectionStatus {
            kind: ChannelKind::OneBotV11,
            instance: "rk-test".into(),
            self_id: "9000".into(),
            connected,
            peer_online: connected,
            generation: 1,
            listen: "127.0.0.1:6199".into(),
        }
    }
}

fn sample_persona_context() -> PersonaContext {
    PersonaContext {
        persona_id: "neutral-rk".into(),
        display_name: "NeutralDemo".into(),
        identity_brief: "Neutral test persona for Phase 1 acceptance.".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "保持平稳克制".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "熟人".into(),
        boundary_guidance: Vec::new(),
        tone: "calm".into(),
        expression_rules: vec!["简短自然".into()],
        worldbook_snippets: Vec::new(),
        negative_canon: Vec::new(),
        daily_texture: Vec::new(),
        voice_cues: Vec::new(),
        origin_memories: Vec::new(),
        local_time_label: Some("16:00（下午）".into()),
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
    conv: &str,
    kind: &str,
    actor: &str,
    presented_text: &str,
    tz_offset_ms: i64,
    persona: Option<PersonaContext>,
) -> TurnView {
    TurnView {
        turn: "t-rk".into(),
        input: "in-rk".into(),
        audience: conv.into(),
        kind: kind.into(),
        attempt: 1,
        revision: 1,
        valid_until: None,
        term: 1,
        members: Vec::new(),
        audience_version: 1,
        bound_person: None,
        presented: vec![presented_text.into()],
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
        persona,
        speakers: vec![SpeakerAuthMeta {
            speaker_id: actor.into(),
            is_owner: true,
            trusted_label: None,
            display_name: Some(OWNER_MC_NAME.into()),
            group_role: None,
            relationship_tier: None,
            adversarial_flags: Vec::new(),
        }],
        adversarial_flags: Vec::new(),
        persona_guard_snippets: Vec::new(),
        agentic_recall_max_steps: 0,
        agentic_memorize_enabled: false,
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        search_enabled: false,
        primary_actor: actor.into(),
        primary_person: actor.into(),
        direct_addressed_actors: vec![actor.into()],
        private_memory_guard_texts: Vec::new(),
        pending_media: Vec::new(),
        closing_candidate: false,
        tz_offset_ms,
        current_group_name: None,
        shared_groups: Vec::new(),
    }
}

// ---------- Child Sidecar Entrypoint for RK-06 & RK-08 ----------

struct RkDuplexSidecarPlugin {
    phase: Arc<AtomicUsize>,
    status_file: PathBuf,
    trigger_file: PathBuf,
}

impl NativePlugin for RkDuplexSidecarPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "rk-duplex-sidecar".into(),
            version: "1.0.0".into(),
            display_name: "RK Duplex Sidecar".into(),
            description: "Full-duplex Rust MCP sidecar for RK-06".into(),
            requires_feature: None,
        }
    }

    fn tools(&self) -> Vec<ToolSpec> {
        if self.phase.load(Ordering::Acquire) == 1 {
            vec![
                ToolSpec {
                    name: "rk_duplex_alpha".into(),
                    description: "Dynamic tool alpha".into(),
                    parameters: json!({
                        "type": "object",
                        "properties": { "msg": { "type": "string" } }
                    }),
                    side_effect: SideEffectClass::ReadOnlyLocal,
                    allow_private_input: false,
                    requires_feature: None,
                    mcp_server: None,
                },
                ToolSpec {
                    name: "rk_duplex_beta".into(),
                    description: "Dynamic tool beta".into(),
                    parameters: json!({ "type": "object" }),
                    side_effect: SideEffectClass::ReadOnlyLocal,
                    allow_private_input: false,
                    requires_feature: None,
                    mcp_server: None,
                },
            ]
        } else {
            Vec::new()
        }
    }

    fn call_tool(
        &self,
        _host: &dyn PluginHost,
        req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        let msg = req
            .arguments
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("ok");
        Ok(PluginToolCallResponse {
            is_error: false,
            text: format!("duplex_tool:{}:{msg}", req.tool_name),
            disclosable_facts: Vec::new(),
            outbound_segments: Vec::new(),
            result_hosts: Vec::new(),
        })
    }

    fn on_host_ready(&self, host: Arc<dyn PluginHost>) -> Result<(), PluginError> {
        let phase = Arc::clone(&self.phase);
        let status_file = self.status_file.clone();
        let trigger_file = self.trigger_file.clone();
        thread::spawn(move || {
            // Wait briefly so initial handshake finishes completely and ZERO host->plugin RPC is in flight.
            thread::sleep(Duration::from_millis(120));

            let t0 = Instant::now();
            let presence_res = host.get_presence("rk-duplex-sidecar", NOW_MS);
            let elapsed_ms = t0.elapsed().as_millis() as u64;

            let status_payload = match presence_res {
                Ok(snap) => json!({
                    "ok": true,
                    "presence": snap.presence,
                    "elapsed_ms": elapsed_ms,
                }),
                Err(e) => json!({
                    "ok": false,
                    "error": e.to_string(),
                    "elapsed_ms": elapsed_ms,
                }),
            };
            let _ = std::fs::write(&status_file, status_payload.to_string());

            // Transition 0 -> 2 tools and notify host asynchronously.
            phase.store(1, Ordering::Release);
            let _ = host.notify_tools_changed("rk-duplex-sidecar");

            // Wait for host test to observe 2 tools and drop the trigger file (no RPC in flight).
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if trigger_file.exists() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }

            // Transition 2 -> 0 tools and notify host asynchronously.
            phase.store(2, Ordering::Release);
            let _ = host.notify_tools_changed("rk-duplex-sidecar");
        });
        Ok(())
    }
}

struct RkHotSidecarPlugin {
    version_tag: &'static str,
    tool_name: &'static str,
}

impl NativePlugin for RkHotSidecarPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "rk-hot-plugin".into(),
            version: format!("{}.0.0", self.version_tag),
            display_name: "RK Hot Swap Sidecar".into(),
            description: "Hot-swappable Rust MCP sidecar for RK-08".into(),
            requires_feature: None,
        }
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: self.tool_name.into(),
            description: format!("Hot swap tool {}", self.version_tag),
            parameters: json!({ "type": "object" }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }]
    }

    fn call_tool(
        &self,
        _host: &dyn PluginHost,
        req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        Ok(PluginToolCallResponse {
            is_error: false,
            text: format!(
                "hot_{}_ok:{}:pid={}",
                self.version_tag,
                req.tool_name,
                std::process::id()
            ),
            disclosable_facts: Vec::new(),
            outbound_segments: Vec::new(),
            result_hosts: Vec::new(),
        })
    }
}

/// Child-process entrypoint for RK-06 & RK-08 `ManagedUds` Rust MCP sidecars.
/// Returns immediately in 0ms during normal `cargo test` runs when `SILIAN_RK_SIDECAR_ROLE` is unset.
#[test]
fn rk_sidecar_child_entrypoint() {
    let Ok(role) = std::env::var("SILIAN_RK_SIDECAR_ROLE") else {
        return;
    };
    let role = role.trim();
    if role.is_empty() {
        return;
    }
    match role {
        "duplex" => {
            let status_file = PathBuf::from(
                std::env::var("SILIAN_RK_STATUS_FILE").expect("SILIAN_RK_STATUS_FILE missing"),
            );
            let trigger_file = PathBuf::from(
                std::env::var("SILIAN_RK_TRIGGER_FILE").expect("SILIAN_RK_TRIGGER_FILE missing"),
            );
            let plugin = Arc::new(RkDuplexSidecarPlugin {
                phase: Arc::new(AtomicUsize::new(0)),
                status_file,
                trigger_file,
            });
            serve_native_plugin_mcp(plugin).expect("serve_native_plugin_mcp duplex");
        }
        "hot_v1" => {
            let plugin = Arc::new(RkHotSidecarPlugin {
                version_tag: "v1",
                tool_name: "rk_hot_v1_tool",
            });
            serve_native_plugin_mcp(plugin).expect("serve_native_plugin_mcp hot_v1");
        }
        "hot_v2" => {
            let plugin = Arc::new(RkHotSidecarPlugin {
                version_tag: "v2",
                tool_name: "rk_hot_v2_tool",
            });
            serve_native_plugin_mcp(plugin).expect("serve_native_plugin_mcp hot_v2");
        }
        other => panic!("unknown SILIAN_RK_SIDECAR_ROLE: {other}"),
    }
}

// ---------- Native Test Plugins for RK-04, RK-05, RK-07 ----------

struct HostCaptureNativePlugin {
    id: String,
    active_kb: Arc<AtomicBool>,
    captured_host: Arc<OnceLock<Arc<dyn PluginHost>>>,
}

impl NativePlugin for HostCaptureNativePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: self.id.clone(),
            version: "0.1.0".into(),
            display_name: self.id.clone(),
            description: "Neutral host-capturing test plugin".into(),
            requires_feature: None,
        }
    }

    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn call_tool(
        &self,
        _host: &dyn PluginHost,
        _req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        Err(PluginError::NotSupported("no tools".into()))
    }

    fn on_host_ready(&self, host: Arc<dyn PluginHost>) -> Result<(), PluginError> {
        let _ = self.captured_host.set(host);
        Ok(())
    }

    fn active_kb_namespaces(&self, _req: &PluginContextHookRequest) -> Vec<String> {
        if self.active_kb.load(Ordering::Acquire) {
            vec!["minecraft".into()]
        } else {
            Vec::new()
        }
    }

    fn collect_l4_context(
        &self,
        _host: &dyn PluginHost,
        _req: &PluginContextHookRequest,
    ) -> Result<PluginContextHookResponse, PluginError> {
        let active_kb_namespaces = if self.active_kb.load(Ordering::Acquire) {
            vec!["minecraft".into()]
        } else {
            Vec::new()
        };
        Ok(PluginContextHookResponse {
            snippets: Vec::new(),
            active_kb_namespaces,
        })
    }
}

// =========================================================================
// RK-01: SQLite v23 -> v24 additive migration, online backup & restore FTS
// =========================================================================

#[test]
fn rk_01_sqlite_v23_to_v24_upgrade_backup_and_restore_rebuilds_fts() {
    let root = TempDirGuard(temp_dir("rk01"));
    let v23_backup = root.0.join("v23-backup");
    let live_dir = root.0.join("live");
    let snap_dir = root.0.join("snap");
    let restored_dir = root.0.join("restored");
    let tail_path = root.0.join("sealed-tail.json");
    let seal_path = root.0.join("sealed-watermark.json");
    std::fs::create_dir_all(&v23_backup).unwrap();
    std::fs::create_dir_all(&live_dir).unwrap();

    // 1. Construct a genuine pre-v24 (`v23`) SQLite DB with pre-existing synthetic rows + valid baseline journal.
    let sql_dir = repo_root().join("crates/store-sqlite/src");
    let py_v23 = Command::new("python3")
        .arg("-c")
        .arg(
            "import hashlib, json, pathlib, sqlite3, sys; \
             sql_dir = pathlib.Path(sys.argv[1]); \
             db_path = pathlib.Path(sys.argv[2]); \
             conn = sqlite3.connect(db_path); \
             files = ['schema.sql'] + [f'v{i}.sql' for i in range(2, 24)]; \
             [conn.executescript((sql_dir / f).read_text(encoding='utf-8')) for f in files]; \
             conn.execute('INSERT INTO actors(id) VALUES (?)', (sys.argv[3],)); \
             conn.execute('INSERT INTO conversations(id, kind) VALUES (?, ?)', (sys.argv[4], 'private')); \
             conn.execute('INSERT INTO conversations(id, kind) VALUES (?, ?)', (sys.argv[5], 'group')); \
             conn.execute('INSERT INTO members(conversation, actor, since, until) VALUES (?, ?, 0, NULL)', (sys.argv[4], sys.argv[3])); \
             proj = {}; \
             [proj.__setitem__(t, {str(r[0]): list(r[1:]) for r in rows}) for t in ('actors', 'conversations', 'members', 'revisions', 'memory_policy_epoch') for rows in [conn.execute(f'SELECT rowid, * FROM \"{t}\"').fetchall()] if rows]; \
             payload = json.dumps({'format': 1, 'baseline': proj}, separators=(',', ':')); \
             prev = conn.execute('SELECT digest FROM watermark WHERE id=1').fetchone()[0]; \
             digest = hashlib.sha256(prev + payload.encode('utf-8')).digest(); \
             conn.execute('INSERT INTO journal(seq, payload, digest) VALUES(1, ?, ?)', (payload, digest)); \
             conn.execute('UPDATE watermark SET seq=1, digest=? WHERE id=1', (digest,)); \
             conn.commit(); \
             assert conn.execute('PRAGMA user_version').fetchone()[0] == 23; \
             conn.close()",
        )
        .arg(&sql_dir)
        .arg(v23_backup.join("silian.db"))
        .arg(OWNER_ACTOR)
        .arg(CONV_PRIVATE_OWNER)
        .arg(CONV_GROUP_DEMO)
        .output()
        .expect("build genuine v23 db");
    assert!(
        py_v23.status.success(),
        "building v23 db failed: {}",
        String::from_utf8_lossy(&py_v23.stderr)
    );
    assert_eq!(
        query_sqlite_scalar(&v23_backup.join("silian.db"), "PRAGMA user_version"),
        "23"
    );
    std::fs::copy(v23_backup.join("silian.db"), live_dir.join("silian.db")).unwrap();

    // 2. Reopen via Store::open -> upgrades cleanly to v24 without disturbing pre-existing tables.
    let note_id = {
        let store = Store::open(&live_dir).expect("Store::open upgrades v23 -> v24");
        assert_eq!(
            query_sqlite_scalar(&live_dir.join("silian.db"), "PRAGMA user_version"),
            "24"
        );
        assert_eq!(
            query_sqlite_scalar(
                &live_dir.join("silian.db"),
                "SELECT COUNT(*) FROM actors WHERE id='actor:owner_demo'"
            ),
            "1",
            "pre-existing actors table must remain intact"
        );
        assert_eq!(
            query_sqlite_scalar(
                &live_dir.join("silian.db"),
                "SELECT COUNT(*) FROM conversations WHERE id IN ('conv:private:owner_demo','conv:group:demo_g1')"
            ),
            "2",
            "pre-existing conversations table must remain intact"
        );

        // Write Chinese kb_notes v1 + revise to v2.
        let v1 = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("iron-smelt-guide".into()),
                    title: "铁矿冶炼与夜营经验".into(),
                    summary: "先备木炭再建熔炉".into(),
                    body: "初入矿洞前先砍原木烧制木炭，准备充足火把和石镐。".into(),
                    tags: vec!["挖矿".into(), "熔炼".into()],
                    confidence: KbConfidence::Tentative,
                    change_reason: "initial_note".into(),
                    pinned: Some(true),
                },
                "self",
                OWNER_ACTOR,
                200,
                20,
                NOW_MS,
            )
            .unwrap();
        assert_eq!(v1.version, 1);

        let v2 = store
            .kb_upsert_note(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("iron-smelt-guide".into()),
                    title: "铁矿冶炼与夜营经验".into(),
                    summary: "熔炉配木炭并留备用火把".into(),
                    body: "挖到粗铁后回地面搭建熔炉，优先锻造铁镐与盾牌，夜营记得放置木门与火把。"
                        .into(),
                    tags: vec!["挖矿".into(), "熔炼".into(), "避难所".into()],
                    confidence: KbConfidence::Verified,
                    change_reason: "verified_in_survival".into(),
                    pinned: Some(true),
                },
                "owner",
                OWNER_ACTOR,
                200,
                20,
                NOW_MS + 10_000,
            )
            .unwrap();
        assert_eq!(v2.version, 2);
        assert_eq!(v2.note_id, v1.note_id);

        // 3. Write <data_dir>/knowledge/minecraft/rules.md and a .tmp file, run online backup + verify.
        let rules_dir = live_dir.join("knowledge").join("minecraft");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.md"),
            "# Minecraft 通用规则\n\n## Digest\n行动前先确认工具、火把与返程安全。\n",
        )
        .unwrap();
        std::fs::write(rules_dir.join("rules.md.tmp"), "temporary incomplete write").unwrap();

        let manifest =
            create_backup_snapshot(&live_dir, &snap_dir, &BackupSnapshotOptions::default())
                .expect("create_backup_snapshot");
        assert_eq!(
            manifest.silian_db_seal.as_ref().map(|s| s.user_version),
            Some(24)
        );
        assert!(
            manifest.files.iter().any(
                |f| f.path == "silian-db/knowledge/minecraft/rules.md" && f.kind == "knowledge"
            ),
            "backup manifest must include silian-db/knowledge/minecraft/rules.md"
        );
        assert!(
            !manifest.files.iter().any(|f| f.path.contains(".tmp")),
            "backup manifest must exclude .tmp files"
        );
        let verify = verify_backup_snapshot(&snap_dir).expect("verify_backup_snapshot");
        assert!(verify.ok);
        assert_eq!(
            verify.silian_db_seal.as_ref().map(|s| s.user_version),
            Some(24)
        );

        v2.note_id
    };

    // 4. Seal live v24 memory & restore from pristine v23 backup + sealed v24 tail into fresh target dir!
    let seal_json = Store::seal_memory(&live_dir, Some(&tail_path)).expect("seal_memory");
    std::fs::write(&seal_path, seal_json).unwrap();
    Store::restore_memory(&restored_dir, &v23_backup, &tail_path, &seal_path)
        .expect("restore_memory v23->v24");

    assert_eq!(
        query_sqlite_scalar(&restored_dir.join("silian.db"), "PRAGMA user_version"),
        "24"
    );
    assert_eq!(
        query_sqlite_scalar(
            &restored_dir.join("silian.db"),
            "SELECT COUNT(*) FROM kb_notes_fts"
        ),
        "1",
        "kb_notes_fts must be automatically rebuilt after restore_memory"
    );

    let restored = Store::open(&restored_dir).expect("open restored v24 store");
    let note = restored
        .kb_get_note_by_id(&note_id)
        .unwrap()
        .expect("restored kb_note missing");
    assert_eq!(note.version, 2);
    assert_eq!(note.confidence, KbConfidence::Verified);
    assert!(note.pinned);
    assert!(note.body.contains("铁镐与盾牌"));

    let revs = restored.kb_list_revisions(&note_id).unwrap();
    assert_eq!(revs.len(), 2);
    assert_eq!(revs[0].version, 2);
    assert_eq!(revs[0].change_reason, "verified_in_survival");
    assert_eq!(revs[1].version, 1);
    assert_eq!(revs[1].change_reason, "initial_note");

    // Verify FTS MATCH directly and via Store Chinese search query.
    let fts_hits = restored
        .kb_search_notes(Some("minecraft"), Some("铁镐 盾牌 熔炉"), None, false, 5)
        .unwrap();
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].0.note_id, note_id);
}

// =========================================================================
// RK-02: External Markdown rules hot reload & path escape rejection
// =========================================================================

#[test]
fn rk_02_external_rules_hot_reload_and_path_escape_rejection() {
    let root = TempDirGuard(temp_dir("rk02"));
    let db_dir = root.0.join("db");
    let rules_dir = root.0.join("rules");
    std::fs::create_dir_all(rules_dir.join("minecraft")).unwrap();
    let rules_file = rules_dir.join("minecraft").join("rules.md");
    std::fs::write(
        &rules_file,
        "# Minecraft 规则 v1\n\n## Digest\n初版摘要：出门探索前先带火把与木镐。\n\n## 生存\n注意天黑前搭避难所。\n",
    )
    .unwrap();

    let mock_llm = MockLlmServer::start("ok");
    let prov = root.0.join("providers.toml");
    write_providers_toml(&prov, mock_llm.addr);

    let kb_cfg = KnowledgeConfig {
        enabled: true,
        rules_dir: Some(rules_dir.to_string_lossy().into_owned()),
        ..KnowledgeConfig::default()
    };
    let runtime = Runtime::open_serve_full(
        &db_dir,
        &prov,
        base_serve_opts(PluginsConfig::default(), kb_cfg),
    )
    .expect("open runtime");

    let reg = runtime.tool_registry();
    let tool_cfg = ToolConfig::default();
    let store = runtime.store();
    let mk_ctx = || ToolContext {
        turn_id: "t-rk02",
        attempt: 1,
        conversation: CONV_PRIVATE_OWNER,
        audience_kind: "private",
        person_id: OWNER_ACTOR,
        actor: OWNER_ACTOR,
        via: "tool",
        now_ms: NOW_MS,
        deadline_ms: NOW_MS + 30_000,
        turn_step: 0,
        private_memories: &[],
        presented_texts: &[],
        search_feature_enabled: false,
        feature_checker: None,
        calendar: store.as_ref(),
        tool_config: &tool_cfg,
    };

    // 1. Read v1 via Runtime::knowledge(), kb_search, and kb_read(slug_or_id="rules").
    let doc_v1 = runtime
        .knowledge()
        .rules_loader()
        .load_namespace("minecraft")
        .unwrap()
        .expect("v1 rules loaded");
    assert!(doc_v1.digest.contains("初版摘要"));

    let search_v1 = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("s1".into()),
            name: "kb_search".into(),
            arguments: json!({ "namespace": "minecraft", "query": "木镐" }),
        },
    );
    assert_eq!(search_v1.status, ToolOutcomeStatus::Ok);
    assert!(search_v1.content.contains("初版摘要"));

    let read_v1 = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("r1".into()),
            name: "kb_read".into(),
            arguments: json!({ "namespace": "minecraft", "slug_or_id": "rules" }),
        },
    );
    assert_eq!(read_v1.status, ToolOutcomeStatus::Ok);
    assert!(read_v1.content.contains("初版摘要"));

    // 2. Modify rules.md on disk WITHOUT restarting Runtime -> new Digest served immediately!
    std::fs::write(
        &rules_file,
        "# Minecraft 规则 v2\n\n## Digest\n热更新新版摘要：优先准备石镐、圆石、熟肉与充足火把，下矿前先标记安全返程点。\n\n## 进阶技巧\n发现铁矿时用石镐采集并留好回程通道。\n",
    )
    .unwrap();

    let doc_v2 = runtime
        .knowledge()
        .rules_loader()
        .load_namespace("minecraft")
        .unwrap()
        .expect("v2 rules hot-reloaded");
    assert!(doc_v2.digest.contains("热更新新版摘要"));
    assert!(!doc_v2.digest.contains("初版摘要"));

    let read_v2 = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("r2".into()),
            name: "kb_read".into(),
            arguments: json!({ "namespace": "minecraft", "slug_or_id": "rules" }),
        },
    );
    assert_eq!(read_v2.status, ToolOutcomeStatus::Ok);
    assert!(read_v2.content.contains("热更新新版摘要"));

    let search_v2 = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("s2".into()),
            name: "kb_search".into(),
            arguments: json!({ "namespace": "minecraft", "query": "熟肉 返程点" }),
        },
    );
    assert_eq!(search_v2.status, ToolOutcomeStatus::Ok);
    assert!(search_v2.content.contains("热更新新版摘要"));

    // 3. Reject illegal namespaces: "../etc", "*", "Minecraft".
    for bad_ns in ["../etc", "*", "Minecraft"] {
        assert!(
            runtime
                .knowledge()
                .rules_loader()
                .load_namespace(bad_ns)
                .is_err(),
            "namespace `{bad_ns}` must be rejected by rules_loader"
        );
        let bad_read = reg.execute(
            &mk_ctx(),
            &ToolCallProposal {
                id: Some("rb".into()),
                name: "kb_read".into(),
                arguments: json!({ "namespace": bad_ns, "slug_or_id": "rules" }),
            },
        );
        assert_eq!(
            bad_read.status,
            ToolOutcomeStatus::InvalidArgs,
            "kb_read must reject illegal namespace `{bad_ns}`"
        );
        let bad_search = reg.execute(
            &mk_ctx(),
            &ToolCallProposal {
                id: Some("sb".into()),
                name: "kb_search".into(),
                arguments: json!({ "namespace": bad_ns, "query": "test" }),
            },
        );
        assert_eq!(
            bad_search.status,
            ToolOutcomeStatus::InvalidArgs,
            "kb_search must reject illegal namespace `{bad_ns}`"
        );
    }

    // 4. Reject symlink escape inside <rules_dir>/escape/rules.md -> outside secret file!
    let outside_secret = root.0.join("outside_secret.md");
    std::fs::write(
        &outside_secret,
        format!("# Outside Secret\n\n## Digest\nDO NOT LEAK {SENTINEL_TOKEN}\n"),
    )
    .unwrap();
    let escape_dir = rules_dir.join("escape");
    std::fs::create_dir_all(&escape_dir).unwrap();
    std::os::unix::fs::symlink(&outside_secret, escape_dir.join("rules.md")).unwrap();

    let esc_err = runtime
        .knowledge()
        .rules_loader()
        .load_namespace("escape")
        .expect_err("symlink escaping rules_dir must be rejected");
    assert!(
        !esc_err.contains(SENTINEL_TOKEN),
        "error message must never leak outside file content"
    );

    let esc_read = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("re".into()),
            name: "kb_read".into(),
            arguments: json!({ "namespace": "escape", "slug_or_id": "rules" }),
        },
    );
    assert_eq!(esc_read.status, ToolOutcomeStatus::InvalidArgs);
    assert!(!esc_read.content.contains(SENTINEL_TOKEN));
}

// =========================================================================
// RK-03: kb_* write gate, sanitizer, monotonic revision rollback & delete
// =========================================================================

#[test]
fn rk_03_kb_tools_write_gate_sanitizer_and_revision_rollback() {
    let root = TempDirGuard(temp_dir("rk03"));
    let db_dir = root.0.join("db");
    let mock_llm = MockLlmServer::start("ok");
    let prov = root.0.join("providers.toml");
    write_providers_toml(&prov, mock_llm.addr);

    let runtime = Runtime::open_serve_full(
        &db_dir,
        &prov,
        base_serve_opts(PluginsConfig::default(), KnowledgeConfig::default()),
    )
    .expect("open runtime");

    let store = runtime.store();
    let route = Route {
        instance: "rk-test".into(),
        self_id: "9000".into(),
    };
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    store.on_connection_ready(&origin, NOW_MS - 10_000).unwrap();
    store
        .sync_group_members(
            &origin,
            "demo_g1",
            &["9000".into(), "owner_demo".into(), "demo_buddy".into()],
            NOW_MS - 9_000,
        )
        .unwrap();
    let _ = store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("owner_demo".into()),
                sender: "owner_demo".into(),
                sender_nick: Some(OWNER_MC_NAME.into()),
                sender_card: None,
                sender_role: None,
                message_id: "m-rk03-1".into(),
                occurred_ms: NOW_MS - 5_000,
                segments: vec![Segment::Text("init".into())],
            },
            NOW_MS - 5_000,
        )
        .unwrap();

    let owner_actor = route.actor_id("owner_demo").0;
    let buddy_actor = route.actor_id("demo_buddy").0;
    let priv_conv = route.conversation_id(&Peer::Private("owner_demo".into())).0;
    let group_conv = route.conversation_id(&Peer::Group("demo_g1".into())).0;

    let reg = runtime.tool_registry();
    let tool_cfg = ToolConfig::default();
    fn make_ctx<'a>(
        store: &'a Store,
        tool_cfg: &'a ToolConfig,
        conv: &'a str,
        kind: &'a str,
        actor: &'a str,
        ts: i64,
    ) -> ToolContext<'a> {
        ToolContext {
            turn_id: "t-rk03",
            attempt: 1,
            conversation: conv,
            audience_kind: kind,
            person_id: actor,
            actor,
            via: "tool",
            now_ms: ts,
            deadline_ms: ts + 30_000,
            turn_step: 0,
            private_memories: &[],
            presented_texts: &[],
            search_feature_enabled: false,
            feature_checker: None,
            calendar: store,
            tool_config: tool_cfg,
        }
    }

    let legal_payload = json!({
        "namespace": "minecraft",
        "slug": "shelter-basics",
        "title": "夜晚避难所要点",
        "summary": "日落前准备火把和木门",
        "body": "天黑前先找平坦地面搭简易小屋，放工作台、熔炉和火把。",
        "tags": ["生存", "避难所"],
        "confidence": "tentative",
        "change_reason": "first_draft"
    });

    // 1. Group chat / non-owner calls kb_upsert -> Forbidden & 0 rows persisted!
    for (conv, kind, actor, label) in [
        (&group_conv, "group", &buddy_actor, "group non-owner"),
        (&group_conv, "group", &owner_actor, "group owner"),
        (&priv_conv, "private", &buddy_actor, "private non-owner"),
    ] {
        let out = reg.execute(
            &make_ctx(store.as_ref(), &tool_cfg, conv, kind, actor, NOW_MS),
            &ToolCallProposal {
                id: Some("forbid".into()),
                name: "kb_upsert".into(),
                arguments: legal_payload.clone(),
            },
        );
        assert_eq!(
            out.status,
            ToolOutcomeStatus::Forbidden,
            "kb_upsert must be Forbidden for {label}"
        );
    }
    assert_eq!(
        store
            .kb_list_notes(Some("minecraft"), None, 50)
            .unwrap()
            .len(),
        0
    );

    // 2. Owner private chat calls kb_upsert on "minecraft" with prohibited patterns -> rejected & 0 rows persisted!
    let bad_mc_bodies = [
        "家在 (12, 64, -8) 附近，记得回来",
        "矿洞入口在 x=12 y=64 z=-8 这里",
        "把火把放到 slot:3 方便切换",
        "发现一大片 minecraft:iron_ore 矿脉",
        "寻路报错 E_NO_STAND 需要绕行",
    ];
    for (i, bad_body) in bad_mc_bodies.iter().enumerate() {
        let out = reg.execute(
            &make_ctx(
                store.as_ref(),
                &tool_cfg,
                &priv_conv,
                "private",
                &owner_actor,
                NOW_MS + i as i64,
            ),
            &ToolCallProposal {
                id: Some(format!("bad-mc-{i}")),
                name: "kb_upsert".into(),
                arguments: json!({
                    "namespace": "minecraft",
                    "slug": format!("bad-mc-note-{i}"),
                    "title": "违规笔记测试",
                    "body": bad_body,
                }),
            },
        );
        assert_eq!(
            out.status,
            ToolOutcomeStatus::InvalidArgs,
            "minecraft sanitizer must reject body with InvalidArgs: {bad_body}"
        );
    }

    // Secret / token patterns: blocked by ToolRegistry PrivacyGate (DeniedSensitive) AND/OR
    // KnowledgeService GlobalKbSanitizer (InvalidArgs), with 0 rows persisted at every layer!
    let bad_secret_bodies = [
        format!("认证头 Bearer {SENTINEL_TOKEN} 不要丢失"),
        format!("配置里写了 token={SENTINEL_TOKEN}"),
    ];
    for (i, bad_body) in bad_secret_bodies.iter().enumerate() {
        let out = reg.execute(
            &make_ctx(
                store.as_ref(),
                &tool_cfg,
                &priv_conv,
                "private",
                &owner_actor,
                NOW_MS + 50 + i as i64,
            ),
            &ToolCallProposal {
                id: Some(format!("bad-sec-{i}")),
                name: "kb_upsert".into(),
                arguments: json!({
                    "namespace": "minecraft",
                    "slug": format!("bad-sec-note-{i}"),
                    "title": "敏感凭据测试",
                    "body": bad_body,
                }),
            },
        );
        assert!(
            matches!(
                out.status,
                ToolOutcomeStatus::InvalidArgs | ToolOutcomeStatus::DeniedSensitive
            ),
            "secret body must be rejected (InvalidArgs or DeniedSensitive), got {:?}: {bad_body}",
            out.status
        );
        // Also assert KnowledgeService GlobalKbSanitizer directly rejects with InvalidArgs.
        let svc_err = runtime
            .knowledge()
            .upsert(
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some(format!("bad-svc-note-{i}")),
                    title: "敏感凭据直写测试".into(),
                    summary: String::new(),
                    body: bad_body.clone(),
                    tags: Vec::new(),
                    confidence: KbConfidence::Tentative,
                    change_reason: String::new(),
                    pinned: None,
                },
                "self",
                &owner_actor,
                NOW_MS + 60 + i as i64,
            )
            .expect_err("GlobalKbSanitizer must reject sentinel credential");
        assert!(
            matches!(svc_err, KbStoreError::InvalidArgs(_)),
            "expected KbStoreError::InvalidArgs, got {svc_err:?}"
        );
    }
    assert_eq!(
        store
            .kb_list_notes(Some("minecraft"), None, 50)
            .unwrap()
            .len(),
        0,
        "rejected writes must persist ZERO rows"
    );
    assert_eq!(
        query_sqlite_scalar(
            &db_dir.join("silian.db"),
            &format!("SELECT COUNT(*) FROM kb_notes WHERE body LIKE '%{SENTINEL_TOKEN}%'")
        ),
        "0"
    );

    // 3. Owner private chat writes legal note v1 -> revises to v2 -> rollback to v1 (monotonic v3).
    let out_v1 = reg.execute(
        &make_ctx(
            store.as_ref(),
            &tool_cfg,
            &priv_conv,
            "private",
            &owner_actor,
            NOW_MS + 100,
        ),
        &ToolCallProposal {
            id: Some("ok-v1".into()),
            name: "kb_upsert".into(),
            arguments: legal_payload,
        },
    );
    assert_eq!(out_v1.status, ToolOutcomeStatus::Ok);
    let parsed_v1: Value = serde_json::from_str(&out_v1.content).unwrap();
    let note_id = parsed_v1["note"]["note_id"].as_str().unwrap().to_owned();
    assert_eq!(parsed_v1["note"]["version"], json!(1));
    let v1_body = parsed_v1["note"]["body"].as_str().unwrap().to_owned();

    let out_v2 = reg.execute(
        &make_ctx(
            store.as_ref(),
            &tool_cfg,
            &priv_conv,
            "private",
            &owner_actor,
            NOW_MS + 200,
        ),
        &ToolCallProposal {
            id: Some("ok-v2".into()),
            name: "kb_upsert".into(),
            arguments: json!({
                "namespace": "minecraft",
                "slug": "shelter-basics",
                "title": "夜晚避难所要点",
                "summary": "补充床与围栏",
                "body": "第二版经验：除了火把和木门，有羊毛就尽早合成床跳过夜晚。",
                "tags": ["生存", "避难所", "床"],
                "confidence": "verified",
                "change_reason": "add_bed_tip"
            }),
        },
    );
    assert_eq!(out_v2.status, ToolOutcomeStatus::Ok);
    let parsed_v2: Value = serde_json::from_str(&out_v2.content).unwrap();
    assert_eq!(parsed_v2["note"]["note_id"], json!(note_id));
    assert_eq!(parsed_v2["note"]["version"], json!(2));

    // Verify kb_read returns v2.
    let read_v2 = reg.execute(
        &make_ctx(
            store.as_ref(),
            &tool_cfg,
            &priv_conv,
            "private",
            &owner_actor,
            NOW_MS + 250,
        ),
        &ToolCallProposal {
            id: Some("rd-v2".into()),
            name: "kb_read".into(),
            arguments: json!({ "namespace": "minecraft", "slug_or_id": "shelter-basics" }),
        },
    );
    assert_eq!(read_v2.status, ToolOutcomeStatus::Ok);
    assert!(read_v2.content.contains("合成床跳过夜晚"));

    // Roll back to v1 -> monotonic version == 3, body == v1_body, change_reason == "rollback:v1".
    let rolled = runtime
        .knowledge()
        .rollback(&note_id, 1, "admin", NOW_MS + 300)
        .expect("rollback to v1");
    assert_eq!(rolled.version, 3);
    assert_eq!(rolled.body, v1_body);

    let revs = store.kb_list_revisions(&note_id).unwrap();
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0].version, 3);
    assert_eq!(revs[0].change_reason, "rollback:v1");
    assert_eq!(revs[0].body, v1_body);
    assert_eq!(revs[1].version, 2);
    assert_eq!(revs[2].version, 1);

    // Non-owner cannot delete.
    let del_forbid = reg.execute(
        &make_ctx(
            store.as_ref(),
            &tool_cfg,
            &group_conv,
            "group",
            &buddy_actor,
            NOW_MS + 350,
        ),
        &ToolCallProposal {
            id: Some("del-f".into()),
            name: "kb_delete".into(),
            arguments: json!({ "namespace": "minecraft", "slug_or_id": "shelter-basics" }),
        },
    );
    assert_eq!(del_forbid.status, ToolOutcomeStatus::Forbidden);

    // Owner private chat soft-deletes -> removed from kb_read & kb_search (FTS), revisions preserved.
    let del_ok = reg.execute(
        &make_ctx(
            store.as_ref(),
            &tool_cfg,
            &priv_conv,
            "private",
            &owner_actor,
            NOW_MS + 400,
        ),
        &ToolCallProposal {
            id: Some("del-ok".into()),
            name: "kb_delete".into(),
            arguments: json!({
                "namespace": "minecraft",
                "slug_or_id": "shelter-basics",
                "reason": "superseded"
            }),
        },
    );
    assert_eq!(del_ok.status, ToolOutcomeStatus::Ok);

    let read_after_del = reg.execute(
        &make_ctx(
            store.as_ref(),
            &tool_cfg,
            &priv_conv,
            "private",
            &owner_actor,
            NOW_MS + 450,
        ),
        &ToolCallProposal {
            id: Some("rd-del".into()),
            name: "kb_read".into(),
            arguments: json!({ "namespace": "minecraft", "slug_or_id": "shelter-basics" }),
        },
    );
    assert_eq!(read_after_del.status, ToolOutcomeStatus::NotFound);

    let search_after_del = reg.execute(
        &make_ctx(
            store.as_ref(),
            &tool_cfg,
            &priv_conv,
            "private",
            &owner_actor,
            NOW_MS + 500,
        ),
        &ToolCallProposal {
            id: Some("sr-del".into()),
            name: "kb_search".into(),
            arguments: json!({ "namespace": "minecraft", "query": "避难所" }),
        },
    );
    assert_eq!(search_after_del.status, ToolOutcomeStatus::Empty);
    assert_eq!(
        query_sqlite_scalar(
            &db_dir.join("silian.db"),
            "SELECT COUNT(*) FROM kb_notes_fts"
        ),
        "0"
    );
    assert_eq!(
        store.kb_list_revisions(&note_id).unwrap().len(),
        3,
        "soft delete must preserve revision audit history"
    );
}

// =========================================================================
// RK-04: L4 KB recall & L1-L3 byte-identical KV-Cache prefix invariance
// =========================================================================

#[test]
fn rk_04_l4_kb_recall_and_l1_l3_prefix_byte_invariance() {
    let root = TempDirGuard(temp_dir("rk04"));
    let db_dir = root.0.join("db");
    let rules_dir = root.0.join("rules");
    std::fs::create_dir_all(rules_dir.join("minecraft")).unwrap();
    // Long Digest (> 140 chars) to verify l4_rules_max_chars budget enforcement.
    let long_digest = "采矿与生存规则摘要：出门先带足火把、圆石、熟食与备用石镐；遇到深洞不贸然直跳，先沿安全路径做标记并留意血量与饱食度变化；收获矿石后及时回营地熔炼整备，避免背包塞满重要物资却忘记返程路线，保持节奏稳健推进不要贪图高危探索。";
    assert!(long_digest.chars().count() > 100);
    std::fs::write(
        rules_dir.join("minecraft").join("rules.md"),
        format!("# MC Rules\n\n## Digest\n{long_digest}\n"),
    )
    .unwrap();

    let mock_llm = MockLlmServer::start("ok");
    let prov = root.0.join("providers.toml");
    write_providers_toml(&prov, mock_llm.addr);

    let kb_cfg = KnowledgeConfig {
        enabled: true,
        rules_dir: Some(rules_dir.to_string_lossy().into_owned()),
        l4_rules_max_chars: 110,
        l4_recall_max_notes: 3,
        l4_recall_max_total_chars: 180,
        ..KnowledgeConfig::default()
    };
    let plugins_cfg = PluginsConfig {
        enabled: true,
        ..PluginsConfig::default()
    };
    let runtime =
        Runtime::open_serve_full(&db_dir, &prov, base_serve_opts(plugins_cfg, kb_cfg.clone()))
            .expect("open runtime");

    // Seed 2 Verified notes + 1 Deprecated note (which MUST NOT be recalled into L4).
    runtime
        .knowledge()
        .upsert(
            &KbUpsertReq {
                namespace: "minecraft".into(),
                slug: Some("iron-smelt".into()),
                title: "铁矿熔炼顺序".into(),
                summary: "挖到铁矿先回地面用木炭熔炼铁锭再做铁镐".into(),
                body: "先做铁镐与盾牌，提高采矿与生存效率。".into(),
                tags: vec!["挖矿".into(), "铁矿".into()],
                confidence: KbConfidence::Verified,
                change_reason: "seed".into(),
                pinned: Some(true),
            },
            "owner",
            OWNER_ACTOR,
            NOW_MS,
        )
        .unwrap();
    runtime
        .knowledge()
        .upsert(
            &KbUpsertReq {
                namespace: "minecraft".into(),
                slug: Some("torch-habit".into()),
                title: "夜营火把习惯".into(),
                summary: "下矿挖铁矿前备齐一组火把与工作台避免摸黑".into(),
                body: "沿途插火把既照明又能标记来时方向。".into(),
                tags: vec!["挖矿".into(), "火把".into()],
                confidence: KbConfidence::Verified,
                change_reason: "seed".into(),
                pinned: Some(false),
            },
            "owner",
            OWNER_ACTOR,
            NOW_MS + 1_000,
        )
        .unwrap();
    runtime
        .knowledge()
        .upsert(
            &KbUpsertReq {
                namespace: "minecraft".into(),
                slug: Some("deprecated-tip".into()),
                title: "已废弃挖矿旧方案".into(),
                summary: "废弃提示：绝不应该被注入 L4 的挖矿铁矿旧经验".into(),
                body: "这是一条已经标记为 deprecated 的旧笔记，挖矿和铁矿查询都不能召回它。".into(),
                tags: vec!["挖矿".into(), "铁矿".into()],
                confidence: KbConfidence::Deprecated,
                change_reason: "deprecated".into(),
                pinned: Some(true),
            },
            "owner",
            OWNER_ACTOR,
            NOW_MS + 2_000,
        )
        .unwrap();

    let active_flag = Arc::new(AtomicBool::new(false));
    let plugin = Arc::new(HostCaptureNativePlugin {
        id: "rk-kb-domain".into(),
        active_kb: active_flag.clone(),
        captured_host: Arc::new(OnceLock::new()),
    });
    runtime
        .plugin_manager()
        .register_native_plugin(
            plugin,
            Some(PluginEntryConfig {
                id: "rk-kb-domain".into(),
                enabled: true,
                kind: PluginKind::Native,
                transport: PluginTransport::InProcess,
                context_hook_enabled: true,
                ..PluginEntryConfig::default()
            }),
        )
        .unwrap();

    // Run with non-UTC+8 timezone (UTC+9) to verify timezone-neutral L4 injection.
    let mut view_inactive = make_turn_view(
        CONV_PRIVATE_OWNER,
        "private",
        OWNER_ACTOR,
        "今晚去挖矿和熔炼铁矿要带什么",
        TZ_UTC9_MS,
        Some(sample_persona_context()),
    );
    let mut view_active = view_inactive.clone();

    active_flag.store(false, Ordering::Release);
    runtime
        .plugin_manager()
        .inject_l4_context(&mut view_inactive, NOW_MS + 5_000);

    active_flag.store(true, Ordering::Release);
    runtime
        .plugin_manager()
        .inject_l4_context(&mut view_active, NOW_MS + 6_000);

    let p_inactive = view_inactive.persona.clone().unwrap();
    let p_active = view_active.persona.clone().unwrap();
    assert!(p_inactive.kb_rule_digests.is_empty());
    assert!(p_inactive.kb_recalled_notes.is_empty());

    // Strict budget assertions on active L4 recall.
    assert_eq!(p_active.kb_rule_digests.len(), 1);
    assert!(
        p_active.kb_rule_digests[0].chars().count() <= kb_cfg.l4_rules_max_chars,
        "rule digest exceeded l4_rules_max_chars ({} > {})",
        p_active.kb_rule_digests[0].chars().count(),
        kb_cfg.l4_rules_max_chars
    );
    assert_eq!(
        p_active.kb_recalled_notes.len(),
        2,
        "expected exactly 2 verified notes, got {:?}",
        p_active.kb_recalled_notes
    );
    let total_note_chars: usize = p_active
        .kb_recalled_notes
        .iter()
        .map(|s| s.chars().count())
        .sum();
    assert!(
        total_note_chars <= kb_cfg.l4_recall_max_total_chars,
        "recalled notes exceeded l4_recall_max_total_chars ({total_note_chars} > {})",
        kb_cfg.l4_recall_max_total_chars
    );

    let mk_express = |p: PersonaContext| ExpressInput {
        act: "answer".into(),
        intent_kind: "answer".into(),
        presented: vec!["今晚去挖矿和熔炼铁矿要带什么".into()],
        presented_messages: Vec::new(),
        group_thread_context: Vec::new(),
        target_speaker_id: None,
        stance_hint: silian_kernel::StanceHint::Normal,
        retry_guidance: None,
        facts: Vec::new(),
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        tone: "calm".into(),
        current_local_time: None,
        persona: Some(p),
        speakers: view_inactive.speakers.clone(),
        adversarial_flags: Vec::new(),
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        history: Vec::new(),
    };
    let mk_deliberate = |p: PersonaContext| DeliberateInput {
        presented: vec!["今晚去挖矿和熔炼铁矿要带什么".into()],
        presented_messages: Vec::new(),
        audience_kind: "private".into(),
        current_group_name: None,
        shared_groups: Vec::new(),
        private_context: Vec::new(),
        facts: Vec::new(),
        availability: None,
        now: NOW_MS + 6_000,
        trigger_kind: Some("direct".into()),
        group_thread_context: Vec::new(),
        persona: Some(p),
        speakers: view_inactive.speakers.clone(),
        adversarial_flags: Vec::new(),
        cross_chat_context: Vec::new(),
        working_memory: Vec::new(),
        available_tools: Vec::new(),
        tool_results: Vec::new(),
        closing_candidate: false,
        history: Vec::new(),
        active_tool_exchange: Vec::new(),
    };

    // Express prompt: L1-L3 byte-identical, L4 contains rules & 2 active notes, excludes deprecated.
    let exp_off = render_express_system_prompt(&mk_express(p_inactive.clone()));
    let exp_on = render_express_system_prompt(&mk_express(p_active.clone()));
    let split_e0 = exp_off
        .find("\n\n## Current Situation")
        .expect("express split marker off");
    let split_e1 = exp_on
        .find("\n\n## Current Situation")
        .expect("express split marker on");
    assert_eq!(
        &exp_off[..split_e0],
        &exp_on[..split_e1],
        "Express L1-L3 static prefix MUST be 100% byte-identical"
    );
    let exp_l4_on = &exp_on[split_e1..];
    assert!(!exp_off.contains("- Domain rules:"));
    assert!(exp_l4_on.contains("- Domain rules:"));
    assert!(exp_l4_on.contains("铁矿熔炼顺序"));
    assert!(exp_l4_on.contains("夜营火把习惯"));
    assert!(
        !exp_on.contains("已废弃挖矿旧方案"),
        "deprecated note must never appear in Express prompt"
    );

    // Deliberate prompt: L1-L3 byte-identical, L4 contains rules & 2 active notes, excludes deprecated.
    let del_off = render_deliberate_system_prompt(&mk_deliberate(p_inactive));
    let del_on = render_deliberate_system_prompt(&mk_deliberate(p_active));
    let split_d0 = del_off
        .find("\n\n## Current Situation")
        .expect("deliberate split marker off");
    let split_d1 = del_on
        .find("\n\n## Current Situation")
        .expect("deliberate split marker on");
    assert_eq!(
        &del_off[..split_d0],
        &del_on[..split_d1],
        "Deliberate L1-L3 static prefix MUST be 100% byte-identical"
    );
    let del_l4_on = &del_on[split_d1..];
    assert!(!del_off.contains("- Domain rules:"));
    assert!(del_l4_on.contains("- Domain rules:"));
    assert!(del_l4_on.contains("铁矿熔炼顺序"));
    assert!(del_l4_on.contains("夜营火把习惯"));
    assert!(
        !del_on.contains("已废弃挖矿旧方案"),
        "deprecated note must never appear in Deliberate prompt"
    );
}

// =========================================================================
// RK-05: Plugin KB least-privilege isolation & Admin KB HTTP API
// =========================================================================

#[test]
fn rk_05_plugin_kb_least_privilege_and_admin_kb_api() {
    // Verify startup config validation rejects wildcard '*' in allowed_kb_namespaces.
    let wildcard_cfg = PluginEntryConfig {
        id: "bad-kb-wildcard".into(),
        kind: PluginKind::Native,
        transport: PluginTransport::InProcess,
        allowed_host_caps: vec![PluginHostCapability::KnowledgeRead],
        allowed_kb_namespaces: vec!["*".into()],
        ..PluginEntryConfig::default()
    };
    assert!(wildcard_cfg.validate().is_err());

    let root = TempDirGuard(temp_dir("rk05"));
    let db_dir = root.0.join("db");
    let rules_dir = root.0.join("rules");
    std::fs::create_dir_all(rules_dir.join("minecraft")).unwrap();
    let rules_file = rules_dir.join("minecraft").join("rules.md");
    std::fs::write(
        &rules_file,
        "# Minecraft Rules\n\n## Digest\n初始规则摘要 v1。\n",
    )
    .unwrap();

    let mock_llm = MockLlmServer::start("ok");
    let prov = root.0.join("providers.toml");
    write_providers_toml(&prov, mock_llm.addr);

    let kb_cfg = KnowledgeConfig {
        enabled: true,
        rules_dir: Some(rules_dir.to_string_lossy().into_owned()),
        ..KnowledgeConfig::default()
    };
    let plugins_cfg = PluginsConfig {
        enabled: true,
        ..PluginsConfig::default()
    };
    let runtime = Arc::new(
        Runtime::open_serve_full(&db_dir, &prov, base_serve_opts(plugins_cfg, kb_cfg))
            .expect("open runtime"),
    );

    // Seed one note in "minecraft" and one note in "other".
    runtime
        .knowledge()
        .upsert(
            &KbUpsertReq {
                namespace: "minecraft".into(),
                slug: Some("torch-tip".into()),
                title: "火把准备".into(),
                summary: "下矿带火把".into(),
                body: "出发前准备充足火把与食物。".into(),
                tags: vec!["生存".into()],
                confidence: KbConfidence::Verified,
                change_reason: "seed".into(),
                pinned: None,
            },
            "owner",
            OWNER_ACTOR,
            NOW_MS,
        )
        .unwrap();
    runtime
        .knowledge()
        .upsert(
            &KbUpsertReq {
                namespace: "other".into(),
                slug: Some("other-secret".into()),
                title: "其他域笔记".into(),
                summary: "非授权域".into(),
                body: "其他命名空间的经验记录。".into(),
                tags: vec!["other".into()],
                confidence: KbConfidence::Verified,
                change_reason: "seed".into(),
                pinned: None,
            },
            "owner",
            OWNER_ACTOR,
            NOW_MS,
        )
        .unwrap();

    // Register plugin with ONLY KnowledgeRead + allowed_kb_namespaces=["minecraft"].
    let captured_host = Arc::new(OnceLock::new());
    let plugin = Arc::new(HostCaptureNativePlugin {
        id: "kb-reader-only".into(),
        active_kb: Arc::new(AtomicBool::new(false)),
        captured_host: captured_host.clone(),
    });
    runtime
        .plugin_manager()
        .register_native_plugin(
            plugin,
            Some(PluginEntryConfig {
                id: "kb-reader-only".into(),
                enabled: true,
                kind: PluginKind::Native,
                transport: PluginTransport::InProcess,
                allowed_host_caps: vec![PluginHostCapability::KnowledgeRead],
                allowed_kb_namespaces: vec!["minecraft".into()],
                ..PluginEntryConfig::default()
            }),
        )
        .unwrap();
    let host = captured_host.get().expect("on_host_ready captured host");

    // 1. Plugin KB least-privilege checks.
    let hits = host
        .kb_search("kb-reader-only", "minecraft", Some("火把"), None, 5)
        .expect("read allowed minecraft namespace must succeed");
    assert!(!hits.is_empty());

    let note = host
        .kb_read("kb-reader-only", "minecraft", "torch-tip")
        .expect("kb_read allowed minecraft note must succeed")
        .expect("note exists");
    assert_eq!(note.slug, "torch-tip");

    let rules_resp = host
        .kb_read_full("kb-reader-only", "minecraft", "rules")
        .expect("kb_read_full rules must succeed");
    assert!(
        rules_resp
            .rules_markdown
            .as_deref()
            .unwrap_or("")
            .contains("初始规则摘要 v1")
    );

    // Writing to minecraft MUST return Forbidden (lacks KnowledgeWrite).
    let write_err = host
        .kb_upsert(
            "kb-reader-only",
            &KbUpsertReq {
                namespace: "minecraft".into(),
                slug: Some("unauthorized-write".into()),
                title: "越权写入".into(),
                summary: String::new(),
                body: "不应落库".into(),
                tags: Vec::new(),
                confidence: KbConfidence::Tentative,
                change_reason: String::new(),
                pinned: None,
            },
            NOW_MS + 100,
        )
        .expect_err("kb_upsert without KnowledgeWrite must fail");
    assert!(matches!(write_err, PluginError::Forbidden(_)));

    // Reading "other" namespace MUST return Forbidden (outside allowed_kb_namespaces).
    let other_search_err = host
        .kb_search("kb-reader-only", "other", None, None, 5)
        .expect_err("kb_search on unauthorized namespace must fail");
    assert!(matches!(other_search_err, PluginError::Forbidden(_)));

    let other_read_err = host
        .kb_read("kb-reader-only", "other", "other-secret")
        .expect_err("kb_read on unauthorized namespace must fail");
    assert!(matches!(other_read_err, PluginError::Forbidden(_)));

    // 2. Real Admin HTTP server backed by Runtime: /api/admin/kb/* endpoints.
    let admin_token = "rk05-admin-token-0123456789abcdef";
    let rt_tokio = tokio::runtime::Runtime::new().unwrap();
    let admin_handle = rt_tokio
        .block_on(start_admin_with_options(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.into(),
            },
            false,
            runtime.clone(),
        ))
        .expect("start admin server");
    let base_url = format!("http://{}", admin_handle.local_addr);
    let http = Client::builder().no_proxy().build().unwrap();

    // Unauthenticated -> 401.
    assert_eq!(
        http.get(format!("{base_url}/api/admin/kb/namespaces"))
            .send()
            .unwrap()
            .status()
            .as_u16(),
        401
    );
    assert_eq!(
        http.get(format!("{base_url}/api/admin/kb/notes"))
            .send()
            .unwrap()
            .status()
            .as_u16(),
        401
    );

    // Cookie login & cross-origin POST CSRF rejection -> 403!
    let login = http
        .post(format!("{base_url}/api/admin/auth/login"))
        .header("Origin", &base_url)
        .json(&json!({ "token": admin_token }))
        .send()
        .unwrap();
    assert_eq!(login.status().as_u16(), 200);
    let cookie = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let csrf_fail = http
        .post(format!("{base_url}/api/admin/kb/notes"))
        .header("Cookie", &cookie)
        .header("Origin", "http://evil.example.invalid")
        .json(&json!({
            "namespace": "minecraft",
            "title": "CSRF test",
            "body": "should be rejected"
        }))
        .send()
        .unwrap();
    assert_eq!(csrf_fail.status().as_u16(), 403);

    // Locked-field tamper check: cannot hot-edit allowed_kb_namespaces!
    let tamper = http
        .put(format!(
            "{base_url}/api/admin/plugins/kb-reader-only/config"
        ))
        .bearer_auth(admin_token)
        .json(&json!({
            "enabled": true,
            "requires_feature": null,
            "timeout_ms": 5000,
            "context_hook_enabled": false,
            "context_timeout_ms": 1500,
            "tick_interval_ms": 0,
            "settings": {},
            "allowed_kb_namespaces": ["minecraft", "other"]
        }))
        .send()
        .unwrap();
    assert_eq!(tamper.status().as_u16(), 400);

    // Authenticated Admin KB flow: namespaces -> create v1 -> update v2 -> revisions -> rollback v3 -> reload rules -> delete.
    let ns_json: Value = http
        .get(format!("{base_url}/api/admin/kb/namespaces"))
        .header("Cookie", &cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let ns_arr = ns_json["namespaces"].as_array().unwrap();
    assert!(
        ns_arr
            .iter()
            .any(|n| n["namespace"] == "minecraft" && n["rules_exists"] == true)
    );
    assert!(ns_arr.iter().any(|n| n["namespace"] == "other"));

    let create_resp = http
        .post(format!("{base_url}/api/admin/kb/notes"))
        .header("Cookie", &cookie)
        .header("Origin", &base_url)
        .json(&json!({
            "namespace": "minecraft",
            "slug": "admin-camp",
            "title": "营地建设",
            "summary": "第一版营地",
            "body": "第一版正文：先立工作台与箱子。",
            "tags": ["营地"],
            "confidence": "tentative",
            "change_reason": "admin_v1"
        }))
        .send()
        .unwrap();
    assert_eq!(create_resp.status().as_u16(), 200);
    let created: Value = create_resp.json().unwrap();
    let admin_note_id = created["note"]["note_id"].as_str().unwrap().to_owned();
    assert_eq!(created["note"]["version"], json!(1));

    let update_resp = http
        .post(format!("{base_url}/api/admin/kb/notes"))
        .bearer_auth(admin_token)
        .json(&json!({
            "namespace": "minecraft",
            "slug": "admin-camp",
            "title": "营地建设",
            "summary": "第二版营地",
            "body": "第二版正文：再加熔炉与栅栏。",
            "tags": ["营地", "熔炉"],
            "confidence": "verified",
            "change_reason": "admin_v2"
        }))
        .send()
        .unwrap();
    assert_eq!(update_resp.status().as_u16(), 200);
    let updated: Value = update_resp.json().unwrap();
    assert_eq!(updated["note"]["note_id"], json!(admin_note_id));
    assert_eq!(updated["note"]["version"], json!(2));

    let list_json: Value = http
        .get(format!(
            "{base_url}/api/admin/kb/notes?namespace=minecraft&query=栅栏&limit=10"
        ))
        .bearer_auth(admin_token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(
        list_json["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["note_id"] == admin_note_id)
    );

    let revs_json: Value = http
        .get(format!(
            "{base_url}/api/admin/kb/notes/{admin_note_id}/revisions"
        ))
        .bearer_auth(admin_token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(revs_json["revisions"].as_array().unwrap().len(), 2);

    let rb_resp = http
        .post(format!(
            "{base_url}/api/admin/kb/notes/{admin_note_id}/rollback"
        ))
        .bearer_auth(admin_token)
        .json(&json!({ "version": 1 }))
        .send()
        .unwrap();
    assert_eq!(rb_resp.status().as_u16(), 200);
    let rb_json: Value = rb_resp.json().unwrap();
    assert_eq!(rb_json["note"]["version"], json!(3));
    assert_eq!(
        rb_json["note"]["body"],
        json!("第一版正文：先立工作台与箱子。")
    );

    // Modify rules.md on disk and trigger /api/admin/kb/rules/reload.
    std::fs::write(
        &rules_file,
        "# Minecraft Rules\n\n## Digest\n管理端重载后的规则摘要 v2。\n",
    )
    .unwrap();
    let reload_resp = http
        .post(format!("{base_url}/api/admin/kb/rules/reload"))
        .bearer_auth(admin_token)
        .send()
        .unwrap();
    assert_eq!(reload_resp.status().as_u16(), 200);
    let reload_json: Value = reload_resp.json().unwrap();
    assert!(
        reload_json
            .to_string()
            .contains("管理端重载后的规则摘要 v2")
    );

    // Delete note cleanly.
    let del_resp = http
        .delete(format!("{base_url}/api/admin/kb/notes/{admin_note_id}"))
        .bearer_auth(admin_token)
        .send()
        .unwrap();
    assert_eq!(del_resp.status().as_u16(), 200);
    let del_json: Value = del_resp.json().unwrap();
    assert_eq!(del_json["deleted"], json!(true));

    let list_after: Value = http
        .get(format!("{base_url}/api/admin/kb/notes?namespace=minecraft"))
        .bearer_auth(admin_token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(
        !list_after["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["note_id"] == admin_note_id)
    );

    rt_tokio.block_on(admin_handle.shutdown());
}

// =========================================================================
// RK-06: Generic Rust MCP Sidecar full-duplex callbacks & dynamic tools
// =========================================================================

#[test]
fn rk_06_generic_rust_mcp_sidecar_full_duplex_callbacks_and_dynamic_tools() {
    let root = TempDirGuard(temp_dir("rk06"));
    let db_dir = root.0.join("db");
    let status_file = root.0.join("duplex-status.json");
    let trigger_file = root.0.join("duplex-trigger.flag");

    let mock_llm = MockLlmServer::start("ok");
    let prov = root.0.join("providers.toml");
    write_providers_toml(&prov, mock_llm.addr);

    let exe = std::env::current_exe().expect("current_exe");
    let mut static_env = BTreeMap::new();
    static_env.insert("SILIAN_RK_SIDECAR_ROLE".into(), "duplex".into());
    static_env.insert(
        "SILIAN_RK_STATUS_FILE".into(),
        status_file.to_string_lossy().into_owned(),
    );
    static_env.insert(
        "SILIAN_RK_TRIGGER_FILE".into(),
        trigger_file.to_string_lossy().into_owned(),
    );

    let plugins_cfg = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "rk-duplex-sidecar".into(),
            enabled: true,
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedUds,
            command: Some(exe.to_string_lossy().into_owned()),
            args: vec![
                "--exact".into(),
                "rk_sidecar_child_entrypoint".into(),
                "--quiet".into(),
            ],
            static_env,
            timeout_ms: 8_000,
            allowed_host_caps: vec![PluginHostCapability::PresenceRead],
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };

    let runtime = Runtime::open_serve_full(
        &db_dir,
        &prov,
        base_serve_opts(plugins_cfg, KnowledgeConfig::default()),
    )
    .expect("open runtime with ManagedUds Rust sidecar");

    let reg = runtime.tool_registry();
    let count_duplex_tools = || {
        reg.all_specs()
            .into_iter()
            .filter(|s| s.name == "rk_duplex_alpha" || s.name == "rk_duplex_beta")
            .count()
    };

    // 1. Poll until unprompted notifications/tools/list_changed transitions tools 0 -> 2.
    let deadline_up = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline_up && count_duplex_tools() < 2 {
        thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        count_duplex_tools(),
        2,
        "expected dynamic tool transition 0 -> 2 via notifications/tools/list_changed"
    );

    // 2. Verify background thread's unprompted host/presence callback succeeded promptly with ZERO host->plugin RPC in flight!
    let status_raw =
        std::fs::read_to_string(&status_file).expect("sidecar must write host/presence status");
    let status_json: Value = serde_json::from_str(&status_raw).unwrap();
    assert_eq!(
        status_json["ok"],
        json!(true),
        "unprompted host/presence failed: {status_json}"
    );
    assert_eq!(status_json["presence"], json!("idle"));
    let cb_elapsed_ms = status_json["elapsed_ms"].as_u64().unwrap_or(99_999);
    assert!(
        cb_elapsed_ms < 2_000,
        "unprompted host/presence should respond in milliseconds, took {cb_elapsed_ms}ms"
    );

    // Execute one dynamically mounted tool to confirm end-to-end usability.
    let call_res = runtime
        .plugin_manager()
        .invoke_plugin_tool(
            "rk-duplex-sidecar",
            &PluginToolCallRequest {
                tool_name: "rk_duplex_alpha".into(),
                arguments: json!({ "msg": "ping" }),
                conversation: CONV_PRIVATE_OWNER.into(),
                audience_kind: "private".into(),
                actor: OWNER_ACTOR.into(),
                person_id: OWNER_ACTOR.into(),
                is_owner: true,
                now_ms: NOW_MS,
                tz_offset_ms: TZ_UTC8_MS,
                timeout_ms: 5_000,
            },
        )
        .expect("call dynamically mounted tool");
    assert_eq!(call_res.text, "duplex_tool:rk_duplex_alpha:ping");

    // 3. Signal sidecar (via filesystem trigger, zero RPC in flight) to transition 2 -> 0 tools.
    std::fs::write(&trigger_file, "go").unwrap();
    let deadline_down = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline_down && count_duplex_tools() > 0 {
        thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        count_duplex_tools(),
        0,
        "expected dynamic tool transition 2 -> 0 via notifications/tools/list_changed"
    );
    assert!(
        runtime
            .plugin_manager()
            .is_plugin_running("rk-duplex-sidecar"),
        "sidecar must stay healthy with zero deadlock"
    );
}

// =========================================================================
// RK-07: InboundChat end-to-end L0 pipeline & capability gate
// =========================================================================

#[test]
fn rk_07_inbound_chat_end_to_end_and_capability_gate() {
    let root = TempDirGuard(temp_dir("rk07"));
    let db_dir = root.0.join("db");
    let expected_reply = "附近很安静，我们先整理好工具再往东边看看。";
    let mock_llm = MockLlmServer::start(expected_reply);
    let prov = root.0.join("providers.toml");
    write_providers_toml(&prov, mock_llm.addr);

    let plugins_cfg = PluginsConfig {
        enabled: true,
        ..PluginsConfig::default()
    };
    let runtime = Runtime::open_serve_full(
        &db_dir,
        &prov,
        base_serve_opts(plugins_cfg, KnowledgeConfig::default()),
    )
    .expect("open runtime");

    let host_ok_slot = Arc::new(OnceLock::new());
    let host_denied_slot = Arc::new(OnceLock::new());
    runtime
        .plugin_manager()
        .register_native_plugin(
            Arc::new(HostCaptureNativePlugin {
                id: "plugin-inbound-ok".into(),
                active_kb: Arc::new(AtomicBool::new(false)),
                captured_host: host_ok_slot.clone(),
            }),
            Some(PluginEntryConfig {
                id: "plugin-inbound-ok".into(),
                enabled: true,
                kind: PluginKind::Native,
                transport: PluginTransport::InProcess,
                allowed_host_caps: vec![PluginHostCapability::InboundChat],
                ..PluginEntryConfig::default()
            }),
        )
        .unwrap();
    runtime
        .plugin_manager()
        .register_native_plugin(
            Arc::new(HostCaptureNativePlugin {
                id: "plugin-inbound-denied".into(),
                active_kb: Arc::new(AtomicBool::new(false)),
                captured_host: host_denied_slot.clone(),
            }),
            Some(PluginEntryConfig {
                id: "plugin-inbound-denied".into(),
                enabled: true,
                kind: PluginKind::Native,
                transport: PluginTransport::InProcess,
                allowed_host_caps: Vec::new(),
                ..PluginEntryConfig::default()
            }),
        )
        .unwrap();

    let host = host_ok_slot.get().expect("captured host");

    // 1. Authorized plugin inbound_chat (UTC+8, owner) -> replied == true, non-empty reply_text.
    let inbound_text = "附近有什么";
    let resp = host
        .inbound_chat(
            "plugin-inbound-ok",
            &PluginInboundChatReq {
                surface_id: "mc-main".into(),
                sender_name: OWNER_MC_NAME.into(),
                is_owner: true,
                text: inbound_text.into(),
                now_ms: NOW_MS,
                tz_offset_ms: TZ_UTC8_MS,
            },
        )
        .expect("authorized inbound_chat must succeed");
    assert!(resp.replied, "expected L0 reply, got {resp:?}");
    let reply_text = resp.reply_text.as_deref().unwrap_or("");
    assert!(!reply_text.trim().is_empty());
    assert_eq!(reply_text, expected_reply);

    // 2. Non-UTC+8 timezone check (tz_offset_ms = 0, DemoBuddy).
    let buddy_text = "天快黑了吗";
    let resp_utc = host
        .inbound_chat(
            "plugin-inbound-ok",
            &PluginInboundChatReq {
                surface_id: "mc-main".into(),
                sender_name: BUDDY_MC_NAME.into(),
                is_owner: false,
                text: buddy_text.into(),
                now_ms: NOW_MS + 5_000,
                tz_offset_ms: TZ_UTC0_MS,
            },
        )
        .expect("non-UTC+8 inbound_chat must succeed");
    assert!(resp_utc.replied);
    assert!(
        resp_utc
            .reply_text
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    );

    // 3. Unauthorized plugin -> PluginError::Forbidden!
    let denied = host
        .inbound_chat(
            "plugin-inbound-denied",
            &PluginInboundChatReq {
                surface_id: "mc-main".into(),
                sender_name: STRANGER_MC_NAME.into(),
                is_owner: false,
                text: inbound_text.into(),
                now_ms: NOW_MS + 10_000,
                tz_offset_ms: TZ_UTC8_MS,
            },
        )
        .expect_err("plugin without InboundChat capability must be denied");
    assert!(matches!(denied, PluginError::Forbidden(_)));

    // 4. Inspect SQLite plugin_audits: audit rows exist, ZERO raw chat text, ZERO sentinel token!
    let audits = runtime
        .store()
        .query_plugin_audits(&AdminPluginAuditsQuery {
            plugin_id: None,
            event: None,
            limit: Some(100),
        })
        .unwrap();
    let audits_str = audits.to_string();
    let arr = audits["audits"].as_array().unwrap();
    assert!(
        arr.iter().any(|row| row["plugin_id"] == "plugin-inbound-ok"
            && row["event"] == "host_callback"
            && row["status"] == "ok"
            && row["detail"]
                .as_str()
                .unwrap_or("")
                .contains("host/chat/inbound")),
        "expected ok host_callback audit for plugin-inbound-ok, got: {audits_str}"
    );
    assert!(
        arr.iter()
            .any(|row| row["plugin_id"] == "plugin-inbound-denied"
                && row["event"] == "host_callback"
                && row["status"] == "forbidden"
                && row["detail"]
                    .as_str()
                    .unwrap_or("")
                    .contains("missing=inbound_chat")),
        "expected forbidden host_callback audit for plugin-inbound-denied, got: {audits_str}"
    );

    // Direct SQL verification on plugin_audits table.
    let raw_audits_count = query_sqlite_scalar(
        &db_dir.join("silian.db"),
        &format!(
            "SELECT COUNT(*) FROM plugin_audits WHERE detail LIKE '%{inbound_text}%' \
             OR detail LIKE '%{buddy_text}%' OR detail LIKE '%{expected_reply}%' \
             OR detail LIKE '%{SENTINEL_TOKEN}%'"
        ),
    );
    assert_eq!(
        raw_audits_count, "0",
        "plugin_audits MUST NOT store raw chat text or sentinel token"
    );
    assert!(!audits_str.contains(inbound_text));
    assert!(!audits_str.contains(buddy_text));
    assert!(!audits_str.contains(expected_reply));
    assert!(!audits_str.contains(SENTINEL_TOKEN));
}

// =========================================================================
// RK-08: Mount-volume atomic binary swap & hot restart zero downtime
// =========================================================================

fn atomic_install_launcher(plugins_bin_dir: &Path, target_name: &str, role: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let final_path = plugins_bin_dir.join(target_name);
    let tmp_path =
        plugins_bin_dir.join(format!(".{target_name}.tmp.{}.{role}", std::process::id()));
    let script = format!(
        "#!/bin/sh\nexport SILIAN_RK_SIDECAR_ROLE={role}\nexec \"{}\" --exact rk_sidecar_child_entrypoint --quiet\n",
        exe.display()
    );
    std::fs::write(&tmp_path, script).unwrap();
    std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Atomic POSIX rename (`mv -f` semantics): running v1 process keeps its old inode safely.
    std::fs::rename(&tmp_path, &final_path).unwrap();
    final_path
}

#[test]
fn rk_08_mount_volume_atomic_binary_swap_and_hot_restart_zero_downtime() {
    let root = TempDirGuard(temp_dir("rk08"));
    let db_dir = root.0.join("db");
    let plugins_bin_dir = root.0.join("plugins-bin");
    std::fs::create_dir_all(&plugins_bin_dir).unwrap();

    // 1. Install v1 executable atomically at <tmp>/plugins-bin/rk-hot-plugin.
    let plugin_bin_path = atomic_install_launcher(&plugins_bin_dir, "rk-hot-plugin", "hot_v1");

    let mock_llm = MockLlmServer::start("会话持续在线，一切正常。");
    let prov = root.0.join("providers.toml");
    write_providers_toml(&prov, mock_llm.addr);

    let plugins_cfg = PluginsConfig {
        enabled: true,
        entries: vec![PluginEntryConfig {
            id: "rk-hot-plugin".into(),
            enabled: true,
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedUds,
            command: Some(plugin_bin_path.to_string_lossy().into_owned()),
            timeout_ms: 8_000,
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };

    let runtime = Arc::new(
        Runtime::open_serve_full(
            &db_dir,
            &prov,
            base_serve_opts(plugins_cfg, KnowledgeConfig::default()),
        )
        .expect("open runtime with hot-swappable sidecar"),
    );
    let onebot_live = Arc::new(AtomicBool::new(true));
    runtime.attach_channel_control(Arc::new(DummyChannelControl {
        connected: onebot_live.clone(),
    }));

    let reg = runtime.tool_registry();
    assert!(reg.has_tool("rk_hot_v1_tool"));
    assert!(!reg.has_tool("rk_hot_v2_tool"));

    let v1_call = runtime
        .plugin_manager()
        .invoke_plugin_tool(
            "rk-hot-plugin",
            &PluginToolCallRequest {
                tool_name: "rk_hot_v1_tool".into(),
                arguments: json!({}),
                conversation: CONV_PRIVATE_OWNER.into(),
                audience_kind: "private".into(),
                actor: OWNER_ACTOR.into(),
                person_id: OWNER_ACTOR.into(),
                is_owner: true,
                now_ms: NOW_MS,
                tz_offset_ms: TZ_UTC8_MS,
                timeout_ms: 5_000,
            },
        )
        .expect("call v1 tool");
    assert!(v1_call.text.starts_with("hot_v1_ok:rk_hot_v1_tool:pid="));
    let v1_pid: u64 = v1_call.text.rsplit("pid=").next().unwrap().parse().unwrap();

    // 2. Open concurrent Silian local conversation session & verify message #1 replies cleanly.
    let sess = runtime.issue(ActorId("a".into())).expect("issue session");
    let conv_id = ConversationId("dm-a".into());
    runtime
        .receive(
            &sess.token,
            conv_id.clone(),
            Message {
                client_message_id: "rk08-pre-swap".into(),
                text: "热替换前测试消息".into(),
                mention_self: false,
                reply_to: None,
            },
        )
        .expect("receive pre-swap msg");

    let wait_assistant_count = |expected: usize| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let evs = runtime.events(&sess.token, &conv_id, 0).unwrap();
            let count = evs.iter().filter(|e| e.kind == "assistant_message").count();
            if count >= expected {
                return count;
            }
            thread::sleep(Duration::from_millis(30));
        }
        let evs = runtime.events(&sess.token, &conv_id, 0).unwrap();
        evs.iter().filter(|e| e.kind == "assistant_message").count()
    };
    assert_eq!(wait_assistant_count(1), 1, "pre-swap local turn must reply");

    // 3. Start real Admin HTTP API backed by Runtime.
    let admin_token = "rk08-admin-token-0123456789abcdef";
    let rt_tokio = tokio::runtime::Runtime::new().unwrap();
    let admin_handle = rt_tokio
        .block_on(start_admin_with_options(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.into(),
            },
            false,
            runtime.clone(),
        ))
        .expect("start admin server");
    let base_url = format!("http://{}", admin_handle.local_addr);
    let http = Client::builder().no_proxy().build().unwrap();

    // 4. Atomically swap <tmp>/plugins-bin/rk-hot-plugin to v2 while v1 & session are live!
    atomic_install_launcher(&plugins_bin_dir, "rk-hot-plugin", "hot_v2");

    // Old v1 process keeps serving safely on old inode until restart is requested!
    let still_v1 = runtime
        .plugin_manager()
        .invoke_plugin_tool(
            "rk-hot-plugin",
            &PluginToolCallRequest {
                tool_name: "rk_hot_v1_tool".into(),
                arguments: json!({}),
                conversation: CONV_PRIVATE_OWNER.into(),
                audience_kind: "private".into(),
                actor: OWNER_ACTOR.into(),
                person_id: OWNER_ACTOR.into(),
                is_owner: true,
                now_ms: NOW_MS + 500,
                tz_offset_ms: TZ_UTC8_MS,
                timeout_ms: 5_000,
            },
        )
        .expect("v1 still runs safely on old inode prior to restart");
    assert!(still_v1.text.contains(&format!("pid={v1_pid}")));

    // Spawn a concurrent local session message right as we trigger hot restart!
    let rt_bg = runtime.clone();
    let tok_bg = sess.token.clone();
    let conv_bg = conv_id.clone();
    let chat_thread = thread::spawn(move || {
        rt_bg
            .receive(
                &tok_bg,
                conv_bg,
                Message {
                    client_message_id: "rk08-during-restart".into(),
                    text: "热重启期间并发对话消息".into(),
                    mention_self: false,
                    reply_to: None,
                },
            )
            .expect("concurrent local message must succeed during plugin restart");
    });

    // 5. Trigger hot restart via POST /api/admin/plugins/rk-hot-plugin/restart!
    let restart_t0 = Instant::now();
    let restart_resp = http
        .post(format!(
            "{base_url}/api/admin/plugins/rk-hot-plugin/restart"
        ))
        .bearer_auth(admin_token)
        .send()
        .expect("POST restart");
    let restart_elapsed = restart_t0.elapsed();
    assert_eq!(restart_resp.status().as_u16(), 200);
    assert!(
        restart_elapsed < Duration::from_secs(10),
        "hot restart should finish within seconds, took {restart_elapsed:?}"
    );
    let restarted: Value = restart_resp.json().unwrap();
    assert_eq!(restarted["status"], json!("running"));
    let new_reported_pid = restarted["pid"].as_u64().unwrap();
    assert_ne!(
        new_reported_pid, v1_pid,
        "restarted plugin must run new v2 binary process"
    );

    chat_thread.join().expect("concurrent chat thread joined");

    // 6. Verify ToolRegistry atomically swapped rk_hot_v1_tool -> rk_hot_v2_tool!
    assert!(!reg.has_tool("rk_hot_v1_tool"));
    assert!(reg.has_tool("rk_hot_v2_tool"));

    let v2_call = runtime
        .plugin_manager()
        .invoke_plugin_tool(
            "rk-hot-plugin",
            &PluginToolCallRequest {
                tool_name: "rk_hot_v2_tool".into(),
                arguments: json!({}),
                conversation: CONV_PRIVATE_OWNER.into(),
                audience_kind: "private".into(),
                actor: OWNER_ACTOR.into(),
                person_id: OWNER_ACTOR.into(),
                is_owner: true,
                now_ms: NOW_MS + 1_500,
                tz_offset_ms: TZ_UTC8_MS,
                timeout_ms: 5_000,
            },
        )
        .expect("call new v2 tool");
    assert!(v2_call.text.starts_with("hot_v2_ok:rk_hot_v2_tool:pid="));
    let v2_pid: u64 = v2_call.text.rsplit("pid=").next().unwrap().parse().unwrap();
    assert_ne!(v2_pid, v1_pid);

    // 7. Verify concurrent local session & OneBot connection had ZERO downtime across the swap!
    assert_eq!(
        wait_assistant_count(2),
        2,
        "concurrent local message sent during restart must complete cleanly"
    );
    runtime
        .receive(
            &sess.token,
            conv_id.clone(),
            Message {
                client_message_id: "rk08-post-swap".into(),
                text: "热重启后继续对话".into(),
                mention_self: false,
                reply_to: None,
            },
        )
        .expect("post-swap local message must succeed on same session");
    assert_eq!(
        wait_assistant_count(3),
        3,
        "post-swap local message must reply without restarting Runtime"
    );
    assert!(
        onebot_live.load(Ordering::SeqCst),
        "OneBot connection must remain uninterrupted across plugin hot restart"
    );

    rt_tokio.block_on(admin_handle.shutdown());
}

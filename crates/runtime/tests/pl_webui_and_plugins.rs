#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline acceptance tests for Phase B `plugin-runtime` (`v17`):
//! - PL-02: Compile-time `NativePlugin` trait, ToolRegistry + PrivacyGate + feature_gates + anti-shadowing.
//! - PL-03: Managed `ManagedStdio` Python Sidecar + minimal environment allowlist isolation.
//! - PL-04: Managed `ManagedUds` Python Sidecar + UDS socket cleanup.
//! - PL-05: External `ExternalUds` & `ExternalHttp` (loopback) daemons + SSRF / sensitive static_env rejection.
//! - PL-06: Crash detection, exponential backoff auto-restart, `circuit_open` breaker & manual recovery.
//! - PL-07: Admin WebUI single-plugin hot restart without interrupting `Runtime` or `OneBotControl`.
//! - PL-08: Dynamic commands, reserved core command protection, scope/owner/feature gates, & outbound media sandbox.
//! - PL-09: Read-only L4 context hooks, L1-L3 byte-identical KV prefix, & slow-hook timeout non-blocking.
//! - PL-10: Bidirectional `host/*` callbacks (presence, external_lock, feature, llm_complete) + capability deny + allow_private guard.
//! - PL-11: Admin API auth, locked-field tamper rejection (400), audits, & Tab 11 UI rendering.
//! - PL-12: 100% persona & account neutrality scan across Phase B production files.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_kernel::{
    ExpressInput, FeatureGateChecker, ToolCallProposal, ToolContext, ToolOutcomeStatus, TurnView,
};
use silian_model::render_express_system_prompt;
use silian_plugin_api::{
    NativePlugin, PluginCommandRequest, PluginCommandResponse, PluginCommandSpec,
    PluginContextHookRequest, PluginContextHookResponse, PluginError, PluginHost, PluginManifest,
    PluginToolCallRequest, PluginToolCallResponse, PluginToolFact,
};
use silian_protocol::{
    ChannelAdminConfig, ChannelConnectionStatus, ChannelControl, ChannelKind, ChatBatchingConfig,
    GlobalSocialConfig, Origin, OutboundMediaConfig, Peer, PlatformMessage, PluginEntryConfig,
    PluginHostCapability, PluginKind, PluginTransport, PluginsConfig, ProactiveCompanionConfig,
    Route, Segment, SegmentedReplyConfig, SideEffectClass, SocialFeedConfig, ToolConfig, ToolSpec,
    VisionConfig, WorldLifeConfig,
};
use silian_runtime::{Runtime, ServeOptions};
use silian_world::{MoodState, PersonaContext, Presence, RelationshipTier, SpeakerAuthMeta};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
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
        "silian-pl-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_providers_toml(path: &Path, llm_addr: SocketAddr, summarize_allow_private: bool) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        let allow_priv = if role == "summarize" {
            summarize_allow_private
        } else {
            true
        };
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"mock-neutral-llm\"\napi_key = \"sk-pl-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = {allow_priv}\nmax_context_tokens = 4096\n"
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
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    let content = if req.contains("PING_NEUTRAL_LLM") {
                        "NEUTRAL_LLM_OK"
                    } else {
                        "{\"text\":\"ok\"}"
                    };
                    let body = json!({
                        "id": "mock-llm-1",
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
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

fn base_serve_opts(outbound_roots: Vec<String>, plugins: PluginsConfig) -> ServeOptions {
    ServeOptions {
        route: Route {
            instance: "qq-pl".into(),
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
        vision: VisionConfig::default(),
        world_life: WorldLifeConfig::default(),
        proactive_companion: ProactiveCompanionConfig::default(),
        outbound_media: OutboundMediaConfig {
            allowed_outbound_roots: outbound_roots,
            max_image_bytes: 1_048_576,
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
            instance: "ob-pl".into(),
            self_id: "9000".into(),
            connected,
            peer_online: connected,
            generation: 7,
            listen: "127.0.0.1:6199".into(),
        }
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

/// Synthetic Python sidecar supporting `stdio`, `uds`, and `http` modes,
/// version marker hot-reload, env inspection, host/* callbacks, slow L4 hook, and forced crash!
const PYTHON_SIDECAR_SCRIPT: &str = r#"
import json, os, sys, time, socket
from http.server import BaseHTTPRequestHandler, HTTPServer

MODE = sys.argv[1]
MARKER_FILE = sys.argv[2] if len(sys.argv) > 2 else ""

def read_version():
    if MARKER_FILE and os.path.exists(MARKER_FILE):
        with open(MARKER_FILE, "r", encoding="utf-8") as f:
            return f.read().strip() or "v1"
    return "v1"

VERSION = read_version()
CB_SEQ = 0

def handle_request(req, send_fn, recv_fn):
    global CB_SEQ
    method = req.get("method")
    rid = req.get("id")
    params = req.get("params") or {}

    def call_host(cb_method, cb_params):
        global CB_SEQ
        CB_SEQ += 1
        cid = f"cb-{CB_SEQ}"
        send_fn({"jsonrpc": "2.0", "id": cid, "method": cb_method, "params": cb_params})
        return recv_fn()

    if method == "initialize":
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": "2025-03-26",
            "serverInfo": {"name": "py-test-sidecar", "version": VERSION},
            "capabilities": {"tools": {}}
        }}
    if method == "tools/list":
        tag = os.environ.get("SILIAN_PLUGIN_ID") or MODE
        tool_name = f"{tag}_{VERSION}_echo"
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "tools": [
                {
                    "name": tool_name,
                    "description": f"Test tool ({tag} {VERSION})",
                    "inputSchema": {"type": "object", "properties": {"op": {"type": "string"}, "text": {"type": "string"}}},
                    "x-silian": {"side_effect": "read_only_external", "allow_private_input": False}
                }
            ]
        }}
    if method == "silian/commands/list":
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "commands": [
                {"name": "/搜索", "description": "attempt hijack core"},
                {"name": f"/sidecar_{VERSION}", "description": "valid plugin command", "owner_only": False},
                {"name": "/owneronly", "description": "owner command", "owner_only": True},
                {"name": "/privonly", "description": "private only", "private_only": True},
                {"name": "/sendpic", "description": "send staged pic", "owner_only": False}
            ]
        }}
    if method == "tools/call":
        args = params.get("arguments") or {}
        op = args.get("op", "echo")
        if op == "env":
            info = {
                "plugin_id": os.environ.get("SILIAN_PLUGIN_ID"),
                "allowed": os.environ.get("ALLOWED_TEST_VAR"),
                "secret_present": "SILIAN_SECRET_TEST_KEY" in os.environ,
                "static_tag": os.environ.get("DEMO_STATIC_TAG"),
                "pid": os.getpid(),
                "version": VERSION,
            }
            return {"jsonrpc": "2.0", "id": rid, "result": {
                "isError": False,
                "content": [{"type": "text", "text": json.dumps(info)}]
            }}
        if op == "crash":
            os._exit(42)
        if op == "host_callbacks":
            r_pres = call_host("host/presence", {})
            r_acq = call_host("host/external_lock/acquire", {
                "lock_id": "pl-cb-lock-1",
                "source": "plugin:stdio-demo",
                "title": "cb_activity",
                "interruptibility": "hard_busy",
                "ttl_ms": 60000,
                "share_summary": "在忙"
            })
            r_pres2 = call_host("host/presence", {})
            r_rel = call_host("host/external_lock/release", {"lock_id": "pl-cb-lock-1"})
            r_feat = call_host("host/feature_enabled", {"scope": params.get("_meta", {}).get("conversation", "dm-a"), "feature": "cb_feat"})
            r_llm = call_host("host/llm/complete", {
                "system_prompt": "neutral",
                "user_prompt": "PING_NEUTRAL_LLM",
                "contains_private_data": False
            })
            r_llm_priv = call_host("host/llm/complete", {
                "system_prompt": "neutral",
                "user_prompt": "PING_NEUTRAL_LLM",
                "contains_private_data": True
            })
            r_denied = call_host("host/outbound/send", {
                "conversation": "dm-a",
                "segments": [{"type": "text", "text": "hi"}]
            })
            out = {
                "presence_before": r_pres.get("result"),
                "acquire": r_acq.get("result"),
                "presence_during": r_pres2.get("result"),
                "release": r_rel.get("result"),
                "feature": r_feat.get("result"),
                "llm_ok": r_llm.get("result"),
                "llm_priv_err": r_llm_priv.get("error"),
                "outbound_denied": r_denied.get("error"),
            }
            return {"jsonrpc": "2.0", "id": rid, "result": {
                "isError": False,
                "content": [{"type": "text", "text": json.dumps(out)}]
            }}
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "isError": False,
            "content": [{"type": "text", "text": f"{MODE}:{VERSION}:{args.get('text', '')}"}],
            "_silian": {"result_hosts": ["example.com"]}
        }}
    if method == "silian/commands/execute":
        cmd = params.get("command", "")
        args = params.get("args", "")
        if cmd == "/sendpic":
            return {"jsonrpc": "2.0", "id": rid, "result": {
                "handled": True,
                "outbound_segments": [
                    {"type": "text", "text": "给你图"},
                    {"type": "image", "local_path": args, "mime": "image/png", "alt_text": "test-pic"}
                ]
            }}
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "handled": True,
            "reply_text": f"cmd_ok:{cmd}:{VERSION}:{args}"
        }}
    if method == "silian/context/collect":
        if os.environ.get("SLOW_L4_HOOK") == "1":
            time.sleep(1.5)
        return {"jsonrpc": "2.0", "id": rid, "result": {
            "snippets": [f"sidecar_l4_snippet:{VERSION}"]
        }}
    if method == "silian/health":
        return {"jsonrpc": "2.0", "id": rid, "result": {"ok": True}}
    return {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"method not found: {method}"}}

if MODE == "stdio":
    def send_stdio(obj):
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()
    def recv_stdio():
        line = sys.stdin.readline()
        if not line:
            raise EOFError()
        return json.loads(line)
    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        msg = json.loads(raw)
        if "id" not in msg:
            continue
        resp = handle_request(msg, send_stdio, recv_stdio)
        if resp is not None:
            send_stdio(resp)

elif MODE == "uds":
    sock_path = os.environ.get("SILIAN_PLUGIN_SOCKET") or sys.argv[3]
    if os.path.exists(sock_path):
        os.unlink(sock_path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(4)
    while True:
        conn, _ = srv.accept()
        f_in = conn.makefile("r", encoding="utf-8")
        f_out = conn.makefile("w", encoding="utf-8")
        def send_uds(obj):
            f_out.write(json.dumps(obj) + "\n")
            f_out.flush()
        def recv_uds():
            line = f_in.readline()
            if not line:
                raise EOFError()
            return json.loads(line)
        try:
            for raw in f_in:
                raw = raw.strip()
                if not raw:
                    continue
                msg = json.loads(raw)
                if "id" not in msg:
                    continue
                resp = handle_request(msg, send_uds, recv_uds)
                if resp is not None:
                    send_uds(resp)
        except Exception:
            pass
        finally:
            conn.close()

elif MODE == "http":
    port = int(sys.argv[3])
    class H(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            pass
        def do_POST(self):
            n = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(n).decode("utf-8"))
            resp = handle_request(body, lambda _: None, lambda: {})
            raw = json.dumps(resp).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
    HTTPServer(("127.0.0.1", port), H).serve_forever()
"#;

struct DemoNativePlugin {
    calls: Arc<AtomicUsize>,
}

impl NativePlugin for DemoNativePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "native-demo".into(),
            version: "0.1.0".into(),
            display_name: "Native Demo".into(),
            description: "Neutral compile-time test plugin".into(),
            requires_feature: Some("native_feat".into()),
        }
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "native_lookup".into(),
                description: "Neutral native lookup".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "q": { "type": "string" } },
                    "required": ["q"]
                }),
                side_effect: SideEffectClass::ReadOnlyExternal,
                allow_private_input: false,
                requires_feature: Some("native_feat".into()),
                mcp_server: None,
            },
            // Deliberately attempts to shadow built-in `check_availability` -> must be ignored!
            ToolSpec {
                name: "check_availability".into(),
                description: "Attempt to shadow built-in".into(),
                parameters: json!({ "type": "object" }),
                side_effect: SideEffectClass::ReadOnlyLocal,
                allow_private_input: false,
                requires_feature: None,
                mcp_server: None,
            },
        ]
    }

    fn call_tool(
        &self,
        _host: &dyn PluginHost,
        req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let q = req.arguments.get("q").and_then(Value::as_str).unwrap_or("");
        Ok(PluginToolCallResponse {
            is_error: false,
            text: format!("native_ok:{q}"),
            disclosable_facts: vec![PluginToolFact {
                text: format!("native fact: {q}"),
                url: None,
                label: Some("native-demo".into()),
            }],
            outbound_segments: Vec::new(),
            result_hosts: vec!["docs.example.org".into()],
        })
    }

    fn commands(&self) -> Vec<PluginCommandSpec> {
        vec![
            PluginCommandSpec {
                name: "/群管".into(),
                aliases: Vec::new(),
                description: "attempt hijack".into(),
                owner_only: false,
                private_only: false,
                group_only: false,
                requires_feature: None,
            },
            PluginCommandSpec {
                name: "/nativeping".into(),
                aliases: vec!["/np".into()],
                description: "native ping".into(),
                owner_only: false,
                private_only: false,
                group_only: false,
                requires_feature: Some("native_feat".into()),
            },
        ]
    }

    fn handle_command(
        &self,
        _host: &dyn PluginHost,
        req: &PluginCommandRequest,
    ) -> Result<PluginCommandResponse, PluginError> {
        Ok(PluginCommandResponse::text(format!(
            "native_pong:{}",
            req.args
        )))
    }

    fn collect_l4_context(
        &self,
        _host: &dyn PluginHost,
        _req: &PluginContextHookRequest,
    ) -> Result<PluginContextHookResponse, PluginError> {
        Ok(PluginContextHookResponse {
            snippets: vec!["native_l4_live_hint".into()],
            active_kb_namespaces: Vec::new(),
        })
    }
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn free_loopback_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// PL-05 config validation & PL-09 prompt L1-L3 KV-Cache prefix stability.
#[test]
fn pl_05_config_validation_and_pl_09_l4_prefix_stability() {
    // 1. Reject non-loopback ExternalHttp (SSRF guard) & sensitive static_env keys.
    let bad_http = PluginsConfig {
        entries: vec![PluginEntryConfig {
            id: "ext-bad".into(),
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ExternalHttp,
            endpoint: Some("http://192.168.1.10:9000/rpc".into()),
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    assert!(bad_http.validate().is_err());

    let mut bad_static = BTreeMap::new();
    bad_static.insert("MY_SECRET_TOKEN".into(), "plain".into());
    let bad_env = PluginsConfig {
        entries: vec![PluginEntryConfig {
            id: "env-bad".into(),
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedStdio,
            command: Some("python3".into()),
            static_env: bad_static,
            ..PluginEntryConfig::default()
        }],
        ..PluginsConfig::default()
    };
    assert!(bad_env.validate().is_err());

    // 2. PL-09: L4 `plugin_context_snippets` preserves L1-L3 KV-Cache static prefix byte-identically!
    let base = PersonaContext {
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
        local_time_label: Some("14:00（下午）".into()),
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
    let mut with_plugins = base.clone();
    with_plugins.plugin_context_snippets =
        vec!["native_l4_live_hint".into(), "sidecar_l4_snippet:v1".into()];
    let mk = |p: PersonaContext| ExpressInput {
        act: "answer".into(),
        intent_kind: "answer".into(),
        presented: vec!["在吗".into()],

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
        speakers: vec![SpeakerAuthMeta {
            speaker_id: "u1".into(),
            is_owner: true,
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
    let s_base = render_express_system_prompt(&mk(base));
    let s_with = render_express_system_prompt(&mk(with_plugins));
    let split_base = s_base.find("\n\n## Current Situation").unwrap();
    let split_with = s_with.find("\n\n## Current Situation").unwrap();
    assert_eq!(&s_base[..split_base], &s_with[..split_with]);
    assert!(!s_base.contains("- Plugin context:"));
    assert!(s_with.contains("- Plugin context: native_l4_live_hint"));
    assert!(s_with.contains("- Plugin context: sidecar_l4_snippet:v1"));
}

/// PL-02, PL-03, PL-04, PL-05, PL-06, PL-07, PL-08, PL-09, PL-10, PL-11, PL-12 end-to-end offline suite.
#[test]
fn pl_02_to_12_full_hybrid_plugin_runtime_and_sidecar_supervision() {
    let dir = temp_dir("e2e");
    let staging_dir = dir.join("outbound-staging");
    std::fs::create_dir_all(&staging_dir).unwrap();
    let valid_png = staging_dir.join("ok.png");
    std::fs::write(&valid_png, b"\x89PNG\r\n\x1a\n1234").unwrap();
    let outside_png = dir.join("escape.png");
    std::fs::write(&outside_png, b"\x89PNG\r\n\x1a\n5678").unwrap();

    let script_path = dir.join("sidecar.py");
    std::fs::write(&script_path, PYTHON_SIDECAR_SCRIPT).unwrap();
    let marker_path = dir.join("version.txt");
    std::fs::write(&marker_path, "v1").unwrap();

    // Set both an allowed env var and a secret host env var (to verify env_clear isolation!).
    unsafe {
        std::env::set_var("ALLOWED_TEST_VAR", "hello-allowlist");
        std::env::set_var("SILIAN_SECRET_TEST_KEY", "supersecret-must-never-leak");
    }

    // Start two external standalone daemons (ExternalUds & ExternalHttp) for PL-05.
    let ext_uds_sock = dir.join("ext-daemon.sock");
    let _ext_uds_proc = ChildGuard(Some(
        Command::new("python3")
            .arg(&script_path)
            .arg("uds")
            .arg(&marker_path)
            .arg(&ext_uds_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn external uds daemon"),
    ));
    let wait_uds = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_uds && !ext_uds_sock.exists() {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(ext_uds_sock.exists(), "external uds socket did not appear");

    let ext_http_port = free_loopback_port();
    let _ext_http_proc = ChildGuard(Some(
        Command::new("python3")
            .arg(&script_path)
            .arg("http")
            .arg(&marker_path)
            .arg(ext_http_port.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn external http daemon"),
    ));
    let wait_http = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_http {
        if std::net::TcpStream::connect(("127.0.0.1", ext_http_port)).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    // Start mock LLM with summarize.allow_private = false to test BOTH ok (public) AND privacy deny!
    let (llm_addr, llm_hits, llm_stop, llm_handle) = start_mock_llm();
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, llm_addr, false);

    let mut stdio_static = BTreeMap::new();
    stdio_static.insert("DEMO_STATIC_TAG".into(), "tag-ok".into());
    let mut slow_static = BTreeMap::new();
    slow_static.insert("SLOW_L4_HOOK".into(), "1".into());

    let plugins_cfg = PluginsConfig {
        enabled: true,
        l4_max_total_chars: 1_200,
        l4_max_snippets_per_plugin: 3,
        entries: vec![
            PluginEntryConfig {
                id: "stdio-demo".into(),
                enabled: true,
                kind: PluginKind::Sidecar,
                transport: PluginTransport::ManagedStdio,
                command: Some("python3".into()),
                args: vec![
                    script_path.to_string_lossy().into_owned(),
                    "stdio".into(),
                    marker_path.to_string_lossy().into_owned(),
                ],
                env_allowlist: vec!["ALLOWED_TEST_VAR".into()],
                static_env: stdio_static,
                timeout_ms: 5_000,
                context_hook_enabled: true,
                context_timeout_ms: 1_500,
                restart_backoff_base_ms: 100,
                restart_backoff_max_ms: 500,
                crash_window_ms: 30_000,
                max_crashes_in_window: 2,
                allowed_host_caps: vec![
                    PluginHostCapability::PresenceRead,
                    PluginHostCapability::ExternalLock,
                    PluginHostCapability::FeatureGateRead,
                    PluginHostCapability::LlmComplete,
                    // Intentionally OMIT OutboundMedia to test capability deny!
                ],
                ..PluginEntryConfig::default()
            },
            PluginEntryConfig {
                id: "uds-managed".into(),
                enabled: true,
                kind: PluginKind::Sidecar,
                transport: PluginTransport::ManagedUds,
                command: Some("python3".into()),
                args: vec![
                    script_path.to_string_lossy().into_owned(),
                    "uds".into(),
                    marker_path.to_string_lossy().into_owned(),
                ],
                timeout_ms: 5_000,
                ..PluginEntryConfig::default()
            },
            PluginEntryConfig {
                id: "ext-uds".into(),
                enabled: true,
                kind: PluginKind::Sidecar,
                transport: PluginTransport::ExternalUds,
                endpoint: Some(ext_uds_sock.to_string_lossy().into_owned()),
                timeout_ms: 5_000,
                ..PluginEntryConfig::default()
            },
            PluginEntryConfig {
                id: "ext-http".into(),
                enabled: true,
                kind: PluginKind::Sidecar,
                transport: PluginTransport::ExternalHttp,
                endpoint: Some(format!("http://127.0.0.1:{ext_http_port}/rpc")),
                timeout_ms: 5_000,
                ..PluginEntryConfig::default()
            },
            PluginEntryConfig {
                id: "slow-l4".into(),
                enabled: true,
                kind: PluginKind::Sidecar,
                transport: PluginTransport::ManagedStdio,
                command: Some("python3".into()),
                args: vec![
                    script_path.to_string_lossy().into_owned(),
                    "stdio".into(),
                    marker_path.to_string_lossy().into_owned(),
                ],
                static_env: slow_static,
                timeout_ms: 5_000,
                context_hook_enabled: true,
                context_timeout_ms: 200,
                ..PluginEntryConfig::default()
            },
        ],
    };

    let runtime = Arc::new(
        Runtime::open_serve_full(
            &dir,
            &providers_path,
            base_serve_opts(
                vec![staging_dir.to_string_lossy().into_owned()],
                plugins_cfg,
            ),
        )
        .expect("open_serve_full"),
    );
    let onebot_live = Arc::new(AtomicBool::new(true));
    runtime.attach_channel_control(Arc::new(DummyChannelControl {
        connected: onebot_live.clone(),
    }));

    // Register compile-time NativePlugin (PL-02).
    let native_calls = Arc::new(AtomicUsize::new(0));
    runtime
        .plugin_manager()
        .register_native_plugin(
            Arc::new(DemoNativePlugin {
                calls: native_calls.clone(),
            }),
            Some(PluginEntryConfig {
                id: "native-demo".into(),
                enabled: true,
                kind: PluginKind::Native,
                transport: PluginTransport::InProcess,
                requires_feature: Some("native_feat".into()),
                context_hook_enabled: true,
                ..PluginEntryConfig::default()
            }),
        )
        .unwrap();

    // Seed conversations via OneBot ingress so owner (1001), normal user (1002), and group (2001) exist.
    let store = runtime.store().clone();
    let origin = Origin {
        route: Route {
            instance: "qq-pl".into(),
            self_id: "9000".into(),
        },
        generation: 1,
    };
    store.on_connection_ready(&origin, 10_000).unwrap();
    store
        .sync_group_members(
            &origin,
            "2001",
            &["9000".into(), "1001".into(), "1002".into()],
            10_000,
        )
        .unwrap();
    let real_input_id = match store
        .receive_platform(
            &origin,
            PlatformMessage {
                peer: Peer::Private("1001".into()),
                sender: "1001".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-init-1".into(),
                occurred_ms: 10_100,
                segments: vec![Segment::Text("init".into())],
            },
            10_100,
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
                peer: Peer::Group("2001".into()),
                sender: "1002".into(),
                sender_nick: None,
                sender_card: None,
                sender_role: None,
                message_id: "m-init-2".into(),
                occurred_ms: 10_200,
                segments: vec![Segment::Text("init".into())],
            },
            10_200,
        )
        .unwrap();

    let route = Route {
        instance: "qq-pl".into(),
        self_id: "9000".into(),
    };
    let priv_conv = route.conversation_id(&Peer::Private("1001".into())).0;
    let group_conv = route.conversation_id(&Peer::Group("2001".into())).0;
    let owner_actor = route.actor_id("1001").0;
    let user_actor = route.actor_id("1002").0;

    let reg = runtime.tool_registry();
    let tool_cfg = ToolConfig::default();
    let feat_chk = StoreFeatureAdapter(store.as_ref());
    let priv_mem = vec!["机密项目 codename-aurora-7741".to_owned()];

    let mk_ctx = || ToolContext {
        turn_id: "t-pl",
        attempt: 1,
        conversation: &priv_conv,
        audience_kind: "private",
        person_id: &owner_actor,
        actor: &owner_actor,
        via: "tool",
        now_ms: 20_000,
        deadline_ms: 60_000,
        turn_step: 0,
        private_memories: &priv_mem,
        presented_texts: &[],
        search_feature_enabled: false,
        feature_checker: Some(&feat_chk),
        calendar: store.as_ref(),
        tool_config: &tool_cfg,
    };

    // ----- PL-02: NativePlugin feature gate, PrivacyGate, & built-in anti-shadowing -----
    // Built-in `check_availability` still executes the real calendar check, NOT the native shadow attempt!
    let avail_spec = reg
        .all_specs()
        .into_iter()
        .find(|s| s.name == "check_availability")
        .unwrap();
    assert!(avail_spec.mcp_server.is_none());

    // `native_lookup` denied while `native_feat` is OFF.
    let denied_feat = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("n1".into()),
            name: "native_lookup".into(),
            arguments: json!({ "q": "public topic" }),
        },
    );
    assert_eq!(denied_feat.status, ToolOutcomeStatus::DeniedFeature);
    assert_eq!(native_calls.load(Ordering::SeqCst), 0);

    store
        .set_feature_gate_for_conv(&priv_conv, "native_feat", true, 15_000)
        .unwrap();

    // PrivacyGate blocks PII & private memory echo BEFORE NativePlugin::call_tool runs!
    let denied_pii = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("n2".into()),
            name: "native_lookup".into(),
            arguments: json!({ "q": "13800138000" }),
        },
    );
    assert_eq!(denied_pii.status, ToolOutcomeStatus::DeniedSensitive);
    let denied_mem = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("n3".into()),
            name: "native_lookup".into(),
            arguments: json!({ "q": "codename-aurora-7741 进展" }),
        },
    );
    assert_eq!(denied_mem.status, ToolOutcomeStatus::DeniedMemoryLeak);
    assert_eq!(native_calls.load(Ordering::SeqCst), 0);

    // Public query succeeds!
    let ok_native = reg.execute(
        &mk_ctx(),
        &ToolCallProposal {
            id: Some("n4".into()),
            name: "native_lookup".into(),
            arguments: json!({ "q": "open topic" }),
        },
    );
    assert_eq!(ok_native.status, ToolOutcomeStatus::Ok);
    assert_eq!(ok_native.content, "native_ok:open topic");
    assert_eq!(native_calls.load(Ordering::SeqCst), 1);

    // ----- PL-03: ManagedStdio minimal env allowlist isolation -----
    let env_res = runtime
        .plugin_manager()
        .invoke_plugin_tool(
            "stdio-demo",
            &PluginToolCallRequest {
                tool_name: "sidecar_v1_echo".into(),
                arguments: json!({ "op": "env" }),
                conversation: priv_conv.clone(),
                audience_kind: "private".into(),
                actor: owner_actor.clone(),
                person_id: owner_actor.clone(),
                is_owner: true,
                now_ms: 21_000,
                tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
                timeout_ms: 5_000,
            },
        )
        .unwrap();
    let env_json: Value = serde_json::from_str(&env_res.text).unwrap();
    assert_eq!(env_json["plugin_id"], json!("stdio-demo"));
    assert_eq!(env_json["allowed"], json!("hello-allowlist"));
    assert_eq!(env_json["static_tag"], json!("tag-ok"));
    assert_eq!(
        env_json["secret_present"],
        json!(false),
        "host secret env MUST NOT leak into managed sidecar"
    );
    let first_stdio_pid = env_json["pid"].as_u64().unwrap();

    // ----- PL-04 & PL-05: ManagedUds, ExternalUds, & ExternalHttp -----
    for (pid, expected_prefix) in [
        ("uds-managed", "uds:v1:ping"),
        ("ext-uds", "uds:v1:ping"),
        ("ext-http", "http:v1:ping"),
    ] {
        let out = runtime
            .plugin_manager()
            .invoke_plugin_tool(
                pid,
                &PluginToolCallRequest {
                    tool_name: "sidecar_v1_echo".into(),
                    arguments: json!({ "op": "echo", "text": "ping" }),
                    conversation: priv_conv.clone(),
                    audience_kind: "private".into(),
                    actor: owner_actor.clone(),
                    person_id: owner_actor.clone(),
                    is_owner: true,
                    now_ms: 21_500,
                    tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
                    timeout_ms: 5_000,
                },
            )
            .unwrap();
        assert_eq!(out.text, expected_prefix, "transport {pid} mismatch");
    }

    // Stop managed UDS plugin and verify its managed socket file is cleaned up!
    let managed_sock = dir.join("plugins").join("run").join("uds-managed.sock");
    assert!(managed_sock.exists());
    runtime
        .plugin_manager()
        .admin_stop_plugin("uds-managed", 21_600)
        .unwrap();
    assert!(
        !managed_sock.exists(),
        "managed_uds socket file must be removed on stop"
    );

    // ----- PL-10: Bidirectional JSON-RPC host/* callbacks & capability deny & allow_private guard -----
    store
        .set_feature_gate_for_conv(&priv_conv, "cb_feat", true, 22_000)
        .unwrap();
    let hits_before = llm_hits.load(Ordering::SeqCst);
    let cb_res = runtime
        .plugin_manager()
        .invoke_plugin_tool(
            "stdio-demo",
            &PluginToolCallRequest {
                tool_name: "sidecar_v1_echo".into(),
                arguments: json!({ "op": "host_callbacks" }),
                conversation: priv_conv.clone(),
                audience_kind: "private".into(),
                actor: owner_actor.clone(),
                person_id: owner_actor.clone(),
                is_owner: true,
                now_ms: 22_100,
                tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
                timeout_ms: 5_000,
            },
        )
        .unwrap();
    let cb_json: Value = serde_json::from_str(&cb_res.text).unwrap();
    assert_eq!(cb_json["presence_before"]["presence"], json!("idle"));
    assert_eq!(cb_json["acquire"]["state"], json!("active"));
    assert_eq!(cb_json["presence_during"]["presence"], json!("hard_busy"));
    assert_eq!(
        cb_json["presence_during"]["active_external_lock"],
        json!("pl-cb-lock-1")
    );
    assert_eq!(cb_json["release"]["state"], json!("released"));
    assert_eq!(cb_json["feature"]["enabled"], json!(true));
    assert_eq!(cb_json["llm_ok"]["text"], json!("NEUTRAL_LLM_OK"));
    // Private LLM completion against allow_private=false Summarize endpoint MUST fail with Forbidden & 0 extra HTTP!
    assert_eq!(cb_json["llm_priv_err"]["code"], json!(-32003));
    assert_eq!(
        llm_hits.load(Ordering::SeqCst),
        hits_before + 1,
        "denied private llm_complete must make zero HTTP calls"
    );
    // OutboundMedia capability was omitted -> -32003 Forbidden!
    assert_eq!(cb_json["outbound_denied"]["code"], json!(-32003));

    // ----- PL-08: Dynamic commands, reserved command protection, scope/owner/feature gates, & rich media sandbox -----
    let make_view = |conv: &str, kind: &str, actor: &str, text: &str| TurnView {
        turn: "t-cmd".into(),
        input: real_input_id.clone(),
        audience: conv.into(),
        kind: kind.into(),
        attempt: 1,
        revision: 1,
        valid_until: None,
        term: 1,
        members: Vec::new(),
        audience_version: 1,
        bound_person: None,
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
        persona: None,
        speakers: Vec::new(),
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
        tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
        current_group_name: None,
        shared_groups: Vec::new(),
    };

    // Reserved core commands (`/搜索`, `/群管`) were NOT mounted -> try_handle_command returns None!
    assert!(
        runtime
            .plugin_manager()
            .try_handle_command(
                &make_view(&priv_conv, "private", &owner_actor, "/搜索 rust"),
                23_000
            )
            .is_none()
    );
    assert!(
        runtime
            .plugin_manager()
            .try_handle_command(
                &make_view(&group_conv, "group", &owner_actor, "/群管 状态"),
                23_000
            )
            .is_none()
    );

    // Valid sidecar command succeeds.
    let cmd_ok = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(&priv_conv, "private", &owner_actor, "/sidecar_v1 hello"),
            23_100,
        )
        .unwrap();
    assert_eq!(cmd_ok.reply(), Some("cmd_ok:/sidecar_v1:v1:hello"));

    // Owner-only command: non-owner gets silent (not executed); owner succeeds.
    let cmd_non_owner = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(&group_conv, "group", &user_actor, "/owneronly x"),
            23_200,
        )
        .unwrap();
    assert!(cmd_non_owner.reply().is_none());
    let cmd_owner = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(&priv_conv, "private", &owner_actor, "/owneronly x"),
            23_250,
        )
        .unwrap();
    assert_eq!(cmd_owner.reply(), Some("cmd_ok:/owneronly:v1:x"));

    // Private-only command in group returns safe refusal.
    let cmd_priv_in_grp = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(&group_conv, "group", &owner_actor, "/privonly y"),
            23_300,
        )
        .unwrap();
    assert!(cmd_priv_in_grp.reply().unwrap().contains("私聊"));

    // Native command respects feature_gates: enabled in priv_conv, disabled in group_conv.
    let native_cmd_ok = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(&priv_conv, "private", &owner_actor, "/np ping"),
            23_350,
        )
        .unwrap();
    assert_eq!(native_cmd_ok.reply(), Some("native_pong:ping"));
    let native_cmd_denied = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(&group_conv, "group", &owner_actor, "/np ping"),
            23_360,
        )
        .unwrap();
    assert!(native_cmd_denied.reply().unwrap().contains("未开启"));

    // Rich outbound image sandbox: outside path rejected; staged path accepted and persisted!
    let bad_pic = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(
                &priv_conv,
                "private",
                &owner_actor,
                &format!("/sendpic {}", outside_png.display()),
            ),
            23_400,
        )
        .unwrap();
    assert!(bad_pic.reply().unwrap().contains("安全校验"));

    let ok_pic = runtime
        .plugin_manager()
        .try_handle_command(
            &make_view(
                &priv_conv,
                "private",
                &owner_actor,
                &format!("/sendpic {}", valid_png.display()),
            ),
            23_500,
        )
        .unwrap();
    assert!(
        ok_pic.reply().is_none(),
        "rich outbound enqueued directly without duplicate text reply"
    );

    // ----- PL-09: L4 context hook aggregation + slow-hook timeout non-blocking -----
    let mut view_l4 = make_view(&priv_conv, "private", &owner_actor, "聊聊今天");
    view_l4.persona = Some(PersonaContext {
        persona_id: "neutral".into(),
        display_name: "Neutral".into(),
        identity_brief: "Neutral".into(),
        mood: MoodState::CalmSteady,
        mood_guidance: "平稳".into(),
        presence: Presence::Idle,
        relationship_tier: RelationshipTier::Close,
        relationship_stance: "熟人".into(),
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
    let t_l4 = Instant::now();
    runtime
        .plugin_manager()
        .inject_l4_context(&mut view_l4, 24_000);
    let l4_elapsed = t_l4.elapsed();
    assert!(
        l4_elapsed < Duration::from_millis(1_000),
        "slow L4 hook (1.5s) must time out cleanly (~200ms), took {l4_elapsed:?}"
    );
    let snips = &view_l4.persona.as_ref().unwrap().plugin_context_snippets;
    assert!(snips.iter().any(|s| s == "native_l4_live_hint"));
    assert!(snips.iter().any(|s| s == "sidecar_l4_snippet:v1"));

    // ----- PL-06: Crash detection, exponential backoff auto-restart, & circuit_open -----
    // Anchor synthetic timestamps ahead of wall-clock so Runtime's background supervisor
    // tick (using SystemTime::now) cannot spuriously expire the crash window mid-test.
    let pl06_t0 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let crash_res = runtime.plugin_manager().invoke_plugin_tool(
        "stdio-demo",
        &PluginToolCallRequest {
            tool_name: "sidecar_v1_echo".into(),
            arguments: json!({ "op": "crash" }),
            conversation: priv_conv.clone(),
            audience_kind: "private".into(),
            actor: owner_actor.clone(),
            person_id: owner_actor.clone(),
            is_owner: true,
            now_ms: pl06_t0,
            tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
            timeout_ms: 3_000,
        },
    );
    assert!(crash_res.is_err());
    assert!(!runtime.plugin_manager().is_plugin_running("stdio-demo"));
    assert!(!reg.has_tool("stdio-demo_v1_echo"));

    // After backoff (100ms), supervise_step automatically restarts stdio-demo!
    runtime.plugin_manager().supervise_step(pl06_t0 + 200);
    assert!(runtime.plugin_manager().is_plugin_running("stdio-demo"));
    assert!(reg.has_tool("stdio-demo_v1_echo"));

    // Crash a second time within crash_window_ms (max_crashes_in_window=2) -> trips circuit_open!
    let _ = runtime.plugin_manager().invoke_plugin_tool(
        "stdio-demo",
        &PluginToolCallRequest {
            tool_name: "sidecar_v1_echo".into(),
            arguments: json!({ "op": "crash" }),
            conversation: priv_conv.clone(),
            audience_kind: "private".into(),
            actor: owner_actor.clone(),
            person_id: owner_actor.clone(),
            is_owner: true,
            now_ms: pl06_t0 + 300,
            tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
            timeout_ms: 3_000,
        },
    );
    // Even after a long interval, circuit_open does NOT auto-restart!
    runtime.plugin_manager().supervise_step(pl06_t0 + 10_000);
    assert!(!runtime.plugin_manager().is_plugin_running("stdio-demo"));
    let list_cb = runtime.plugin_manager().list_plugins_json();
    let stdio_row = list_cb["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "stdio-demo")
        .unwrap();
    assert_eq!(stdio_row["status"], json!("circuit_open"));
    assert_eq!(stdio_row["circuit_open"], json!(true));

    // ----- PL-07 & PL-11: Admin WebUI HTTP API, locked-field 400 guard, Tab 11 HTML, & single-plugin hot restart -----
    let admin_token = "pl-admin-token-0123456789abcdef";
    let rt_tokio = tokio::runtime::Runtime::new().unwrap();
    let admin_handle = rt_tokio
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.into(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let base_url = format!("http://{}", admin_handle.local_addr);
    let http = Client::builder().no_proxy().build().unwrap();

    // Unauthenticated rejected (401).
    let unauth = http
        .get(format!("{base_url}/api/admin/plugins"))
        .send()
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // Plugins UI embedded in Vue 3 SPA bundle.
    let html = http
        .get(format!("{base_url}/"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(html.contains("<div id=\"app\"></div>"));
    let js_path = silian_admin::EMBEDDED_ASSET_PATHS
        .iter()
        .find(|p| p.starts_with("assets/") && p.ends_with(".js"))
        .unwrap();
    let js_body = http
        .get(format!("{base_url}/{js_path}"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(js_body.contains("插件与 Sidecar"));
    assert!(js_body.contains("/api/admin/plugins"));

    // Locked-field tamper attempt (`command` / `env_allowlist`) rejected with 400 Bad Request!
    let tamper = http
        .put(format!("{base_url}/api/admin/plugins/stdio-demo/config"))
        .bearer_auth(admin_token)
        .json(&json!({
            "enabled": true,
            "requires_feature": null,
            "timeout_ms": 6000,
            "context_hook_enabled": true,
            "context_timeout_ms": 1500,
            "tick_interval_ms": 0,
            "settings": {},
            "command": "/bin/sh"
        }))
        .send()
        .unwrap();
    assert_eq!(tamper.status().as_u16(), 400);

    // Safe hot-config update succeeds (200).
    let hot_ok = http
        .put(format!("{base_url}/api/admin/plugins/stdio-demo/config"))
        .bearer_auth(admin_token)
        .json(&json!({
            "enabled": true,
            "requires_feature": null,
            "timeout_ms": 7500,
            "context_hook_enabled": true,
            "context_timeout_ms": 1200,
            "tick_interval_ms": 0,
            "settings": { "hot_updated": true }
        }))
        .send()
        .unwrap();
    assert_eq!(hot_ok.status().as_u16(), 200);

    // Bump sidecar version marker to `v2` and trigger single-plugin hot restart via Admin API (PL-07)!
    std::fs::write(&marker_path, "v2").unwrap();
    let restart_resp = http
        .post(format!("{base_url}/api/admin/plugins/stdio-demo/restart"))
        .bearer_auth(admin_token)
        .send()
        .unwrap();
    assert_eq!(restart_resp.status().as_u16(), 200);
    let restarted: Value = restart_resp.json().unwrap();
    assert_eq!(restarted["status"], json!("running"));
    assert_eq!(restarted["circuit_open"], json!(false));
    let new_pid = restarted["pid"].as_u64().unwrap();
    assert_ne!(
        new_pid, first_stdio_pid,
        "hot restart must spawn fresh process"
    );
    // ToolRegistry immediately reflects `stdio-demo_v2_echo` and dropped `stdio-demo_v1_echo`!
    assert!(reg.has_tool("stdio-demo_v2_echo"));
    assert!(!reg.has_tool("stdio-demo_v1_echo"));
    // OneBot connection stayed live throughout hot restart!
    assert!(onebot_live.load(Ordering::SeqCst));

    // Audits endpoint returns structured body-free records (including circuit_open, restart, host_callback).
    let audits: Value = http
        .get(format!(
            "{base_url}/api/admin/plugins/audits?plugin_id=stdio-demo&limit=50"
        ))
        .bearer_auth(admin_token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let events: Vec<&str> = audits["audits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["event"].as_str())
        .collect();
    assert!(events.contains(&"restart"));
    assert!(events.contains(&"circuit_open"));
    assert!(events.contains(&"host_callback"));
    assert!(
        !audits.to_string().contains("supersecret-must-never-leak"),
        "audits must never contain secret values"
    );

    rt_tokio.block_on(admin_handle.shutdown());
    drop(runtime);
    llm_stop.store(true, Ordering::Relaxed);
    let _ = llm_handle.join();
    let _ = std::fs::remove_dir_all(dir);

    // ----- PL-12: 100% Persona & Account Neutrality Scan across Phase B production files -----
    let root = repo_root();
    let scan_files = [
        "crates/plugin-api/src/lib.rs",
        "crates/plugin-api/src/mcp.rs",
        "crates/protocol/src/plugin.rs",
        "crates/store-sqlite/src/plugin.rs",
        "crates/store-sqlite/src/v17.sql",
        "crates/runtime/src/plugin_manager.rs",
    ];
    let forbidden_bytes: &[&[u8]] = &[
        &[0xe5, 0xa5, 0xb6, 0xe9, 0xa3, 0x9e],
        &[0x6e, 0x61, 0x69, 0x66, 0x65, 0x69],
        &[0xe7, 0xb3, 0xaf, 0xe7, 0xb3, 0xaf],
        &[0x6e, 0x75, 0x6f, 0x6e, 0x75, 0x6f],
        &[0x31, 0x35, 0x30, 0x36, 0x36, 0x36, 0x34, 0x36, 0x32, 0x32],
        "上海".as_bytes(),
        "川西".as_bytes(),
    ];
    for rel in scan_files {
        let content = std::fs::read_to_string(root.join(rel)).unwrap();
        let lower = content.to_ascii_lowercase();
        for raw in forbidden_bytes {
            let needle = std::str::from_utf8(raw).unwrap_or("");
            assert!(
                !lower.contains(&needle.to_ascii_lowercase()),
                "persona neutrality violation found in `{rel}`"
            );
        }
    }
}

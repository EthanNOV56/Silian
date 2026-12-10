#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline end-to-end acceptance tests for Phase 3 `tool-runtime-search`:
//! - TS-02: Dual-mode Role::Deliberate gateway (`native`, `json`, `auto`, and conflict check).
//! - TS-09: Admin WebUI Tools & Search HTTP API (registry, persistence, SSRF lock 400, audits, Auth/CSRF).
//! - TS-10: Converged Docker template validation and legacy deployment template removal.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_channel_onebot::ServeConfig;
use silian_kernel::{
    CallContext, DeliberateInput, Intent, Proposal, RoleGateway, SideEffectClass, ToolCall,
    ToolCallProposal, ToolConfig, ToolSpec, ToolWireMode, WireMessage,
};
use silian_model::Gateway;
use silian_protocol::{GlobalSocialConfig, Route, SegmentedReplyConfig};
use silian_runtime::{Runtime, ServeOptions};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-ts-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_providers_toml(path: &Path, addr: SocketAddr, delib_extra: &str) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-ts-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
        if role == "deliberate" && !delib_extra.is_empty() {
            s.push_str(delib_extra);
            s.push('\n');
        }
    }
    std::fs::write(path, s).unwrap();
}

fn spawn_capture_llm(
    responses: Vec<Value>,
) -> (SocketAddr, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = captured.clone();
    let handle = thread::spawn(move || {
        for resp_json in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(he) = header_end
                    && raw.len() >= he + content_len
                {
                    break;
                }
            }
            if let Some(he) = header_end
                && let Ok(val) = serde_json::from_slice::<Value>(&raw[he..])
            {
                cap_clone.lock().unwrap().push(val);
            }
            let body = resp_json.to_string();
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(http.as_bytes());
        }
    });
    (addr, captured, handle)
}

fn sample_search_spec() -> ToolSpec {
    ToolSpec {
        name: "web_search".into(),
        description: "Public web search".into(),
        parameters: json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        }),
        side_effect: SideEffectClass::ReadOnlyExternal,
        allow_private_input: false,
        requires_feature: Some("search".into()),
        mcp_server: None,
    }
}

/// TS-02: Dual-mode Role::Deliberate gateway (`native`, `json`, `auto`) and conflict rejection.
#[test]
fn ts_02_dual_mode_gateway_native_json_auto_and_conflict() {
    let dir = temp_dir("ts02");

    // 1. Conflict check: tool_mode="native" + response_format="json_object" MUST fail startup config.
    let bad_path = dir.join("bad_providers.toml");
    write_providers_toml(
        &bad_path,
        "127.0.0.1:18080".parse().unwrap(),
        "tool_mode = \"native\"\nresponse_format = \"json_object\"",
    );
    let err = Gateway::open_file(&bad_path).err().unwrap();
    assert!(err.to_string().contains("tool_mode='native'"));

    // 2. Native mode: sends OpenAI `tools` + `tool_choice="auto"`, parses `choices[0].message.tool_calls`,
    //    and serializes follow-up `active_tool_exchange` with standard `type="function"` + `role="tool"`.
    let (addr_native, cap_native, h_native) = spawn_capture_llm(vec![
        json!({
            "id": "nat-1",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_native_1",
                        "type": "function",
                        "function": {
                            "name": "web_search",
                            "arguments": "{\"query\":\"Rust 1.85\"}"
                        }
                    }]
                }
            }]
        }),
        json!({
            "id": "nat-2",
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "{\"kind\":\"decide\",\"intent\":{\"kind\":\"answer\"},\"fact_ids\":[\"w1\"]}"
                }
            }]
        }),
    ]);
    let native_path = dir.join("native.toml");
    write_providers_toml(&native_path, addr_native, "tool_mode = \"native\"");
    let gw_native = Gateway::open_file(&native_path).unwrap();
    assert_eq!(
        gw_native.policy(silian_kernel::Role::Deliberate).tool_mode,
        ToolWireMode::Native
    );
    let ctx = CallContext {
        id: "c1".into(),
        deadline: 99_999,
    };
    let mut input = DeliberateInput {
        presented: vec!["Rust 1.85 有什么更新".into()],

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
        persona: None,
        speakers: vec![],
        adversarial_flags: vec![],
        cross_chat_context: vec![],
        working_memory: Vec::new(),
        available_tools: vec![sample_search_spec()],
        tool_results: vec![],
        closing_candidate: false,
        history: vec![],
        active_tool_exchange: vec![],
    };
    let r1 = gw_native.deliberate(&ctx, &input).unwrap();
    assert_eq!(
        r1.value,
        Proposal::ToolCalls {
            calls: vec![ToolCallProposal {
                id: Some("call_native_1".into()),
                name: "web_search".into(),
                arguments: json!({"query": "Rust 1.85"}),
            }]
        }
    );
    input.active_tool_exchange = vec![
        WireMessage::Assistant {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call_native_1".into(),
                name: "web_search".into(),
                arguments: r#"{"query":"Rust 1.85"}"#.into(),
            }],
        },
        WireMessage::Tool {
            tool_call_id: "call_native_1".into(),
            name: "web_search".into(),
            content: "[W1] Rust 1.85".into(),
        },
    ];
    let r2 = gw_native.deliberate(&ctx, &input).unwrap();
    assert!(matches!(
        r2.value,
        Proposal::Decide {
            intent: Intent::Answer {},
            ..
        }
    ));
    h_native.join().unwrap();
    let reqs_native = cap_native.lock().unwrap();
    assert_eq!(reqs_native[0]["tool_choice"], "auto");
    assert_eq!(reqs_native[0]["tools"][0]["type"], "function");
    assert_eq!(reqs_native[0]["tools"][0]["function"]["name"], "web_search");
    let msgs2 = reqs_native[1]["messages"].as_array().unwrap();
    let asst = msgs2.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(asst["tool_calls"][0]["type"], "function");
    assert_eq!(asst["tool_calls"][0]["function"]["name"], "web_search");
    assert!(
        msgs2
            .iter()
            .any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_native_1")
    );

    // 3. JSON mode (and Auto with response_format=json_object): NEVER sends `tools` or bare `role="tool"`.
    let (addr_json, cap_json, h_json) = spawn_capture_llm(vec![json!({
        "id": "js-1",
        "choices": [{
            "finish_reason": "stop",
            "message": {
                "role": "assistant",
                "content": "{\"kind\":\"tool_calls\",\"calls\":[{\"name\":\"web_search\",\"arguments\":{\"query\":\"Rust 1.85\"}}]}"
            }
        }]
    })]);
    let auto_json_path = dir.join("auto_json.toml");
    write_providers_toml(
        &auto_json_path,
        addr_json,
        "tool_mode = \"auto\"\nresponse_format = \"json_object\"",
    );
    let gw_auto_json = Gateway::open_file(&auto_json_path).unwrap();
    let rj = gw_auto_json.deliberate(&ctx, &input).unwrap();
    assert!(matches!(rj.value, Proposal::ToolCalls { .. }));
    h_json.join().unwrap();
    let reqs_json = cap_json.lock().unwrap();
    assert!(reqs_json[0].get("tools").is_none());
    assert!(reqs_json[0].get("tool_choice").is_none());
    let jmsgs = reqs_json[0]["messages"].as_array().unwrap();
    assert!(!jmsgs.iter().any(|m| m["role"] == "tool"));

    let _ = std::fs::remove_dir_all(&dir);
}

async fn spawn_simple_mock_llm() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                let body = json!({
                    "id": "mock-ts09",
                    "choices": [{"message": {"content": "{\"allow\":true}"}}]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    addr
}

/// TS-09: Admin WebUI `/api/admin/tools`, `/api/admin/tools/config` (hot persistence + locked
/// endpoint/api_key_env 400 SSRF guard), `/api/admin/tools/audits`, and Auth/CSRF enforcement.
#[test]
fn ts_09_admin_webui_tools_tab_ssrf_lock_and_auth_csrf() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mock_addr = rt.block_on(spawn_simple_mock_llm());

    let dir = temp_dir("ts09");
    let data_dir = dir.join("data");
    let providers_path = dir.join("providers.toml");
    write_providers_toml(&providers_path, mock_addr, "tool_mode = \"auto\"");

    let mut startup_tools = ToolConfig::default();
    startup_tools.web_search.enabled = false;
    startup_tools.web_search.endpoint = "https://api.deepseek.com/v1/tools/search".into();
    startup_tools.web_search.api_key_env = "SEARCH_API_KEY".into();

    let make_opts = || ServeOptions {
        route: Route {
            instance: "onebot-dev".into(),
            self_id: "9000".into(),
        },
        owner_ids: vec!["1000".into()],
        private_chat_enabled: true,
        private_peers: vec!["1001".into()],
        enabled_groups: vec![],
        group_require_mention: false,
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
        tools: startup_tools.clone(),
        vision: Default::default(),
        world_life: Default::default(),
        proactive_companion: Default::default(),
        outbound_media: Default::default(),
        channel_admin: Default::default(),
        social_feed: Default::default(),
        plugins: Default::default(),
        group_gate: Default::default(),
        knowledge: Default::default(),
    };

    let runtime =
        Arc::new(Runtime::open_serve_full(&data_dir, &providers_path, make_opts()).unwrap());
    // Seed one tool audit directly on Store to verify `/api/admin/tools/audits` filtering.
    use silian_kernel::DecisionStore;
    runtime
        .store()
        .record_tool_audit(&silian_kernel::ToolAuditRecord {
            audit_id: "ta:ts09:1".into(),
            turn: "t-ts09".into(),
            attempt: 1,
            conversation: "dm-1001".into(),
            audience_kind: "private".into(),
            person_id: "person:1001".into(),
            tool_name: "web_search".into(),
            side_effect: SideEffectClass::ReadOnlyExternal,
            via: "command".into(),
            status: silian_kernel::ToolOutcomeStatus::Ok,
            elapsed_ms: 88,
            meta: silian_kernel::ToolAuditMeta {
                provider: Some("deepseek".into()),
                endpoint: Some("https://api.deepseek.com/v1/tools/search".into()),
                http_status: Some(200),
                attempts: 1,
                result_count: 2,
                input_len: 10,
                input_sha256: "b".repeat(64),
                result_hosts: vec!["rust-lang.org".into()],
                reason: None,
            },
            created_at: 1_794_877_200_000,
        })
        .unwrap();

    let token = "ts09-admin-secret-token-1234567890";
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
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    // 1. Unauthenticated -> 401.
    let unauth = client
        .get(format!("{base}/api/admin/tools"))
        .send()
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // 2. Cookie mutation without Origin/Referer -> 403 CSRF.
    let login = client
        .post(format!("{base}/api/admin/auth/login"))
        .json(&json!({"token": token}))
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
    let csrf_fail = client
        .put(format!("{base}/api/admin/tools/config"))
        .header("cookie", &cookie)
        .json(&startup_tools)
        .send()
        .unwrap();
    assert_eq!(csrf_fail.status().as_u16(), 403);

    // 3. GET /api/admin/tools returns registered tools & runtime summary (zero raw key).
    let tools_resp: Value = client
        .get(format!("{base}/api/admin/tools"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let tool_names: Vec<&str> = tools_resp["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"check_availability"));
    assert!(tool_names.contains(&"web_search"));
    assert_eq!(tools_resp["runtime"]["deliberate_tool_mode"], "auto");
    assert_eq!(tools_resp["runtime"]["provider_configured"], false);
    assert_eq!(tools_resp["runtime"]["api_key_env"], "SEARCH_API_KEY");
    assert!(tools_resp["runtime"]["api_key_configured"].is_boolean());

    // 4. Attempting to mutate locked endpoint or api_key_env via Admin API -> 400 Bad Request!
    let mut evil_endpoint = startup_tools.clone();
    evil_endpoint.web_search.endpoint = "https://evil.example.com/steal".into();
    let r_ssrf = client
        .put(format!("{base}/api/admin/tools/config"))
        .bearer_auth(token)
        .json(&evil_endpoint)
        .send()
        .unwrap();
    assert_eq!(r_ssrf.status().as_u16(), 400);

    let mut evil_env = startup_tools.clone();
    evil_env.web_search.api_key_env = "SILIAN_ADMIN_TOKEN".into();
    let r_env = client
        .put(format!("{base}/api/admin/tools/config"))
        .bearer_auth(token)
        .json(&evil_env)
        .send()
        .unwrap();
    assert_eq!(r_env.status().as_u16(), 400);

    // 5. Valid hot update -> 200 and persists across Runtime restart.
    let mut updated = startup_tools.clone();
    updated.web_search.enabled = true;
    updated.web_search.person_hourly_limit = 33;
    updated.max_tool_steps_per_turn = 4;
    let r_ok = client
        .put(format!("{base}/api/admin/tools/config"))
        .bearer_auth(token)
        .json(&updated)
        .send()
        .unwrap();
    assert_eq!(r_ok.status().as_u16(), 200);

    // 6. Filtered tool_audits query.
    let aud: Value = client
        .get(format!(
            "{base}/api/admin/tools/audits?tool_name=web_search&via=command&limit=10"
        ))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(aud["audits"].as_array().unwrap().len(), 1);
    assert_eq!(aud["audits"][0]["result_hosts"], json!(["rust-lang.org"]));

    rt.block_on(admin.shutdown());
    drop(runtime);

    // Restart Runtime with default TOML (web_search.enabled=false) -> admin hot config survives!
    let runtime2 = Runtime::open_serve_full(&data_dir, &providers_path, make_opts()).unwrap();
    let (reloaded, _, by) = runtime2.store().load_tools_config_public().unwrap();
    assert_eq!(by, "admin");
    assert!(reloaded.web_search.enabled);
    assert_eq!(reloaded.web_search.person_hourly_limit, 33);
    assert_eq!(reloaded.max_tool_steps_per_turn, 4);
    assert_eq!(
        reloaded.web_search.endpoint,
        "https://api.deepseek.com/v1/tools/search"
    );
    drop(runtime2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// TS-10: Verify converged neutral Docker deployment templates (`deploy/docker/`) and neutral
/// example persona/world packs validate cleanly, while legacy deployment dirs and repo-root
/// provider templates are removed from git.
#[test]
fn ts_10_converged_docker_templates_validate_and_legacy_removed() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    // 1. Legacy deployment directories & repo-root template are removed.
    let legacy_root_tpl = concat!("local", ".example.toml");
    for removed in ["deploy/napcat", legacy_root_tpl] {
        assert!(
            !repo_root.join(removed).exists(),
            "legacy path must no longer exist: {removed}"
        );
        if repo_root.join(".git").exists() {
            let out = std::process::Command::new("git")
                .args(["ls-files", removed])
                .current_dir(repo_root)
                .output()
                .unwrap();
            assert!(out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stdout).trim().is_empty(),
                "legacy path must no longer be tracked in git: {removed}"
            );
        }
    }

    // 2. Converged deploy/docker templates exist and enforce multi-stage build, protocol-only
    //    orchestration (zero third-party IM clients), and loopback-only host port bindings.
    for required in [
        "deploy/docker/Dockerfile",
        "deploy/docker/README.md",
        "deploy/docker/compose.yaml",
        "deploy/docker/env.example",
        "deploy/docker/silian-ctl.sh",
    ] {
        assert!(
            repo_root.join(required).is_file(),
            "converged Docker template missing: {required}"
        );
    }
    let dockerfile = std::fs::read_to_string(repo_root.join("deploy/docker/Dockerfile")).unwrap();
    assert!(dockerfile.contains("AS builder"));
    assert!(dockerfile.contains("cargo build --release --locked"));
    assert!(!dockerfile.contains("COPY target/release/silian"));
    assert!(dockerfile.contains("CMD [\"serve\"]"));

    let compose = std::fs::read_to_string(repo_root.join("deploy/docker/compose.yaml")).unwrap();
    assert!(compose.contains("127.0.0.1:${SILIAN_ADMIN_PORT:-8174}:8174"));
    assert!(compose.contains("127.0.0.1:${SILIAN_ONEBOT_PORT:-6199}:6199"));
    assert!(compose.contains("silian-egress"));
    assert!(
        !compose.to_ascii_lowercase().contains("napcat"),
        "protocol-only compose.yaml must not bundle third-party IM clients"
    );

    let env_tpl = std::fs::read_to_string(repo_root.join("deploy/docker/env.example")).unwrap();
    for key in [
        "SILIAN_INSTANCE=example",
        "SILIAN_ADMIN_PORT=8174",
        "SILIAN_ONEBOT_PORT=6199",
    ] {
        assert!(
            env_tpl.contains(key),
            "deploy/docker/env.example missing {key}"
        );
    }

    // 3. Minimal ServeConfig with [global_social] and [tools.web_search] still validates cleanly.
    let dir = temp_dir("ts10");
    let tmp_cfg = dir.join("silian.toml");
    let raw = r#"
[onebot]
instance = "example"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "900000001"
token_env = "TS10_TEST_ONEBOT_TOKEN"
private_peers = ["100000001"]

[admin]
enabled = true
listen = "127.0.0.1:8174"
token_env = "TS10_TEST_ADMIN_TOKEN"

[global_social]
max_group_to_private_items = 6

[tools]
enabled = true

[tools.web_search]
enabled = true
api_key_env = "SEARCH_API_KEY"
"#;
    std::fs::write(&tmp_cfg, raw).unwrap();
    // SAFETY: unique test-only env variable names used solely in this test.
    unsafe {
        std::env::set_var("TS10_TEST_ONEBOT_TOKEN", "ts10-onebot-token-0123456789");
        std::env::set_var("TS10_TEST_ADMIN_TOKEN", "ts10-admin-token-0123456789");
    }
    let validated = ServeConfig::load_and_validate(&tmp_cfg).unwrap();
    assert!(validated.tools.enabled);
    assert!(validated.tools.web_search.enabled);
    assert_eq!(validated.tools.web_search.api_key_env, "SEARCH_API_KEY");
    assert_eq!(validated.global_social.max_group_to_private_items, 6);

    let _ = std::fs::remove_dir_all(&dir);
}

/// TS-11: Unified `[providers.search]` in `providers.toml` overrides legacy `[tools.web_search]`
/// endpoint & `api_key_env`, exposes `provider_configured = true` in Admin WebUI & overview,
/// and enforces SSRF lock on the overridden values.
#[test]
fn ts_11_providers_search_section_precedence_and_ssrf_lock() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mock_addr = rt.block_on(spawn_simple_mock_llm());

    let dir = temp_dir("ts11");
    let data_dir = dir.join("data");
    let providers_path = dir.join("providers.toml");
    let env_var = "SILIAN_TEST_TS11_SEARCH_KEY";
    let custom_endpoint = format!("http://{mock_addr}/v1/tools/search");

    // SAFETY: unique test-only env var name.
    unsafe {
        std::env::set_var(env_var, "sk-ts11-search-secret-never-leak");
    }

    write_providers_toml(&providers_path, mock_addr, "tool_mode = \"auto\"");
    let mut prov_text = std::fs::read_to_string(&providers_path).unwrap();
    prov_text.push_str(&format!(
        "\n[providers.search]\nprovider = \"deepseek\"\nendpoint = \"{custom_endpoint}\"\napi_key_env = \"{env_var}\"\n"
    ));
    std::fs::write(&providers_path, prov_text).unwrap();

    // Startup `silian.toml` uses default ToolConfig (different endpoint & SEARCH_API_KEY);
    // `[providers.search]` must take precedence!
    let opts = ServeOptions {
        route: Route {
            instance: "onebot-ts11".into(),
            self_id: "9000".into(),
        },
        owner_ids: vec!["1000".into()],
        private_chat_enabled: true,
        private_peers: vec!["1001".into()],
        enabled_groups: vec![],
        group_require_mention: false,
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
        vision: Default::default(),
        world_life: Default::default(),
        proactive_companion: Default::default(),
        outbound_media: Default::default(),
        channel_admin: Default::default(),
        social_feed: Default::default(),
        plugins: Default::default(),
        group_gate: Default::default(),
        knowledge: Default::default(),
    };

    let runtime = Arc::new(Runtime::open_serve_full(&data_dir, &providers_path, opts).unwrap());
    let token = "ts11-admin-secret-token-1234567890";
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
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    let tools_resp: Value = client
        .get(format!("{base}/api/admin/tools"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(tools_resp["config"]["web_search"]["enabled"], true);
    assert_eq!(
        tools_resp["config"]["web_search"]["endpoint"],
        custom_endpoint
    );
    assert_eq!(tools_resp["config"]["web_search"]["api_key_env"], env_var);
    assert_eq!(tools_resp["runtime"]["provider_configured"], true);
    assert_eq!(tools_resp["runtime"]["api_key_env"], env_var);
    assert_eq!(tools_resp["runtime"]["api_key_configured"], true);
    assert!(!tools_resp.to_string().contains("sk-ts11-search-secret"));

    // Overview also reports `[providers.search]` cleanly with zero secret leakage.
    let ov: Value = client
        .get(format!("{base}/api/admin/overview"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ov["providers"]["search"]["provider_configured"], true);
    assert_eq!(ov["providers"]["search"]["api_key_configured"], true);
    assert!(!ov.to_string().contains("sk-ts11-search-secret"));

    // SSRF guard: mutating the `[providers.search]` locked endpoint or env var -> 400.
    let mut bad_cfg: ToolConfig = serde_json::from_value(tools_resp["config"].clone()).unwrap();
    bad_cfg.web_search.endpoint = "https://evil.example.com/steal".into();
    let r_bad = client
        .put(format!("{base}/api/admin/tools/config"))
        .bearer_auth(token)
        .json(&bad_cfg)
        .send()
        .unwrap();
    assert_eq!(r_bad.status().as_u16(), 400);

    rt.block_on(admin.shutdown());
    drop(runtime);
    unsafe {
        std::env::remove_var(env_var);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

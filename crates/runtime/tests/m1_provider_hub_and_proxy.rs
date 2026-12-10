#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! End-to-end offline integration & regression tests for Milestone 1
//! (`neutral-infra-and-provider-hub`, `v18 -> v19`):
//! - `M1-AC1`: Zero-config / zero-providers setup-ready boot, hot WebUI configuration without restart,
//!   immediate completion & full cognitive turn, plus one-time `--providers` seed import.
//! - `M1-AC2`: Encrypted & `env_ref` Sources, multi-capability Models, `POST /api/admin/providers/test`,
//!   masked `api_key_hint` & zero plaintext leak in API/audits/raw SQLite files, mismatched/invalid
//!   `SILIAN_MASTER_KEY` graceful degraded boot, `master.key` backup isolation, and `409 Conflict`
//!   referential integrity on `DELETE`.
//! - `M1-AC3`: Dual local mock servers (`Mock-A` & `Mock-B`), hot-swapping 5 core roles + 4 aux
//!   capabilities + `plugin.image_gen` + `media.omni`/`media.audio` + 3-state text sub-tasks
//!   (`explicit` / `inherit` / `disabled`), plus invalid routing rejection (`400`) preserving rollback.
//! - `M1-AC4`: Local mock HTTP proxy (`explicit` vs Source `direct` override vs `no_proxy`),
//!   `socks5://` & `socks5h://` client construction + credential redaction, `allow_private_endpoint`
//!   matrix & permanent cloud metadata hard-rejection, `Policy::none()` blocking `302` redirects,
//!   `PluginManager` sidecar proxy env forwarding (`HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` vs `direct`/`socks5`),
//!   and `host/media/complete` execution over active `media.omni`/`media.audio` slots.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_channel_onebot::ServeConfig;
use silian_kernel::{
    Calendar, CallContext, DecisionStore, DeliberateInput, Embedder, ExpressInput, InboxStore,
    ModelError, Proposal, ReflectInput, Reranker, ReviewInput, RoleGateway, SummarizeInput,
    SummarizeSource, Tool, ToolContext, ToolOutcomeStatus, VisionDetail, VisionGateway,
    VisionRequest, Window,
};
use silian_model::{
    MediaPayloadItem,
    http_client::{
        EffectiveProxy, HttpClientSpec, build_blocking_client, redact_proxy_url,
        validate_endpoint_with_policy,
    },
};
use silian_plugin_api::PluginToolCallRequest;
use silian_protocol::{
    ActorId, ChannelAdminConfig, ConversationId, Error as ProtoError, GlobalSocialConfig,
    MemoryInfraConfig, Message, OutboundMediaConfig, PluginEntryConfig, PluginHostCapability,
    PluginKind, PluginTransport, PluginsConfig, ProactiveCompanionConfig, Route,
    SegmentedReplyConfig, SocialFeedConfig, ToolConfig, VisionConfig, WorldLifeConfig,
};
use silian_runtime::{Runtime, ServeOptions};
use silian_store_sqlite::{BackupSnapshotOptions, create_backup_snapshot, verify_backup_snapshot};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn lock(keys: &[&str]) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = keys
            .iter()
            .map(|k| ((*k).to_owned(), std::env::var(k).ok()))
            .collect();
        Self { _lock: lock, saved }
    }

    fn set(&self, key: &str, val: &str) {
        // SAFETY: serialized via ENV_LOCK across all tests in this integration binary.
        unsafe { std::env::set_var(key, val) };
    }

    fn remove(&self, key: &str) {
        // SAFETY: serialized via ENV_LOCK across all tests in this integration binary.
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..) {
            // SAFETY: serialized via ENV_LOCK across all tests in this integration binary.
            unsafe {
                match v {
                    Some(prev) => std::env::set_var(k, prev),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-m1-rt-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn direct_client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

struct RecordedRequest {
    method: String,
    target: String,
    auth_header: Option<String>,
    body: String,
}

struct MockServerHandle {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl MockServerHandle {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn requests_snapshot(&self) -> Vec<(String, String, Option<String>, String)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r.method.clone(),
                    r.target.clone(),
                    r.auth_header.clone(),
                    r.body.clone(),
                )
            })
            .collect()
    }
}

impl Drop for MockServerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<ParsedHttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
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
            for line in hdr.lines().skip(1) {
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
    let he = header_end?;
    let head = String::from_utf8_lossy(&raw[..he - 4]).into_owned();
    let mut lines = head.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let body_end = (he + content_len).min(raw.len());
    let body = String::from_utf8_lossy(&raw[he..body_end]).into_owned();
    Some(ParsedHttpRequest {
        method,
        target,
        headers,
        body,
    })
}

/// Multi-capability synthetic mock provider server tagged with `tag` (e.g. `"MOCK_A"`, `"MOCK_B"`).
/// Handles chat/vision/omni/audio completions, embeddings, rerank, deepseek search, image_gen, and `/v1/models`.
fn spawn_multi_mock_provider(tag: &'static str) -> MockServerHandle {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_bg = hits.clone();
    let reqs_bg = requests.clone();
    let stop_bg = stop.clone();

    let join = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let Some(ParsedHttpRequest {
                        method,
                        target,
                        headers,
                        body,
                    }) = read_http_request(&mut stream)
                    else {
                        continue;
                    };
                    let auth = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                        .map(|(_, v)| v.clone());
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    reqs_bg.lock().unwrap().push(RecordedRequest {
                        method: method.clone(),
                        target: target.clone(),
                        auth_header: auth,
                        body: body.clone(),
                    });

                    let resp_body = if target.contains("/models") && method == "GET" {
                        json!({
                            "object": "list",
                            "data": [{"id": format!("model-{tag}"), "object": "model"}]
                        })
                        .to_string()
                    } else if target.contains("/embeddings") {
                        let count = serde_json::from_str::<Value>(&body)
                            .ok()
                            .and_then(|v| v.get("input").and_then(Value::as_array).map(Vec::len))
                            .unwrap_or(1);
                        let vec_val = if tag == "MOCK_B" {
                            json!([0.0, 1.0, 0.0, 0.0])
                        } else {
                            json!([1.0, 0.0, 0.0, 0.0])
                        };
                        let data: Vec<Value> = (0..count)
                            .map(|_| json!({ "embedding": vec_val }))
                            .collect();
                        json!({ "data": data }).to_string()
                    } else if target.contains("/rerank") {
                        let score = if tag == "MOCK_B" { 0.91 } else { 0.77 };
                        json!({
                            "results": [
                                { "index": 0, "relevance_score": score }
                            ]
                        })
                        .to_string()
                    } else if target.contains("/tools/search") || target.contains("/search") {
                        json!({
                            "results": [{
                                "title": format!("Search result from {tag}"),
                                "url": format!("https://example.org/{}", tag.to_ascii_lowercase()),
                                "summary": format!("Synthetic search summary from {tag}"),
                                "date": "2026-11-25"
                            }]
                        })
                        .to_string()
                    } else if target.contains("/images/generations")
                        || target.contains("/images/edits")
                    {
                        let png_b64 = BASE64.encode(format!("PNG_BYTES_FROM_{tag}").as_bytes());
                        json!({
                            "data": [{
                                "b64_json": png_b64,
                                "revised_prompt": format!("revised_by_{tag}"),
                                "size": "512x512"
                            }]
                        })
                        .to_string()
                    } else {
                        // OpenAI-compatible chat / vision / omni / audio / text-slot endpoint
                        let content = if body.contains("deliberate_task") {
                            r#"{"kind":"decide","intent":{"kind":"answer"},"fact_ids":[]}"#
                                .to_owned()
                        } else if body.contains("express_task")
                            || body.contains("role-templates-p7-v1:express")
                        {
                            json!({ "text": format!("reply_from_{tag}") }).to_string()
                        } else if body.contains("review_task") {
                            r#"{"allow":true,"reject_code":"none","reason":null}"#.to_owned()
                        } else if body.contains("reflect_task") {
                            r#"{"relations":[],"memorize":[],"social_grades":[]}"#.to_owned()
                        } else if body.contains("summarize_task") {
                            json!({
                                "text": format!("summary_from_{tag}"),
                                "evidence_ids": ["e1"],
                                "key_facts": [],
                                "topics": []
                            })
                            .to_string()
                        } else if body.contains("caption / ocr_text / tags / mood") {
                            json!({
                                "caption": format!("vision_caption_{tag}"),
                                "ocr_text": "",
                                "tags": [tag],
                                "mood": "neutral"
                            })
                            .to_string()
                        } else {
                            format!("COMPLETION_FROM_{tag}")
                        };
                        json!({
                            "id": format!("chat-{tag}"),
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": content
                                }
                            }],
                            "usage": { "prompt_tokens": 8, "completion_tokens": 4, "total_tokens": 12 }
                        })
                        .to_string()
                    };

                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(http.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(8));
                }
                Err(_) => break,
            }
        }
    });

    MockServerHandle {
        addr,
        hits,
        requests,
        stop,
        join: Some(join),
    }
}

/// Local mock HTTP forward proxy server: records proxied requests (absolute-URI `POST http://...`)
/// and returns a synthetic 200 JSON completion tagged `"VIA_LOCAL_PROXY"`.
fn spawn_mock_http_proxy() -> MockServerHandle {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_bg = hits.clone();
    let reqs_bg = requests.clone();
    let stop_bg = stop.clone();

    let join = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let Some(ParsedHttpRequest {
                        method,
                        target,
                        headers,
                        body,
                    }) = read_http_request(&mut stream)
                    else {
                        continue;
                    };
                    let auth = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                        .map(|(_, v)| v.clone());
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    reqs_bg.lock().unwrap().push(RecordedRequest {
                        method,
                        target,
                        auth_header: auth,
                        body,
                    });
                    let resp_body = json!({
                        "id": "proxy-ok",
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "role": "assistant", "content": "VIA_LOCAL_PROXY" }
                        }]
                    })
                    .to_string();
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(http.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(8));
                }
                Err(_) => break,
            }
        }
    });

    MockServerHandle {
        addr,
        hits,
        requests,
        stop,
        join: Some(join),
    }
}

/// Local mock HTTP server that always replies `302 Found` pointing to `redirect_location`.
fn spawn_redirect_server(redirect_location: String) -> MockServerHandle {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_bg = hits.clone();
    let reqs_bg = requests.clone();
    let stop_bg = stop.clone();

    let join = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let Some(ParsedHttpRequest {
                        method,
                        target,
                        headers,
                        body,
                    }) = read_http_request(&mut stream)
                    else {
                        continue;
                    };
                    let auth = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                        .map(|(_, v)| v.clone());
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    reqs_bg.lock().unwrap().push(RecordedRequest {
                        method,
                        target,
                        auth_header: auth,
                        body,
                    });
                    let http = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {redirect_location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(http.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(8));
                }
                Err(_) => break,
            }
        }
    });

    MockServerHandle {
        addr,
        hits,
        requests,
        stop,
        join: Some(join),
    }
}

struct DummyCal;
impl Calendar for DummyCal {
    fn availability(&self, _window: &Window) -> Result<bool, ProtoError> {
        Ok(true)
    }
}

fn login_admin_cookie(client: &Client, admin_addr: SocketAddr, token: &str) -> String {
    let resp = client
        .post(format!("http://{admin_addr}/api/admin/auth/login"))
        .json(&json!({ "token": token }))
        .send()
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    set_cookie.split(';').next().unwrap().trim().to_owned()
}

fn write_legacy_seed_toml(path: &Path, addr: SocketAddr, api_key: &str) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 200\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"seed-chat-model\"\napi_key = \"{api_key}\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 4096\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

/// M1-AC1:
/// - Empty temp `SILIAN_DATA_DIR`, zero `--config`, zero `--providers`
/// - `ServeConfig::from_env_minimal()` validates minimal env bootstrap
/// - `GET /healthz` returns `200` with `providers_configured == false`, `ready_for_chat == false`, `schema_version == 19`
/// - Login to WebUI (Cookie + same-origin CSRF) -> create Source + Model + Routing via `/api/admin/providers/*`
/// - `GET /healthz` flips to `providers_configured == true`, `ready_for_chat == true` WITHOUT restarting
/// - Immediate LLM completion AND full cognitive `run_turn` succeed
/// - One-time `--providers` seed import imports when DB is empty and is ignored on subsequent reopen.
#[test]
fn m1_ac1_zero_config_setup_mode_hot_ready_and_one_time_seed_import() {
    let env = EnvGuard::lock(&[
        "SILIAN_MASTER_KEY",
        "SILIAN_ADMIN_TOKEN",
        "SILIAN_ADMIN_TOKEN_ENV",
        "SILIAN_ADMIN_BIND",
        "SILIAN_ADMIN_ALLOW_NON_LOOPBACK",
        "SILIAN_ONEBOT_LISTEN",
        "SILIAN_ONEBOT_SELF_ID",
        "SILIAN_ONEBOT_TOKEN",
        "SILIAN_ONEBOT_TOKEN_ENV",
    ]);
    env.remove("SILIAN_MASTER_KEY");
    env.remove("SILIAN_ADMIN_TOKEN_ENV");
    env.remove("SILIAN_ADMIN_ALLOW_NON_LOOPBACK");
    env.remove("SILIAN_ONEBOT_LISTEN");
    env.remove("SILIAN_ONEBOT_SELF_ID");
    env.remove("SILIAN_ONEBOT_TOKEN");
    env.remove("SILIAN_ONEBOT_TOKEN_ENV");

    // 1. Verify ServeConfig::from_env_minimal() rejects short token & non-loopback without opt-in
    env.set("SILIAN_ADMIN_TOKEN", "too-short");
    env.set("SILIAN_ADMIN_BIND", "127.0.0.1:0");
    assert!(ServeConfig::from_env_minimal().is_err());

    let admin_token = "m1-ac1-admin-token-0123456789abcd";
    env.set("SILIAN_ADMIN_TOKEN", admin_token);
    env.set("SILIAN_ADMIN_BIND", "0.0.0.0:8174");
    assert!(ServeConfig::from_env_minimal().is_err());

    env.set("SILIAN_ADMIN_BIND", "127.0.0.1:0");
    let bootstrap = ServeConfig::from_env_minimal().unwrap();
    assert!(bootstrap.admin.enabled);
    assert_eq!(bootstrap.admin.token, admin_token);
    assert!(bootstrap.onebot.is_none());

    // 2. Boot Runtime + AdminServer on brand-new empty data_dir (zero --config, zero --providers)
    let dir = temp_dir("ac1");
    let data_dir = dir.join("empty-data");
    let mock_a = spawn_multi_mock_provider("MOCK_A");
    let mock_b = spawn_multi_mock_provider("MOCK_B");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let runtime = Arc::new(
        Runtime::open_serve_v19(
            &data_dir,
            None,
            None,
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    let admin = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: bootstrap.admin.listen,
                token: bootstrap.admin.token.clone(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let admin_addr = admin.local_addr;
    let origin = format!("http://{admin_addr}");
    let client = direct_client();

    // 3. /healthz returns 200 in Setup / Degraded-Ready state
    let hz_resp = client
        .get(format!("http://{admin_addr}/healthz"))
        .send()
        .unwrap();
    assert_eq!(hz_resp.status().as_u16(), 200);
    let hz: Value = hz_resp.json().unwrap();
    assert_eq!(hz["ok"], true);
    assert_eq!(
        hz["schema_version"],
        silian_protocol::CURRENT_SCHEMA_VERSION
    );
    assert_eq!(hz["providers_configured"], false);
    assert_eq!(hz["ready_for_chat"], false);
    assert!(
        hz["degraded_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "core_roles_unconfigured")
    );

    // Calling completion while unconfigured returns clean ModelError::Unconfigured (zero panic)
    assert_eq!(
        runtime
            .hub()
            .snapshot()
            .complete_neutral("sys", "hello", false, Some(32)),
        Err(ModelError::Unconfigured)
    );

    // 4. Login via WebUI cookie flow -> create Source + Model + bind 5 core roles via Admin API
    let cookie = login_admin_cookie(&client, admin_addr, admin_token);

    let r_src = client
        .post(format!("http://{admin_addr}/api/admin/providers/sources"))
        .header("Cookie", &cookie)
        .header("Origin", &origin)
        .json(&json!({
            "source_id": "src-ac1",
            "display_name": "Synthetic Primary",
            "protocol": "openai_compatible",
            "base_url": format!("http://{}/v1", mock_a.addr),
            "auth_mode": "encrypted",
            "api_key": "sk-test-synthetic-ac1-0123456789",
            "allow_private_endpoint": true,
            "allow_private_data": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_src.status().as_u16(), 200);

    let r_mod = client
        .post(format!("http://{admin_addr}/api/admin/providers/models"))
        .header("Cookie", &cookie)
        .header("Origin", &origin)
        .json(&json!({
            "model_id": "m-ac1-chat",
            "source_id": "src-ac1",
            "display_name": "Synthetic Chat",
            "remote_model": "synthetic-chat-v1",
            "capability": "chat",
            "max_context_tokens": 8192,
            "max_output_tokens": 512
        }))
        .send()
        .unwrap();
    assert_eq!(r_mod.status().as_u16(), 200);

    let r_route = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Cookie", &cookie)
        .header("Origin", &origin)
        .json(&json!({
            "slots": [
                { "slot_key": "role.deliberate", "binding_mode": "explicit", "model_id": "m-ac1-chat" },
                { "slot_key": "role.express",    "binding_mode": "explicit", "model_id": "m-ac1-chat" },
                { "slot_key": "role.review",     "binding_mode": "explicit", "model_id": "m-ac1-chat" },
                { "slot_key": "role.reflect",    "binding_mode": "explicit", "model_id": "m-ac1-chat" },
                { "slot_key": "role.summarize",  "binding_mode": "explicit", "model_id": "m-ac1-chat" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_route.status().as_u16(), 200);

    // 5. WITHOUT restarting, /healthz flips to providers_configured=true & ready_for_chat=true
    let hz2: Value = client
        .get(format!("http://{admin_addr}/healthz"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        hz2["schema_version"],
        silian_protocol::CURRENT_SCHEMA_VERSION
    );
    assert_eq!(hz2["providers_configured"], true);
    assert_eq!(hz2["ready_for_chat"], true);
    assert_eq!(hz2["degraded"], false);

    // 6. Immediate completion + full end-to-end cognitive turn succeed without restart
    let text = runtime
        .hub()
        .snapshot()
        .complete_neutral("sys", "hello ac1", true, Some(64))
        .unwrap();
    assert_eq!(text, "COMPLETION_FROM_MOCK_A");

    let store = runtime.store();
    let tok = store.issue(ActorId("a".into())).unwrap().token;
    store
        .receive(
            &tok,
            ConversationId("dm-a".into()),
            Message {
                client_message_id: "m1-ac1-msg-1".into(),
                text: "你好，测试零配置热切首轮对话".into(),
                mention_self: false,
                reply_to: None,
            },
            1_794_790_800_000,
        )
        .unwrap();
    let view = store
        .begin_attempt(1_794_790_800_010)
        .unwrap()
        .expect("attempt view must be ready");
    let snap = runtime.hub().snapshot();
    let commit = silian_kernel::run_turn(store.as_ref(), snap.as_ref(), &view, || {
        Ok(1_794_790_800_020)
    })
    .unwrap();
    let msg_id = commit.message.expect("turn must emit reply message");
    assert_eq!(store.read_event_body(&msg_id).unwrap(), "reply_from_MOCK_A");

    rt.block_on(admin.shutdown());
    drop(runtime);

    // 7. One-time `--providers` seed import: imports on empty DB, ignored on subsequent reopen
    let seed_dir = dir.join("seed-data");
    let seed_a = dir.join("seed_a.toml");
    let seed_b = dir.join("seed_b.toml");
    write_legacy_seed_toml(&seed_a, mock_a.addr, "sk-test-synthetic-seed-a-0001");
    write_legacy_seed_toml(&seed_b, mock_b.addr, "sk-test-synthetic-seed-b-0002");

    let hits_a_before = mock_a.hits();
    let rt_seed1 = Runtime::open_serve_v19(
        &seed_dir,
        Some(&seed_a),
        None,
        MemoryInfraConfig::default(),
        None,
        None,
    )
    .unwrap();
    assert!(rt_seed1.hub().snapshot().health.providers_configured);
    assert!(rt_seed1.hub().snapshot().health.ready_for_chat);
    let out1 = rt_seed1
        .hub()
        .snapshot()
        .complete_neutral("sys", "seed check 1", false, Some(32))
        .unwrap();
    assert_eq!(out1, "COMPLETION_FROM_MOCK_A");
    assert!(mock_a.hits() > hits_a_before);
    assert_eq!(mock_b.hits(), 0);
    drop(rt_seed1);

    // Reopen SAME seed_dir passing a DIFFERENT --providers file (`seed_b`) -> MUST be ignored!
    let hits_a_mid = mock_a.hits();
    let rt_seed2 = Runtime::open_serve_v19(
        &seed_dir,
        Some(&seed_b),
        None,
        MemoryInfraConfig::default(),
        None,
        None,
    )
    .unwrap();
    let out2 = rt_seed2
        .hub()
        .snapshot()
        .complete_neutral("sys", "seed check 2", false, Some(32))
        .unwrap();
    assert_eq!(out2, "COMPLETION_FROM_MOCK_A");
    assert!(mock_a.hits() > hits_a_mid);
    assert_eq!(
        mock_b.hits(),
        0,
        "second --providers file MUST be ignored once DB already has sources"
    );
    drop(rt_seed2);

    let _ = std::fs::remove_dir_all(&dir);
}

/// M1-AC2:
/// - 1 `encrypted` Source + 1 `env_ref` Source + multiple Models (`chat`, `vision`, `image_gen`, `omni`)
/// - `POST /api/admin/providers/test` returns `ok == true`, `status_code == 200`, `latency_ms`, `proxy_used`
/// - `GET /api/admin/providers/overview` exposes only masked `api_key_hint` (never plaintext)
/// - Raw SQLite files (`silian.db` + `-wal`) and audits contain zero plaintext API keys
/// - Mismatched/invalid `SILIAN_MASTER_KEY` on restart boots gracefully in degraded mode (`200 /healthz`,
///   `degraded == true`, `secret_status == "key_unavailable"`, zero panic)
/// - `create_backup_snapshot` default (`include_secrets = false`) excludes `master.key` while
///   `include_secrets = true` includes `secrets/master.key`
/// - `DELETE` Source with child Models returns `409`, `DELETE` Model referenced by slot returns `409`.
#[test]
fn m1_ac2_secrets_test_probe_redaction_degraded_boot_backup_and_409_conflict() {
    let env = EnvGuard::lock(&["SILIAN_MASTER_KEY", "SILIAN_TEST_M1_AC2_ENV_KEY"]);
    env.remove("SILIAN_MASTER_KEY");
    let enc_secret = "sk-test-synthetic-1234567890";
    let env_secret = "sk-test-synthetic-envkey-9988";
    env.set("SILIAN_TEST_M1_AC2_ENV_KEY", env_secret);

    let dir = temp_dir("ac2");
    let data_dir = dir.join("data");
    let mock = spawn_multi_mock_provider("MOCK_A");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let runtime = Arc::new(
        Runtime::open_serve_v19(
            &data_dir,
            None,
            None,
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    let admin_token = "m1-ac2-admin-token-0123456789abcd";
    let admin = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.to_owned(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let admin_addr = admin.local_addr;
    let client = direct_client();
    let auth = format!("Bearer {admin_token}");

    // Auto-generated master.key exists with 0600 on unix
    let mk_path = data_dir.join("master.key");
    assert!(mk_path.is_file(), "master.key must be auto-generated");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&mk_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 1. Create 1 encrypted Source + 1 env_ref Source
    let r1 = client
        .post(format!("http://{admin_addr}/api/admin/providers/sources"))
        .header("Authorization", &auth)
        .json(&json!({
            "source_id": "src-enc",
            "display_name": "Encrypted Source",
            "protocol": "openai_compatible",
            "base_url": format!("http://{}/v1", mock.addr),
            "auth_mode": "encrypted",
            "api_key": enc_secret,
            "allow_private_endpoint": true,
            "allow_private_data": true
        }))
        .send()
        .unwrap();
    assert_eq!(r1.status().as_u16(), 200);

    let r2 = client
        .post(format!("http://{admin_addr}/api/admin/providers/sources"))
        .header("Authorization", &auth)
        .json(&json!({
            "source_id": "src-env",
            "display_name": "EnvRef Source",
            "protocol": "openai_compatible",
            "base_url": format!("http://{}/v1", mock.addr),
            "auth_mode": "env_ref",
            "api_key_env": "SILIAN_TEST_M1_AC2_ENV_KEY",
            "allow_private_endpoint": true,
            "allow_private_data": true
        }))
        .send()
        .unwrap();
    assert_eq!(r2.status().as_u16(), 200);

    // 2. Create multiple Models (`chat`, `vision`, `image_gen`, `omni`)
    for (mid, sid, cap, remote) in [
        ("m-chat", "src-enc", "chat", "synthetic-chat"),
        ("m-vision", "src-enc", "vision", "synthetic-vision"),
        ("m-image", "src-env", "image_gen", "synthetic-image"),
        ("m-omni", "src-env", "omni", "synthetic-omni"),
    ] {
        let rm = client
            .post(format!("http://{admin_addr}/api/admin/providers/models"))
            .header("Authorization", &auth)
            .json(&json!({
                "model_id": mid,
                "source_id": sid,
                "display_name": mid,
                "remote_model": remote,
                "capability": cap
            }))
            .send()
            .unwrap();
        assert_eq!(rm.status().as_u16(), 200, "create model {mid} failed");
    }

    // 3. POST /api/admin/providers/test against local mock HTTP server
    for (sid, mid, expected_secret) in [
        ("src-enc", "m-chat", enc_secret),
        ("src-env", "m-omni", env_secret),
        ("src-env", "m-image", env_secret),
    ] {
        let test_resp: Value = client
            .post(format!("http://{admin_addr}/api/admin/providers/test"))
            .header("Authorization", &auth)
            .json(&json!({
                "source_id": sid,
                "model_id": mid,
                "allow_paid_probe": false
            }))
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(
            test_resp["ok"], true,
            "probe failed for {sid}/{mid}: {test_resp}"
        );
        assert_eq!(test_resp["status_code"], 200);
        assert!(test_resp["latency_ms"].as_u64().is_some());
        assert_eq!(test_resp["proxy_used"], "direct");
        let resp_str = test_resp.to_string();
        assert!(!resp_str.contains(expected_secret));
    }

    // Confirm mock server actually received the decrypted & env-resolved Bearer tokens
    let seen_auths: Vec<String> = mock
        .requests_snapshot()
        .into_iter()
        .filter_map(|(_, _, a, _)| a)
        .collect();
    assert!(
        seen_auths
            .iter()
            .any(|a| a == &format!("Bearer {enc_secret}"))
    );
    assert!(
        seen_auths
            .iter()
            .any(|a| a == &format!("Bearer {env_secret}"))
    );

    // Bind `m-chat` to core roles so DELETE model 409 can be tested
    let r_route = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [
                { "slot_key": "role.deliberate", "binding_mode": "explicit", "model_id": "m-chat" },
                { "slot_key": "role.express",    "binding_mode": "explicit", "model_id": "m-chat" },
                { "slot_key": "role.review",     "binding_mode": "explicit", "model_id": "m-chat" },
                { "slot_key": "role.reflect",    "binding_mode": "explicit", "model_id": "m-chat" },
                { "slot_key": "role.summarize",  "binding_mode": "explicit", "model_id": "m-chat" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_route.status().as_u16(), 200);

    // 4. GET /api/admin/providers/overview returns only masked api_key_hint, zero plaintext
    let ov_raw = client
        .get(format!("http://{admin_addr}/api/admin/providers/overview"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        !ov_raw.contains(enc_secret),
        "overview leaked encrypted secret"
    );
    assert!(
        !ov_raw.contains(env_secret),
        "overview leaked env_ref secret"
    );
    let ov: Value = serde_json::from_str(&ov_raw).unwrap();
    let sources = ov["sources"].as_array().unwrap();
    let enc_view = sources
        .iter()
        .find(|s| s["source_id"] == "src-enc")
        .unwrap();
    assert_eq!(enc_view["api_key_hint"], "sk-...7890");
    assert_eq!(enc_view["secret_status"], "ok");
    let env_view = sources
        .iter()
        .find(|s| s["source_id"] == "src-env")
        .unwrap();
    assert_eq!(env_view["auth_mode"], "env_ref");
    assert_eq!(env_view["api_key_env"], "SILIAN_TEST_M1_AC2_ENV_KEY");
    assert_eq!(env_view["secret_status"], "ok");

    // Audits contain zero plaintext secrets
    let audits_raw = client
        .get(format!("http://{admin_addr}/api/admin/audits"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(!audits_raw.contains(enc_secret));
    assert!(!audits_raw.contains(env_secret));

    // Raw SQLite files (silian.db & -wal) contain zero plaintext API keys
    for fname in ["silian.db", "silian.db-wal", "silian.db-shm"] {
        let fpath = data_dir.join(fname);
        if fpath.is_file() {
            let bytes = std::fs::read(&fpath).unwrap();
            assert!(
                !bytes
                    .windows(enc_secret.len())
                    .any(|w| w == enc_secret.as_bytes()),
                "raw sqlite file {fname} leaked plaintext encrypted key!"
            );
            assert!(
                !bytes
                    .windows(env_secret.len())
                    .any(|w| w == env_secret.as_bytes()),
                "raw sqlite file {fname} leaked plaintext env_ref key!"
            );
        }
    }

    // 5. Referential integrity: DELETE Source with child Models -> 409; DELETE Model referenced by slot -> 409
    let del_src = client
        .delete(format!(
            "http://{admin_addr}/api/admin/providers/sources/src-enc"
        ))
        .header("Authorization", &auth)
        .send()
        .unwrap();
    assert_eq!(del_src.status().as_u16(), 409);

    let del_mod_in_use = client
        .delete(format!(
            "http://{admin_addr}/api/admin/providers/models/m-chat"
        ))
        .header("Authorization", &auth)
        .send()
        .unwrap();
    assert_eq!(del_mod_in_use.status().as_u16(), 409);

    // Unreferenced model can be deleted cleanly (200)
    let del_mod_free = client
        .delete(format!(
            "http://{admin_addr}/api/admin/providers/models/m-vision"
        ))
        .header("Authorization", &auth)
        .send()
        .unwrap();
    assert_eq!(del_mod_free.status().as_u16(), 200);

    // 6. Backup isolation: default (include_secrets=false) excludes master.key; include_secrets=true includes secrets/master.key
    let snap_no_sec = dir.join("backup-default");
    let m_default = create_backup_snapshot(
        &data_dir,
        &snap_no_sec,
        &BackupSnapshotOptions {
            config_dir: None,
            include_secrets: false,
        },
    )
    .unwrap();
    assert!(!m_default.includes_secrets);
    assert!(!snap_no_sec.join("secrets/master.key").exists());
    assert!(
        !m_default
            .files
            .iter()
            .any(|f| f.path.contains("master.key")),
        "default backup must exclude master.key"
    );
    assert!(verify_backup_snapshot(&snap_no_sec).unwrap().ok);

    let snap_with_sec = dir.join("backup-with-secrets");
    let m_with = create_backup_snapshot(
        &data_dir,
        &snap_with_sec,
        &BackupSnapshotOptions {
            config_dir: None,
            include_secrets: true,
        },
    )
    .unwrap();
    assert!(m_with.includes_secrets);
    assert!(snap_with_sec.join("secrets/master.key").is_file());
    assert!(
        m_with
            .files
            .iter()
            .any(|f| f.path == "secrets/master.key" && f.kind == "secret")
    );
    assert!(verify_backup_snapshot(&snap_with_sec).unwrap().ok);

    // 7. Restart with mismatched SILIAN_MASTER_KEY -> graceful degraded boot (200 /healthz, degraded=true, key_unavailable, zero panic)
    rt.block_on(admin.shutdown());
    assert_eq!(
        Arc::strong_count(&runtime),
        1,
        "admin.shutdown() must release all Runtime references before restart"
    );
    drop(runtime);

    env.set(
        "SILIAN_MASTER_KEY",
        "abababababababababababababababababababababababababababababababab",
    );
    let runtime_deg = Arc::new(
        Runtime::open_serve_v19(
            &data_dir,
            None,
            None,
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    let admin_deg = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.to_owned(),
            },
            runtime_deg.clone(),
        ))
        .unwrap();
    let deg_addr = admin_deg.local_addr;

    let hz_deg_resp = client
        .get(format!("http://{deg_addr}/healthz"))
        .send()
        .unwrap();
    assert_eq!(hz_deg_resp.status().as_u16(), 200);
    let hz_deg: Value = hz_deg_resp.json().unwrap();
    assert_eq!(hz_deg["degraded"], true);
    assert_eq!(hz_deg["ready_for_chat"], false);

    let ov_deg: Value = client
        .get(format!("http://{deg_addr}/api/admin/providers/overview"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let enc_deg = ov_deg["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source_id"] == "src-enc")
        .unwrap();
    assert_eq!(enc_deg["secret_status"], "key_unavailable");
    assert_eq!(enc_deg["api_key_hint"], "sk-...7890");
    let env_deg = ov_deg["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source_id"] == "src-env")
        .unwrap();
    assert_eq!(env_deg["secret_status"], "ok");

    rt.block_on(admin_deg.shutdown());
    assert_eq!(
        Arc::strong_count(&runtime_deg),
        1,
        "admin_deg.shutdown() must release all Runtime references before restart"
    );
    drop(client);
    drop(rt);
    drop(runtime_deg);

    // Malformed SILIAN_MASTER_KEY also boots gracefully without panic
    env.set("SILIAN_MASTER_KEY", "not-a-valid-32-byte-key");
    let runtime_bad_env = Runtime::open_serve_v19(
        &data_dir,
        None,
        None,
        MemoryInfraConfig::default(),
        None,
        None,
    )
    .unwrap();
    let bad_h = runtime_bad_env.hub().snapshot().health.clone();
    assert!(bad_h.degraded);
    assert_eq!(bad_h.master_key_status, "invalid_env");
    drop(runtime_bad_env);

    let _ = std::fs::remove_dir_all(&dir);
}

/// M1-AC3:
/// - 2 distinct local mock LLM/media/image servers (`Mock-A` & `Mock-B`)
/// - Bind 5 core roles, 4 aux capabilities, `plugin.image_gen`, `media.omni`/`media.audio`,
///   and text sub-tasks (`life.diary`, `draw.scene_expand`, `divination.interpret`, `media.annotate`, `social_feed.draft`)
///   to `Mock-A` and assert every call hits `Mock-A`
/// - Hot-swap via `PUT /api/admin/providers/routing` to `Mock-B` (with 3-state text sub-task matrix:
///   `explicit` Mock-B, `inherit -> summarize`, and `disabled -> SlotDisabled`) and assert next calls
///   immediately hit `Mock-B` with zero hits to `Mock-A` and zero restarts
/// - Invalid routing update (binding `embedding` model to `role.express`, or disabling a core role)
///   returns `400` and preserves active `Mock-B` routing intact.
#[test]
fn m1_ac3_dual_mock_hot_swap_all_slots_three_state_subtasks_and_invalid_rollback() {
    let env = EnvGuard::lock(&["SILIAN_MASTER_KEY"]);
    env.remove("SILIAN_MASTER_KEY");

    let dir = temp_dir("ac3");
    let data_dir = dir.join("data");
    let mock_a = spawn_multi_mock_provider("MOCK_A");
    let mock_b = spawn_multi_mock_provider("MOCK_B");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let runtime = Arc::new(
        Runtime::open_serve_v19(
            &data_dir,
            None,
            None,
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    let admin_token = "m1-ac3-admin-token-0123456789abcd";
    let admin = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.to_owned(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let admin_addr = admin.local_addr;
    let client = direct_client();
    let auth = format!("Bearer {admin_token}");

    // Helper: create protocol sources & models for a given mock server
    let setup_cluster = |prefix: &str, addr: SocketAddr| {
        for (suffix, proto, path) in [
            ("openai", "openai_compatible", format!("http://{addr}/v1")),
            ("rerank", "rerank_http", format!("http://{addr}/v1/rerank")),
            (
                "search",
                "search_deepseek",
                format!("http://{addr}/v1/tools/search"),
            ),
            (
                "image",
                "openai_image",
                format!("http://{addr}/v1/images/generations"),
            ),
        ] {
            let sid = format!("src-{prefix}-{suffix}");
            let r = client
                .post(format!("http://{admin_addr}/api/admin/providers/sources"))
                .header("Authorization", &auth)
                .json(&json!({
                    "source_id": sid,
                    "display_name": sid,
                    "protocol": proto,
                    "base_url": path,
                    "auth_mode": "encrypted",
                    "api_key": format!("sk-test-synthetic-{prefix}-{suffix}-0001"),
                    "allow_private_endpoint": true,
                    "allow_private_data": true
                }))
                .send()
                .unwrap();
            assert_eq!(r.status().as_u16(), 200, "create source {sid} failed");
        }

        for (cap, src_suffix, dim) in [
            ("chat", "openai", None),
            ("vision", "openai", None),
            ("embedding", "openai", Some(4usize)),
            ("rerank", "rerank", None),
            ("web_search", "search", None),
            ("image_gen", "image", None),
            ("omni", "openai", None),
            ("audio", "openai", None),
        ] {
            let mid = format!("m-{prefix}-{cap}");
            let sid = format!("src-{prefix}-{src_suffix}");
            let r = client
                .post(format!("http://{admin_addr}/api/admin/providers/models"))
                .header("Authorization", &auth)
                .json(&json!({
                    "model_id": mid,
                    "source_id": sid,
                    "display_name": mid,
                    "remote_model": format!("{prefix}-{cap}-v1"),
                    "capability": cap,
                    "max_context_tokens": 8192,
                    "max_output_tokens": 512,
                    "embedding_dimension": dim
                }))
                .send()
                .unwrap();
            assert_eq!(r.status().as_u16(), 200, "create model {mid} failed");
        }
    };

    setup_cluster("a", mock_a.addr);
    setup_cluster("b", mock_b.addr);

    // 1. Bind ALL slots to Mock-A
    let r_bind_a = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [
                { "slot_key": "role.deliberate",     "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "role.express",        "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "role.review",         "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "role.reflect",        "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "role.summarize",      "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "aux.vision",          "binding_mode": "explicit", "model_id": "m-a-vision" },
                { "slot_key": "aux.embedding",       "binding_mode": "explicit", "model_id": "m-a-embedding" },
                { "slot_key": "aux.rerank",          "binding_mode": "explicit", "model_id": "m-a-rerank" },
                { "slot_key": "aux.web_search",      "binding_mode": "explicit", "model_id": "m-a-web_search" },
                { "slot_key": "plugin.image_gen",    "binding_mode": "explicit", "model_id": "m-a-image_gen" },
                { "slot_key": "media.omni",          "binding_mode": "explicit", "model_id": "m-a-omni" },
                { "slot_key": "media.audio",         "binding_mode": "inherit" },
                { "slot_key": "life.diary",          "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "draw.scene_expand",   "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "divination.interpret","binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "media.annotate",      "binding_mode": "explicit", "model_id": "m-a-chat" },
                { "slot_key": "social_feed.draft",   "binding_mode": "explicit", "model_id": "m-a-chat" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_bind_a.status().as_u16(), 200);

    // Helper to exercise all 5 core roles + 4 aux + image_gen + media.omni/audio
    let exercise_core_and_aux = |expected_tag: &str| {
        let snap = runtime.hub().snapshot();
        let ctx = CallContext {
            id: format!("ctx-{expected_tag}"),
            deadline: 999_999,
        };

        // 5 core roles
        let d_out = snap
            .deliberate(
                &ctx,
                &DeliberateInput {
                    presented: vec!["hi".into()],
                    presented_messages: vec![],
                    audience_kind: "private".into(),
                    current_group_name: None,
                    shared_groups: vec![],
                    private_context: vec![],
                    facts: vec![],
                    availability: None,
                    now: 1_000,
                    trigger_kind: None,
                    group_thread_context: vec![],
                    persona: None,
                    speakers: vec![],
                    adversarial_flags: vec![],
                    cross_chat_context: vec![],
                    working_memory: Vec::new(),
                    available_tools: vec![],
                    tool_results: vec![],
                    closing_candidate: false,
                    history: vec![],
                    active_tool_exchange: vec![],
                },
            )
            .unwrap();
        assert!(matches!(d_out.value, Proposal::Decide { .. }));

        let e_out = snap
            .express(
                &ctx,
                &ExpressInput {
                    act: "reply".into(),
                    intent_kind: "answer".into(),
                    presented: vec!["hi".into()],
                    presented_messages: vec![],
                    group_thread_context: vec![],
                    target_speaker_id: None,
                    stance_hint: Default::default(),
                    retry_guidance: None,
                    facts: vec![],
                    audience_kind: "private".into(),
                    current_group_name: None,
                    shared_groups: vec![],
                    tone: "neutral".into(),
                    current_local_time: None,
                    persona: None,
                    speakers: vec![],
                    adversarial_flags: vec![],
                    cross_chat_context: vec![],
                    working_memory: Vec::new(),
                    history: vec![],
                },
            )
            .unwrap();
        assert_eq!(e_out.value.text, format!("reply_from_{expected_tag}"));

        let rev_out = snap
            .review(
                &ctx,
                &ReviewInput {
                    draft_id: "d1".into(),
                    draft: e_out.value.text.clone(),
                    audience_kind: "private".into(),
                    approved_intent: "answer".into(),
                    presented: vec!["hi".into()],
                    presented_messages: vec![],
                    group_thread_context: vec![],
                    permitted_claims: vec![],
                    protected_context: vec![],
                    channel_purpose: "chat".into(),
                    speakers: vec![],
                    adversarial_flags: vec![],
                    negative_canon: vec![],
                    expression_rules: vec![],
                    persona_boundaries: vec![],
                    effective_tone: String::new(),
                    priority_boundary_directive: None,
                },
            )
            .unwrap();
        assert!(rev_out.value.allow);

        let ref_out = snap
            .reflect(
                &ctx,
                &ReflectInput {
                    audience_kind: "private".into(),
                    current_local_time: None,
                    evidence: vec![],
                    assistant_reply: Some("ok".into()),
                    recent_context: vec![],
                    persons: vec![],
                    speakers: vec![],
                    current_relations: vec![],
                    allow_memorize: false,
                },
            )
            .unwrap();
        assert!(ref_out.value.relations.is_empty());

        let sum_out = snap
            .summarize(
                &ctx,
                &SummarizeInput {
                    audience_kind: "private".into(),
                    room: "dm-ac3".into(),
                    coverage: "recent".into(),
                    current_local_time: None,
                    sources: vec![SummarizeSource {
                        id: "e1".into(),
                        text: "hello".into(),
                        time: None,
                    }],
                },
            )
            .unwrap();
        assert_eq!(sum_out.value.text, format!("summary_from_{expected_tag}"));

        // 4 aux capabilities
        let v_client = snap.vision.as_ref().expect("aux.vision configured");
        let v_res = v_client
            .analyze(
                &VisionRequest {
                    mime: "image/png".into(),
                    bytes_base64: BASE64.encode(b"fake-png"),
                    is_sticker: false,
                    accompanying_text: "test".into(),
                    detail: VisionDetail::Low,
                    deadline_ms: 9_999_999_999_999,
                    max_retries: 0,
                    retry_backoff_ms: 0,
                },
                "p1",
                "t1",
                1_000,
                &VisionConfig::default(),
            )
            .unwrap();
        assert_eq!(
            v_res.analysis.caption,
            format!("vision_caption_{expected_tag}")
        );

        let emb = snap.embedding.as_ref().expect("aux.embedding configured");
        let vecs = emb.embed(&["hello world"]).unwrap();
        assert_eq!(vecs.len(), 1);
        let first_vec = vecs[0].as_ref().unwrap();
        if expected_tag == "MOCK_B" {
            assert_eq!(first_vec[1], 1.0);
        } else {
            assert_eq!(first_vec[0], 1.0);
        }

        let rr = snap.rerank.as_ref().expect("aux.rerank configured");
        let ranked = rr.rerank("query", &["doc1"], 1).unwrap();
        assert_eq!(ranked.len(), 1);

        let search_tool = snap.search.as_ref().expect("aux.web_search configured");
        let mut tcfg = ToolConfig::default();
        tcfg.web_search.enabled = true;
        let tctx = ToolContext {
            turn_id: "turn-ac3",
            attempt: 1,
            conversation: "dm-ac3",
            audience_kind: "public",
            person_id: "p1",
            actor: "100000001",
            via: "tool",
            now_ms: 1_000,
            deadline_ms: 60_000,
            turn_step: 1,
            private_memories: &[],
            presented_texts: &[],
            search_feature_enabled: true,
            feature_checker: None,
            calendar: &DummyCal,
            tool_config: &tcfg,
        };
        let s_out = search_tool.execute(&tctx, &json!({ "query": "rust test" }));
        assert_eq!(s_out.status, ToolOutcomeStatus::Ok);
        assert!(s_out.content.contains(expected_tag));

        // plugin.image_gen
        let img = snap
            .generate_image("sunset over hills", "1:1", "auto", false, &[], false)
            .unwrap();
        assert_eq!(img.revised_prompt, format!("revised_by_{expected_tag}"));
        assert_eq!(
            img.image_bytes,
            format!("PNG_BYTES_FROM_{expected_tag}").as_bytes()
        );

        // media.omni & media.audio
        let (omni_txt, _, omni_slot) = snap
            .complete_media(
                "media.omni",
                "sys",
                "describe media",
                &[MediaPayloadItem {
                    mime_type: "image/png".into(),
                    base64_data: BASE64.encode(b"img"),
                }],
                Some(64),
                Some(0.2),
                false,
            )
            .unwrap();
        assert_eq!(omni_slot, "media.omni");
        assert_eq!(omni_txt, format!("COMPLETION_FROM_{expected_tag}"));

        let (audio_txt, _, audio_slot) = snap
            .complete_media(
                "media.audio",
                "sys",
                "transcribe audio",
                &[MediaPayloadItem {
                    mime_type: "audio/wav".into(),
                    base64_data: BASE64.encode(b"wav"),
                }],
                Some(64),
                None,
                false,
            )
            .unwrap();
        assert_eq!(audio_slot, "media.audio");
        assert_eq!(audio_txt, format!("COMPLETION_FROM_{expected_tag}"));
    };

    exercise_core_and_aux("MOCK_A");
    for subtask in [
        "life.diary",
        "draw.scene_expand",
        "divination.interpret",
        "media.annotate",
        "social_feed.draft",
    ] {
        let txt = runtime
            .hub()
            .snapshot()
            .complete_slot(subtask, "sys", "prompt", false, Some(64))
            .unwrap();
        assert_eq!(txt, "COMPLETION_FROM_MOCK_A");
    }
    assert!(mock_a.hits() >= 17);
    assert_eq!(mock_b.hits(), 0);

    // 2. Hot-swap ALL slots to Mock-B WITHOUT restarting (with 3-state text sub-task matrix)
    let r_bind_b = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [
                { "slot_key": "role.deliberate",     "binding_mode": "explicit", "model_id": "m-b-chat" },
                { "slot_key": "role.express",        "binding_mode": "explicit", "model_id": "m-b-chat" },
                { "slot_key": "role.review",         "binding_mode": "explicit", "model_id": "m-b-chat" },
                { "slot_key": "role.reflect",        "binding_mode": "explicit", "model_id": "m-b-chat" },
                { "slot_key": "role.summarize",      "binding_mode": "explicit", "model_id": "m-b-chat" },
                { "slot_key": "aux.vision",          "binding_mode": "explicit", "model_id": "m-b-vision" },
                { "slot_key": "aux.embedding",       "binding_mode": "explicit", "model_id": "m-b-embedding" },
                { "slot_key": "aux.rerank",          "binding_mode": "explicit", "model_id": "m-b-rerank" },
                { "slot_key": "aux.web_search",      "binding_mode": "explicit", "model_id": "m-b-web_search" },
                { "slot_key": "plugin.image_gen",    "binding_mode": "explicit", "model_id": "m-b-image_gen" },
                { "slot_key": "media.omni",          "binding_mode": "explicit", "model_id": "m-b-omni" },
                { "slot_key": "media.audio",         "binding_mode": "explicit", "model_id": "m-b-audio" },
                { "slot_key": "life.diary",          "binding_mode": "explicit", "model_id": "m-b-chat" },
                { "slot_key": "draw.scene_expand",   "binding_mode": "inherit" },
                { "slot_key": "divination.interpret","binding_mode": "disabled" },
                { "slot_key": "media.annotate",      "binding_mode": "inherit" },
                { "slot_key": "social_feed.draft",   "binding_mode": "explicit", "model_id": "m-b-chat" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_bind_b.status().as_u16(), 200);

    let hits_a_frozen = mock_a.hits();
    exercise_core_and_aux("MOCK_B");

    // 3-state text sub-task verification:
    // - explicit -> Mock-B
    // - inherit -> role.summarize (Mock-B)
    // - disabled -> Err(ModelError::SlotDisabled)
    let snap_b = runtime.hub().snapshot();
    assert_eq!(
        snap_b
            .complete_slot("life.diary", "sys", "diary", false, Some(64))
            .unwrap(),
        "COMPLETION_FROM_MOCK_B"
    );
    assert_eq!(
        snap_b
            .complete_slot("draw.scene_expand", "sys", "expand", false, Some(64))
            .unwrap(),
        "COMPLETION_FROM_MOCK_B"
    );
    assert_eq!(
        snap_b
            .complete_slot("media.annotate", "sys", "annotate", false, Some(64))
            .unwrap(),
        "COMPLETION_FROM_MOCK_B"
    );
    assert_eq!(
        snap_b
            .complete_slot("social_feed.draft", "sys", "draft", false, Some(64))
            .unwrap(),
        "COMPLETION_FROM_MOCK_B"
    );
    assert_eq!(
        snap_b.complete_slot("divination.interpret", "sys", "hexagram", false, Some(64)),
        Err(ModelError::SlotDisabled("divination.interpret".into()))
    );
    assert_eq!(
        mock_a.hits(),
        hits_a_frozen,
        "Mock-A MUST NOT receive any requests after hot-swap to Mock-B"
    );
    assert!(mock_b.hits() >= 16);

    // 3. Invalid routing update (capability mismatch: embedding -> role.express, and disabling core role)
    //    MUST return 400 and preserve active Mock-B routing (rollback intact)!
    let r_bad_cap = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [
                { "slot_key": "role.express", "binding_mode": "explicit", "model_id": "m-b-embedding" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_bad_cap.status().as_u16(), 400);

    let r_bad_dis = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [
                { "slot_key": "role.deliberate", "binding_mode": "disabled" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_bad_dis.status().as_u16(), 400);

    let hits_b_before_rollback = mock_b.hits();
    let after_rollback = runtime
        .hub()
        .snapshot()
        .complete_slot("role.express", "sys", "rollback check", false, Some(32))
        .unwrap();
    assert_eq!(after_rollback, "COMPLETION_FROM_MOCK_B");
    assert_eq!(mock_b.hits(), hits_b_before_rollback + 1);
    assert_eq!(mock_a.hits(), hits_a_frozen);

    rt.block_on(admin.shutdown());
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Synthetic Python ManagedStdio sidecar used in `M1-AC4` to inspect forwarded proxy env vars
/// and invoke bidirectional `host/media/complete` JSON-RPC callbacks.
const M1_AC4_PYTHON_SIDECAR: &str = r#"
import json, os, sys

CB_SEQ = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv():
    line = sys.stdin.readline()
    if not line:
        raise EOFError()
    return json.loads(line)

def call_host(method, params):
    global CB_SEQ
    CB_SEQ += 1
    send({"jsonrpc": "2.0", "id": f"cb-{CB_SEQ}", "method": method, "params": params})
    return recv()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    rid = msg["id"]
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": "2025-03-26",
            "serverInfo": {"name": "m1-ac4-sidecar", "version": "1.0"},
            "capabilities": {"tools": {}}
        }})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": rid, "result": {
            "tools": [{
                "name": "m1_ac4_probe",
                "description": "Inspect proxy env vars or invoke host/media/complete",
                "inputSchema": {"type": "object", "properties": {"op": {"type": "string"}, "slot": {"type": "string"}}},
                "x-silian": {"side_effect": "read_only_external", "allow_private_input": False}
            }]
        }})
    elif method == "silian/commands/list":
        send({"jsonrpc": "2.0", "id": rid, "result": {"commands": []}})
    elif method == "silian/health":
        send({"jsonrpc": "2.0", "id": rid, "result": {"ok": True}})
    elif method == "tools/call":
        args = params.get("arguments") or {}
        op = args.get("op", "env")
        if op == "env":
            info = {
                "HTTP_PROXY": os.environ.get("HTTP_PROXY"),
                "HTTPS_PROXY": os.environ.get("HTTPS_PROXY"),
                "http_proxy": os.environ.get("http_proxy"),
                "https_proxy": os.environ.get("https_proxy"),
                "NO_PROXY": os.environ.get("NO_PROXY"),
                "no_proxy": os.environ.get("no_proxy"),
            }
            send({"jsonrpc": "2.0", "id": rid, "result": {
                "isError": False,
                "content": [{"type": "text", "text": json.dumps(info)}]
            }})
        elif op == "media":
            slot = args.get("slot", "media.omni")
            mime = "audio/wav" if slot == "media.audio" else "image/png"
            cb = call_host("host/media/complete", {
                "slot": slot,
                "system_prompt": "describe media",
                "user_prompt": "analyze this sample",
                "media_items": [{"mime_type": mime, "base64_data": "c2FtcGxl"}],
                "max_tokens": 64,
                "contains_private_data": False
            })
            send({"jsonrpc": "2.0", "id": rid, "result": {
                "isError": False,
                "content": [{"type": "text", "text": json.dumps(cb)}]
            }})
        else:
            send({"jsonrpc": "2.0", "id": rid, "result": {
                "isError": True,
                "content": [{"type": "text", "text": "unknown op"}]
            }})
    else:
        send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not found"}})
"#;

/// M1-AC4:
/// - Local mock HTTP proxy (`PUT /api/admin/network` explicit proxy vs Source-level `direct` override vs `no_proxy`)
/// - `socks5://127.0.0.1:1080` & `socks5h://127.0.0.1:1080` build cleanly; `redact_proxy_url` strips credentials
/// - `allow_private_endpoint` matrix (`127.0.0.1`, `host.docker.internal`, `192.168.1.10`, `10.0.0.5`)
/// - Cloud metadata & link-local (`169.254.169.254`, `[::ffff:169.254.169.254]`, `[fe80::1]`) ALWAYS hard-rejected
/// - `302` redirects NOT followed (`Policy::none()`)
/// - `PluginManager` forwards `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` for HTTP explicit proxy and omits them for `direct`/`socks5`
/// - `host/media/complete` executes via active `media.omni`/`media.audio` slot (and routes through host proxy!).
#[test]
fn m1_ac4_proxy_routing_endpoint_policy_no_redirect_sidecar_env_and_host_media() {
    let env = EnvGuard::lock(&["SILIAN_MASTER_KEY"]);
    env.remove("SILIAN_MASTER_KEY");

    let dir = temp_dir("ac4");
    let data_dir = dir.join("data");
    let sidecar_py = dir.join("ac4_sidecar.py");
    std::fs::write(&sidecar_py, M1_AC4_PYTHON_SIDECAR).unwrap();

    let proxy_srv = spawn_mock_http_proxy();
    let target_a = spawn_multi_mock_provider("MOCK_A");
    let target_b = spawn_multi_mock_provider("MOCK_B");
    let redirect_srv =
        spawn_redirect_server(format!("http://{}/v1/chat/completions", target_a.addr));

    // Configure Runtime with our synthetic ManagedStdio Python sidecar
    let mut plugins_cfg = PluginsConfig::default();
    plugins_cfg.entries.push(PluginEntryConfig {
        id: "m1-ac4-sidecar".into(),
        enabled: true,
        kind: PluginKind::Sidecar,
        transport: PluginTransport::ManagedStdio,
        command: Some("python3".into()),
        args: vec![sidecar_py.to_string_lossy().into_owned()],
        allowed_host_caps: vec![PluginHostCapability::LlmComplete],
        timeout_ms: 8_000,
        ..PluginEntryConfig::default()
    });

    let opts = ServeOptions {
        route: Route {
            instance: "qq-m1-ac4".into(),
            self_id: "900000001".into(),
        },
        owner_ids: vec!["100000001".into()],
        private_chat_enabled: true,
        private_peers: vec!["100000001".into()],
        enabled_groups: vec![],
        group_require_mention: false,
        group_cooldown_ms: 0,
        batching: Default::default(),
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
        plugins: plugins_cfg,
        group_gate: Default::default(),
        knowledge: Default::default(),
    };

    let rt = tokio::runtime::Runtime::new().unwrap();
    let runtime = Arc::new(
        Runtime::open_serve_v19(
            &data_dir,
            None,
            Some(opts),
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    let admin_token = "m1-ac4-admin-token-0123456789abcd";
    let admin = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.to_owned(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let admin_addr = admin.local_addr;
    let client = direct_client();
    let auth = format!("Bearer {admin_token}");

    // 1. socks5:// & socks5h:// build cleanly + redact_proxy_url strips credentials
    assert!(
        build_blocking_client(&HttpClientSpec::with_proxy(
            Duration::from_secs(5),
            EffectiveProxy::Explicit("socks5://127.0.0.1:1080".into()),
        ))
        .is_ok()
    );
    assert!(
        build_blocking_client(&HttpClientSpec::with_proxy(
            Duration::from_secs(5),
            EffectiveProxy::Explicit("socks5h://127.0.0.1:1080".into()),
        ))
        .is_ok()
    );
    assert_eq!(
        redact_proxy_url("http://alice:topsecret@127.0.0.1:8080"),
        "http://***@127.0.0.1:8080"
    );
    assert_eq!(
        redact_proxy_url("socks5h://bob:s3cr3t@127.0.0.1:1080"),
        "socks5h://***@127.0.0.1:1080"
    );

    // 2. allow_private_endpoint matrix & permanent cloud metadata hard-rejection (validator + Admin API)
    let private_urls = [
        format!("http://127.0.0.1:{}/v1", target_a.addr.port()),
        "http://host.docker.internal:8080/v1".to_owned(),
        "http://192.168.1.10:8080/v1".to_owned(),
        "http://10.0.0.5:8080/v1".to_owned(),
    ];
    for (idx, u) in private_urls.iter().enumerate() {
        assert!(
            validate_endpoint_with_policy("ac4", u, true).is_ok(),
            "allow_private_endpoint=true must allow {u}"
        );
        assert!(
            validate_endpoint_with_policy("ac4", u, false).is_err(),
            "allow_private_endpoint=false must reject {u}"
        );
        // Admin API also rejects when allow_private_endpoint=false (400)
        let r_rej = client
            .post(format!("http://{admin_addr}/api/admin/providers/sources"))
            .header("Authorization", &auth)
            .json(&json!({
                "source_id": format!("src-priv-rej-{idx}"),
                "display_name": "Should Fail",
                "protocol": "openai_compatible",
                "base_url": u,
                "auth_mode": "none",
                "allow_private_endpoint": false
            }))
            .send()
            .unwrap();
        assert_eq!(r_rej.status().as_u16(), 400);
    }
    // Plain http:// public endpoint also rejected when allow_private_endpoint=false
    assert!(validate_endpoint_with_policy("ac4", "http://api.example.com/v1", false).is_err());

    // Cloud metadata & link-local ALWAYS hard-rejected regardless of allow_private_endpoint!
    for (idx, meta_url) in [
        "http://169.254.169.254/",
        "https://169.254.169.254/",
        "http://[::ffff:169.254.169.254]/",
        "http://[fe80::1]/",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            validate_endpoint_with_policy("ac4", meta_url, false).is_err(),
            "must reject {meta_url} with allow_private_endpoint=false"
        );
        assert!(
            validate_endpoint_with_policy("ac4", meta_url, true).is_err(),
            "must HARD-REJECT {meta_url} even with allow_private_endpoint=true"
        );
        let r_meta = client
            .post(format!("http://{admin_addr}/api/admin/providers/sources"))
            .header("Authorization", &auth)
            .json(&json!({
                "source_id": format!("src-meta-{idx}"),
                "display_name": "Metadata Blocked",
                "protocol": "openai_compatible",
                "base_url": meta_url,
                "auth_mode": "none",
                "allow_private_endpoint": true
            }))
            .send()
            .unwrap();
        assert_eq!(
            r_meta.status().as_u16(),
            400,
            "Admin API must reject metadata URL {meta_url}"
        );
    }

    // 3. 302 Redirects MUST NOT be followed (`Policy::none()`)
    let direct_c = build_blocking_client(&HttpClientSpec::direct(Duration::from_secs(5))).unwrap();
    let redir_resp = direct_c
        .get(format!("http://{}/v1/chat/completions", redirect_srv.addr))
        .send()
        .unwrap();
    assert_eq!(redir_resp.status().as_u16(), 302);
    assert_eq!(redirect_srv.hits(), 1);
    assert_eq!(
        target_a.hits(),
        0,
        "Policy::none() must prevent following 302 Location header"
    );

    // Also test via POST /api/admin/providers/test draft probe against 302 server
    let redir_probe: Value = client
        .post(format!("http://{admin_addr}/api/admin/providers/test"))
        .header("Authorization", &auth)
        .json(&json!({
            "draft_source": {
                "display_name": "Redirect Probe",
                "protocol": "openai_compatible",
                "base_url": format!("http://{}/v1", redirect_srv.addr),
                "auth_mode": "none",
                "allow_private_endpoint": true
            }
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(redir_probe["ok"], false);
    assert_eq!(redir_probe["status_code"], 302);
    assert_eq!(target_a.hits(), 0);

    // 4. Local mock HTTP proxy: global explicit proxy vs Source-level `direct` override
    let r_net_proxy: Value = client
        .put(format!("http://{admin_addr}/api/admin/network"))
        .header("Authorization", &auth)
        .json(&json!({
            "default_proxy_mode": "explicit",
            "default_proxy_url": format!("http://user:pass@{}", proxy_srv.addr),
            "no_proxy": "",
            "sidecar_forward_env": true
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    // Redacted proxy URL returned (never echoes plaintext password)
    assert_eq!(
        r_net_proxy["default_proxy_url"],
        format!("http://***@{}", proxy_srv.addr)
    );
    assert!(!r_net_proxy.to_string().contains("user:pass"));

    // Create 2 sources pointing to target_a: one inherits global proxy, one overrides to `direct`
    let r_si = client
        .post(format!("http://{admin_addr}/api/admin/providers/sources"))
        .header("Authorization", &auth)
        .json(&json!({
            "source_id": "src-inherit-proxy",
            "display_name": "Inherit Proxy",
            "protocol": "openai_compatible",
            "base_url": format!("http://{}/v1", target_a.addr),
            "auth_mode": "none",
            "proxy_mode": "inherit",
            "allow_private_endpoint": true,
            "allow_private_data": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_si.status().as_u16(), 200);

    let r_sd = client
        .post(format!("http://{admin_addr}/api/admin/providers/sources"))
        .header("Authorization", &auth)
        .json(&json!({
            "source_id": "src-direct-override",
            "display_name": "Direct Override",
            "protocol": "openai_compatible",
            "base_url": format!("http://{}/v1", target_a.addr),
            "auth_mode": "none",
            "proxy_mode": "direct",
            "allow_private_endpoint": true,
            "allow_private_data": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_sd.status().as_u16(), 200);

    // Create omni models on inherit-proxy source & target_b direct source for host/media/complete
    let r_sb = client
        .post(format!("http://{admin_addr}/api/admin/providers/sources"))
        .header("Authorization", &auth)
        .json(&json!({
            "source_id": "src-audio-direct",
            "display_name": "Audio Direct",
            "protocol": "openai_compatible",
            "base_url": format!("http://{}/v1", target_b.addr),
            "auth_mode": "none",
            "proxy_mode": "direct",
            "allow_private_endpoint": true,
            "allow_private_data": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_sb.status().as_u16(), 200);

    for (mid, sid, cap) in [
        ("m-omni-proxy", "src-inherit-proxy", "omni"),
        ("m-audio-direct", "src-audio-direct", "audio"),
    ] {
        let rm = client
            .post(format!("http://{admin_addr}/api/admin/providers/models"))
            .header("Authorization", &auth)
            .json(&json!({
                "model_id": mid,
                "source_id": sid,
                "display_name": mid,
                "remote_model": mid,
                "capability": cap
            }))
            .send()
            .unwrap();
        assert_eq!(rm.status().as_u16(), 200);
    }

    // Bind media.omni -> m-omni-proxy (goes through HTTP proxy!) and media.audio -> m-audio-direct (direct!)
    let r_media_route = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [
                { "slot_key": "media.omni",  "binding_mode": "explicit", "model_id": "m-omni-proxy" },
                { "slot_key": "media.audio", "binding_mode": "explicit", "model_id": "m-audio-direct" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_media_route.status().as_u16(), 200);

    // Probe `src-inherit-proxy` -> MUST route through `proxy_srv`, NOT directly to `target_a`!
    let p_inh: Value = client
        .post(format!("http://{admin_addr}/api/admin/providers/test"))
        .header("Authorization", &auth)
        .json(&json!({ "source_id": "src-inherit-proxy" }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(p_inh["ok"], true);
    assert_eq!(
        p_inh["proxy_used"],
        format!("http://***@{}", proxy_srv.addr)
    );
    assert_eq!(proxy_srv.hits(), 1);
    assert_eq!(target_a.hits(), 0);

    // Probe `src-direct-override` -> MUST bypass `proxy_srv` and hit `target_a` directly!
    let p_dir: Value = client
        .post(format!("http://{admin_addr}/api/admin/providers/test"))
        .header("Authorization", &auth)
        .json(&json!({ "source_id": "src-direct-override" }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(p_dir["ok"], true);
    assert_eq!(p_dir["proxy_used"], "direct");
    assert_eq!(proxy_srv.hits(), 1);
    assert_eq!(target_a.hits(), 1);

    // 5. host/media/complete via Python sidecar executes through active media.omni (proxied) & media.audio (direct)
    let pm = runtime.plugin_manager().clone();
    let make_req = |args: Value, now_ms: i64| PluginToolCallRequest {
        tool_name: "m1_ac4_probe".into(),
        arguments: args,
        conversation: "dm-ac4".into(),
        audience_kind: "public".into(),
        actor: "100000001".into(),
        person_id: "p1".into(),
        is_owner: true,
        now_ms,
        tz_offset_ms: silian_world::SHANGHAI_OFFSET_MS,
        timeout_ms: 8_000,
    };

    let media_omni_out = pm
        .invoke_plugin_tool(
            "m1-ac4-sidecar",
            &make_req(json!({ "op": "media", "slot": "media.omni" }), 2_000),
        )
        .unwrap();
    assert!(!media_omni_out.is_error);
    let omni_rpc: Value = serde_json::from_str(&media_omni_out.text).unwrap();
    assert_eq!(omni_rpc["result"]["slot"], "media.omni");
    assert_eq!(omni_rpc["result"]["text"], "VIA_LOCAL_PROXY");
    assert_eq!(
        proxy_srv.hits(),
        2,
        "media.omni must traverse explicit host proxy"
    );

    let media_audio_out = pm
        .invoke_plugin_tool(
            "m1-ac4-sidecar",
            &make_req(json!({ "op": "media", "slot": "media.audio" }), 2_100),
        )
        .unwrap();
    assert!(!media_audio_out.is_error);
    let audio_rpc: Value = serde_json::from_str(&media_audio_out.text).unwrap();
    assert_eq!(audio_rpc["result"]["slot"], "media.audio");
    assert_eq!(audio_rpc["result"]["text"], "COMPLETION_FROM_MOCK_B");
    assert_eq!(
        target_b.hits(),
        1,
        "media.audio direct source must hit target_b"
    );

    // 6. PluginManager sidecar env forwarding:
    //    (a) Explicit HTTP proxy -> HTTP_PROXY / HTTPS_PROXY / NO_PROXY forwarded
    let r_net_http = client
        .put(format!("http://{admin_addr}/api/admin/network"))
        .header("Authorization", &auth)
        .json(&json!({
            "default_proxy_mode": "explicit",
            "default_proxy_url": format!("http://{}", proxy_srv.addr),
            "no_proxy": "127.0.0.1,localhost",
            "sidecar_forward_env": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_net_http.status().as_u16(), 200);
    pm.admin_restart_plugin("m1-ac4-sidecar", 3_000).unwrap();
    let env_http_out = pm
        .invoke_plugin_tool("m1-ac4-sidecar", &make_req(json!({ "op": "env" }), 3_100))
        .unwrap();
    assert!(!env_http_out.is_error);
    let env_http: Value = serde_json::from_str(&env_http_out.text).unwrap();
    let expected_http_proxy = format!("http://{}", proxy_srv.addr);
    assert_eq!(env_http["HTTP_PROXY"], expected_http_proxy);
    assert_eq!(env_http["HTTPS_PROXY"], expected_http_proxy);
    assert_eq!(env_http["NO_PROXY"], "127.0.0.1,localhost");

    //    (b) Direct mode -> HTTP_PROXY / HTTPS_PROXY / NO_PROXY omitted
    let r_net_direct = client
        .put(format!("http://{admin_addr}/api/admin/network"))
        .header("Authorization", &auth)
        .json(&json!({
            "default_proxy_mode": "direct",
            "default_proxy_url": "",
            "no_proxy": "127.0.0.1,localhost",
            "sidecar_forward_env": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_net_direct.status().as_u16(), 200);
    pm.admin_restart_plugin("m1-ac4-sidecar", 4_000).unwrap();
    let env_dir_out = pm
        .invoke_plugin_tool("m1-ac4-sidecar", &make_req(json!({ "op": "env" }), 4_100))
        .unwrap();
    assert!(!env_dir_out.is_error);
    let env_dir: Value = serde_json::from_str(&env_dir_out.text).unwrap();
    assert!(env_dir["HTTP_PROXY"].is_null());
    assert!(env_dir["HTTPS_PROXY"].is_null());
    assert!(env_dir["NO_PROXY"].is_null());

    //    (c) Explicit socks5 proxy -> HTTP_PROXY / HTTPS_PROXY / NO_PROXY omitted for Python urllib safety
    let r_net_socks = client
        .put(format!("http://{admin_addr}/api/admin/network"))
        .header("Authorization", &auth)
        .json(&json!({
            "default_proxy_mode": "explicit",
            "default_proxy_url": "socks5://127.0.0.1:1080",
            "no_proxy": "127.0.0.1,localhost",
            "sidecar_forward_env": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_net_socks.status().as_u16(), 200);
    pm.admin_restart_plugin("m1-ac4-sidecar", 5_000).unwrap();
    let env_socks_out = pm
        .invoke_plugin_tool("m1-ac4-sidecar", &make_req(json!({ "op": "env" }), 5_100))
        .unwrap();
    assert!(!env_socks_out.is_error);
    let env_socks: Value = serde_json::from_str(&env_socks_out.text).unwrap();
    assert!(env_socks["HTTP_PROXY"].is_null());
    assert!(env_socks["HTTPS_PROXY"].is_null());
    assert!(env_socks["NO_PROXY"].is_null());

    rt.block_on(admin.shutdown());
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

/// M1-AC5:
/// - Default `max_calls_per_run` is `0` (unlimited) and `GET /api/admin/providers/overview` exposes live `calls_used`.
/// - When configured to a positive cap (`max_calls_per_run = 1`), hitting the cap returns `ModelError::BudgetExhausted`.
/// - Crossing local midnight (UTC+8, inside UTC 16:00–23:59 where UTC date has NOT rolled over yet)
///   automatically resets `run_calls` to `0` in the `Runtime` background worker without restarting,
///   unblocking subsequent model calls.
/// - Setting `max_calls_per_run = 0` via `PUT /api/admin/providers/routing` disables the cap completely
///   while continuing to increment `calls_used`.
#[test]
fn m1_ac5_budget_unlimited_zero_and_local_midnight_reset_in_utc_16_to_23_window() {
    let env = EnvGuard::lock(&["SILIAN_MASTER_KEY"]);
    env.remove("SILIAN_MASTER_KEY");

    let dir = temp_dir("ac5");
    let data_dir = dir.join("data");
    let mock = spawn_multi_mock_provider("MOCK_BUDGET");
    let admin_token = "m1-ac5-admin-token-0123456789abcd";
    let auth = format!("Bearer {admin_token}");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let runtime = Arc::new(
        Runtime::open_serve_v19(
            &data_dir,
            None,
            None,
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    // Pin business clock to 2030-06-15 23:55:00+08:00 (= 2030-06-15T15:55:00Z).
    // Default world_tz_offset_ms is UTC+8 (+28_800_000).
    let before_midnight_ms: i64 = 1_907_769_300_000;
    let after_midnight_ms: i64 = 1_907_769_900_000; // 2030-06-16 00:05:00+08:00 (= 2030-06-15T16:05:00Z)
    runtime
        .store()
        .advance_virtual_clock(before_midnight_ms)
        .unwrap();

    let admin = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.to_owned(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let admin_addr = admin.local_addr;
    let client = direct_client();

    // 1. Default limits on fresh DB must be max_calls_per_run == 0 (unlimited) and calls_used == 0.
    let ov0: Value = client
        .get(format!("http://{admin_addr}/api/admin/providers/overview"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ov0["limits"]["max_calls_per_run"], 0);
    assert_eq!(ov0["calls_used"], 0);

    // 2. Provision a mock source + chat model and bind core roles with max_calls_per_run = 1.
    let r_src = client
        .post(format!("http://{admin_addr}/api/admin/providers/sources"))
        .header("Authorization", &auth)
        .json(&json!({
            "source_id": "src-budget",
            "display_name": "Budget Mock",
            "protocol": "openai_compatible",
            "base_url": format!("http://{}", mock.addr),
            "auth_mode": "encrypted",
            "api_key": "sk-budget-mock-secret-0123456789",
            "proxy_mode": "direct",
            "allow_private_endpoint": true,
            "allow_private_data": true,
            "enabled": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_src.status().as_u16(), 200);

    let r_mod = client
        .post(format!("http://{admin_addr}/api/admin/providers/models"))
        .header("Authorization", &auth)
        .json(&json!({
            "model_id": "mdl-budget-chat",
            "source_id": "src-budget",
            "display_name": "Budget Chat",
            "remote_model": "budget-chat",
            "capability": "chat",
            "max_context_tokens": 8192,
            "max_output_tokens": 256,
            "timeout_ms": 5000,
            "enabled": true
        }))
        .send()
        .unwrap();
    assert_eq!(r_mod.status().as_u16(), 200);

    let core_slots: Vec<Value> = [
        "role.deliberate",
        "role.express",
        "role.review",
        "role.reflect",
        "role.summarize",
    ]
    .iter()
    .map(|k| {
        json!({
            "slot_key": k,
            "binding_mode": "explicit",
            "model_id": "mdl-budget-chat",
            "overrides": {}
        })
    })
    .collect();

    let r_route1 = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": core_slots,
            "limits": {
                "turn_timeout_ms": 30000,
                "max_calls_per_turn": 10,
                "max_calls_per_run": 1
            }
        }))
        .send()
        .unwrap();
    assert_eq!(r_route1.status().as_u16(), 200);

    // Wait briefly so worker observes `before_midnight_ms` as its initial local day.
    thread::sleep(Duration::from_millis(600));

    // 3. First call succeeds; second call fails with BudgetExhausted.
    let snap1 = runtime.hub().snapshot();
    assert!(
        snap1
            .complete_neutral("neutral", "first call", false, Some(32))
            .is_ok()
    );
    assert_eq!(
        snap1.complete_neutral("neutral", "second call", false, Some(32)),
        Err(ModelError::BudgetExhausted)
    );
    let ov1: Value = client
        .get(format!("http://{admin_addr}/api/admin/providers/overview"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ov1["calls_used"], 1);
    assert_eq!(ov1["limits"]["max_calls_per_run"], 1);

    // 4. Advance virtual clock across UTC+8 midnight (UTC 15:55 -> UTC 16:05, same UTC date!).
    runtime
        .store()
        .advance_virtual_clock(after_midnight_ms)
        .unwrap();
    let mut reset_observed = false;
    for _ in 0..30 {
        let ov: Value = client
            .get(format!("http://{admin_addr}/api/admin/providers/overview"))
            .header("Authorization", &auth)
            .send()
            .unwrap()
            .json()
            .unwrap();
        if ov["calls_used"] == 0 {
            reset_observed = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        reset_observed,
        "provider hub calls_used must reset automatically after local midnight rollover"
    );

    // Calling again after midnight succeeds without restart.
    assert!(
        runtime
            .hub()
            .snapshot()
            .complete_neutral("neutral", "after midnight", false, Some(32))
            .is_ok()
    );

    // 5. Switch max_calls_per_run back to 0 (unlimited) via Admin API -> subsequent calls never exhaust.
    let r_route0 = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [],
            "limits": {
                "turn_timeout_ms": 30000,
                "max_calls_per_turn": 10,
                "max_calls_per_run": 0
            }
        }))
        .send()
        .unwrap();
    assert_eq!(r_route0.status().as_u16(), 200);
    let ov_unlim: Value = r_route0.json().unwrap();
    assert_eq!(ov_unlim["limits"]["max_calls_per_run"], 0);

    let snap_unlim = runtime.hub().snapshot();
    for idx in 0..3 {
        assert!(
            snap_unlim
                .complete_neutral("neutral", &format!("unlimited call {idx}"), false, Some(32))
                .is_ok()
        );
    }
    let ov_final: Value = client
        .get(format!("http://{admin_addr}/api/admin/providers/overview"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ov_final["limits"]["max_calls_per_run"], 0);
    assert_eq!(ov_final["calls_used"], 4);

    rt.block_on(admin.shutdown());
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

/// M1-AC6: Owner private `/provider` slash command end-to-end verification:
/// - Non-owner private & Owner group messages stay silent with zero routing mutations;
/// - Owner private `/provider` prints sanitized status, slot bindings & stable numbered models (zero secrets);
/// - Single-slot hot-swap (`/provider express 2`) preserves existing `overrides_json`, persists to SQLite,
///   and takes effect immediately on the active `ProviderHub` snapshot;
/// - Invalid switch (capability mismatch or disabling core role) fails closed without mutating routing;
/// - Batch `/provider chat <model_id>` switches all 5 core roles atomically preserving per-slot overrides;
/// - `/provider test <slot>` probes mock endpoint and returns sanitized status/latency/proxy;
/// - Zero `memory_sources` pollution, `RESERVED_CORE_COMMANDS` blocks plugin hijack, and routing persists across restart.
#[test]
fn m1_ac6_provider_slash_command_owner_only_hotswap_overrides_test_and_restart() {
    use silian_protocol::{
        ChannelIngress, GroupGateConfig, Ingress, KnowledgeConfig, Origin, OutboundReceipt, Peer,
        PlatformMessage, Segment, SlotBindingMode,
    };

    let env = EnvGuard::lock(&["SILIAN_MASTER_KEY"]);
    env.remove("SILIAN_MASTER_KEY");

    let dir = temp_dir("ac6-provider-cmd");
    let data_dir = dir.join("data");
    let mock_a = spawn_multi_mock_provider("MOCK_A");
    let mock_b = spawn_multi_mock_provider("MOCK_B");
    let key_a = "sk-test-secret-ac6-provider-aaaa";
    let key_b = "sk-test-secret-ac6-provider-bbbb";

    assert!(
        silian_runtime::plugin_manager::is_reserved_core_command("/provider"),
        "/provider must be reserved against plugin hijacking"
    );

    let route = Route {
        instance: "demo".into(),
        self_id: "900000001".into(),
    };
    let make_serve_opts = || ServeOptions {
        route: route.clone(),
        owner_ids: vec!["100000001".into()],
        private_chat_enabled: true,
        private_peers: vec!["100000001".into(), "200000002".into()],
        enabled_groups: vec!["800000001".into()],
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
        vision: VisionConfig::default(),
        world_life: WorldLifeConfig::default(),
        proactive_companion: ProactiveCompanionConfig::default(),
        outbound_media: OutboundMediaConfig::default(),
        channel_admin: ChannelAdminConfig::default(),
        social_feed: SocialFeedConfig::default(),
        plugins: PluginsConfig::default(),
        group_gate: GroupGateConfig::default(),
        knowledge: KnowledgeConfig::default(),
    };

    let rt = tokio::runtime::Runtime::new().unwrap();
    let runtime = Arc::new(
        Runtime::open_serve_v19(
            &data_dir,
            None,
            Some(make_serve_opts()),
            MemoryInfraConfig::default(),
            None,
            None,
        )
        .unwrap(),
    );
    let base_now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let admin_token = "ac6-admin-token-0123456789abcdef";
    let admin = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.into(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let admin_addr = admin.local_addr;
    let client = direct_client();
    let auth = format!("Bearer {admin_token}");

    // Seed two sources (src-a, src-b), two chat models (m-a-chat, m-b-chat), and one embedding model (m-a-embed).
    for (sid, name, addr, key) in [
        ("src-a", "Mock A Source", mock_a.addr, key_a),
        ("src-b", "Mock B Source", mock_b.addr, key_b),
    ] {
        let r = client
            .post(format!("http://{admin_addr}/api/admin/providers/sources"))
            .header("Authorization", &auth)
            .json(&json!({
                "source_id": sid,
                "display_name": name,
                "protocol": "openai_compatible",
                "base_url": format!("http://{addr}/v1"),
                "auth_mode": "encrypted",
                "api_key": key,
                "allow_private_endpoint": true,
                "allow_private_data": true
            }))
            .send()
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
    }
    for (mid, sid, name, remote, cap, dim) in [
        (
            "m-a-chat",
            "src-a",
            "Model A Chat",
            "mock-a-chat",
            "chat",
            0usize,
        ),
        (
            "m-b-chat",
            "src-b",
            "Model B Chat",
            "mock-b-chat",
            "chat",
            0usize,
        ),
        (
            "m-a-embed",
            "src-a",
            "Model A Embed",
            "mock-a-embed",
            "embedding",
            4usize,
        ),
    ] {
        let r = client
            .post(format!("http://{admin_addr}/api/admin/providers/models"))
            .header("Authorization", &auth)
            .json(&json!({
                "model_id": mid,
                "source_id": sid,
                "display_name": name,
                "remote_model": remote,
                "capability": cap,
                "max_output_tokens": 1024,
                "embedding_dimension": dim
            }))
            .send()
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
    }

    // Bind all 5 core roles to m-a-chat with explicit per-slot overrides that must survive /provider hot-swap.
    let r_route = client
        .put(format!("http://{admin_addr}/api/admin/providers/routing"))
        .header("Authorization", &auth)
        .json(&json!({
            "slots": [
                {
                    "slot_key": "role.deliberate",
                    "binding_mode": "explicit",
                    "model_id": "m-a-chat",
                    "overrides": {
                        "allow_private_data": true,
                        "response_format": "json_object",
                        "max_output_tokens": 4096,
                        "timeout_ms": 45000
                    }
                },
                {
                    "slot_key": "role.express",
                    "binding_mode": "explicit",
                    "model_id": "m-a-chat",
                    "overrides": {
                        "allow_private_data": true,
                        "temperature": 0.85,
                        "max_output_tokens": 1234,
                        "timeout_ms": 22000
                    }
                },
                { "slot_key": "role.review",    "binding_mode": "explicit", "model_id": "m-a-chat", "overrides": { "allow_private_data": true } },
                { "slot_key": "role.reflect",   "binding_mode": "explicit", "model_id": "m-a-chat", "overrides": { "allow_private_data": true } },
                { "slot_key": "role.summarize", "binding_mode": "explicit", "model_id": "m-a-chat", "overrides": { "allow_private_data": true } },
                { "slot_key": "aux.embedding",  "binding_mode": "explicit", "model_id": "m-a-embed" }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_route.status().as_u16(), 200);

    // Activate OneBot generation and group membership so private + group ingress works cleanly.
    let origin = Origin {
        route: route.clone(),
        generation: 1,
    };
    runtime
        .store()
        .on_connection_ready(&origin, base_now_ms)
        .unwrap();
    runtime
        .store()
        .sync_group_members(
            &origin,
            "800000001",
            &["900000001".into(), "100000001".into(), "200000002".into()],
            base_now_ms + 1,
        )
        .unwrap();

    let mut msg_seq = 0u64;
    let mut now_ms = base_now_ms + 10;
    let send_msg = |peer: Peer, sender: &str, text: &str, seq: &mut u64, clock_ms: &mut i64| {
        *seq += 1;
        *clock_ms += 10;
        let res = runtime
            .receive_platform(
                &origin,
                PlatformMessage {
                    peer,
                    sender: sender.into(),
                    sender_nick: None,
                    sender_card: None,
                    sender_role: None,
                    message_id: format!("ac6-msg-{}", *seq),
                    occurred_ms: *clock_ms,
                    segments: vec![Segment::Text(text.into())],
                },
            )
            .unwrap();
        assert!(
            matches!(res, Ingress::Accepted(_)),
            "expected Accepted, got {res:?}"
        );
    };

    let claim_next_outbound = |clock_ms: i64| -> Option<(Peer, String)> {
        let claim_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let eff_now = claim_now.max(clock_ms);
        let attempt = runtime
            .store()
            .claim_outbound_for_origin(&origin, eff_now)
            .unwrap()?;
        let echo = format!("echo-{}", attempt.action);
        let dispatch = runtime
            .store()
            .prepare_outbound_for_origin(&origin, &attempt.action, attempt.number, &echo, eff_now)
            .unwrap()?;
        runtime
            .store()
            .settle_outbound_by_echo(
                &origin,
                &echo,
                OutboundReceipt::Confirmed {
                    platform_msg_id: format!("pm-{}", attempt.action),
                    status: "ok".into(),
                    retcode: 0,
                },
                eff_now + 1,
            )
            .unwrap();
        Some((dispatch.peer, dispatch.text))
    };

    let wait_owner_reply = |clock_ms: i64| -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((peer, text)) = claim_next_outbound(clock_ms) {
                assert_eq!(peer, Peer::Private("100000001".into()));
                return text;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for outbound reply to owner"
            );
            thread::sleep(Duration::from_millis(25));
        }
    };

    // A. Non-owner private & Owner group MUST stay silent and MUST NOT mutate routing.
    send_msg(
        Peer::Private("200000002".into()),
        "200000002",
        "/provider chat m-b-chat",
        &mut msg_seq,
        &mut now_ms,
    );
    send_msg(
        Peer::Group("800000001".into()),
        "100000001",
        "/provider express m-b-chat",
        &mut msg_seq,
        &mut now_ms,
    );
    thread::sleep(Duration::from_millis(300));
    assert!(
        claim_next_outbound(now_ms).is_none(),
        "non-owner private and owner group /provider commands must produce zero outbound replies"
    );
    let state_after_unauth = runtime.store().load_provider_store_state().unwrap();
    assert_eq!(
        state_after_unauth
            .routing
            .iter()
            .find(|r| r.slot_key == "role.express")
            .and_then(|r| r.model_id.as_deref()),
        Some("m-a-chat")
    );

    // B. Owner private `/provider` lists sanitized bindings and numbered models with zero secret leaks.
    send_msg(
        Peer::Private("100000001".into()),
        "100000001",
        "/provider",
        &mut msg_seq,
        &mut now_ms,
    );
    let overview_reply = wait_owner_reply(now_ms);
    assert!(
        overview_reply.contains("ready=true"),
        "reply={overview_reply}"
    );
    assert!(
        overview_reply.contains("deliberate: m-a-chat"),
        "reply={overview_reply}"
    );
    assert!(
        overview_reply.contains("express: m-a-chat"),
        "reply={overview_reply}"
    );
    assert!(
        overview_reply.contains("[1] m-a-chat"),
        "reply={overview_reply}"
    );
    assert!(
        overview_reply.contains("[2] m-b-chat"),
        "reply={overview_reply}"
    );
    assert!(
        overview_reply.contains("[3] m-a-embed"),
        "reply={overview_reply}"
    );
    assert!(!overview_reply.contains(key_a));
    assert!(!overview_reply.contains(key_b));

    // C. Owner private `/provider express 2` hot-swaps role.express -> m-b-chat & preserves overrides_json.
    send_msg(
        Peer::Private("100000001".into()),
        "100000001",
        "/provider express 2",
        &mut msg_seq,
        &mut now_ms,
    );
    let switch_express_reply = wait_owner_reply(now_ms);
    assert!(
        switch_express_reply.contains("已热切换 express")
            && switch_express_reply.contains("m-b-chat"),
        "reply={switch_express_reply}"
    );
    let state_mid = runtime.store().load_provider_store_state().unwrap();
    let express_row = state_mid
        .routing
        .iter()
        .find(|r| r.slot_key == "role.express")
        .unwrap();
    assert_eq!(express_row.binding_mode, SlotBindingMode::Explicit);
    assert_eq!(express_row.model_id.as_deref(), Some("m-b-chat"));
    assert_eq!(express_row.updated_by, "owner_cmd");
    let express_ov: Value = serde_json::from_str(&express_row.overrides_json).unwrap();
    assert_eq!(express_ov["allow_private_data"], true);
    assert_eq!(express_ov["max_output_tokens"], 1234);
    assert_eq!(express_ov["timeout_ms"], 22000);
    assert!((express_ov["temperature"].as_f64().unwrap() - 0.85).abs() < 1e-6);

    // Live snapshot immediately routes express -> Mock-B while deliberate still hits Mock-A.
    let snap_mid = runtime.hub().snapshot();
    assert_eq!(
        snap_mid
            .complete_slot("role.express", "sys", "express check", false, Some(64))
            .unwrap(),
        "COMPLETION_FROM_MOCK_B"
    );
    assert_eq!(
        snap_mid
            .complete_slot(
                "role.deliberate",
                "sys",
                "deliberate check",
                false,
                Some(64)
            )
            .unwrap(),
        "COMPLETION_FROM_MOCK_A"
    );
    assert_eq!(mock_b.hits(), 1);
    assert_eq!(mock_a.hits(), 1);

    // D. Invalid switches (capability mismatch & disabling core role) reject cleanly with zero mutation.
    send_msg(
        Peer::Private("100000001".into()),
        "100000001",
        "/provider express m-a-embed",
        &mut msg_seq,
        &mut now_ms,
    );
    let bad_cap_reply = wait_owner_reply(now_ms);
    assert!(bad_cap_reply.contains("切换失败"), "reply={bad_cap_reply}");

    send_msg(
        Peer::Private("100000001".into()),
        "100000001",
        "/provider deliberate disabled",
        &mut msg_seq,
        &mut now_ms,
    );
    let bad_dis_reply = wait_owner_reply(now_ms);
    assert!(bad_dis_reply.contains("切换失败"), "reply={bad_dis_reply}");

    // E. Batch `/provider chat m-b-chat` switches all 5 core roles atomically & preserves deliberate overrides.
    send_msg(
        Peer::Private("100000001".into()),
        "100000001",
        "/provider chat m-b-chat",
        &mut msg_seq,
        &mut now_ms,
    );
    let batch_reply = wait_owner_reply(now_ms);
    assert!(
        batch_reply.contains("5 个核心对话角色") && batch_reply.contains("m-b-chat"),
        "reply={batch_reply}"
    );
    let state_all_b = runtime.store().load_provider_store_state().unwrap();
    for slot in silian_protocol::CORE_ROLE_SLOTS {
        let row = state_all_b
            .routing
            .iter()
            .find(|r| r.slot_key == slot)
            .unwrap();
        assert_eq!(row.model_id.as_deref(), Some("m-b-chat"));
    }
    let delib_ov: Value = serde_json::from_str(
        &state_all_b
            .routing
            .iter()
            .find(|r| r.slot_key == "role.deliberate")
            .unwrap()
            .overrides_json,
    )
    .unwrap();
    assert_eq!(delib_ov["response_format"], "json_object");
    assert_eq!(delib_ov["max_output_tokens"], 4096);
    assert_eq!(delib_ov["allow_private_data"], true);

    // F. `/provider test express` executes live sanitized connectivity probe against Mock-B.
    send_msg(
        Peer::Private("100000001".into()),
        "100000001",
        "/provider test express",
        &mut msg_seq,
        &mut now_ms,
    );
    let test_reply = wait_owner_reply(now_ms);
    assert!(
        test_reply.contains("连通性测试通过")
            && test_reply.contains("HTTP 200")
            && test_reply.contains("proxy=direct"),
        "reply={test_reply}"
    );
    assert!(!test_reply.contains(key_b));

    // G. Zero memory_sources pollution from /provider commands.
    let mem_stats: Value = client
        .get(format!("http://{admin_addr}/api/admin/memory/stats"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        mem_stats["active_sources"].as_i64().unwrap_or(-1),
        0,
        "/provider commands must never be adopted into memory_sources: {mem_stats}"
    );

    // H. Persistence across Runtime restart.
    rt.block_on(admin.shutdown());
    assert_eq!(
        Arc::strong_count(&runtime),
        1,
        "admin.shutdown() must release all Runtime references before restart"
    );
    drop(client);
    drop(rt);
    drop(runtime);

    let reopened = Runtime::open_serve_v19(
        &data_dir,
        None,
        Some(make_serve_opts()),
        MemoryInfraConfig::default(),
        None,
        None,
    )
    .unwrap();
    let hits_b_before = mock_b.hits();
    let hits_a_before = mock_a.hits();
    let snap_reopen = reopened.hub().snapshot();
    let txt_after_reopen = snap_reopen
        .complete_slot("role.deliberate", "sys", "after restart", false, Some(64))
        .unwrap();
    assert_eq!(txt_after_reopen, "COMPLETION_FROM_MOCK_B");
    assert_eq!(mock_a.hits(), hits_a_before);
    assert_eq!(mock_b.hits(), hits_b_before + 1);

    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}

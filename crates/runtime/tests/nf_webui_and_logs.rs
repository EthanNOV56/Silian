#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! End-to-end offline tests for Admin WebUI security boundary (NF-07),
//! all six Admin management sections (NF-08), and structured rotating logs + redaction (NF-09).
use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_channel_onebot::ServeConfig;
use silian_protocol::{AdminLogQuery, ChannelConnectionStatus, ChannelControl, ChannelKind, Route};
use silian_runtime::{
    Runtime, ServeOptions,
    logging::{RotatingJsonlWriter, SilianSubscriber, read_filtered_logs},
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct MockControl {
    refreshed: Mutex<Vec<String>>,
}

impl ChannelControl for MockControl {
    fn trigger_group_member_refresh(&self, group_id: &str) -> bool {
        self.refreshed.lock().unwrap().push(group_id.to_owned());
        true
    }
    fn connection_snapshot(&self) -> ChannelConnectionStatus {
        ChannelConnectionStatus {
            kind: ChannelKind::OneBotV11,
            instance: "example".into(),
            self_id: "900000001".into(),
            connected: true,
            peer_online: true,
            generation: 1,
            listen: "127.0.0.1:6199".into(),
        }
    }
}

async fn spawn_mock_embed_and_llm_server() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("/v1/embeddings") {
                    // Parse input array length if present, default to 1 vector of dim 4.
                    let count = req
                        .split("\r\n\r\n")
                        .nth(1)
                        .and_then(|b| serde_json::from_str::<Value>(b).ok())
                        .and_then(|v| v.get("input").and_then(Value::as_array).map(Vec::len))
                        .unwrap_or(1);
                    let data: Vec<Value> = (0..count)
                        .map(|_| json!({"embedding": [1.0, 0.0, 0.0, 0.0]}))
                        .collect();
                    json!({"data": data}).to_string()
                } else {
                    let content = if req.contains("recall_task") {
                        r#"{"evidence_ids":[]}"#
                    } else if req.contains("relation_task") {
                        r#"{"kind":"skip"}"#
                    } else if req.contains("deliberate_task") {
                        r#"{"kind":"decide","intent":{"kind":"answer"},"fact_ids":[]}"#
                    } else if req.contains("express_task")
                        || req.contains("role-templates-p7-v1:express")
                    {
                        r#"{"text":"收到，动态群重连后正常回复"}"#
                    } else if req.contains("summarize_task") {
                        r#"{"text":"摘要","evidence_ids":[]}"#
                    } else {
                        r#"{"allow":true}"#
                    };
                    json!({
                        "id": "mock-req",
                        "choices": [{"message": {"content": content}}]
                    })
                    .to_string()
                };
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

fn write_mock_providers(path: &std::path::Path, mock_addr: SocketAddr) {
    let mut toml = String::from(
        r#"format = 2

[limits]
turn_timeout_ms = 30000
max_calls_per_turn = 10
max_calls_per_run = 100
"#,
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        toml.push_str(&format!(
            r#"
[providers.{role}]
endpoint = "http://{mock_addr}/v1/chat/completions"
model = "gpt-4o-mini"
api_key = "sk-test-mock-secret-{role}-0123456789"
timeout_ms = 5000
max_output_tokens = 256
allow_private = true
max_context_tokens = 0
"#
        ));
    }
    toml.push_str(&format!(
        r#"
[embedding]
endpoint = "http://{mock_addr}/v1/embeddings"
model = "mock-bge-m3"
api_key = "sk-test-embed-secret-0123456789"
dimension = 4
allow_private = true
"#
    ));
    std::fs::write(path, toml).unwrap();
}

#[test]
fn nf_07_admin_security_boundary_auth_cookie_and_csrf() {
    // 1. Config rejects 0.0.0.0 bind and short/missing token!
    let dir = temp_dir("nf07-cfg");
    // SAFETY: test-dedicated env vars.
    unsafe {
        std::env::set_var("SILIAN_TEST_NF07_OB", "ob-secret");
        std::env::set_var("SILIAN_TEST_NF07_SHORT", "short");
        std::env::set_var("SILIAN_TEST_NF07_OK", "valid-admin-token-0123456789abcdef");
    }
    let bad_bind = dir.join("bad_bind.toml");
    std::fs::write(
        &bad_bind,
        r#"
[onebot]
instance = "test"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_NF07_OB"

[admin]
enabled = true
listen = "0.0.0.0:8174"
token_env = "SILIAN_TEST_NF07_OK"
"#,
    )
    .unwrap();
    assert!(ServeConfig::load_and_validate(&bad_bind).is_err());

    let bad_tok = dir.join("bad_tok.toml");
    std::fs::write(
        &bad_tok,
        r#"
[onebot]
instance = "test"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_TEST_NF07_OB"

[admin]
enabled = true
listen = "127.0.0.1:8174"
token_env = "SILIAN_TEST_NF07_SHORT"
"#,
    )
    .unwrap();
    assert!(ServeConfig::load_and_validate(&bad_tok).is_err());

    // 2. Start live loopback admin server and verify 401, login cookie attrs, and CSRF 403!
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mock_addr = rt.block_on(spawn_mock_embed_and_llm_server());
    let providers = dir.join("providers.toml");
    write_mock_providers(&providers, mock_addr);
    let runtime = Arc::new(
        Runtime::open_serve_full(
            &dir.join("db"),
            &providers,
            ServeOptions {
                route: Route {
                    instance: "example".into(),
                    self_id: "900000001".into(),
                },
                owner_ids: vec!["100000001".into()],
                private_chat_enabled: true,
                private_peers: vec!["100000001".into()],
                enabled_groups: vec!["1130403803".into()],
                group_require_mention: false,
                group_cooldown_ms: 0,
                batching: Default::default(),
                persona_origin_path: None,
                persona_worldbook_path: None,
                auto_embed: false,
                auto_embed_interval_ms: 3000,
                auto_summarize_rounds: 0,
                hybrid_prefilter_k: 24,
                log_dir: None,
                segmented_reply: Default::default(),
                global_social: Default::default(),
                tools: Default::default(),
                vision: Default::default(),
                world_life: Default::default(),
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

    let token = "valid-admin-token-0123456789abcdef".to_owned();
    let handle = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: token.clone(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let base = format!("http://{}", handle.local_addr);
    let client = Client::builder().no_proxy().build().unwrap();

    // Unauthenticated read-only /healthz -> 200 OK with zero sensitive data!
    let hz = client.get(format!("{base}/healthz")).send().unwrap();
    assert_eq!(hz.status().as_u16(), 200);
    let hz_body: Value = hz.json().unwrap();
    assert_eq!(hz_body["ok"], true);
    assert!(hz_body.get("connected").is_some());

    // Unauthenticated API calls -> 401!
    for ep in [
        "/api/admin/overview",
        "/api/admin/access",
        "/api/admin/persona",
        "/api/admin/memory/stats",
        "/api/admin/social/states",
        "/api/admin/world/overview",
    ] {
        let r = client.get(format!("{base}{ep}")).send().unwrap();
        assert_eq!(r.status().as_u16(), 401, "expected 401 on {ep}");
    }

    // Wrong token login -> 401!
    let bad_login = client
        .post(format!("{base}/api/admin/auth/login"))
        .json(&json!({"token": "wrong-token-12345678"}))
        .send()
        .unwrap();
    assert_eq!(bad_login.status().as_u16(), 401);

    // Valid token login -> 200 with HttpOnly; SameSite=Strict cookie!
    let ok_login = client
        .post(format!("{base}/api/admin/auth/login"))
        .json(&json!({"token": token}))
        .send()
        .unwrap();
    assert_eq!(ok_login.status().as_u16(), 200);
    let set_cookie = ok_login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=2592000"), "{set_cookie}");
    let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();

    // Cross-origin cookie mutation -> 403 CSRF rejected!
    let csrf = client
        .patch(format!("{base}/api/admin/access/policy"))
        .header("Cookie", &cookie_pair)
        .header("Origin", "http://evil.example")
        .json(&json!({"private_chat_enabled": false}))
        .send()
        .unwrap();
    assert_eq!(csrf.status().as_u16(), 403);

    // Same-origin cookie mutation -> 200!
    let ok_mut = client
        .patch(format!("{base}/api/admin/access/policy"))
        .header("Cookie", &cookie_pair)
        .header("Origin", &base)
        .json(&json!({"private_chat_enabled": false}))
        .send()
        .unwrap();
    assert_eq!(ok_mut.status().as_u16(), 200);

    // R-04 regression: embedded Vue 3 SPA assets must contain zero inline HTML handlers
    // and be served cleanly via GET /, GET /favicon.svg, and GET /assets/*.
    let root_resp = client.get(format!("{base}/")).send().unwrap();
    assert_eq!(root_resp.status().as_u16(), 200);
    let root_html = root_resp.text().unwrap();
    assert!(root_html.contains("<div id=\"app\"></div>"));
    for rel in silian_admin::EMBEDDED_ASSET_PATHS {
        if rel == &"index.html" {
            continue;
        }
        let asset_path = format!("/{rel}");
        let asset_resp = client.get(format!("{base}{asset_path}")).send().unwrap();
        assert_eq!(
            asset_resp.status().as_u16(),
            200,
            "expected 200 for {asset_path}"
        );
        let lower = asset_resp.text().unwrap().to_ascii_lowercase();
        for pat in ["onclick=", "onchange=", "onsubmit="] {
            assert!(
                !lower.contains(pat),
                "inline handler '{pat}' found in WebUI asset {asset_path}"
            );
        }
    }

    // R-05 regression: cross-origin cookie logout -> 403 CSRF rejected; same-origin logout -> 200 & invalidates session!
    let csrf_logout = client
        .post(format!("{base}/api/admin/auth/logout"))
        .header("Cookie", &cookie_pair)
        .header("Origin", "http://evil.example")
        .send()
        .unwrap();
    assert_eq!(csrf_logout.status().as_u16(), 403);
    let still_authed = client
        .get(format!("{base}/api/admin/overview"))
        .header("Cookie", &cookie_pair)
        .send()
        .unwrap();
    assert_eq!(still_authed.status().as_u16(), 200);

    let ok_logout = client
        .post(format!("{base}/api/admin/auth/logout"))
        .header("Cookie", &cookie_pair)
        .header("Origin", &base)
        .send()
        .unwrap();
    assert_eq!(ok_logout.status().as_u16(), 200);
    let after_logout = client
        .get(format!("{base}/api/admin/overview"))
        .header("Cookie", &cookie_pair)
        .send()
        .unwrap();
    assert_eq!(after_logout.status().as_u16(), 401);

    rt.block_on(handle.shutdown());
    drop(runtime);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn nf_08_admin_six_sections_full_crud_loop() {
    let dir = temp_dir("nf08-crud");
    let log_dir = dir.join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::write(
        log_dir.join("silian.log"),
        "{\"ts\":1,\"level\":\"INFO\",\"target\":\"silian_kernel\",\"message\":\"turn ok\",\"turn_id\":\"t-88\"}\n",
    )
    .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let mock_addr = rt.block_on(spawn_mock_embed_and_llm_server());
    let providers = dir.join("providers.toml");
    write_mock_providers(&providers, mock_addr);

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let runtime = Arc::new(
        Runtime::open_serve_full(
            &dir.join("db"),
            &providers,
            ServeOptions {
                route: Route {
                    instance: "example".into(),
                    self_id: "900000001".into(),
                },
                owner_ids: vec!["100000001".into()],
                private_chat_enabled: true,
                private_peers: vec!["100000001".into()],
                enabled_groups: vec!["1130403803".into()],
                group_require_mention: false,
                group_cooldown_ms: 0,
                batching: Default::default(),
                persona_origin_path: Some(root.join("personas/example/persona_origin.toml")),
                persona_worldbook_path: Some(root.join("personas/example/worldbook.toml")),
                auto_embed: false,
                auto_embed_interval_ms: 3000,
                auto_summarize_rounds: 0,
                hybrid_prefilter_k: 24,
                log_dir: Some(log_dir),
                segmented_reply: Default::default(),
                global_social: Default::default(),
                tools: Default::default(),
                vision: Default::default(),
                world_life: Default::default(),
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
    let ctrl = Arc::new(MockControl {
        refreshed: Mutex::new(Vec::new()),
    });
    runtime.attach_channel_control(ctrl.clone());

    let token = "nf08-full-crud-admin-token-0123456789".to_owned();
    let handle = rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: token.clone(),
            },
            runtime.clone(),
        ))
        .unwrap();
    let base = format!("http://{}", handle.local_addr);
    let auth = format!("Bearer {token}");
    let client = Client::builder().no_proxy().build().unwrap();

    // Embedded SPA HTML has zero external CDN links!
    let html = client
        .get(format!("{base}/"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(!html.contains("https://cdn") && !html.contains("http://cdn"));
    assert!(html.contains("<div id=\"app\"></div>"));
    let js_path = silian_admin::EMBEDDED_ASSET_PATHS
        .iter()
        .find(|p| p.starts_with("assets/") && p.ends_with(".js"))
        .unwrap();
    let js = client
        .get(format!("{base}/{js_path}"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(js.contains("总览与日志") && js.contains("世界与生活"));

    // 1. Overview & Logs
    let ov: Value = client
        .get(format!("{base}/api/admin/overview"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ov["persona"]["persona_id"], "example");
    let logs: Value = client
        .get(format!("{base}/api/admin/logs?q=t-88"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(logs["logs"].as_array().unwrap().len(), 1);

    // 2. Access & Safety
    let r = client
        .post(format!("{base}/api/admin/access/private"))
        .header("Authorization", &auth)
        .json(&json!({"user_id": "20010", "feature": "chat", "enabled": true, "note": "friend"}))
        .send()
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let r = client
        .post(format!("{base}/api/admin/access/groups"))
        .header("Authorization", &auth)
        .json(&json!({"group_id": "30010", "enabled": true, "require_mention": true, "natural_join": false, "cooldown_ms": 5000}))
        .send()
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert!(ctrl.refreshed.lock().unwrap().iter().any(|g| g == "30010"));
    let r = client
        .post(format!("{base}/api/admin/safety/actors/block"))
        .header("Authorization", &auth)
        .json(&json!({"actor_id": "20099", "blocked": true, "note": "troll"}))
        .send()
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let r = client
        .post(format!("{base}/api/admin/safety/actors/20099/clear"))
        .header("Authorization", &auth)
        .send()
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);

    // 3. Persona & Worldbook
    let prev: Value = client
        .post(format!("{base}/api/admin/persona/preview"))
        .header("Authorization", &auth)
        .json(&json!({"audience_kind": "group", "presence": "sleeping", "tension": 0}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(prev["mood"], "focused_interrupted");
    let wb_res = client
        .post(format!("{base}/api/admin/worldbook"))
        .header("Authorization", &auth)
        .json(&json!({
            "id": "custom:test:1",
            "kind": "concept",
            "enabled": true,
            "source": "admin",
            "evidence_refs": ["origin:admin_test"],
            "content": "测试世界书条目内容。"
        }))
        .send()
        .unwrap();
    assert_eq!(wb_res.status().as_u16(), 200);
    let wb_patch = client
        .patch(format!("{base}/api/admin/worldbook/custom:test:1"))
        .header("Authorization", &auth)
        .json(&json!({"enabled": false}))
        .send()
        .unwrap();
    assert_eq!(wb_patch.status().as_u16(), 200);

    // 4. Memory
    let mstats: Value = client
        .get(format!("{base}/api/admin/memory/stats"))
        .header("Authorization", &auth)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(mstats.get("active_sources").is_some());
    let reidx = client
        .post(format!("{base}/api/admin/memory/reindex"))
        .header("Authorization", &auth)
        .send()
        .unwrap();
    assert_eq!(reidx.status().as_u16(), 200);

    // 5. Social
    let b_res = client
        .put(format!("{base}/api/admin/social/bindings"))
        .header("Authorization", &auth)
        .json(
            &json!({"actor": "onebot:example:900000001:user:100000001", "person": "person:owner"}),
        )
        .send()
        .unwrap();
    assert_eq!(b_res.status().as_u16(), 200);
    let bl_res = client
        .put(format!("{base}/api/admin/social/baselines"))
        .header("Authorization", &auth)
        .json(&json!({"person_id": "person:owner", "audience": "private", "group_scope": "", "familiarity": 5000, "trust": 6000, "warmth": 5500, "tension": 0}))
        .send()
        .unwrap();
    assert_eq!(bl_res.status().as_u16(), 200);

    // 6. World & Life
    let act_res = client
        .post(format!("{base}/api/admin/world/activities"))
        .header("Authorization", &auth)
        .json(&json!({"id": "act:reading", "goal_id": "goal:reading", "title": "阅读 Rust RFC"}))
        .send()
        .unwrap();
    assert_eq!(act_res.status().as_u16(), 200);
    let pause_res = client
        .post(format!(
            "{base}/api/admin/world/activities/act:reading/pause"
        ))
        .header("Authorization", &auth)
        .send()
        .unwrap();
    assert_eq!(pause_res.status().as_u16(), 200);
    let pro_res = client
        .put(format!("{base}/api/admin/world/proactive"))
        .header("Authorization", &auth)
        .json(&json!({"mode": "shadow", "target_conversation": null, "target_actor": null, "quiet_start_hour": 23, "quiet_end_hour": 7, "min_interval_ms": 3600000, "daily_budget": 2}))
        .send()
        .unwrap();
    assert_eq!(pro_res.status().as_u16(), 200);

    rt.block_on(handle.shutdown());
    drop(runtime);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn nf_09_structured_rotating_logs_and_redaction() {
    let dir = temp_dir("nf09-logs");
    let log_path = dir.join("silian.log");
    let writer = Arc::new(RotatingJsonlWriter::new(log_path.clone(), 4096, 3).unwrap());
    let sub = SilianSubscriber::new("info", None, Some(writer));

    tracing::subscriber::with_default(sub, || {
        for i in 0..80 {
            let prompt_tokens = Some(1200u64 + i as u64);
            let completion_tokens = Some(64u64);
            tracing::warn!(
                turn_id = format!("turn-{i}"),
                role = "express",
                prompt_tokens = ?prompt_tokens,
                completion_tokens = ?completion_tokens,
                total_tokens = 1264u64 + i as u64,
                max_output_tokens = 1024u32,
                api_key = "sk-live-secret-key-999999999999",
                token = "super-secret-admin-token-888888",
                access_token = "super-secret-access-token-666666",
                detail = "Bearer my-leaked-bearer-secret-777777",
                "mock provider 500 failure #{i}"
            );
        }
    });

    // Verify rotation occurred and max_files = 3 cap is honored!
    assert!(log_path.exists());
    assert!(dir.join("silian.log.1").exists());
    assert!(!dir.join("silian.log.4").exists());

    // Verify 0600 permissions on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Verify zero secret leakage across active + rotated files!
    for name in ["silian.log", "silian.log.1", "silian.log.2", "silian.log.3"] {
        let p = dir.join(name);
        if p.exists() {
            let text = std::fs::read_to_string(&p).unwrap();
            assert!(
                !text.contains("sk-live-secret-key-999999999999"),
                "leaked in {name}"
            );
            assert!(
                !text.contains("super-secret-admin-token-888888"),
                "leaked in {name}"
            );
            assert!(
                !text.contains("super-secret-access-token-666666"),
                "leaked in {name}"
            );
            assert!(
                !text.contains("my-leaked-bearer-secret-777777"),
                "leaked in {name}"
            );
            assert!(
                text.contains("[REDACTED]"),
                "missing redaction marker in {name}"
            );
        }
    }

    // Verify structured log filter query by level & turn_id!
    let filtered = read_filtered_logs(
        Some(&dir),
        &AdminLogQuery {
            level: Some("WARN".into()),
            module: None,
            q: Some("turn-79".into()),
            limit: Some(10),
        },
    );
    let arr = filtered["logs"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["role"], "express");
    // Token usage telemetry MUST stay visible while secret token fields remain redacted.
    assert_eq!(arr[0]["prompt_tokens"], "Some(1279)");
    assert_eq!(arr[0]["completion_tokens"], "Some(64)");
    assert_eq!(arr[0]["total_tokens"], 1343);
    assert_eq!(arr[0]["max_output_tokens"], 1024);
    assert_eq!(arr[0]["token"], "[REDACTED]");
    assert_eq!(arr[0]["access_token"], "[REDACTED]");
    assert_eq!(arr[0]["api_key"], "[REDACTED]");
    assert_eq!(arr[0]["detail"], "[REDACTED]");

    let _ = std::fs::remove_dir_all(dir);
}

async fn ws_connect(addr: SocketAddr, token: &str, self_id: &str) -> tokio::net::TcpStream {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /ws HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Authorization: Bearer {token}\r\n\
         X-Self-ID: {self_id}\r\n\
         X-Client-Role: Universal\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut hdr = Vec::new();
    let mut b = [0u8; 1];
    while !hdr.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut b).await.unwrap();
        hdr.push(b[0]);
    }
    let text = String::from_utf8_lossy(&hdr);
    assert!(text.starts_with("HTTP/1.1 101"), "{text}");
    stream
}

async fn ws_send_text(stream: &mut tokio::net::TcpStream, payload: &str) {
    let bytes = payload.as_bytes();
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut frame = Vec::with_capacity(14 + bytes.len());
    frame.push(0x81); // FIN + Text
    if bytes.len() < 126 {
        frame.push(0x80 | (bytes.len() as u8));
    } else if bytes.len() <= 65535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in bytes.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream.write_all(&frame).await.unwrap();
}

async fn ws_read_text(stream: &mut tokio::net::TcpStream) -> Option<String> {
    loop {
        let mut h = [0u8; 2];
        if stream.read_exact(&mut h).await.is_err() {
            return None;
        }
        let opcode = h[0] & 0x0f;
        let masked = (h[1] & 0x80) != 0;
        let mut len = (h[1] & 0x7f) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.ok()?;
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.ok()?;
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await.ok()?;
        }
        let mut buf = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut buf).await.ok()?;
        }
        if masked {
            for (i, b) in buf.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        match opcode {
            1 => return String::from_utf8(buf).ok(),
            8 => return None,
            9 => {
                // Ping -> reply Pong
                let mut pong = vec![0x8a, 0x80 | (buf.len() as u8), 0, 0, 0, 0];
                pong.extend_from_slice(&buf);
                let _ = stream.write_all(&pong).await;
            }
            _ => {}
        }
    }
}

#[test]
fn r01_dynamic_group_refreshes_members_on_reconnect_and_restart() {
    use silian_channel_onebot::config::{
        MemoryRuntimeConfig, ValidatedLoggingConfig, ValidatedOneBotConfig,
    };
    use silian_protocol::{AdminPort, GroupAllowUpsert};
    use std::collections::BTreeSet;
    use std::time::Duration;

    let dir = temp_dir("r01-dyn-grp");
    let db_dir = dir.join("db");
    let providers = dir.join("providers.toml");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mock_addr = rt.block_on(spawn_mock_embed_and_llm_server());
    write_mock_providers(&providers, mock_addr);

    let make_opts = || ServeOptions {
        route: Route {
            instance: "example".into(),
            self_id: "900000001".into(),
        },
        owner_ids: vec!["100000001".into()],
        private_chat_enabled: true,
        private_peers: vec!["100000001".into()],
        enabled_groups: vec!["1130403803".into()],
        group_require_mention: false,
        group_cooldown_ms: 0,
        batching: Default::default(),
        persona_origin_path: None,
        persona_worldbook_path: None,
        auto_embed: false,
        auto_embed_interval_ms: 3000,
        auto_summarize_rounds: 0,
        hybrid_prefilter_k: 24,
        log_dir: None,
        segmented_reply: Default::default(),
        global_social: Default::default(),
        tools: Default::default(),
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
    let make_ob_cfg = || ValidatedOneBotConfig {
        route: Route {
            instance: "example".into(),
            self_id: "900000001".into(),
        },
        listen: "127.0.0.1:0".parse().unwrap(),
        path: "/ws".into(),
        token: "test-ob-token".into(),
        client_role: "Universal".into(),
        owner_ids: vec!["100000001".into()],
        private_chat_enabled: true,
        private_peers: vec!["100000001".into()],
        enabled_groups: vec!["1130403803".into()],
        provider: None,
        action_timeout_ms: 5_000,
        max_pending_frames: 64,
        max_frame_bytes: 262_144,
        group_require_mention: false,
        group_cooldown_ms: 0,
        batching: Default::default(),
        persona: None,
        memory: MemoryRuntimeConfig::default(),
        admin: None,
        logging: ValidatedLoggingConfig {
            dir: None,
            level: "info".into(),
            max_file_bytes: 1_048_576,
            max_files: 3,
            wire_debug: false,
        },
        segmented_reply: Default::default(),
        global_social: Default::default(),
        tools: Default::default(),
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

    // Helper: connect WS, answer get_login_info + get_group_member_list for expected_count groups.
    let handshake_and_collect_refreshes =
        |addr: SocketAddr, expected_groups: usize| -> (tokio::net::TcpStream, BTreeSet<String>) {
            rt.block_on(async {
                let mut ws = ws_connect(addr, "test-ob-token", "900000001").await;
                let mut refreshed = BTreeSet::new();
                while refreshed.len() < expected_groups {
                    let msg = tokio::time::timeout(Duration::from_secs(5), ws_read_text(&mut ws))
                        .await
                        .expect("timed out waiting for OneBot handshake/member refresh")
                        .expect("ws closed early");
                    let v: Value = serde_json::from_str(&msg).unwrap();
                    let action = v["action"].as_str().unwrap_or("");
                    let echo = v["echo"].as_str().unwrap_or("");
                    match action {
                        "get_login_info" => {
                            let resp = json!({
                                "status": "ok",
                                "retcode": 0,
                                "data": {"user_id": 900000001u64, "nickname": "Bot"},
                                "echo": echo
                            });
                            ws_send_text(&mut ws, &resp.to_string()).await;
                        }
                        "get_group_member_list" => {
                            let gid = v["params"]["group_id"]
                                .as_i64()
                                .map(|n| n.to_string())
                                .or_else(|| v["params"]["group_id"].as_str().map(str::to_owned))
                                .unwrap();
                            refreshed.insert(gid);
                            let resp = json!({
                                "status": "ok",
                                "retcode": 0,
                                "data": [
                                    {"user_id": 100000001u64},
                                    {"user_id": 20002u64},
                                    {"user_id": 900000001u64}
                                ],
                                "echo": echo
                            });
                            ws_send_text(&mut ws, &resp.to_string()).await;
                        }
                        _ => {}
                    }
                }
                (ws, refreshed)
            })
        };

    // Phase 1: dynamically allow group "30003" while static config only has "1130403803",
    // then verify WS reconnect refreshes BOTH "1130403803" and "30003"!
    let runtime1 = Arc::new(Runtime::open_serve_full(&db_dir, &providers, make_opts()).unwrap());
    let ob1 = rt
        .block_on(silian_channel_onebot::start(
            make_ob_cfg(),
            runtime1.clone(),
        ))
        .unwrap();
    runtime1.attach_channel_control(ob1.control.clone());
    runtime1
        .upsert_group_allow(&GroupAllowUpsert {
            group_id: "30003".into(),
            enabled: true,
            require_mention: false,
            natural_join: true,
            cooldown_ms: 0,
            note: "dynamic".into(),
        })
        .unwrap();

    let (ws1, refreshed1) = handshake_and_collect_refreshes(ob1.local_addr, 2);
    assert!(refreshed1.contains("1130403803"), "{refreshed1:?}");
    assert!(refreshed1.contains("30003"), "{refreshed1:?}");
    drop(ws1);

    // Reconnect on same server (gen 2) -> must refresh BOTH groups again!
    let (ws2, refreshed2) = handshake_and_collect_refreshes(ob1.local_addr, 2);
    assert!(refreshed2.contains("1130403803"), "{refreshed2:?}");
    assert!(refreshed2.contains("30003"), "{refreshed2:?}");
    drop(ws2);

    rt.block_on(ob1.shutdown());
    // Wait briefly for any detached OneBot close task to drop its Arc<Runtime> so writer.lock is released.
    for _ in 0..50 {
        if Arc::strong_count(&runtime1) == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(runtime1);

    // Phase 2: full restart with original static config (ONLY "1130403803") on same DB.
    // Must auto-refresh dynamic group "30003" on connect and successfully reply to a message in "30003"!
    let runtime2 = Arc::new(Runtime::open_serve_full(&db_dir, &providers, make_opts()).unwrap());
    let ob2 = rt
        .block_on(silian_channel_onebot::start(
            make_ob_cfg(),
            runtime2.clone(),
        ))
        .unwrap();
    runtime2.attach_channel_control(ob2.control.clone());

    let (mut ws3, refreshed3) = handshake_and_collect_refreshes(ob2.local_addr, 2);
    assert!(refreshed3.contains("1130403803"), "{refreshed3:?}");
    assert!(refreshed3.contains("30003"), "{refreshed3:?}");

    // Send a group message in dynamically allowed group "30003" and verify real send_group_msg!
    rt.block_on(async {
        let now_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let inbound = json!({
            "time": now_sec,
            "self_id": 900000001u64,
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 90001,
            "group_id": 30003u64,
            "user_id": 20002u64,
            "message": [
                {"type": "at", "data": {"qq": "900000001"}},
                {"type": "text", "data": {"text": " 重启后动态群能回吗"}}
            ],
            "raw_message": "[CQ:at,qq=900000001] 重启后动态群能回吗"
        });
        ws_send_text(&mut ws3, &inbound.to_string()).await;

        let mut got_reply = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            let Ok(Some(msg)) =
                tokio::time::timeout(Duration::from_secs(5), ws_read_text(&mut ws3)).await
            else {
                break;
            };
            let v: Value = serde_json::from_str(&msg).unwrap();
            if v["action"].as_str() == Some("send_group_msg") {
                let gid = v["params"]["group_id"]
                    .as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v["params"]["group_id"].as_str().map(str::to_owned));
                assert_eq!(gid.as_deref(), Some("30003"));
                let echo = v["echo"].as_str().unwrap_or("");
                let ack = json!({
                    "status": "ok",
                    "retcode": 0,
                    "data": {"message_id": 90002},
                    "echo": echo
                });
                ws_send_text(&mut ws3, &ack.to_string()).await;
                got_reply = true;
                break;
            }
        }
        assert!(
            got_reply,
            "expected bot to reply in dynamically allowed group 30003 after restart"
        );
    });

    drop(ws3);
    rt.block_on(ob2.shutdown());
    drop(runtime2);
    let _ = std::fs::remove_dir_all(dir);
}

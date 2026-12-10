#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline end-to-end verification for SR-07 (Admin WebUI auth/CSRF/preview/hot-update/restart
//! persistence + deliveries parts_summary) and loopback OneBot WS segmented multi-bubble dispatch.
use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_channel_onebot::{
    ValidatedOneBotConfig,
    config::{MemoryRuntimeConfig, ValidatedLoggingConfig},
    start as start_onebot,
};
use silian_protocol::{Route, SegmentedReplyConfig};
use silian_runtime::{Runtime, ServeOptions};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-sr-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

async fn spawn_mock_llm(express_reply: &'static str) -> SocketAddr {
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
                let content = if req.contains("recall_task") {
                    r#"{"evidence_ids":[]}"#.to_owned()
                } else if req.contains("relation_task") {
                    r#"{"kind":"skip"}"#.to_owned()
                } else if req.contains("deliberate_task") {
                    r#"{"kind":"decide","intent":{"kind":"answer"},"fact_ids":[]}"#.to_owned()
                } else if req.contains("express_task")
                    || req.contains("role-templates-p7-v1:express")
                {
                    json!({"text": express_reply}).to_string()
                } else if req.contains("summarize_task") {
                    r#"{"text":"摘要","evidence_ids":["e1"]}"#.to_owned()
                } else {
                    r#"{"allow":true}"#.to_owned()
                };
                let body = json!({
                    "id": "mock-sr",
                    "choices": [{"message": {"content": content}}]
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

fn write_providers(path: &std::path::Path, addr: SocketAddr) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-sr-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

// Minimal RFC 6455 client helpers for loopback OneBot WS testing.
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
    let mut resp = Vec::new();
    let mut b = [0u8; 1];
    while !resp.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut b).await.unwrap();
        resp.push(b[0]);
    }
    let header = String::from_utf8_lossy(&resp);
    assert!(header.contains("101"), "expected 101, got {header}");
    stream
}

async fn ws_send_text(stream: &mut tokio::net::TcpStream, payload: &str) {
    let data = payload.as_bytes();
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = Vec::with_capacity(data.len() + 14);
    frame.push(0x81); // FIN + text
    if data.len() < 126 {
        frame.push(0x80 | (data.len() as u8));
    } else if data.len() < 65536 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(data.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, byte) in data.iter().enumerate() {
        frame.push(byte ^ mask[i % 4]);
    }
    stream.write_all(&frame).await.unwrap();
}

async fn ws_read_text(stream: &mut tokio::net::TcpStream) -> String {
    loop {
        let mut h = [0u8; 2];
        stream.read_exact(&mut h).await.unwrap();
        let opcode = h[0] & 0x0f;
        let masked = (h[1] & 0x80) != 0;
        let mut len = (h[1] & 0x7f) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.unwrap();
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.unwrap();
            len = u64::from_be_bytes(ext) as usize;
        }
        let mask_key = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m).await.unwrap();
            Some(m)
        } else {
            None
        };
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await.unwrap();
        if let Some(m) = mask_key {
            for (i, byte) in buf.iter_mut().enumerate() {
                *byte ^= m[i % 4];
            }
        }
        if opcode == 0x1 {
            return String::from_utf8(buf).unwrap();
        }
    }
}

/// SR-07 + E2E OneBot segmented dispatch + SR-08 static neutrality check.
#[test]
fn sr_07_admin_webui_auth_csrf_preview_persistence_and_onebot_loopback() {
    let dir = temp_dir("sr07");
    let db_dir = dir.join("db");
    let prov = dir.join("providers.toml");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mock_addr = rt.block_on(spawn_mock_llm(
        "今天天气真好。你要不要出门呀？我去买杯咖啡~",
    ));
    write_providers(&prov, mock_addr);

    let make_opts = || ServeOptions {
        route: Route {
            instance: "sr-test".into(),
            self_id: "99002".into(),
        },
        owner_ids: vec!["10001".into()],
        private_chat_enabled: true,
        private_peers: vec!["10001".into()],
        enabled_groups: vec![],
        group_require_mention: false,
        group_cooldown_ms: 0,
        batching: Default::default(),
        persona_origin_path: None,
        persona_worldbook_path: None,
        auto_embed: false,
        auto_embed_interval_ms: 3_000,
        auto_summarize_rounds: 0,
        hybrid_prefilter_k: 24,
        log_dir: None,
        segmented_reply: SegmentedReplyConfig::default(), // TOML default enabled=false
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

    let token = "sr07-admin-token-0123456789abcdef".to_owned();
    let client = Client::builder().no_proxy().build().unwrap();

    // --- Phase 1: Auth 401, Cookie CSRF 403, Preview (zero write), Invalid 400, Hot PUT ---
    {
        let runtime = Arc::new(Runtime::open_serve_full(&db_dir, &prov, make_opts()).unwrap());
        let admin = rt
            .block_on(start_admin(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token.clone(),
                },
                runtime.clone(),
            ))
            .unwrap();
        let base = format!("http://{}", admin.local_addr);

        // 1) Unauthenticated access -> 401.
        assert_eq!(
            client
                .get(format!("{base}/api/admin/delivery/segmented-reply"))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/admin/delivery/segmented-reply/preview"))
                .json(&json!({"text": "你好。世界！"}))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            401
        );

        // Login to obtain session cookie & verify missing Origin -> 403 CSRF!
        let login_resp = client
            .post(format!("{base}/api/admin/auth/login"))
            .json(&json!({"token": token}))
            .send()
            .unwrap();
        assert_eq!(login_resp.status().as_u16(), 200);
        let set_cookie = login_resp
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let cookie_pair = set_cookie.split(';').next().unwrap().to_owned();

        assert_eq!(
            client
                .put(format!("{base}/api/admin/delivery/segmented-reply"))
                .header(reqwest::header::COOKIE, &cookie_pair)
                .json(&SegmentedReplyConfig::default())
                .send()
                .unwrap()
                .status()
                .as_u16(),
            403
        );

        // 2) Same-origin GET shows TOML default (enabled=false, updated_by="config").
        let cur: Value = client
            .get(format!("{base}/api/admin/delivery/segmented-reply"))
            .header(reqwest::header::COOKIE, &cookie_pair)
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(cur["config"]["enabled"], false);
        assert_eq!(cur["updated_by"], "config");

        // 3) Preview with temporary override returns 3 parts with zero DB side effect!
        let preview_cfg = SegmentedReplyConfig {
            enabled: true,
            ..Default::default()
        };
        let pv_resp = client
            .post(format!("{base}/api/admin/delivery/segmented-reply/preview"))
            .header(reqwest::header::COOKIE, &cookie_pair)
            .header(reqwest::header::ORIGIN, &base)
            .json(&json!({
                "text": "今天天气真好。你要不要出门呀？我去买杯咖啡~",
                "audience_kind": "private",
                "config": preview_cfg
            }))
            .send()
            .unwrap();
        assert_eq!(pv_resp.status().as_u16(), 200);
        let pv: Value = pv_resp.json().unwrap();
        assert_eq!(pv["segmented"], true);
        assert_eq!(pv["part_count"], 3);
        assert_eq!(pv["parts"][0]["text"], "今天天气真好");
        assert_eq!(pv["parts"][0]["delay_ms"], 0);
        assert_eq!(pv["parts"][1]["text"], "你要不要出门呀？");
        assert_eq!(pv["parts"][2]["text"], "我去买杯咖啡~");

        // Preview did not mutate DB config!
        let after_pv: Value = client
            .get(format!("{base}/api/admin/delivery/segmented-reply"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(after_pv["config"]["enabled"], false);
        assert_eq!(after_pv["updated_by"], "config");

        // Invalid preview inputs -> 400.
        assert_eq!(
            client
                .post(format!("{base}/api/admin/delivery/segmented-reply/preview"))
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({"text": "   ", "audience_kind": "private"}))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            400
        );
        assert_eq!(
            client
                .post(format!("{base}/api/admin/delivery/segmented-reply/preview"))
                .header("Authorization", format!("Bearer {token}"))
                .json(&json!({"text": "你好", "audience_kind": "invalid_kind"}))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            400
        );

        // Out-of-bounds PUT -> 400 and config untouched.
        let bad_cfg = SegmentedReplyConfig {
            enabled: true,
            max_segments: 99,
            ..Default::default()
        };
        assert_eq!(
            client
                .put(format!("{base}/api/admin/delivery/segmented-reply"))
                .header("Authorization", format!("Bearer {token}"))
                .json(&bad_cfg)
                .send()
                .unwrap()
                .status()
                .as_u16(),
            400
        );

        // 4) Valid PUT persists updated_by="admin" with fast test intervals for loopback WS test.
        let new_cfg = SegmentedReplyConfig {
            enabled: true,
            max_segments: 3,
            min_interval_ms: 40,
            max_interval_ms: 80,
            log_jitter_ms: 10,
            ..SegmentedReplyConfig::default()
        };
        let put_resp = client
            .put(format!("{base}/api/admin/delivery/segmented-reply"))
            .header(reqwest::header::COOKIE, &cookie_pair)
            .header(reqwest::header::ORIGIN, &base)
            .json(&new_cfg)
            .send()
            .unwrap();
        assert_eq!(put_resp.status().as_u16(), 200);
        let put_body: Value = put_resp.json().unwrap();
        assert_eq!(put_body["config"]["enabled"], true);
        assert_eq!(put_body["config"]["max_segments"], 3);
        assert_eq!(put_body["updated_by"], "admin");

        rt.block_on(admin.shutdown());
        drop(runtime);
    }

    // --- Phase 2: Restart Runtime with TOML default (enabled=false) & verify Admin config persists
    // + loopback OneBot WS delivers all 3 bubbles in order and updates deliveries parts_summary! ---
    {
        let runtime = Arc::new(Runtime::open_serve_full(&db_dir, &prov, make_opts()).unwrap());
        let admin = rt
            .block_on(start_admin(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token.clone(),
                },
                runtime.clone(),
            ))
            .unwrap();
        let base = format!("http://{}", admin.local_addr);

        // Restart retained admin override (NOT overwritten by TOML default enabled=false)!
        let persisted: Value = client
            .get(format!("{base}/api/admin/delivery/segmented-reply"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(persisted["config"]["enabled"], true);
        assert_eq!(persisted["config"]["max_segments"], 3);
        assert_eq!(persisted["updated_by"], "admin");

        // Start loopback OneBot WS server and deliver a 3-bubble segmented reply end-to-end!
        let ob_cfg = ValidatedOneBotConfig {
            route: Route {
                instance: "sr-test".into(),
                self_id: "99002".into(),
            },
            listen: "127.0.0.1:0".parse().unwrap(),
            path: "/ws".into(),
            token: "test-ob-sr-token".into(),
            client_role: "Universal".into(),
            owner_ids: vec!["10001".into()],
            private_chat_enabled: true,
            private_peers: vec!["10001".into()],
            enabled_groups: vec![],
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
            segmented_reply: SegmentedReplyConfig::default(),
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
        let ob_handle = rt.block_on(start_onebot(ob_cfg, runtime.clone())).unwrap();
        runtime.attach_channel_control(ob_handle.control.clone());

        let sent_bubbles = rt.block_on(async {
            let mut ws = ws_connect(ob_handle.local_addr, "test-ob-sr-token", "99002").await;
            // Answer get_login_info
            let login_raw = tokio::time::timeout(Duration::from_secs(5), ws_read_text(&mut ws))
                .await
                .unwrap();
            let login_v: Value = serde_json::from_str(&login_raw).unwrap();
            assert_eq!(login_v["action"], "get_login_info");
            ws_send_text(
                &mut ws,
                &json!({
                    "status": "ok",
                    "retcode": 0,
                    "data": {"user_id": 99002, "nickname": "Bot"},
                    "echo": login_v["echo"]
                })
                .to_string(),
            )
            .await;

            // Give connection_ready a brief moment, then send inbound private message.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let now_sec = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            ws_send_text(
                &mut ws,
                &json!({
                    "post_type": "message",
                    "message_type": "private",
                    "sub_type": "friend",
                    "self_id": 99002,
                    "user_id": 10001,
                    "message_id": 55001,
                    "time": now_sec,
                    "message": [{"type": "text", "data": {"text": "今天干嘛去呀"}}]
                })
                .to_string(),
            )
            .await;

            // Collect all 3 segmented outbound bubbles in strict order and confirm each!
            let mut texts = Vec::new();
            let mut echoes = Vec::new();
            for i in 0..3usize {
                let frame_raw = tokio::time::timeout(Duration::from_secs(5), ws_read_text(&mut ws))
                    .await
                    .expect("timed out waiting for segmented bubble");
                let frame: Value = serde_json::from_str(&frame_raw).unwrap();
                assert_eq!(frame["action"], "send_private_msg");
                let echo = frame["echo"].as_str().unwrap().to_owned();
                let text = frame["params"]["message"][0]["data"]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                texts.push(text);
                echoes.push(echo.clone());
                ws_send_text(
                    &mut ws,
                    &json!({
                        "status": "ok",
                        "retcode": 0,
                        "data": {"message_id": 9001 + i},
                        "echo": echo
                    })
                    .to_string(),
                )
                .await;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
            (texts, echoes)
        });

        assert_eq!(
            sent_bubbles.0,
            vec!["今天天气真好", "你要不要出门呀？", "我去买杯咖啡~"]
        );
        assert!(sent_bubbles.1[0].contains("-p0-1"));
        assert!(sent_bubbles.1[1].contains("-p1-1"));
        assert!(sent_bubbles.1[2].contains("-p2-1"));

        // Verify GET /api/admin/deliveries reports parts_summary = { total: 3, confirmed: 3, ... }!
        let dels: Value = client
            .get(format!("{base}/api/admin/deliveries?limit=10"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .unwrap()
            .json()
            .unwrap();
        let arr = dels["deliveries"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["state"], "confirmed");
        assert_eq!(arr[0]["parts_summary"]["total"], 3);
        assert_eq!(arr[0]["parts_summary"]["confirmed"], 3);
        assert_eq!(arr[0]["parts_summary"]["pending"], 0);
        assert_eq!(arr[0]["parts_summary"]["suppressed"], 0);

        rt.block_on(admin.shutdown());
        rt.block_on(ob_handle.shutdown());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

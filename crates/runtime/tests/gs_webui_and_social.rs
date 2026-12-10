#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline end-to-end acceptance test for GS-07 (Admin WebUI global social states, backward-compatible
//! & simplified baselines, hot config persistence across restart, memory disclosure promote/reject/downgrade,
//! and Bearer/Cookie + CSRF auth enforcement).
use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_protocol::{ActorId, ConversationId, GlobalSocialConfig, Message, Route, Sessions};
use silian_runtime::{Runtime, ServeOptions};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-gs-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

async fn spawn_mock_llm() -> SocketAddr {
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
                    r#"{"evidence_ids":[]}"#
                } else if req.contains("relation_task") {
                    r#"{"kind":"skip"}"#
                } else if req.contains("deliberate_task") {
                    r#"{"kind":"decide","intent":{"kind":"answer"},"fact_ids":[]}"#
                } else if req.contains("express_task")
                    || req.contains("role-templates-p7-v1:express")
                {
                    r#"{"text":"好的，收到。"}"#
                } else if req.contains("summarize_task") {
                    r#"{"text":"摘要","evidence_ids":["e1"]}"#
                } else {
                    r#"{"allow":true}"#
                };
                let body = json!({
                    "id": "mock-gs",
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
            "\n[providers.{role}]\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-gs-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
    }
    std::fs::write(path, s).unwrap();
}

#[test]
fn gs_07_admin_webui_global_social_states_config_persistence_disclosures_and_auth() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mock_addr = rt.block_on(spawn_mock_llm());

    let dir = temp_dir("gs07");
    let db_dir = dir.join("db");
    let prov = dir.join("providers.toml");
    write_providers(&prov, mock_addr);

    let make_opts = || ServeOptions {
        route: Route {
            instance: "gs-test".into(),
            self_id: "99003".into(),
        },
        owner_ids: vec!["10001".into()],
        private_chat_enabled: true,
        private_peers: vec!["10001".into()],
        enabled_groups: vec!["20001".into()],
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
        segmented_reply: Default::default(),
        global_social: GlobalSocialConfig::default(), // TOML default: max_group_to_private_items = 6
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

    let token = "gs07-admin-token-0123456789abcdef".to_owned();
    let client = Client::builder().no_proxy().build().unwrap();

    // --- Phase 1: Auth/CSRF, Global States, New & Legacy Baselines, Hot Config, Disclosures ---
    {
        let runtime = Arc::new(Runtime::open_serve_full(&db_dir, &prov, make_opts()).unwrap());
        // Seed two private messages from local actor 'a' (one safe preference, one sensitive PII).
        let sess = runtime.issue(ActorId("a".into())).unwrap();
        runtime
            .receive(
                &sess.token,
                ConversationId("dm-a".into()),
                Message {
                    client_message_id: "gs07-safe".into(),
                    text: "平时喜欢喝冰美式".into(),
                    mention_self: false,
                    reply_to: None,
                },
            )
            .unwrap();
        runtime
            .receive(
                &sess.token,
                ConversationId("dm-a".into()),
                Message {
                    client_message_id: "gs07-pii".into(),
                    text: "我的手机号是 13800138000，别告诉别人".into(),
                    mention_self: false,
                    reply_to: None,
                },
            )
            .unwrap();

        // Wait for runtime worker to process both turns and adopt messages into memory_sources.
        let mut adopted_safe: Option<(String, String, String)> = None;
        let mut adopted_pii: Option<(String, String, String)> = None;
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

        for _ in 0..60 {
            let mems: Value = client
                .get(format!("{base}/api/admin/memory/sources?limit=20"))
                .bearer_auth(&token)
                .send()
                .unwrap()
                .json()
                .unwrap();
            if let Some(arr) = mems["sources"].as_array() {
                for item in arr {
                    let txt = item["text"].as_str().unwrap_or("");
                    if txt.contains("冰美式") {
                        adopted_safe = Some((
                            item["instance"].as_str().unwrap().to_owned(),
                            item["kind"].as_str().unwrap().to_owned(),
                            item["id"].as_str().unwrap().to_owned(),
                        ));
                    }
                    if txt.contains("13800138000") {
                        adopted_pii = Some((
                            item["instance"].as_str().unwrap().to_owned(),
                            item["kind"].as_str().unwrap().to_owned(),
                            item["id"].as_str().unwrap().to_owned(),
                        ));
                    }
                }
            }
            if adopted_safe.is_some() && adopted_pii.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let (safe_inst, safe_kind, safe_id) = adopted_safe.expect("safe message adopted");
        let (pii_inst, pii_kind, pii_id) = adopted_pii.expect("pii message adopted");

        // 1. Unauthenticated requests -> 401
        assert_eq!(
            client
                .get(format!("{base}/api/admin/social/config"))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            client
                .get(format!("{base}/api/admin/social/disclosures"))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            401
        );

        // Login with cookie and test missing Origin CSRF -> 403
        let login = client
            .post(format!("{base}/api/admin/auth/login"))
            .header("Origin", &base)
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
        assert_eq!(
            client
                .put(format!("{base}/api/admin/social/config"))
                .header("Cookie", &cookie)
                .json(&GlobalSocialConfig::default())
                .send()
                .unwrap()
                .status()
                .as_u16(),
            403
        );

        // 2. PUT baseline with NEW simplified global payload (no audience/group_scope) -> 200
        let put_new = client
            .put(format!("{base}/api/admin/social/baselines"))
            .bearer_auth(&token)
            .json(&json!({
                "person_id": "person:a",
                "familiarity": 6000,
                "trust": 6500,
                "warmth": 6000,
                "tension": 0
            }))
            .send()
            .unwrap();
        assert_eq!(put_new.status().as_u16(), 200);

        // 3. PUT baseline with LEGACY payload (audience + group_scope) -> still 200!
        let put_legacy = client
            .put(format!("{base}/api/admin/social/baselines"))
            .bearer_auth(&token)
            .json(&json!({
                "person_id": "person:b",
                "audience": "private",
                "group_scope": "",
                "familiarity": 5200,
                "trust": 5500,
                "warmth": 5600,
                "tension": 0
            }))
            .send()
            .unwrap();
        assert_eq!(put_legacy.status().as_u16(), 200);

        // GET /api/admin/social/states returns enriched global view.
        let states_res: Value = client
            .get(format!("{base}/api/admin/social/states"))
            .bearer_auth(&token)
            .send()
            .unwrap()
            .json()
            .unwrap();
        let st_a = states_res["states"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["person_id"] == "person:a")
            .expect("person:a in global states");
        assert_eq!(st_a["relationship_tier"], "close");
        assert_eq!(st_a["private_tone"], "warm");
        assert_eq!(st_a["group_tone"], "friendly");
        assert!(st_a["private_interactions"].as_i64().unwrap() >= 2);

        // 4. PUT /api/admin/social/config: invalid -> 400; valid -> 200 persisted as updated_by='admin'.
        let bad_cfg = client
            .put(format!("{base}/api/admin/social/config"))
            .bearer_auth(&token)
            .json(&json!({
                "group_to_private_enabled": true,
                "group_to_private_window_ms": 1000,
                "max_group_to_private_items": 6,
                "private_to_group_deliberate_enabled": true,
                "shareable_profile_in_group_enabled": true,
                "max_private_context_items": 6,
                "max_shareable_profile_items": 4
            }))
            .send()
            .unwrap();
        assert_eq!(bad_cfg.status().as_u16(), 400);

        let updated_cfg = GlobalSocialConfig {
            group_to_private_enabled: false,
            group_to_private_window_ms: 3_600_000,
            max_group_to_private_items: 3,
            private_to_group_deliberate_enabled: true,
            shareable_profile_in_group_enabled: true,
            max_private_context_items: 4,
            max_shareable_profile_items: 2,
        };
        let put_cfg = client
            .put(format!("{base}/api/admin/social/config"))
            .bearer_auth(&token)
            .json(&updated_cfg)
            .send()
            .unwrap();
        assert_eq!(put_cfg.status().as_u16(), 200);
        let put_cfg_json: Value = put_cfg.json().unwrap();
        assert_eq!(put_cfg_json["updated_by"], "admin");
        assert_eq!(put_cfg_json["config"]["max_group_to_private_items"], 3);

        // 5. Disclosures: promote safe -> 200; promote PII -> 400; downgrade safe -> 200!
        let prom_safe = client
            .put(format!("{base}/api/admin/social/disclosures"))
            .bearer_auth(&token)
            .json(&json!({
                "instance": safe_inst,
                "kind": safe_kind,
                "id": safe_id,
                "disclosure_level": "shareable_profile",
                "category": "preference"
            }))
            .send()
            .unwrap();
        assert_eq!(prom_safe.status().as_u16(), 200);

        let prom_pii = client
            .put(format!("{base}/api/admin/social/disclosures"))
            .bearer_auth(&token)
            .json(&json!({
                "instance": pii_inst,
                "kind": pii_kind,
                "id": pii_id,
                "disclosure_level": "shareable_profile",
                "category": "general"
            }))
            .send()
            .unwrap();
        assert_eq!(prom_pii.status().as_u16(), 400);

        let list1: Value = client
            .get(format!(
                "{base}/api/admin/social/disclosures?person_id=person:a&disclosure_level=shareable_profile"
            ))
            .bearer_auth(&token)
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(list1["disclosures"].as_array().unwrap().len(), 1);
        assert_eq!(list1["disclosures"][0]["category"], "preference");

        let down_safe = client
            .put(format!("{base}/api/admin/social/disclosures"))
            .bearer_auth(&token)
            .json(&json!({
                "instance": safe_inst,
                "kind": safe_kind,
                "id": safe_id,
                "disclosure_level": "private_strict",
                "category": "preference"
            }))
            .send()
            .unwrap();
        assert_eq!(down_safe.status().as_u16(), 200);

        let list2: Value = client
            .get(format!(
                "{base}/api/admin/social/disclosures?person_id=person:a&disclosure_level=shareable_profile"
            ))
            .bearer_auth(&token)
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(list2["disclosures"].as_array().unwrap().len(), 0);

        rt.block_on(admin.shutdown());
    }

    // --- Phase 2: Restart Runtime with default TOML config -> Admin override MUST survive! ---
    {
        let runtime2 = Arc::new(Runtime::open_serve_full(&db_dir, &prov, make_opts()).unwrap());
        let admin2 = rt
            .block_on(start_admin(
                AdminServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    token: token.clone(),
                },
                runtime2.clone(),
            ))
            .unwrap();
        let base2 = format!("http://{}", admin2.local_addr);
        let cfg2: Value = client
            .get(format!("{base2}/api/admin/social/config"))
            .bearer_auth(&token)
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(cfg2["updated_by"], "admin");
        assert_eq!(cfg2["config"]["group_to_private_enabled"], false);
        assert_eq!(cfg2["config"]["max_group_to_private_items"], 3);
        assert_eq!(cfg2["config"]["max_shareable_profile_items"], 2);
        rt.block_on(admin2.shutdown());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

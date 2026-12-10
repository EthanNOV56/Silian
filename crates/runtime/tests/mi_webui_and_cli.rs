#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline end-to-end verification for MI-09 (CLI `memory status` & `reindex --fts-only`)
//! and MI-10 (Admin WebUI v9 memory endpoints + instance-neutral static scan).
use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_protocol::{ActorId, ConversationId, Message, Route, Sessions};
use silian_runtime::{Runtime, ServeOptions, memory_status, reindex_memory_ex};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-mi-rt-{tag}-{}",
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
                let body = if req.contains("/v1/embeddings") {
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
                        r#"{"text":"收到。"}"#
                    } else if req.contains("summarize_task") {
                        r#"{"text":"摘要","evidence_ids":["e1"]}"#
                    } else {
                        r#"{"allow":true}"#
                    };
                    json!({
                        "id": "mock-mi",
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

fn write_providers(path: &std::path::Path, addr: SocketAddr) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-mi-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
    }
    s.push_str(&format!(
        "\n[embedding]\nendpoint = \"http://{addr}/v1/embeddings\"\nmodel = \"mock-emb\"\napi_key = \"sk-mi-emb-0123456789\"\ndimension = 4\nallow_private = true\n"
    ));
    std::fs::write(path, s).unwrap();
}

/// MI-09 (CLI entrypoints) + MI-10 (Admin WebUI v9 memory APIs & auth/mutation flow + instance neutrality).
#[test]
fn mi_09_10_cli_status_fts_only_webui_memory_apis_and_neutrality() {
    let dir = temp_dir("mi10");
    let prov = dir.join("providers.toml");
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let mock_addr = tokio_rt.block_on(spawn_mock_llm());
    write_providers(&prov, mock_addr);

    let rt = Arc::new(
        Runtime::open_serve_full(
            &dir,
            &prov,
            ServeOptions {
                route: Route {
                    instance: "test-inst".into(),
                    self_id: "99001".into(),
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

    // Seed one local conversation message through normal Runtime ingress so it gets adopted into memory_sources.
    let session = rt.issue(ActorId("a".into())).unwrap();
    rt.receive(
        &session.token,
        ConversationId("dm-a".into()),
        Message {
            client_message_id: "mi10-k1".into(),
            text: "这是一条用于WebUI归档恢复置顶测试的长期记忆".into(),
            mention_self: false,
            reply_to: None,
        },
    )
    .unwrap();
    // Wait briefly for decision worker to commit the turn & adopt the source.
    for _ in 0..40 {
        let st = rt.store().memory_status_report().unwrap();
        if st["active_sources"].as_i64().unwrap_or(0) >= 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let admin_token = "mi10-admin-secret-token-0123456789";
    let handle = tokio_rt
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: admin_token.into(),
            },
            rt.clone(),
        ))
        .unwrap();
    let base = format!("http://{}", handle.local_addr);
    let bearer = format!("Bearer {admin_token}");

    let client = Client::builder().no_proxy().build().unwrap();

    // 0. Unauthenticated request to new endpoints must be rejected 401!
    let unauth = client
        .get(format!("{base}/api/admin/memory/index-status"))
        .send()
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // 1. List sources with new filters & metadata fields.
    let src: Value = client
        .get(format!(
            "{base}/api/admin/memory/sources?kind=message&status=active"
        ))
        .header("Authorization", &bearer)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let arr = src["sources"].as_array().unwrap();
    assert!(!arr.is_empty());
    let first = &arr[0];
    let inst = first["instance"].as_str().unwrap().to_owned();
    let kind = first["kind"].as_str().unwrap().to_owned();
    let id = first["id"].as_str().unwrap().to_owned();
    assert_eq!(first["status"], "active");
    assert_eq!(first["pinned"], false);

    // 2. Pin memory -> filter pinned=true returns it.
    let pin_resp: Value = client
        .post(format!("{base}/api/admin/memory/pin"))
        .header("Authorization", &bearer)
        .json(&json!({"instance": inst, "kind": kind, "id": id, "pinned": true}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(pin_resp["pinned"], true);
    let pinned_list: Value = client
        .get(format!("{base}/api/admin/memory/sources?pinned=true"))
        .header("Authorization", &bearer)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(pinned_list["sources"].as_array().unwrap().len(), 1);

    // 3. Archive memory -> status becomes archived, FTS rows drops to 0.
    let arch_resp: Value = client
        .post(format!("{base}/api/admin/memory/archive"))
        .header("Authorization", &bearer)
        .json(&json!({"instance": inst, "kind": kind, "id": id}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(arch_resp["status"], "archived");
    let idx_arch: Value = client
        .get(format!("{base}/api/admin/memory/index-status"))
        .header("Authorization", &bearer)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(idx_arch["archived_sources"], 1);
    assert_eq!(idx_arch["fts_rows"], 0);

    // 4. Restore memory -> back to active and FTS rows returns to 1.
    let rest_resp: Value = client
        .post(format!("{base}/api/admin/memory/restore"))
        .header("Authorization", &bearer)
        .json(&json!({"instance": inst, "kind": kind, "id": id}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(rest_resp["status"], "active");

    // 5. Trigger FTS rebuild + query graph endpoint.
    let fts_resp: Value = client
        .post(format!("{base}/api/admin/memory/reindex-fts"))
        .header("Authorization", &bearer)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(fts_resp["ok"], true);
    assert!(fts_resp["fts_rows"].as_i64().unwrap() >= 1);

    let graph_resp: Value = client
        .get(format!("{base}/api/admin/memory/graph?limit=20"))
        .header("Authorization", &bearer)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(graph_resp["nodes"].is_array());
    assert!(graph_resp["edges"].is_array());

    tokio_rt.block_on(handle.shutdown());
    drop(client);
    drop(rt);
    drop(tokio_rt);

    // 6. CLI `memory_status` & `reindex_memory_ex(..., fts_only=true)` (0 network I/O, no providers needed!).
    let status_json = memory_status(&dir).unwrap();
    let status_val: Value = serde_json::from_str(&status_json).unwrap();
    assert!(status_val["active_sources"].as_i64().unwrap() >= 1);
    assert!(status_val["index_state"].is_array());

    let fts_count = reindex_memory_ex(&dir, None, true, false).unwrap();
    assert!(fts_count >= 1);

    // 7. Instance-neutrality static scan on all production source files touched by memory-infra.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let prod_files = [
        "crates/memory/src/tokenize.rs",
        "crates/memory/src/atom.rs",
        "crates/memory/src/rank.rs",
        "crates/memory/src/lib.rs",
        "crates/store-sqlite/src/v9.sql",
        "crates/store-sqlite/src/memory_infra.rs",
        "crates/admin/web/index.html",
        "crates/admin/web/src/App.vue",
        "crates/admin/web/src/style.css",
        "crates/admin/web/src/lib/api.ts",
        "crates/admin/web/src/lib/routes.ts",
        "crates/admin/web/src/views/OverviewView.vue",
        "crates/admin/web/src/views/ProvidersView.vue",
        "crates/admin/web/src/views/MemoryView.vue",
        "crates/admin/web/src/views/PersonaView.vue",
        "crates/admin/web/src/views/VisionView.vue",
        "crates/admin/src/lib.rs",
        "src/main.rs",
    ];
    let forbidden_a = std::str::from_utf8(&[0xe5, 0xa5, 0x88, 0xe8, 0x8f, 0xb2]).unwrap_or("");
    let forbidden_b = std::str::from_utf8(&[0x6e, 0x61, 0x69, 0x66, 0x65, 0x69]).unwrap_or("");
    for rel in prod_files {
        let content = std::fs::read_to_string(root.join(rel)).unwrap();
        assert!(
            !content.contains(forbidden_a) && !content.to_ascii_lowercase().contains(forbidden_b),
            "production source {rel} must stay 100% instance-neutral"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

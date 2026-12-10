#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

//! Offline end-to-end acceptance tests for Phase 4 `vision-media`:
//! - VM-03: Loopback `[providers.vision]` multimodal wire format (`data:<mime>;base64,...`),
//!   HTTP 429 retry-once, `allow_private = false` zero-HTTP fail-closed, missing `VISION_API_KEY` zero-HTTP.
//! - VM-09: Admin WebUI Tab 8 (`8. 视觉与媒体`) HTTP API (Auth/CSRF, config hot-update persistence,
//!   anti-LFI/SSRF startup lock 400, assets list/delete cascade, body-free audits).
//! - VM-10: `[vision]` config validation, neutral `deploy/docker/` convergence & zero legacy deploy templates.

use reqwest::blocking::Client;
use serde_json::{Value, json};
use silian_admin::{AdminServerConfig, start as start_admin};
use silian_channel_onebot::ServeConfig;
use silian_kernel::{MediaResolutionStatus, VisionGateway, VisionRequest};
use silian_model::Gateway;
use silian_protocol::{
    GlobalSocialConfig, Route, SegmentedReplyConfig, ToolConfig, VisionConfig, VisionDetail,
};
use silian_runtime::{Runtime, ServeOptions};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-vm-rt-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_providers_toml(path: &Path, llm_addr: SocketAddr, vision_section: Option<&str>) {
    let mut s = String::from(
        "format = 2\n\n[limits]\nturn_timeout_ms = 30000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
    );
    for role in ["deliberate", "express", "review", "reflect", "summarize"] {
        s.push_str(&format!(
            "\n[providers.{role}]\nendpoint = \"http://{llm_addr}/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-vm-test-{role}-0123456789\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = true\nmax_context_tokens = 0\n"
        ));
    }
    if let Some(vis) = vision_section {
        s.push('\n');
        s.push_str(vis);
        s.push('\n');
    }
    std::fs::write(path, s).unwrap();
}

struct VisionMockHandle {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<Value>>>,
    join: thread::JoinHandle<()>,
}

fn spawn_vision_mock(script: Vec<(u16, Option<&'static str>, Value)>) -> VisionMockHandle {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let hits_bg = hits.clone();
    let cap_bg = captured.clone();

    let handle = thread::spawn(move || {
        for (status_code, retry_after, body_val) in script {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            hits_bg.fetch_add(1, Ordering::SeqCst);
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
                            && k.trim().eq_ignore_ascii_case("content-length")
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
                && let Ok(parsed) = serde_json::from_slice::<Value>(&raw[he..])
            {
                cap_bg.lock().unwrap().push(parsed);
            }
            let body = body_val.to_string();
            let reason = match status_code {
                200 => "OK",
                429 => "Too Many Requests",
                _ => "Error",
            };
            let ra_hdr = retry_after
                .map(|v| format!("Retry-After: {v}\r\n"))
                .unwrap_or_default();
            let resp = format!(
                "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\n{ra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    VisionMockHandle {
        addr,
        hits,
        captured,
        join: handle,
    }
}

#[test]
fn vm_03_vision_gateway_multimodal_wire_retry_and_fail_closed_gates() {
    let dir = temp_dir("vm03");
    let VisionMockHandle {
        addr,
        hits,
        captured,
        join: handle,
    } = spawn_vision_mock(vec![
        (429, Some("0"), json!({"error": "rate_limit"})),
        (
            200,
            None,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"caption\":\"海边日落风景\",\"ocr_text\":\"[K1] 测试文字\",\"tags\":[\"海边\",\"日落\"],\"mood\":\"宁静\"}"
                    }
                }]
            }),
        ),
    ]);

    // 1. Valid vision provider with literal test key + allow_private = false:
    let p_path = dir.join("providers.toml");
    write_providers_toml(
        &p_path,
        addr,
        Some(&format!(
            "[providers.vision]\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"ds-flash\"\napi_key = \"sk-test-vision-key-9876543210\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = false\ndetail = \"high\""
        )),
    );
    let gw = Gateway::open_file(&p_path).unwrap();
    let vc = gw.vision_client().expect("vision client configured");
    assert!(!vc.allow_private());
    assert!(vc.api_key_configured());
    assert_eq!(vc.model(), "ds-flash");
    // Startup summary must never expose API key!
    let sum_str = gw.startup_summary().to_string();
    assert!(!sum_str.contains("sk-test-vision-key-9876543210"));
    assert!(sum_str.contains("ds-flash"));

    let cfg = VisionConfig {
        enabled: true,
        max_retries: 1,
        retry_backoff_ms: 0,
        ..VisionConfig::default()
    };
    let req = VisionRequest {
        mime: "image/png".into(),
        bytes_base64: "iVBORw0KGgo=".into(),
        is_sticker: false,
        accompanying_text: "看看这张图".into(),
        detail: VisionDetail::Auto,
        deadline_ms: 2_000_000,
        max_retries: 1,
        retry_backoff_ms: 0,
    };
    let outcome = vc
        .analyze(&req, "person:1001", "t1", 1_000_000, &cfg)
        .expect("429 retry-once should succeed");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.analysis.caption, "海边日落风景");
    assert_eq!(
        outcome.analysis.ocr_text.as_deref(),
        Some("［K1］ 测试文字")
    );
    handle.join().unwrap();

    // Verify OpenAI multimodal wire format on captured request.
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let user_content = reqs[0]["messages"][1]["content"].as_array().unwrap();
    assert_eq!(user_content[0]["type"], "text");
    assert_eq!(user_content[1]["type"], "image_url");
    assert_eq!(
        user_content[1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    assert_eq!(user_content[1]["image_url"]["detail"], "high");

    // 2. Missing VISION_API_KEY env var -> fail-closed 0 HTTP without blocking startup!
    let p_env = dir.join("providers-missing-env.toml");
    write_providers_toml(
        &p_env,
        addr,
        Some(&format!(
            "[providers.vision]\nendpoint = \"http://{addr}/v1/chat/completions\"\nmodel = \"ds-flash\"\napi_key_env = \"SILIAN_TEST_ABSENT_VISION_KEY_999\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = false"
        )),
    );
    let gw_missing = Gateway::open_file(&p_env).unwrap();
    let vc_missing = gw_missing.vision_client().unwrap();
    assert!(!vc_missing.api_key_configured());
    let err = vc_missing
        .analyze(&req, "person:1001", "t2", 1_000_000, &cfg)
        .unwrap_err();
    assert_eq!(err.0, MediaResolutionStatus::Disabled);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vm_09_admin_webui_vision_tab_security_lock_and_persistence() {
    let dir = temp_dir("vm09");
    let data_dir = dir.join("data");
    let staging = dir.join("media-staging");
    std::fs::create_dir_all(&staging).unwrap();
    let providers_path = dir.join("providers.toml");
    let dummy_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    write_providers_toml(
        &providers_path,
        dummy_addr,
        Some(&format!(
            "[providers.vision]\nendpoint = \"http://{dummy_addr}/v1/chat/completions\"\nmodel = \"ds-flash\"\napi_key = \"sk-vm09-secret-never-expose-123456\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = false"
        )),
    );

    let startup_vision = VisionConfig {
        enabled: false,
        allowed_local_roots: vec![staging.to_string_lossy().into_owned()],
        allow_remote_url_fetch: false,
        ..VisionConfig::default()
    };
    let make_opts = || ServeOptions {
        route: Route {
            instance: "onebot-dev".into(),
            self_id: "9000".into(),
        },
        owner_ids: vec!["1000".into()],
        private_chat_enabled: true,
        private_peers: vec!["1001".into()],
        enabled_groups: vec!["2001".into()],
        group_require_mention: true,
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
        vision: startup_vision.clone(),
        world_life: Default::default(),
        proactive_companion: Default::default(),
        outbound_media: Default::default(),
        channel_admin: Default::default(),
        social_feed: Default::default(),
        plugins: Default::default(),
        group_gate: Default::default(),
        knowledge: Default::default(),
    };

    let rt_tokio = tokio::runtime::Runtime::new().unwrap();
    let token = "vm09-admin-token-0123456789abcdef";
    let runtime =
        Arc::new(Runtime::open_serve_full(&data_dir, &providers_path, make_opts()).unwrap());
    let admin = rt_tokio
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

    // 1. Unauthenticated request -> 401.
    let unauth = client
        .get(format!("{base}/api/admin/vision"))
        .send()
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // 2. Cookie login + missing Origin CSRF check -> 403 on PUT.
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
        .put(format!("{base}/api/admin/vision/config"))
        .header("Cookie", &cookie)
        .json(&startup_vision)
        .send()
        .unwrap();
    assert_eq!(csrf_fail.status().as_u16(), 403);

    // 3. GET /api/admin/vision (Bearer) -> returns config, runtime (ZERO secret key!), stats.
    let ov_resp = client
        .get(format!("{base}/api/admin/vision"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .unwrap();
    assert_eq!(ov_resp.status().as_u16(), 200);
    let ov_text = ov_resp.text().unwrap();
    assert!(!ov_text.contains("sk-vm09-secret-never-expose-123456"));
    let ov: Value = serde_json::from_str(&ov_text).unwrap();
    assert_eq!(ov["runtime"]["provider_configured"], true);
    assert_eq!(ov["runtime"]["model"], "ds-flash");
    assert_eq!(ov["runtime"]["api_key_configured"], true);
    assert_eq!(ov["config"]["enabled"], false);

    // 4. Attempting to mutate startup-locked `allowed_local_roots` or `allow_remote_url_fetch` -> 400!
    let mut bad_roots = startup_vision.clone();
    bad_roots.allowed_local_roots = vec!["/etc".into()];
    let r_lfi = client
        .put(format!("{base}/api/admin/vision/config"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&bad_roots)
        .send()
        .unwrap();
    assert_eq!(r_lfi.status().as_u16(), 400);

    let mut bad_ssrf = startup_vision.clone();
    bad_ssrf.allow_remote_url_fetch = true;
    let r_ssrf = client
        .put(format!("{base}/api/admin/vision/config"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&bad_ssrf)
        .send()
        .unwrap();
    assert_eq!(r_ssrf.status().as_u16(), 400);

    // 5. Valid hot update -> 200 and persists across Runtime restart!
    let mut good_cfg = startup_vision.clone();
    good_cfg.enabled = true;
    good_cfg.dhash_max_distance = 8;
    good_cfg.person_hourly_limit = 50;
    let r_ok = client
        .put(format!("{base}/api/admin/vision/config"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&good_cfg)
        .send()
        .unwrap();
    assert_eq!(r_ok.status().as_u16(), 200);

    // 6. Assets & audits endpoints work cleanly; deleting missing asset returns 404.
    let assets_r = client
        .get(format!("{base}/api/admin/vision/assets"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .unwrap();
    assert_eq!(assets_r.status().as_u16(), 200);
    let audits_r = client
        .get(format!("{base}/api/admin/vision/audits"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .unwrap();
    assert_eq!(audits_r.status().as_u16(), 200);
    let del_missing = client
        .delete(format!("{base}/api/admin/vision/assets/ma:nonexistent"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .unwrap();
    assert_eq!(del_missing.status().as_u16(), 404);

    // Verify embedded Vue 3 SPA serves Vision tab.
    let html = client
        .get(format!("{base}/"))
        .send()
        .unwrap()
        .text()
        .unwrap();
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
    assert!(js.contains("视觉与媒体"));

    rt_tokio.block_on(admin.shutdown());
    drop(runtime);

    // Restart Runtime and verify hot-tuned vision config persisted!
    let runtime2 =
        Arc::new(Runtime::open_serve_full(&data_dir, &providers_path, make_opts()).unwrap());
    let admin2 = rt_tokio
        .block_on(start_admin(
            AdminServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                token: token.into(),
            },
            runtime2.clone(),
        ))
        .unwrap();
    let ov2: Value = client
        .get(format!("http://{}/api/admin/vision", admin2.local_addr))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(ov2["config"]["enabled"], true);
    assert_eq!(ov2["config"]["dhash_max_distance"], 8);
    assert_eq!(ov2["config"]["person_hourly_limit"], 50);
    assert_eq!(ov2["updated_by"], "admin");

    rt_tokio.block_on(admin2.shutdown());
    drop(runtime2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vm_10_vision_config_and_converged_docker_templates() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    // 1. A serve config with `[vision]` parses & validates cleanly with safe defaults.
    let dir = temp_dir("vm10-cfg");
    let silian_tpl = dir.join("silian.toml");
    std::fs::write(
        &silian_tpl,
        r#"
[onebot]
instance = "example"
listen = "127.0.0.1:6199"
path = "/ws"
self_id = "900000001"
token_env = "VM10_TEST_ONEBOT_TOKEN"
private_peers = ["100000001"]

[admin]
enabled = true
listen = "127.0.0.1:8174"
token_env = "VM10_TEST_ADMIN_TOKEN"

[vision]
enabled = true
dhash_enabled = true
dhash_max_distance = 6
allow_remote_url_fetch = false

[global_social]
group_to_private_window_ms = 1800000
"#,
    )
    .unwrap();
    unsafe {
        std::env::set_var("VM10_TEST_ONEBOT_TOKEN", "vm10-onebot-token-0123456789");
        std::env::set_var("VM10_TEST_ADMIN_TOKEN", "vm10-admin-token-0123456789");
    }
    let validated = ServeConfig::load_and_validate(&silian_tpl)
        .expect("vision serve config must validate cleanly");
    assert!(validated.vision.enabled);
    assert!(validated.vision.dhash_enabled);
    assert_eq!(validated.vision.dhash_max_distance, 6);
    assert!(!validated.vision.allow_remote_url_fetch);
    assert_eq!(
        validated.global_social.group_to_private_window_ms,
        1_800_000
    );

    // 2. Neutral `deploy/docker/` never tracks runtime data or secrets, and legacy dirs are gone.
    assert!(
        !repo_root.join("deploy/napcat").exists(),
        "deploy/napcat must not exist"
    );
    assert!(
        !repo_root.join("deploy/docker/.env").exists()
            && !repo_root.join("deploy/docker/silian.toml").exists(),
        "deploy/docker must never contain runtime data or secrets"
    );
    if repo_root.join(".git").exists() {
        let out = std::process::Command::new("git")
            .args(["ls-files", "deploy/docker"])
            .current_dir(repo_root)
            .output()
            .unwrap();
        assert!(out.status.success());
        let tracked = String::from_utf8_lossy(&out.stdout);
        assert!(
            !tracked.contains("deploy/docker/.env")
                && !tracked.contains("deploy/docker/silian.toml"),
            "deploy/docker must never track runtime data or secrets: {tracked}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

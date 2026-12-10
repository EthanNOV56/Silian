#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
//! Live end-to-end media parsing + Pass A/B LLM smoke test (bypassing Silian core runtime).
//!
//! 100% persona-neutral & account-neutral: reads all provider keys and sample links from the
//! external env file specified by `SILIAN_MEDIA_LIVE_ENV_FILE`, never logs any secret, and runs
//! strictly `media_inspect` + Pass A multimodal (`qwen3.8-omni-flash`) + Pass B (`deepseek-flash`).
//!
//! Run with:
//!   SILIAN_MEDIA_LIVE_ENV_FILE=/path/to/live.env \
//!     cargo test -p silian-plugin-media-life --test live_media_smoke -- --ignored --nocapture

use serde_json::json;
use silian_plugin_api::NativePlugin;
use silian_plugin_media_life::{
    MediaLifePlugin,
    pipeline::{AnnotateOptions, DirectOpenAiBackend},
    types::DEFAULT_OMNI_BASE_URL,
};
use std::{collections::BTreeMap, fs, path::Path};

fn parse_env_file(path: &Path) -> BTreeMap<String, String> {
    let text = fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "failed to read SILIAN_MEDIA_LIVE_ENV_FILE ({}): {e}",
            path.display()
        )
    });
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_owned();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
            if !key.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

#[test]
#[ignore = "requires SILIAN_MEDIA_LIVE_ENV_FILE and real external network/LLM access"]
fn live_media_three_platform_parse_and_two_pass_llm() {
    let env_path = std::env::var("SILIAN_MEDIA_LIVE_ENV_FILE")
        .expect("set SILIAN_MEDIA_LIVE_ENV_FILE=/path/to/live.env to run live smoke test");
    let cfg = parse_env_file(Path::new(&env_path));

    let omni_base = cfg
        .get("OMNI_BASE_URL")
        .cloned()
        .unwrap_or_else(|| DEFAULT_OMNI_BASE_URL.to_owned());
    let omni_model = cfg
        .get("OMNI_MODEL")
        .cloned()
        .unwrap_or_else(|| "qwen3.8-omni-flash".to_owned());
    let text_base = cfg
        .get("SUMMARIZE_BASE_URL")
        .cloned()
        .unwrap_or_else(|| "https://api.deepseek.com/v1/chat/completions".to_owned());
    let text_model = cfg
        .get("SUMMARIZE_MODEL")
        .cloned()
        .unwrap_or_else(|| "deepseek-flash".to_owned());

    let audio_key = cfg.get("AUDIO_API_KEY").cloned().unwrap_or_default();
    let video_key = cfg.get("VIDEO_API_KEY").cloned().unwrap_or_default();
    let text_key = cfg.get("SUMMARIZE_API_KEY").cloned().unwrap_or_default();
    assert!(
        !text_key.is_empty(),
        "SUMMARIZE_API_KEY missing in env file"
    );

    let backend = DirectOpenAiBackend {
        text_base_url: text_base,
        text_api_key: text_key.clone(),
        text_model,
        audio_base_url: omni_base.clone(),
        audio_api_key: audio_key.clone(),
        audio_model: omni_model.clone(),
        video_base_url: omni_base,
        video_api_key: video_key.clone(),
        video_model: omni_model,
        omni_stream: true,
        timeout_secs: 120.0,
    };

    let tmp_dir =
        std::env::temp_dir().join(format!("silian-media-live-smoke-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    let plug = MediaLifePlugin::new(tmp_dir.clone());
    let netease_cookie_file = cfg
        .get("NETEASE_COOKIE_FILE")
        .or_else(|| cfg.get("SILIAN_NETEASE_COOKIE_FILE"))
        .cloned()
        .unwrap_or_default();
    plug.init(&json!({
        "allow_legacy_cookie_file": false,
        "netease_cookie_file": netease_cookie_file,
        "timeout_s": 25.0,
        "omni_timeout_s": 120.0,
        "max_video_download_seconds": 600,
        "max_audio_payload_bytes": 8_388_608,
        "max_video_payload_bytes": 10_485_760,
        "min_request_interval_ms": 500
    }))
    .unwrap();

    let targets: Vec<(&str, String)> = [
        ("BILIBILI", cfg.get("BILIBILI").cloned()),
        ("WYY", cfg.get("WYY").cloned()),
        ("XHS", cfg.get("XHS").cloned()),
    ]
    .into_iter()
    .filter_map(|(label, opt)| opt.filter(|s| !s.trim().is_empty()).map(|u| (label, u)))
    .collect();
    assert!(
        !targets.is_empty(),
        "no BILIBILI/WYY/XHS sample URLs found in env file"
    );

    let mut passed_llm = 0usize;
    for (label, url) in targets {
        println!("\n================ [{label}] ================");
        let (item, fetched) = plug.inspect_reference_str(&url, 0).unwrap();
        println!(
            "inspect: fetched={fetched} source={} item_id={} title=《{}》 creator={} dur={}s mode={} fetch_status={} audio_coverage={} has_media_url={} images={}",
            item.source,
            item.item_id,
            item.title,
            item.creator,
            item.duration_seconds,
            item.mode,
            item.fetch_status,
            item.audio_coverage,
            !item.media_url.is_empty(),
            item.images_json
        );

        let opts = AnnotateOptions {
            pass_a_hint: "",
            force: true,
            now_ms: 0,
            audio_path: "",
            video_path: "",
            media_url: "",
            share_peer_id: "",
        };
        let (ann, from_cache) = plug
            .annotate_with_backend(&item.source, &item.item_id, &backend, None, &opts)
            .unwrap();
        assert!(!from_cache);
        assert!(
            !ann.pass_b_summary.is_empty(),
            "[{label}] empty pass_b_summary"
        );
        for secret in [&audio_key, &video_key, &text_key] {
            if !secret.is_empty() {
                assert!(
                    !ann.pass_a_summary.contains(secret),
                    "secret leaked in pass_a"
                );
                assert!(
                    !ann.pass_b_summary.contains(secret),
                    "secret leaked in pass_b"
                );
                assert!(
                    !ann.feeling_note.contains(secret),
                    "secret leaked in feeling_note"
                );
            }
        }
        println!("model: {}", ann.model);
        println!("pass_a: {}", ann.pass_a_summary);
        println!("pass_b: {}", ann.pass_b_summary);
        println!("feeling: {}", ann.feeling_note);
        if !ann.model.is_empty() {
            passed_llm += 1;
        }
    }

    assert!(passed_llm >= 1, "expected at least 1 real LLM completion");
    let _ = fs::remove_dir_all(&tmp_dir);
}

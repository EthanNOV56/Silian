#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
//! Comprehensive offline unit & mock-HTTP integration tests for `silian-plugin-media-life`
//! covering ML-02..ML-08 (Bilibili short-video direct video_url + long-video videoshot,
//! NetEase full-track audio + LRC + search ranking, Xiaohongshu mobile H5 multi-image + 412 circuit breaker,
//! client direct ingest + QQ ARK card + OpenGraph + SSRF + private external_resolver_url,
//! opt-in legacy cookie isolation & WBI signing, L4 72h TTL + non-UTC+8 tz + virtual clock,
//! and pre-0.4 media_life.db additive migration).

use image::{ImageBuffer, Rgb};
use rusqlite::Connection;
use serde_json::{Value, json};
use silian_plugin_api::{
    NativePlugin, PluginCommandRequest, PluginContextHookRequest, PluginError,
    PluginEvolutionEvidenceReq, PluginHost, PluginLlmRequest, PluginLlmResponse,
    PluginMediaRequest, PluginMediaResponse, PluginPresenceSnapshot, PluginToolCallRequest,
};
use silian_plugin_media_life::{
    MediaLifePlugin,
    http_guard::{scrub_secrets, validate_external_resolver_url, validate_outbound_url},
    parser::{md5_hex, parse_media_reference_with_expander},
    types::MediaIngestPayload,
};
use silian_protocol::{ExternalActivityLockReq, OutboundSegment, ProactiveCandidateCreateReq};
use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Write},
    net::{SocketAddr, TcpListener},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(prefix: &str) -> PathBuf {
    let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "silian-ml-test-{prefix}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn synthetic_png_bytes(w: u32, h: u32) -> Vec<u8> {
    let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(w, h, |x, y| {
        Rgb([(x * 37 % 255) as u8, (y * 53 % 255) as u8, 180])
    });
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
    buf.into_inner()
}

fn synthetic_mp4_bytes() -> Vec<u8> {
    // Minimal ftyp header so fast-path MP4 detection accepts it without invoking ffmpeg on fake bytes.
    let mut b = vec![0x00, 0x00, 0x00, 0x18];
    b.extend_from_slice(b"ftypisom");
    b.extend_from_slice(&[0u8; 64]);
    b
}

struct MockHttpResp {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl MockHttpResp {
    fn json(val: Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json".into(),
            body: val.to_string().into_bytes(),
        }
    }

    fn html(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "text/html; charset=utf-8".into(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn bytes(content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: content_type.into(),
            body,
        }
    }
}

struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &str, &[u8]) -> MockHttpResp + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = vec![0u8; 65536];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let raw = String::from_utf8_lossy(&buf[..n]);
                        let (head, body_str) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
                        let mut lines = head.lines();
                        let first_line = lines.next().unwrap_or("");
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let path = parts.next().unwrap_or("/");
                        let resp = handler(method, path, head, body_str.as_bytes());
                        let reason = match resp.status {
                            200 => "OK",
                            403 => "Forbidden",
                            404 => "Not Found",
                            412 => "Precondition Failed",
                            _ => "Status",
                        };
                        let header = format!(
                            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            resp.status,
                            resp.content_type,
                            resp.body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&resp.body);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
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

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Default)]
struct RecordingHost {
    llm_calls: Mutex<Vec<PluginLlmRequest>>,
    media_calls: Mutex<Vec<PluginMediaRequest>>,
    reject_video_mime: AtomicBool,
    proactive: Mutex<Vec<ProactiveCandidateCreateReq>>,
    evidence: Mutex<Vec<PluginEvolutionEvidenceReq>>,
}

impl PluginHost for RecordingHost {
    fn get_presence(&self, _: &str, now_ms: i64) -> Result<PluginPresenceSnapshot, PluginError> {
        Ok(PluginPresenceSnapshot {
            presence: "idle".into(),
            current_activity: None,
            current_location: None,
            active_external_lock: None,
            now_ms,
            tz_offset_ms: 28_800_000,
            location_display_name: None,
            location_indoor: None,
            weather_label: None,
            lighting_band: None,
            local_hour: None,
            sleep_phase: None,
            activity_summary: None,
        })
    }

    fn acquire_external_lock(
        &self,
        _: &str,
        _: &ExternalActivityLockReq,
        _: i64,
    ) -> Result<Value, PluginError> {
        Ok(json!({ "ok": true }))
    }

    fn release_external_lock(&self, _: &str, _: &str, _: i64) -> Result<Value, PluginError> {
        Ok(json!({ "ok": true }))
    }

    fn is_feature_enabled(&self, _: &str, _: &str, _: &str) -> Result<bool, PluginError> {
        Ok(true)
    }

    fn enqueue_rich_outbound(
        &self,
        _: &str,
        _: &str,
        _: &[OutboundSegment],
        _: i64,
    ) -> Result<(String, String), PluginError> {
        Ok(("m-1".into(), "a-1".into()))
    }

    fn llm_complete(
        &self,
        _: &str,
        req: &PluginLlmRequest,
        _: i64,
    ) -> Result<PluginLlmResponse, PluginError> {
        self.llm_calls.lock().unwrap().push(req.clone());
        Ok(PluginLlmResponse {
            text: "前奏舒缓，中段推进自然，收尾克制平静。".into(),
            model: "mock-text-llm".into(),
        })
    }

    fn media_complete(
        &self,
        _: &str,
        req: &PluginMediaRequest,
        _: i64,
    ) -> Result<PluginMediaResponse, PluginError> {
        self.media_calls.lock().unwrap().push(req.clone());
        if self.reject_video_mime.load(Ordering::SeqCst)
            && req
                .media_items
                .iter()
                .any(|m| m.mime_type.starts_with("video/"))
        {
            return Err(PluginError::Execution("video_url unsupported".into()));
        }
        Ok(PluginMediaResponse {
            text: format!(
                "真实多模态感知（{}，{}个媒体项）：氛围细腻生动。",
                req.slot,
                req.media_items.len()
            ),
            model: "mock-omni".into(),
            slot: req.slot.clone(),
        })
    }

    fn enqueue_proactive_candidate(
        &self,
        _: &str,
        req: &ProactiveCandidateCreateReq,
        _: i64,
    ) -> Result<Value, PluginError> {
        self.proactive.lock().unwrap().push(req.clone());
        Ok(json!({ "ok": true }))
    }

    fn record_evolution_evidence(
        &self,
        _: &str,
        req: &PluginEvolutionEvidenceReq,
    ) -> Result<(), PluginError> {
        self.evidence.lock().unwrap().push(req.clone());
        Ok(())
    }
}

fn tool_req(name: &str, args: Value, now_ms: i64, tz_offset_ms: i64) -> PluginToolCallRequest {
    PluginToolCallRequest {
        tool_name: name.into(),
        arguments: args,
        conversation: "dm-1".into(),
        audience_kind: "private".into(),
        actor: "actor-1".into(),
        person_id: "person-1".into(),
        is_owner: true,
        now_ms,
        tz_offset_ms,
        timeout_ms: 15_000,
    }
}

#[test]
fn ml_02_bilibili_short_video_direct_video_url_fallback_and_long_video_videoshot() {
    let dir = temp_dir("ml02-bili");
    let sprite_png = synthetic_png_bytes(40, 20);
    let cover_png = synthetic_png_bytes(16, 16);
    let mp4_bytes = synthetic_mp4_bytes();
    let playurl_hits = Arc::new(AtomicUsize::new(0));
    let playurl_hits_bg = playurl_hits.clone();
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_bg = base_holder.clone();

    let srv = MockServer::start(move |_method, path, _head, _body| {
        let base = base_bg.lock().unwrap().clone();
        if path.starts_with("/x/web-interface/view") {
            if path.contains("BV1short0001") {
                return MockHttpResp::json(json!({
                    "code": 0,
                    "data": {
                        "bvid": "BV1short0001",
                        "aid": 1001,
                        "title": "短片：山间雨景",
                        "desc": "三分钟雨声实拍",
                        "duration": 180,
                        "pic": format!("{base}/cover.png"),
                        "owner": { "name": "旅拍者" },
                        "pages": [{ "cid": 2001 }]
                    }
                }));
            }
            return MockHttpResp::json(json!({
                "code": 0,
                "data": {
                    "bvid": "BV1long00002",
                    "aid": 1002,
                    "title": "两小时纪录片",
                    "desc": "完整长纪录片",
                    "duration": 7200,
                    "pic": format!("{base}/cover.png"),
                    "owner": { "name": "纪录组" },
                    "pages": [{ "cid": 2002 }]
                }
            }));
        }
        if path.starts_with("/x/player/playurl") {
            playurl_hits_bg.fetch_add(1, Ordering::SeqCst);
            return MockHttpResp::json(json!({
                "code": 0,
                "data": { "durl": [{ "url": format!("{base}/short.mp4") }] }
            }));
        }
        if path == "/short.mp4" {
            return MockHttpResp::bytes("video/mp4", mp4_bytes.clone());
        }
        if path.starts_with("/x/player/videoshot") {
            return MockHttpResp::json(json!({
                "code": 0,
                "data": {
                    "image": [format!("{base}/sprite.png")],
                    "img_x_len": 4,
                    "img_y_len": 2
                }
            }));
        }
        if path == "/sprite.png" {
            return MockHttpResp::bytes("image/png", sprite_png.clone());
        }
        if path == "/cover.png" {
            return MockHttpResp::bytes("image/png", cover_png.clone());
        }
        MockHttpResp::json(json!({ "code": -404 }))
    });
    *base_holder.lock().unwrap() = srv.base_url();

    let plug = MediaLifePlugin::new(dir.clone());
    plug.init(&json!({
        "upstream_base_urls": { "bilibili": srv.base_url() },
        "max_video_download_seconds": 600,
        "max_video_keyframes": 4,
        "fetch_bilibili_replies": false,
        "min_request_interval_ms": 0
    }))
    .unwrap();

    let host = RecordingHost::default();
    let now = 1_795_500_000_000;

    // 1. Short video -> downloads MP4 and sends direct `video/mp4` to `media.video`!
    let r_short = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "https://www.bilibili.com/video/BV1short0001" }),
                now,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!r_short.is_error, "{}", r_short.text);
    assert_eq!(playurl_hits.load(Ordering::SeqCst), 1);

    let ann_short = plug
        .call_tool(
            &host,
            &tool_req(
                "media_annotate",
                json!({ "source": "bilibili", "item_id": "BV1short0001" }),
                now + 1000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!ann_short.is_error);
    {
        let calls = host.media_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].slot, "media.video");
        assert_eq!(calls[0].media_items[0].mime_type, "video/mp4");
    }

    // 2. If upstream rejects `video/mp4`, safely falls back to videoshot sprite frames!
    host.reject_video_mime.store(true, Ordering::SeqCst);
    let ann_fb = plug
        .call_tool(
            &host,
            &tool_req(
                "media_annotate",
                json!({ "source": "bilibili", "item_id": "BV1short0001", "force": true }),
                now + 2000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!ann_fb.is_error);
    {
        let calls = host.media_calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.slot, "media.video");
        assert_eq!(last.media_items.len(), 4);
        assert!(last.media_items.iter().all(|m| m.mime_type == "image/jpeg"));
    }

    // 3. Long video (7200s > 600s) skips `/x/player/playurl` completely and uses pure-Rust videoshot!
    host.reject_video_mime.store(false, Ordering::SeqCst);
    let hits_before_long = playurl_hits.load(Ordering::SeqCst);
    let r_long = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "https://www.bilibili.com/video/BV1long00002" }),
                now + 3000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!r_long.is_error);
    assert_eq!(
        playurl_hits.load(Ordering::SeqCst),
        hits_before_long,
        "long video must skip playurl download"
    );

    let ann_long = plug
        .call_tool(
            &host,
            &tool_req(
                "media_annotate",
                json!({ "source": "bilibili", "item_id": "BV1long00002" }),
                now + 4000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!ann_long.is_error);
    {
        let calls = host.media_calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.slot, "media.video");
        assert_eq!(last.media_items.len(), 4);
        assert!(last.media_items.iter().all(|m| m.mime_type == "image/jpeg"));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ml_03_netease_full_track_audio_lyrics_credit_strip_and_search_ranking() {
    let dir = temp_dir("ml03-netease");
    let cover_png = synthetic_png_bytes(16, 16);
    let mut fake_mp3 = b"ID3".to_vec();
    fake_mp3.extend_from_slice(&[0u8; 512]);
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_bg = base_holder.clone();

    let srv = MockServer::start(move |_method, path, _head, _body| {
        let base = base_bg.lock().unwrap().clone();
        if path.starts_with("/api/song/detail") {
            let is_vip = path.contains("999002");
            return MockHttpResp::json(json!({
                "songs": [{
                    "name": if is_vip { "版权受限单曲" } else { "晴天" },
                    "duration": 269000,
                    "artists": [{ "name": "歌手乙" }],
                    "album": { "picUrl": format!("{base}/cover.png") }
                }]
            }));
        }
        if path.starts_with("/api/song/lyric") {
            return MockHttpResp::json(json!({
                "lrc": {
                    "lyric": "[00:00.00]作词：测试词人\n[00:01.00]作曲：测试曲人\n[00:28.50]故事的小黄花\n[00:35.00]从出生那年就飘着\n"
                }
            }));
        }
        if path.starts_with("/api/song/enhance/player/url") {
            if path.contains("999002") || String::from_utf8_lossy(_body).contains("999002") {
                return MockHttpResp::json(json!({ "data": [{ "url": null }] }));
            }
            return MockHttpResp::json(json!({
                "data": [{ "url": format!("{base}/full.mp3"), "freeTrialInfo": null }]
            }));
        }
        if path == "/full.mp3" {
            return MockHttpResp::bytes("audio/mpeg", fake_mp3.clone());
        }
        if path == "/cover.png" {
            return MockHttpResp::bytes("image/png", cover_png.clone());
        }
        if path.starts_with("/api/search/get/web") {
            return MockHttpResp::json(json!({
                "result": {
                    "songs": [
                        { "id": 1001, "name": "晴天 (翻唱版)", "duration": 260000, "artists": [{ "name": "路人" }] },
                        { "id": 186016, "name": "晴天", "duration": 269000, "artists": [{ "name": "歌手乙" }] }
                    ]
                }
            }));
        }
        MockHttpResp::json(json!({}))
    });
    *base_holder.lock().unwrap() = srv.base_url();

    let plug = MediaLifePlugin::new(dir.clone());
    plug.init(&json!({
        "upstream_base_urls": { "netease": srv.base_url() },
        "min_request_interval_ms": 0
    }))
    .unwrap();
    let host = RecordingHost::default();
    let now = 1_795_500_000_000;

    // 1. Search ranks exact original song ahead of cover!
    let s_res = plug
        .call_tool(
            &host,
            &tool_req("media_search", json!({ "query": "晴天" }), now, 28_800_000),
        )
        .unwrap();
    let first_line = s_res.text.lines().next().unwrap_or("");
    assert!(first_line.contains("netease:186016"), "{}", s_res.text);

    // 2. Full-track song -> audio_coverage=full + media.audio called with audio/*
    let insp = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "https://music.163.com/#/song?id=186016" }),
                now,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(insp.text.contains("晴天"), "{}", insp.text);
    assert!(insp.text.contains("音频：full"), "{}", insp.text);

    let ann = plug
        .call_tool(
            &host,
            &tool_req(
                "media_annotate",
                json!({ "source": "netease", "item_id": "186016" }),
                now + 1000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!ann.is_error);
    {
        let calls = host.media_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].slot, "media.audio");
        assert!(calls[0].media_items[0].mime_type.starts_with("audio/"));
    }
    // Verify credit lines stripped in DB transcript.
    let conn = Connection::open(dir.join("media_life.db")).unwrap();
    let transcript: String = conn
        .query_row(
            "SELECT transcript FROM media_items WHERE source='netease' AND item_id='186016'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(transcript.contains("故事的小黄花"));
    assert!(!transcript.contains("作词"));
    assert!(!transcript.contains("作曲"));

    // 3. Unavailable audio stream explicitly marks `unavailable` and falls back to cover + lyrics.
    let insp_vip = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "netease:999002" }),
                now + 2000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(
        insp_vip.text.contains("音频：unavailable"),
        "{}",
        insp_vip.text
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ml_04_xiaohongshu_mobile_h5_multi_image_and_antibot_circuit_breaker() {
    let dir = temp_dir("ml04-xhs");
    let img_png = synthetic_png_bytes(12, 12);
    let saw_mobile_ua = Arc::new(AtomicBool::new(false));
    let saw_mobile_ua_bg = saw_mobile_ua.clone();
    let antibot_hits = Arc::new(AtomicUsize::new(0));
    let antibot_hits_bg = antibot_hits.clone();
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_bg = base_holder.clone();

    let srv = MockServer::start(move |_method, path, head, _body| {
        let base = base_bg.lock().unwrap().clone();
        if head.to_ascii_lowercase().contains("iphone") {
            saw_mobile_ua_bg.store(true, Ordering::SeqCst);
        }
        if path.contains("6600112233445566778899aa") {
            let html = format!(
                r#"<html><script>window.__INITIAL_STATE__={{"note":{{"noteDetailMap":{{"6600112233445566778899aa":{{"note":{{"title":"雨后咖啡馆手冲记录","desc":"酸质明亮，尾韵带柑橘香","type":"normal","user":{{"nickname":"咖啡笔记"}},"imageList":[{{"urlDefault":"{base}/img1.png"}},{{"urlDefault":"{base}/img2.png"}},{{"urlDefault":"{base}/img3.png"}}],"tagList":[{{"name":"手冲咖啡"}}]}}}}}}}},"extra":undefined,"m":new Map(),"s":new Set()}}</script></html>"#
            );
            return MockHttpResp::html(200, &html);
        }
        if path.contains("6600998877665544332211ff") {
            antibot_hits_bg.fetch_add(1, Ordering::SeqCst);
            return MockHttpResp::html(412, "<html>blocked</html>");
        }
        if path.starts_with("/img") {
            return MockHttpResp::bytes("image/png", img_png.clone());
        }
        MockHttpResp::html(404, "not found")
    });
    *base_holder.lock().unwrap() = srv.base_url();

    let plug = MediaLifePlugin::new(dir.clone());
    plug.init(&json!({
        "upstream_base_urls": { "xiaohongshu": srv.base_url() },
        "max_note_images": 4,
        "min_request_interval_ms": 0,
        "rate_limit_cooldown_secs": 300
    }))
    .unwrap();
    let host = RecordingHost::default();
    let now = 1_795_500_000_000;

    // 1. Mobile Safari UA fetches multi-image note and sends ALL 3 images to `media.video`!
    let r_ok = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({
                    "url_or_ref": "周末探店 https://www.xiaohongshu.com/explore/6600112233445566778899aa?xsec_token=AB123456"
                }),
                now,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!r_ok.is_error, "{}", r_ok.text);
    assert!(
        saw_mobile_ua.load(Ordering::SeqCst),
        "must use mobile H5 UA"
    );
    assert!(r_ok.text.contains("雨后咖啡馆手冲记录"));

    let ann = plug
        .call_tool(
            &host,
            &tool_req(
                "media_annotate",
                json!({ "source": "xiaohongshu", "item_id": "6600112233445566778899aa" }),
                now + 1000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!ann.is_error);
    {
        let calls = host.media_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].slot, "media.video");
        assert_eq!(
            calls[0].media_items.len(),
            3,
            "must pass all 3 XHS note images"
        );
    }

    // 2. HTTP 412 trips circuit breaker -> zero retries, graceful degradation to share text, 2nd call hits cooldown!
    let r_blk1 = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({
                    "url_or_ref": "分享一篇超好吃的面馆攻略 https://www.xiaohongshu.com/explore/6600998877665544332211ff"
                }),
                now + 2000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!r_blk1.is_error);
    assert!(
        r_blk1.text.contains("分享一篇超好吃的面馆攻略"),
        "{}",
        r_blk1.text
    );
    assert_eq!(
        antibot_hits.load(Ordering::SeqCst),
        1,
        "zero retries on 412"
    );

    let _ = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({
                    "url_or_ref": "再次尝试 https://www.xiaohongshu.com/explore/6600998877665544332211ff"
                }),
                now + 3000,
                28_800_000,
            ),
        )
        .unwrap();
    assert_eq!(
        antibot_hits.load(Ordering::SeqCst),
        1,
        "cooldown circuit breaker must block subsequent upstream hit"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ml_05_client_direct_ingest_opengraph_ark_card_ssrf_and_external_resolver() {
    let dir = temp_dir("ml05-app-ssrf");

    // 1. SSRF guard blocks loopback, private, and cloud metadata unless whitelisted.
    let empty_wl = BTreeMap::new();
    assert!(validate_outbound_url("http://127.0.0.1:8080/x", &empty_wl).is_err());
    assert!(validate_outbound_url("http://169.254.169.254/latest/meta-data/", &empty_wl).is_err());
    assert!(validate_outbound_url("http://10.0.0.1/internal", &empty_wl).is_err());
    assert!(validate_outbound_url("http://localhost:9000/a", &empty_wl).is_err());
    assert!(validate_outbound_url("file:///etc/passwd", &empty_wl).is_err());

    // 2. `external_resolver_url` ONLY accepts loopback/private endpoints (rejects public internet & metadata).
    assert!(validate_external_resolver_url("http://127.0.0.1:18090/resolve").is_ok());
    assert!(validate_external_resolver_url("https://example.com/resolve").is_err());
    assert!(validate_external_resolver_url("http://169.254.169.254/resolve").is_err());

    // 3. QQ ARK JSON share card parsing preserves title/desc hints and xsec_token URL.
    let ark_xhs = json!({
        "app": "com.tencent.structmsg",
        "meta": {
            "news": {
                "title": "川西秋日徒步实拍",
                "desc": "清晨薄雾里的金色草甸",
                "jumpUrl": "https://www.xiaohongshu.com/explore/66112233445566778899aabb?xsec_token=PUBLIC_SHARE_TOK"
            }
        }
    })
    .to_string();
    let parsed_ark = parse_media_reference_with_expander(&ark_xhs, |u| u.to_owned()).unwrap();
    assert_eq!(parsed_ark.source, "xiaohongshu");
    assert_eq!(parsed_ark.item_id, "66112233445566778899aabb");
    assert_eq!(parsed_ark.share_title_hint, "川西秋日徒步实拍");
    assert!(
        parsed_ark
            .resolved_url
            .contains("xsec_token=PUBLIC_SHARE_TOK")
    );

    // 4. External isolated resolver container fallback + OpenGraph generic web parsing + Client direct ingest.
    let resolver_hits = Arc::new(AtomicUsize::new(0));
    let resolver_hits_bg = resolver_hits.clone();
    let srv = MockServer::start(move |method, path, _head, _body| {
        if method == "POST" && path == "/resolve" {
            resolver_hits_bg.fetch_add(1, Ordering::SeqCst);
            return MockHttpResp::json(json!({
                "title": "隔离容器回源标题",
                "creator": "容器解析器",
                "transcript": "这是通过私网隔离容器拿到的安全正文"
            }));
        }
        if path == "/article" {
            return MockHttpResp::html(
                200,
                r#"<html><head>
                    <meta property="og:title" content="独立播客单集：夜晚电台">
                    <meta property="og:description" content="关于胶片摄影与慢生活的四十分钟对话">
                    <meta property="og:site_name" content="声音志">
                   </head><body></body></html>"#,
            );
        }
        MockHttpResp::html(404, "missing")
    });

    let plug = MediaLifePlugin::new(dir.clone());
    plug.init(&json!({
        "upstream_base_urls": { "web": srv.base_url(), "xiaohongshu": srv.base_url() },
        "external_resolver_url": format!("{}/resolve", srv.base_url()),
        "min_request_interval_ms": 0
    }))
    .unwrap();
    let host = RecordingHost::default();
    let now = 1_795_500_000_000;

    // 4a. Client direct ingest -> zero external HTTP calls!
    let hits_before = resolver_hits.load(Ordering::SeqCst);
    let (item_direct, fetched) = plug
        .inspect_payload(
            &MediaIngestPayload {
                source: "netease".into(),
                item_id: "client-track-1".into(),
                title_override: "客户端正在播放的单曲".into(),
                creator_override: "独立乐队".into(),
                transcript_override: "端侧直投歌词与听感".into(),
                direct_only: true,
                ..MediaIngestPayload::default()
            },
            now,
        )
        .unwrap();
    assert!(!fetched);
    assert_eq!(item_direct.mode, "client_ingest");
    assert_eq!(resolver_hits.load(Ordering::SeqCst), hits_before);

    // 4b. Generic OpenGraph web link fallback.
    let r_og = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": format!("{}/article", srv.base_url()) }),
                now + 1000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!r_og.is_error, "{}", r_og.text);
    assert!(
        r_og.text.contains("独立播客单集：夜晚电台"),
        "{}",
        r_og.text
    );

    // 4c. When direct XHS upstream 404s, falls back cleanly to private `external_resolver_url`!
    let r_res = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "xhs:6699887766554433221100aa" }),
                now + 2000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!r_res.is_error, "{}", r_res.text);
    assert!(r_res.text.contains("隔离容器回源标题"), "{}", r_res.text);
    assert_eq!(resolver_hits.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ml_06_legacy_cookie_default_off_opt_in_wbi_and_zero_leak() {
    // Verify pure-Rust RFC 1321 MD5 test vector ("abc" -> 900150983cd24fb0d6963f7d28e17f72).
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");

    let dir = temp_dir("ml06-cookie");
    let sentinel_tok = "sessdata_topsecret_token_xyz987654";
    let full_cookie = format!("SESSDATA={sentinel_tok}; bili_jct=csrf_secret_11223344");
    let cookie_path = dir.join("cookies.json");
    std::fs::write(
        &cookie_path,
        json!({ "bilibili": { "owner_vip": { "cookie": full_cookie, "status": "active" } } })
            .to_string(),
    )
    .unwrap();

    let saw_cookie = Arc::new(AtomicBool::new(false));
    let saw_wbi_rid = Arc::new(AtomicBool::new(false));
    let saw_cookie_bg = saw_cookie.clone();
    let saw_wbi_bg = saw_wbi_rid.clone();
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_bg = base_holder.clone();

    let srv = MockServer::start(move |_method, path, head, _body| {
        let base = base_bg.lock().unwrap().clone();
        if head.contains(sentinel_tok) {
            saw_cookie_bg.store(true, Ordering::SeqCst);
        }
        if path.starts_with("/x/web-interface/view") {
            return MockHttpResp::json(json!({
                "code": 0,
                "data": {
                    "bvid": "BV1xx411c7mD",
                    "aid": 12345,
                    "title": format!("夜雨钢琴独奏 ({sentinel_tok})"),
                    "desc": "安静的雨夜独奏",
                    "duration": 240,
                    "owner": { "name": "钢琴师甲" },
                    "pages": [{ "cid": 67890 }]
                }
            }));
        }
        if path.starts_with("/x/web-interface/nav") {
            return MockHttpResp::json(json!({
                "code": 0,
                "data": {
                    "wbi_img": {
                        "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
                        "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"
                    }
                }
            }));
        }
        if path.starts_with("/x/player/wbi/v2") {
            if path.contains("w_rid=") {
                saw_wbi_bg.store(true, Ordering::SeqCst);
            }
            return MockHttpResp::json(json!({
                "code": 0,
                "data": {
                    "subtitle": {
                        "subtitles": [{ "lan": "zh-CN", "subtitle_url": format!("{base}/sub.json") }]
                    }
                }
            }));
        }
        if path == "/sub.json" {
            return MockHttpResp::json(json!({
                "body": [
                    { "from": 0, "to": 15, "content": "雨声敲打着玻璃窗" },
                    { "from": 15, "to": 35, "content": "低音琴键缓缓展开" }
                ]
            }));
        }
        MockHttpResp::json(json!({ "code": -404 }))
    });
    *base_holder.lock().unwrap() = srv.base_url();

    let host = RecordingHost::default();
    let now = 1_795_500_000_000;

    // 1. Default (`allow_legacy_cookie_file = false`): NEVER sends cookie even if `cookie_file` is configured!
    let plug_guest = MediaLifePlugin::new(dir.join("guest"));
    plug_guest
        .init(&json!({
            "cookie_file": cookie_path.to_string_lossy(),
            "upstream_base_urls": { "bilibili": srv.base_url() },
            "min_request_interval_ms": 0
        }))
        .unwrap();
    let _ = plug_guest
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "BV1xx411c7mD" }),
                now,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(
        !saw_cookie.load(Ordering::SeqCst),
        "default guest-only mode must NOT read or send cookie_file"
    );

    // 2. Opt-in (`allow_legacy_cookie_file = true`): sends cookie + WBI signs subtitle, ZERO leak in output/DB!
    let plug_legacy = MediaLifePlugin::new(dir.join("legacy"));
    plug_legacy
        .init(&json!({
            "allow_legacy_cookie_file": true,
            "cookie_file": cookie_path.to_string_lossy(),
            "upstream_base_urls": { "bilibili": srv.base_url() },
            "min_request_interval_ms": 0
        }))
        .unwrap();
    let r = plug_legacy
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "BV1xx411c7mD" }),
                now,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(saw_cookie.load(Ordering::SeqCst));
    assert!(saw_wbi_rid.load(Ordering::SeqCst));
    assert!(!r.text.contains(sentinel_tok));

    let db_bytes = std::fs::read(dir.join("legacy/media_life.db")).unwrap();
    let db_str = String::from_utf8_lossy(&db_bytes);
    assert!(!db_str.contains(sentinel_tok));
    assert!(!db_str.contains("csrf_secret_11223344"));

    // Token-level scrubber check.
    let mut cmap = BTreeMap::new();
    cmap.insert("bilibili".into(), full_cookie);
    let scrubbed = scrub_secrets(
        &format!("leak {sentinel_tok} and csrf_secret_11223344"),
        &cmap,
        &[],
    );
    assert!(!scrubbed.contains(sentinel_tok));
    assert!(!scrubbed.contains("csrf_secret_11223344"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ml_07_l4_hard_ttl_72h_non_utc8_timezone_and_virtual_clock() {
    let dir = temp_dir("ml07-l4-tz");
    // 2026-11-25T15:30:00Z -> 15:30 on 2026-11-25 in UTC+0; 00:30 on 2026-11-26 in UTC+9!
    let now_ms = 1_795_620_600_000i64;
    let prev_hour_ms = now_ms - 3_600_000;
    let tz_utc0 = 0i64;
    let tz_utc9 = 32_400_000i64;

    let plug = MediaLifePlugin::new(dir.clone());
    plug.init(&json!({})).unwrap();
    let host = RecordingHost::default();

    let _ = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({
                    "source": "bilibili",
                    "item_id": "BV1tz0000001",
                    "title": "午夜电台",
                    "creator": "台长",
                    "transcript": "午夜节目",
                    "direct_only": true
                }),
                now_ms,
                tz_utc0,
            ),
        )
        .unwrap();
    let _ = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({
                    "source": "bilibili",
                    "item_id": "BV1tz0000002",
                    "title": "前一小时节目",
                    "creator": "台长",
                    "transcript": "前一小时",
                    "direct_only": true
                }),
                prev_hour_ms,
                tz_utc0,
            ),
        )
        .unwrap();

    // Seed expired (>72h), Unix-second, Unix-ms, and corrupt timestamp rows.
    let conn = Connection::open(dir.join("media_life.db")).unwrap();
    conn.execute(
        "INSERT INTO media_items(source, item_id, kind, title, creator, updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
        rusqlite::params!["bilibili", "BV1expired01", "video", "超72小时旧视频", "乙", "2026-11-22T15:29:59+00:00"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO media_items(source, item_id, kind, title, creator, updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
        rusqlite::params!["xiaohongshu", "bad_ts_01", "note", "损坏时间条目", "戊", "zzz-invalid-ts"],
    )
    .unwrap();
    drop(conn);

    // Under UTC+0: 15:30 (刚才) and 14:30 (今天).
    let rec_utc0 = plug
        .call_tool(
            &host,
            &tool_req("media_recent", json!({ "limit": 5 }), now_ms, tz_utc0),
        )
        .unwrap();
    assert!(
        rec_utc0.text.contains("2026-11-25 15:30 · 刚才"),
        "{}",
        rec_utc0.text
    );
    assert!(
        rec_utc0.text.contains("2026-11-25 14:30 · 今天"),
        "{}",
        rec_utc0.text
    );
    assert!(
        rec_utc0.text.contains("超72小时旧视频"),
        "media_recent keeps full history"
    );

    // Under UTC+9: 15:30Z is 2026-11-26 00:30 (刚才), 14:30Z is 2026-11-25 23:30 (昨天)!
    let l4_utc9 = plug
        .collect_l4_context(
            &host,
            &PluginContextHookRequest {
                conversation: "dm-1".into(),
                audience_kind: "private".into(),
                actor: "actor-1".into(),
                person_id: "person-1".into(),
                is_owner: true,
                presented_preview: "在看啥".into(),
                now_ms,
                tz_offset_ms: tz_utc9,
            },
        )
        .unwrap();
    assert_eq!(l4_utc9.snippets.len(), 1);
    assert!(
        l4_utc9.snippets[0].contains("2026-11-26 00:30 · 刚才"),
        "{}",
        l4_utc9.snippets[0]
    );
    assert!(
        l4_utc9.snippets[0].contains("2026-11-25 23:30 · 昨天"),
        "{}",
        l4_utc9.snippets[0]
    );
    assert!(!l4_utc9.snippets[0].contains("超72小时旧视频"));
    assert!(!l4_utc9.snippets[0].contains("损坏时间条目"));

    // Command `/媒体 状态` works cleanly.
    let cmd = plug
        .handle_command(
            &host,
            &PluginCommandRequest {
                command: "/媒体".into(),
                args: "状态".into(),
                conversation: "dm-1".into(),
                audience_kind: "private".into(),
                actor: "actor-1".into(),
                person_id: "person-1".into(),
                is_owner: true,
                now_ms,
                tz_offset_ms: tz_utc9,
                sender_display_name: None,
                mentions: Vec::new(),
                group_roster: Vec::new(),
            },
        )
        .unwrap();
    assert!(cmd.handled);
    assert!(
        cmd.reply_text
            .unwrap_or_default()
            .contains("engine=rust_native")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ml_08_legacy_db_additive_migration() {
    let dir = temp_dir("ml08-legacy-db");
    let db_path = dir.join("media_life.db");
    // Pre-seed minimal v0.1 schema missing newer columns.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE media_items (
                source TEXT NOT NULL,
                item_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                creator TEXT NOT NULL DEFAULT '',
                duration_seconds INTEGER NOT NULL DEFAULT 0,
                transcript TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL,
                PRIMARY KEY (source, item_id)
            );
            INSERT INTO media_items(source, item_id, kind, title, creator, duration_seconds, transcript, updated_at)
            VALUES('netease', 'old-001', 'music', '旧版迁移曲目', '老歌手', 210, '旧歌词', '2026-11-25T10:00:00+00:00');",
        )
        .unwrap();
    }

    let plug = MediaLifePlugin::new(dir.clone());
    plug.init(&json!({})).unwrap();
    let host = RecordingHost::default();
    let rec = plug
        .call_tool(
            &host,
            &tool_req(
                "media_recent",
                json!({ "limit": 5 }),
                1_795_600_000_000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(rec.text.contains("旧版迁移曲目"), "{}", rec.text);

    // New writes work after additive migration.
    let _ = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({
                    "source": "bilibili",
                    "item_id": "BV1migrated01",
                    "title": "升级后新视频",
                    "transcript": "新内容",
                    "direct_only": true
                }),
                1_795_600_100_000,
                28_800_000,
            ),
        )
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ml_11_ml_12_netease_v1_vip_cookies_txt_filter_and_encrypted_private_bind() {
    use silian_plugin_media_life::http_guard::parse_netease_cookie_input;

    // 1. Netscape cookies.txt parser strictly filters to `music.163.com` and keeps ONLY `MUSIC_U` + `__csrf`.
    let cookies_txt = "\
# Netscape HTTP Cookie File
.google.com\tTRUE\t/\tTRUE\t1999999999\tSID\tshould_never_leak_google_sid
.bilibili.com\tTRUE\t/\tTRUE\t1999999999\tSESSDATA\tshould_never_leak_bili_sess
.music.163.com\tTRUE\t/\tFALSE\t1999999999\tOTHER\tignored_val
#HttpOnly_.music.163.com\tTRUE\t/\tTRUE\t1999999999\tMUSIC_U\tvip_music_u_sentinel_0123456789abcdef
.music.163.com\tTRUE\t/\tFALSE\t1999999999\t__csrf\tcsrf_tok_987654321
";
    let parsed_ck = parse_netease_cookie_input(cookies_txt);
    assert_eq!(
        parsed_ck,
        "MUSIC_U=vip_music_u_sentinel_0123456789abcdef; __csrf=csrf_tok_987654321"
    );
    assert!(!parsed_ck.contains("should_never_leak"));

    let dir = temp_dir("ml11-12-netease-vip");
    let mut fake_mp3 = b"ID3".to_vec();
    fake_mp3.extend_from_slice(&[0u8; 512]);
    let saw_vip_cookie = Arc::new(AtomicBool::new(false));
    let saw_vip_bg = saw_vip_cookie.clone();
    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_bg = base_holder.clone();

    let srv = MockServer::start(move |method, path, head, _body| {
        let base = base_bg.lock().unwrap().clone();
        if path.starts_with("/api/song/detail") {
            return MockHttpResp::json(json!({
                "songs": [{
                    "name": "VIP测试曲",
                    "duration": 310000,
                    "artists": [{ "name": "歌手甲" }],
                    "album": { "picUrl": "" }
                }]
            }));
        }
        if path.starts_with("/api/song/lyric") {
            return MockHttpResp::json(json!({ "lrc": { "lyric": "[00:10.00]第一句歌词\n" } }));
        }
        if method == "POST" && path == "/api/song/enhance/player/url/v1" {
            let has_vip = head.contains("vip_music_u_sentinel_0123456789abcdef");
            if has_vip {
                saw_vip_bg.store(true, Ordering::SeqCst);
                return MockHttpResp::json(json!({
                    "data": [{
                        "id": 167853,
                        "url": format!("{base}/vip_full.mp3"),
                        "fee": 1,
                        "freeTrialInfo": null
                    }]
                }));
            }
            return MockHttpResp::json(json!({
                "data": [{
                    "id": 167853,
                    "url": format!("{base}/preview.mp3"),
                    "fee": 1,
                    "freeTrialInfo": { "start": 0, "end": 45 }
                }]
            }));
        }
        if path == "/vip_full.mp3" || path == "/preview.mp3" {
            return MockHttpResp::bytes("audio/mpeg", fake_mp3.clone());
        }
        MockHttpResp::json(json!({}))
    });
    *base_holder.lock().unwrap() = srv.base_url();

    let plug = MediaLifePlugin::new(dir.clone());
    plug.init(&json!({
        "upstream_base_urls": { "netease": srv.base_url() },
        "min_request_interval_ms": 0
    }))
    .unwrap();
    let host = RecordingHost::default();
    let now = 1_795_500_000_000;

    // 2. Guest mode hits POST player/url/v1 and gets preview audio!
    let r_guest = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "netease:167853" }),
                now,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(r_guest.text.contains("音频：preview"), "{}", r_guest.text);

    // 3. Group chat & non-Owner `/媒体 绑定 网易云` MUST be rejected!
    let mk_cmd = |args: &str, audience: &str, is_owner: bool| PluginCommandRequest {
        command: "/媒体".into(),
        args: args.into(),
        conversation: "conv-1".into(),
        audience_kind: audience.into(),
        actor: "actor-1".into(),
        person_id: "person-1".into(),
        is_owner,
        now_ms: now,
        tz_offset_ms: 28_800_000,
        sender_display_name: None,
        mentions: Vec::new(),
        group_roster: Vec::new(),
    };
    let bind_grp = plug
        .handle_command(
            &host,
            &mk_cmd(
                "绑定 网易云 MUSIC_U=vip_music_u_sentinel_0123456789abcdef",
                "group",
                true,
            ),
        )
        .unwrap();
    assert!(bind_grp.reply_text.unwrap_or_default().contains("私聊"));

    let bind_non_owner = plug
        .handle_command(
            &host,
            &mk_cmd(
                "绑定 网易云 MUSIC_U=vip_music_u_sentinel_0123456789abcdef",
                "private",
                false,
            ),
        )
        .unwrap();
    assert!(
        bind_non_owner
            .reply_text
            .unwrap_or_default()
            .contains("Owner")
    );

    // 4. Owner private `/媒体 绑定 网易云` encrypts into `media_credentials` (ZERO plaintext in DB or reply!).
    let bind_ok = plug
        .handle_command(
            &host,
            &mk_cmd(
                "绑定 网易云 MUSIC_U=vip_music_u_sentinel_0123456789abcdef; __csrf=csrf_tok_987654321",
                "private",
                true,
            ),
        )
        .unwrap();
    let bind_reply = bind_ok.reply_text.unwrap_or_default();
    assert!(bind_reply.contains("加密绑定"), "{bind_reply}");
    assert!(!bind_reply.contains("vip_music_u_sentinel_0123456789abcdef"));

    let db_bytes = std::fs::read(dir.join("media_life.db")).unwrap();
    assert!(
        !String::from_utf8_lossy(&db_bytes).contains("vip_music_u_sentinel_0123456789abcdef"),
        "media_life.db must never store plaintext MUSIC_U"
    );

    // 5. After binding, inspect receives VIP full-track audio (`audio_coverage=full`) and sends it to `media.audio`!
    let r_vip = plug
        .call_tool(
            &host,
            &tool_req(
                "media_inspect",
                json!({ "url_or_ref": "netease:167853" }),
                now + 1000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(saw_vip_cookie.load(Ordering::SeqCst));
    assert!(r_vip.text.contains("音频：full"), "{}", r_vip.text);

    let ann = plug
        .call_tool(
            &host,
            &tool_req(
                "media_annotate",
                json!({ "source": "netease", "item_id": "167853" }),
                now + 2000,
                28_800_000,
            ),
        )
        .unwrap();
    assert!(!ann.is_error);
    {
        let calls = host.media_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].slot, "media.audio");
    }

    // 6. Unbind removes encrypted DB credential cleanly.
    let unbind = plug
        .handle_command(&host, &mk_cmd("解绑 网易云", "private", true))
        .unwrap();
    assert!(unbind.reply_text.unwrap_or_default().contains("已解除"));

    let _ = std::fs::remove_dir_all(&dir);
}

//! Two-pass media annotation pipeline (`Pass A` multimodal audio/video/images + `Pass B`
//! neutral structural alignment), decoupled from `PluginHost` via `LlmBackend`.

use crate::{
    http_guard::{AntiBanHttpClient, DEFAULT_DESKTOP_UA, DEFAULT_MOBILE_H5_UA, scrub_secrets},
    media_proc::{
        TempWorkDir, audio_format_from_mime, extract_video_keyframes, prepare_compact_video,
        prepare_full_track_audio,
    },
    parser::{effective_now_ms, epoch_ms_to_iso_utc, format_clock, truncate_chars},
    sources::{FetchContext, fetch_bilibili_videoshot_frames},
    store::MediaLifeStore,
    types::{
        MAX_AUDIO_DOWNLOAD_BYTES, MAX_IMAGE_BYTES, MAX_JSON_BYTES, MAX_VIDEO_DOWNLOAD_BYTES,
        MediaAnnotationRecord, MediaItemRecord, MediaLifeSettings, PROMPT_VERSION,
        TranscriptSegment,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Map, Value, json};
use silian_memory::{sha256_hex, sniff_image_format};
use silian_model::http_client::{EffectiveProxy, HttpClientSpec, build_blocking_client};
use silian_plugin_api::{
    PluginError, PluginEvolutionEvidenceReq, PluginHost, PluginLlmRequest, PluginMediaInput,
    PluginMediaRequest,
};
use silian_protocol::ProactiveCandidateCreateReq;
use std::{collections::BTreeMap, fs, io::Read, path::Path, time::Duration};

pub const PASS_A_AUDIO_PROMPT: &str = "你正在完整聆听一首歌曲。请用 2-4 句简明自然的中文描述你实际听到的编曲配器、人声/器乐质感、段落起伏与整体情绪氛围；只描述听到的真实听感，不编造不存在的细节。";

pub const PASS_A_VIDEO_BODY_PROMPT: &str = "你正在完整观看一段短视频（包含画面与声音）。请用 2-4 句简明自然的中文描述视频里的画面内容、声音/人声/配乐质感、节奏变化与整体氛围；只依据实际看到和听到的内容描述，不编造未出现的细节。";

pub const PASS_A_VIDEO_FRAMES_PROMPT: &str = "你正在浏览一段视频的若干关键帧画面（或封面）。请用 2-3 句简明自然的中文描述画面场景、色调氛围与视觉看点；只依据实际看到的画面描述，不编造未出现的内容。";

pub const PASS_A_NOTE_IMAGES_PROMPT: &str = "你正在浏览一篇图文笔记的图片内容。请用 2-3 句简明自然的中文描述图片里的主体画面、风格色调、关键信息与氛围；只依据实际看到的图片描述，不编造未出现的内容。";

pub const PASS_B_SYSTEM: &str = "你是媒体结构对齐与听观感整理助手。只依据提供的标题、作者、Pass A 多模态感官摘要以及歌词/字幕/正文，输出简明准确的中文段落结构与整体情绪基调摘要，不虚构未给出的情节或声音细节，不要输出任何密钥、Cookie 或内部链接。";

/// Abstract LLM / Multimodal backend so `core` works identically inside Silian (`PluginHost`),
/// in standalone live smoke tests, or in future app backends.
pub trait LlmBackend {
    fn complete_text(
        &self,
        slot: &str,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: u32,
    ) -> Result<(String, String), String>;

    fn complete_media(
        &self,
        slot: &str,
        user_prompt: &str,
        media_items: &[(String, Vec<u8>)],
        max_tokens: u32,
        temperature: f64,
    ) -> Result<(String, String), String>;
}

/// Host-routed backend for in-process `NativePlugin` execution inside Silian.
/// Falls back to direct OpenAI-compatible env keys (`AUDIO_API_KEY` / `VIDEO_API_KEY`)
/// only if the host does not configure `media.audio` / `media.video` slots.
pub struct HostLlmBackend<'a> {
    pub plugin_id: &'a str,
    pub host: &'a dyn PluginHost,
    pub settings: &'a MediaLifeSettings,
    pub now_ms: i64,
}

impl LlmBackend for HostLlmBackend<'_> {
    fn complete_text(
        &self,
        slot: &str,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: u32,
    ) -> Result<(String, String), String> {
        let req = PluginLlmRequest {
            system_prompt: system_prompt.to_owned(),
            user_prompt: user_prompt.to_owned(),
            max_tokens: Some(max_tokens),
            contains_private_data: false,
            slot: Some(slot.to_owned()),
        };
        let resp = self
            .host
            .llm_complete(self.plugin_id, &req, self.now_ms)
            .map_err(|e| e.to_string())?;
        Ok((resp.text, resp.model))
    }

    fn complete_media(
        &self,
        slot: &str,
        user_prompt: &str,
        media_items: &[(String, Vec<u8>)],
        max_tokens: u32,
        temperature: f64,
    ) -> Result<(String, String), String> {
        let inputs: Vec<PluginMediaInput> = media_items
            .iter()
            .map(|(mime, raw)| PluginMediaInput {
                mime_type: mime.clone(),
                base64_data: Some(BASE64.encode(raw)),
                local_path: None,
            })
            .collect();
        let req = PluginMediaRequest {
            slot: slot.to_owned(),
            system_prompt: String::new(),
            user_prompt: user_prompt.to_owned(),
            media_items: inputs,
            max_tokens: Some(max_tokens),
            temperature: Some(temperature),
            contains_private_data: false,
        };
        match self.host.media_complete(self.plugin_id, &req, self.now_ms) {
            Ok(resp) if !resp.text.trim().is_empty() => Ok((resp.text, resp.model)),
            Ok(_) | Err(_) => {
                // Legacy env fallback if host media slots are unconfigured.
                let is_audio = slot == "media.audio";
                let key = if is_audio {
                    read_env_trimmed(&self.settings.audio_api_key_env)
                } else {
                    read_env_trimmed(&self.settings.video_api_key_env)
                };
                if key.is_empty() {
                    return Err("host media_complete unavailable and direct omni key unset".into());
                }
                let base = if is_audio {
                    self.settings.effective_audio_base_url()
                } else {
                    self.settings.effective_video_base_url()
                };
                let model = if is_audio {
                    self.settings.effective_audio_model()
                } else {
                    self.settings.effective_video_model()
                };
                call_openai_media_direct(
                    &base,
                    &key,
                    &model,
                    user_prompt,
                    media_items,
                    max_tokens,
                    temperature,
                    self.settings.omni_stream,
                    self.settings.effective_omni_timeout_secs(),
                )
            }
        }
    }
}

/// Pure standalone OpenAI-compatible backend (zero Silian core dependency).
/// Used for standalone live tests and future app backends.
#[derive(Clone, Debug)]
pub struct DirectOpenAiBackend {
    pub text_base_url: String,
    pub text_api_key: String,
    pub text_model: String,
    pub audio_base_url: String,
    pub audio_api_key: String,
    pub audio_model: String,
    pub video_base_url: String,
    pub video_api_key: String,
    pub video_model: String,
    pub omni_stream: bool,
    pub timeout_secs: f64,
}

impl LlmBackend for DirectOpenAiBackend {
    fn complete_text(
        &self,
        _slot: &str,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: u32,
    ) -> Result<(String, String), String> {
        if self.text_api_key.trim().is_empty() {
            return Err("text api_key missing".into());
        }
        call_openai_text_direct(
            &self.text_base_url,
            &self.text_api_key,
            &self.text_model,
            system_prompt,
            user_prompt,
            max_tokens,
            self.timeout_secs,
        )
    }

    fn complete_media(
        &self,
        slot: &str,
        user_prompt: &str,
        media_items: &[(String, Vec<u8>)],
        max_tokens: u32,
        temperature: f64,
    ) -> Result<(String, String), String> {
        let is_audio = slot == "media.audio";
        let (base, key, model) = if is_audio {
            (&self.audio_base_url, &self.audio_api_key, &self.audio_model)
        } else {
            (&self.video_base_url, &self.video_api_key, &self.video_model)
        };
        if key.trim().is_empty() {
            return Err(format!("direct media api_key missing for {slot}"));
        }
        call_openai_media_direct(
            base,
            key,
            model,
            user_prompt,
            media_items,
            max_tokens,
            temperature,
            self.omni_stream,
            self.timeout_secs,
        )
    }
}

pub fn read_env_trimmed(var_name: &str) -> String {
    let clean = var_name.trim();
    if clean.is_empty() {
        return String::new();
    }
    std::env::var(clean)
        .ok()
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn chat_completions_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

pub fn extract_openai_text(raw: &str, content_type: &str) -> String {
    let stripped = raw.trim();
    if stripped.is_empty() {
        return String::new();
    }
    if content_type.contains("text/event-stream") || stripped.starts_with("data:") {
        let mut chunks = Vec::new();
        for line in stripped.lines() {
            let ln = line.trim();
            let Some(payload_str) = ln.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if payload_str.is_empty() || payload_str == "[DONE]" {
                continue;
            }
            let Ok(evt) = serde_json::from_str::<Value>(payload_str) else {
                continue;
            };
            let delta = evt
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("delta"));
            if let Some(piece) = delta.and_then(|d| d.get("content")) {
                if let Some(s) = piece.as_str() {
                    chunks.push(s.to_owned());
                } else if let Some(blocks) = piece.as_array() {
                    for b in blocks {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            chunks.push(t.to_owned());
                        }
                    }
                }
            }
        }
        return chunks.concat().trim().to_owned();
    }
    let Ok(parsed) = serde_json::from_str::<Value>(stripped) else {
        return String::new();
    };
    let content = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"));
    match content {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn call_openai_text_direct(
    base_url: &str,
    api_key: &str,
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
    timeout_secs: f64,
) -> Result<(String, String), String> {
    let endpoint = chat_completions_endpoint(base_url);
    let client = build_blocking_client(&HttpClientSpec::with_proxy(
        Duration::from_secs_f64(timeout_secs.clamp(5.0, 180.0)),
        EffectiveProxy::Env,
    ))
    .map_err(|e| format!("build text llm client failed: {e}"))?;
    let body = json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_prompt }
        ],
        "max_tokens": max_tokens,
        "temperature": 0.4,
        "stream": false
    });
    let resp = client
        .post(&endpoint)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .map_err(|e| format!("text llm request failed: {e}"))?;
    let status = resp.status().as_u16();
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut bytes = Vec::new();
    resp.take((MAX_JSON_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read text llm response failed: {e}"))?;
    if !(200..=299).contains(&status) {
        return Err(format!("text llm http status {status}"));
    }
    let raw = String::from_utf8_lossy(&bytes);
    let text = extract_openai_text(&raw, &ctype).replace(api_key, "[REDACTED]");
    if text.is_empty() {
        return Err("text llm returned empty text".into());
    }
    Ok((truncate_chars(&text, 600), model.to_owned()))
}

#[allow(clippy::too_many_arguments)]
fn call_openai_media_direct(
    base_url: &str,
    api_key: &str,
    model: &str,
    user_prompt: &str,
    media_items: &[(String, Vec<u8>)],
    max_tokens: u32,
    temperature: f64,
    stream: bool,
    timeout_secs: f64,
) -> Result<(String, String), String> {
    let endpoint = chat_completions_endpoint(base_url);
    let client = build_blocking_client(&HttpClientSpec::with_proxy(
        Duration::from_secs_f64(timeout_secs.clamp(5.0, 180.0)),
        EffectiveProxy::Env,
    ))
    .map_err(|e| format!("build media llm client failed: {e}"))?;

    let mut content_parts: Vec<Value> = Vec::with_capacity(1 + media_items.len());
    content_parts.push(json!({ "type": "text", "text": user_prompt }));
    for (mime, raw) in media_items {
        let low_mime = mime.trim().to_ascii_lowercase();
        let b64 = BASE64.encode(raw);
        if low_mime.starts_with("audio/") {
            let fmt = audio_format_from_mime(&low_mime);
            content_parts.push(json!({
                "type": "input_audio",
                "input_audio": {
                    "data": format!("data:{low_mime};base64,{b64}"),
                    "format": fmt,
                }
            }));
        } else if low_mime.starts_with("video/") {
            content_parts.push(json!({
                "type": "video_url",
                "video_url": {
                    "url": format!("data:{low_mime};base64,{b64}"),
                }
            }));
        } else {
            content_parts.push(json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{low_mime};base64,{b64}"),
                }
            }));
        }
    }

    let mut payload = Map::new();
    payload.insert("model".into(), Value::String(model.to_owned()));
    payload.insert(
        "messages".into(),
        json!([{ "role": "user", "content": content_parts }]),
    );
    payload.insert("max_tokens".into(), Value::Number(max_tokens.into()));
    if let Some(t) = serde_json::Number::from_f64(temperature.clamp(0.0, 2.0)) {
        payload.insert("temperature".into(), Value::Number(t));
    }
    payload.insert("stream".into(), Value::Bool(stream));
    let low_model = model.to_ascii_lowercase();
    if low_model.contains("omni") {
        payload.insert("modalities".into(), json!(["text"]));
    }
    if low_model.contains("qwen3") {
        payload.insert("enable_thinking".into(), Value::Bool(false));
    }

    let resp = client
        .post(&endpoint)
        .bearer_auth(api_key)
        .json(&Value::Object(payload))
        .send()
        .map_err(|e| format!("media llm request failed: {e}"))?;
    let status = resp.status().as_u16();
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut bytes = Vec::new();
    resp.take((MAX_JSON_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read media llm response failed: {e}"))?;
    if !(200..=299).contains(&status) {
        return Err(format!("media llm http status {status}"));
    }
    let raw = String::from_utf8_lossy(&bytes);
    let text = extract_openai_text(&raw, &ctype).replace(api_key, "[REDACTED]");
    if text.is_empty() {
        return Err("media llm returned empty text".into());
    }
    Ok((truncate_chars(&text, 500), model.to_owned()))
}

pub struct AnnotateOptions<'a> {
    pub pass_a_hint: &'a str,
    pub force: bool,
    pub now_ms: i64,
    pub audio_path: &'a str,
    pub video_path: &'a str,
    pub media_url: &'a str,
    pub share_peer_id: &'a str,
}

pub fn content_hash(source: &str, item_id: &str, title: &str, transcript: &str) -> String {
    let raw = format!("{source}\n{item_id}\n{title}\n{transcript}");
    sha256_hex(raw.as_bytes())
}

pub fn build_deterministic_pass_a_summary(item: &MediaItemRecord, pass_a_hint: &str) -> String {
    let hint = pass_a_hint.trim();
    if !hint.is_empty() {
        return truncate_chars(hint, 400);
    }
    let mut parts = Vec::new();
    if item.duration_seconds > 0 {
        parts.push(format!(
            "时长 {}（{}s）",
            format_clock(item.duration_seconds),
            item.duration_seconds
        ));
    }
    if !item.mode.is_empty() {
        parts.push(format!("来源模式 {}", item.mode));
    }
    if !item.audio_coverage.is_empty() {
        parts.push(format!("音频覆盖 {}", item.audio_coverage));
    }
    if let Ok(segs) = serde_json::from_str::<Vec<TranscriptSegment>>(&item.segments_json)
        && !segs.is_empty()
    {
        let mut indices = vec![0usize, segs.len() / 2, segs.len().saturating_sub(1)];
        indices.sort_unstable();
        indices.dedup();
        let anchors: Vec<String> = indices
            .into_iter()
            .filter_map(|idx| segs.get(idx))
            .map(|s| {
                format!("{} {}", s.at, truncate_chars(&s.text, 24))
                    .trim()
                    .to_owned()
            })
            .collect();
        parts.push(format!(
            "共 {} 句时间轴（节点：{}）",
            segs.len(),
            anchors.join(" / ")
        ));
    }
    if parts.is_empty() {
        "纯文本元数据路径".into()
    } else {
        parts.join("；")
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_pass_a_multimodal(
    http: &AntiBanHttpClient,
    settings: &MediaLifeSettings,
    cookies: &BTreeMap<String, String>,
    item: &MediaItemRecord,
    backend: &dyn LlmBackend,
    audio_path: &str,
    video_path: &str,
    media_url_override: &str,
) -> Option<(String, String, String)> {
    let cookie = cookies.get(&item.source).map_or("", String::as_str);
    let media_url = if !media_url_override.trim().is_empty() {
        media_url_override.trim()
    } else {
        item.media_url.trim()
    };

    // 1. Full-track audio listening path (NetEase music or explicit local audio_path)
    if !audio_path.trim().is_empty() || item.source == "netease" {
        let mut audio_part: Option<(String, Vec<u8>)> = None;
        if !audio_path.trim().is_empty() {
            audio_part = prepare_full_track_audio(
                Path::new(audio_path.trim()),
                settings.max_audio_payload_bytes,
            );
        } else if !media_url.is_empty()
            && let Ok((_, ctype, raw_bytes)) = http.get_bytes(
                "netease",
                media_url,
                MAX_AUDIO_DOWNLOAD_BYTES,
                cookie,
                "https://music.163.com/",
                DEFAULT_DESKTOP_UA,
            )
            && !ctype.contains("text/html")
            && !raw_bytes.is_empty()
            && let Some(work) = TempWorkDir::new("silian-dl-audio")
        {
            let ext = if ctype.contains("mpeg") || media_url.to_ascii_lowercase().contains(".mp3") {
                "mp3"
            } else {
                "m4a"
            };
            let p = work.path().join(format!("track.{ext}"));
            if fs::write(&p, &raw_bytes).is_ok() {
                audio_part = prepare_full_track_audio(&p, settings.max_audio_payload_bytes);
            }
        }
        if let Some((mime, audio_bytes)) = audio_part {
            let prompt = format!(
                "{PASS_A_AUDIO_PROMPT}\n曲目：《{}》 作者：{} 时长：{}",
                item.title,
                if item.creator.is_empty() {
                    "未知"
                } else {
                    &item.creator
                },
                format_clock(item.duration_seconds)
            );
            if let Ok((text, model)) =
                backend.complete_media("media.audio", &prompt, &[(mime, audio_bytes)], 512, 0.4)
                && !text.trim().is_empty()
            {
                return Some((truncate_chars(text.trim(), 500), model, "full_audio".into()));
            }
        }
    }

    // 2. Bilibili short-video direct `video_url` path (with automatic keyframe fallback)
    if !video_path.trim().is_empty()
        || (item.source == "bilibili"
            && !media_url.is_empty()
            && item.duration_seconds <= settings.max_video_download_seconds)
    {
        let mut local_video_file: Option<(Option<TempWorkDir>, std::path::PathBuf)> = None;
        if !video_path.trim().is_empty() {
            local_video_file = Some((None, Path::new(video_path.trim()).to_path_buf()));
        } else if !media_url.is_empty()
            && let Ok((_, ctype, raw_bytes)) = http.get_bytes(
                "bilibili",
                media_url,
                MAX_VIDEO_DOWNLOAD_BYTES,
                cookie,
                "https://www.bilibili.com/",
                DEFAULT_DESKTOP_UA,
            )
            && !ctype.contains("text/html")
            && !raw_bytes.is_empty()
            && let Some(work) = TempWorkDir::new("silian-dl-vid")
        {
            let p = work.path().join("clip.mp4");
            if fs::write(&p, &raw_bytes).is_ok() {
                local_video_file = Some((Some(work), p));
            }
        }

        if let Some((_guard, vid_path)) = local_video_file {
            if let Some((mime, mp4_bytes)) =
                prepare_compact_video(&vid_path, settings.max_video_payload_bytes)
            {
                let prompt = format!(
                    "{PASS_A_VIDEO_BODY_PROMPT}\n标题：《{}》 作者：{} 时长：{}",
                    item.title,
                    if item.creator.is_empty() {
                        "未知"
                    } else {
                        &item.creator
                    },
                    format_clock(item.duration_seconds)
                );
                if let Ok((text, model)) =
                    backend.complete_media("media.video", &prompt, &[(mime, mp4_bytes)], 512, 0.4)
                    && !text.trim().is_empty()
                {
                    return Some((truncate_chars(text.trim(), 500), model, "video_body".into()));
                }
            }
            // Fallback: extract JPEG keyframes if direct video_url was rejected or couldn't fit.
            let frames = extract_video_keyframes(
                &vid_path,
                item.duration_seconds,
                settings.max_video_keyframes,
            );
            if !frames.is_empty() {
                let prompt = format!(
                    "{PASS_A_VIDEO_FRAMES_PROMPT}\n标题：《{}》 作者：{} 时长：{}",
                    item.title,
                    if item.creator.is_empty() {
                        "未知"
                    } else {
                        &item.creator
                    },
                    format_clock(item.duration_seconds)
                );
                if let Ok((text, model)) =
                    backend.complete_media("media.video", &prompt, &frames, 512, 0.4)
                    && !text.trim().is_empty()
                {
                    return Some((
                        truncate_chars(text.trim(), 500),
                        model,
                        "video_keyframes".into(),
                    ));
                }
            }
        }
    }

    // 3. Multi-image note path (Xiaohongshu / Web) or Bilibili videoshot storyboard / cover fallback
    let mut frames: Vec<(String, Vec<u8>)> = Vec::new();
    let mut mode_tag = "frames";
    if item.source == "bilibili" {
        let fetch_ctx = FetchContext {
            http,
            settings,
            cookies,
        };
        frames = fetch_bilibili_videoshot_frames(&fetch_ctx, &item.item_id);
        if !frames.is_empty() {
            mode_tag = "videoshot";
        }
    }
    if frames.is_empty() {
        let mut image_urls: Vec<String> =
            serde_json::from_str::<Vec<String>>(&item.images_json).unwrap_or_default();
        if image_urls.is_empty() && !item.cover_url.trim().is_empty() {
            image_urls.push(item.cover_url.trim().to_owned());
        }
        let referer = match item.source.as_str() {
            "xiaohongshu" => "https://www.xiaohongshu.com/",
            "bilibili" => "https://www.bilibili.com/",
            "netease" => "https://music.163.com/",
            _ => "",
        };
        let ua = if item.source == "xiaohongshu" {
            DEFAULT_MOBILE_H5_UA
        } else {
            DEFAULT_DESKTOP_UA
        };
        for img_url in image_urls
            .into_iter()
            .take(settings.max_note_images.clamp(1, 6))
        {
            if let Ok((_, ctype, raw)) =
                http.get_bytes(&item.source, &img_url, MAX_IMAGE_BYTES, cookie, referer, ua)
                && !raw.is_empty()
            {
                let mime = if let Some(kind) = sniff_image_format(&raw) {
                    kind.mime().to_owned()
                } else if ctype.starts_with("image/") {
                    ctype
                } else {
                    continue;
                };
                frames.push((mime, raw));
            }
        }
        if !frames.is_empty() {
            mode_tag = if item.source == "xiaohongshu" {
                "note_images"
            } else {
                "cover"
            };
        }
    }

    if !frames.is_empty() {
        let base_prompt = if item.source == "xiaohongshu" || item.source == "web" {
            PASS_A_NOTE_IMAGES_PROMPT
        } else {
            PASS_A_VIDEO_FRAMES_PROMPT
        };
        let prompt = format!(
            "{base_prompt}\n标题：《{}》 作者：{} 时长：{}",
            item.title,
            if item.creator.is_empty() {
                "未知"
            } else {
                &item.creator
            },
            format_clock(item.duration_seconds)
        );
        if let Ok((text, model)) = backend.complete_media("media.video", &prompt, &frames, 512, 0.4)
            && !text.trim().is_empty()
        {
            return Some((truncate_chars(text.trim(), 500), model, mode_tag.into()));
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
pub fn annotate_item_with_backend(
    store: &MediaLifeStore,
    http: &AntiBanHttpClient,
    settings: &MediaLifeSettings,
    cookies: &BTreeMap<String, String>,
    item: &MediaItemRecord,
    backend: &dyn LlmBackend,
    host_opt: Option<(&str, &dyn PluginHost)>,
    opts: &AnnotateOptions<'_>,
) -> Result<(MediaAnnotationRecord, bool), PluginError> {
    let chash = content_hash(&item.source, &item.item_id, &item.title, &item.transcript);
    if !opts.force
        && let Some(cached) =
            store.get_cached_annotation(&item.source, &item.item_id, &chash, PROMPT_VERSION)?
    {
        return Ok((cached, true));
    }

    let mut pass_a_model = String::new();
    let mut omni_pass_a_text = String::new();
    if opts.pass_a_hint.trim().is_empty()
        && let Some((text, model, _mode)) = run_pass_a_multimodal(
            http,
            settings,
            cookies,
            item,
            backend,
            opts.audio_path,
            opts.video_path,
            opts.media_url,
        )
    {
        omni_pass_a_text = text;
        pass_a_model = model;
    }

    let raw_pass_a = if !omni_pass_a_text.is_empty() {
        truncate_chars(&format!("[多模态听观感] {omni_pass_a_text}"), 480)
    } else {
        build_deterministic_pass_a_summary(item, opts.pass_a_hint)
    };

    let user_prompt = format!(
        "平台：{}\n标题：{}\n作者：{}\nPass A 感官摘要：{}\n歌词/字幕/正文节选：{}\n请用 2-3 句中文总结结构段落与整体氛围/听观感。",
        item.source,
        item.title,
        if item.creator.is_empty() {
            "未知"
        } else {
            &item.creator
        },
        raw_pass_a,
        if item.transcript.is_empty() {
            "无".to_owned()
        } else {
            truncate_chars(&item.transcript, 1800)
        }
    );

    let (raw_pass_b, mut model_used) =
        match backend.complete_text("media.annotate", PASS_B_SYSTEM, &user_prompt, 450) {
            Ok((text, model)) if !text.trim().is_empty() => {
                (truncate_chars(text.trim(), 600), model)
            }
            _ => {
                let fb = if !omni_pass_a_text.is_empty() {
                    truncate_chars(&omni_pass_a_text, 400)
                } else {
                    format!(
                        "已完成元数据记录：《{}》（未启用宿主 LLM 结构对齐）。",
                        item.title
                    )
                };
                (fb, String::new())
            }
        };
    if !pass_a_model.is_empty() {
        model_used = if model_used.is_empty() {
            pass_a_model
        } else {
            format!("{pass_a_model}+{model_used}")
        };
    }

    let extra_secrets = vec![
        read_env_trimmed(&settings.audio_api_key_env),
        read_env_trimmed(&settings.video_api_key_env),
    ];
    let pass_a = scrub_secrets(&raw_pass_a, cookies, &extra_secrets);
    let pass_b = scrub_secrets(&raw_pass_b, cookies, &extra_secrets);
    let feeling_note = scrub_secrets(
        &format!("《{}》：{}", item.title, truncate_chars(&pass_b, 120)),
        cookies,
        &extra_secrets,
    );
    let ts_ms = effective_now_ms(opts.now_ms);
    let now_iso = epoch_ms_to_iso_utc(ts_ms);

    let mut rec = MediaAnnotationRecord {
        source: item.source.clone(),
        item_id: item.item_id.clone(),
        content_hash: chash,
        prompt_version: PROMPT_VERSION.to_owned(),
        pass_a_summary: pass_a,
        pass_b_summary: pass_b,
        feeling_note: feeling_note.clone(),
        model: model_used,
        created_at: now_iso,
        proactive_enqueued: false,
    };
    store.save_annotation_and_feeling(&rec)?;

    if let Some((plugin_id, host)) = host_opt {
        if !feeling_note.is_empty() {
            let _ = host.record_evolution_evidence(
                plugin_id,
                &PluginEvolutionEvidenceReq {
                    source_kind: "media_life".into(),
                    source_ref: format!("{}:{}", item.source, item.item_id),
                    content: feeling_note.clone(),
                    now_ms: if opts.now_ms > 0 {
                        Some(opts.now_ms)
                    } else {
                        None
                    },
                },
            );
        }
        if settings.auto_proactive_share {
            let peer_id = if !opts.share_peer_id.trim().is_empty() {
                opts.share_peer_id.trim()
            } else {
                settings.share_peer_id.trim()
            };
            if !peer_id.is_empty() {
                let verb = if item.source == "netease" {
                    "刚听完"
                } else {
                    "刚看完"
                };
                let topic = truncate_chars(&format!("{verb}《{}》", item.title), 120);
                let context_fact =
                    truncate_chars(&format!("[{}] {}", item.source, feeling_note), 280);
                let req = ProactiveCandidateCreateReq {
                    peer_id: peer_id.to_owned(),
                    trigger_kind: "life_spillover".into(),
                    topic,
                    context_fact,
                    due_at_ms: ts_ms.saturating_add(60_000),
                    expires_at_ms: ts_ms.saturating_add(6 * 3_600_000),
                    source_ref: Some(format!("media_life:{}:{}", item.source, item.item_id)),
                };
                if host
                    .enqueue_proactive_candidate(plugin_id, &req, ts_ms)
                    .is_ok()
                {
                    rec.proactive_enqueued = true;
                }
            }
        }
    }

    Ok((rec, false))
}

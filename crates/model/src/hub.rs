//! Hot-swappable two-layer Provider Hub (`ProviderSource -> ModelInstance -> Routing Slots`),
//! connectivity probe, multimodal media completion, image generation routing, and legacy TOML seed importer (`v19`).

use crate::{
    ADAPTER_VERSION, ChatWireProtocol, ConfigError, DeepSeekWebSearchTool, EmbeddingClient,
    MAX_RESPONSE_BYTES, MODEL_TABLE_VERSION, RawProvidersFile, RawRoleProvider, RerankClient,
    RoleClient, TEMPLATE_VERSION, VisionClient, complete_neutral_on_client, decode_role_json,
    detect_content_filter_http_error, execute_express_on_client, execute_role_on_client,
    execute_wire_on_client, format_classifier_history,
    http_client::{
        HttpClientSpec, build_blocking_client, is_loopback_http_url, redact_proxy_url,
        resolve_effective_proxy, validate_endpoint_with_policy, validate_proxy_url,
    },
    is_valid_env_name, merge_sampling_penalties, probe_content_filter_on_client,
    render_deliberate_system_prompt, render_express_system_prompt, render_reflect_system_prompt,
    render_review_system_prompt, render_role_system_prompt, resolve_gemini_generate_url,
    sanitize_provider_id, sanitize_toml_err,
    secret::{MasterKeyStore, mask_secret},
    strip_think_blocks, unconfigured_fallback_policy, validate_custom_extra_body,
    validate_custom_headers, validate_optional_embedding, validate_optional_rerank,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use reqwest::header::HeaderMap;
use serde_json::{Map, Value, json};
use silian_kernel::{
    CallContext, CallMeta, DeliberateInput, EndpointPolicy, ExpressDraft, ExpressInput,
    LimitsPolicy, ModelError, OverflowPolicy, Proposal, ReflectInput, ReflectOutput,
    ReviewDecision, ReviewInput, Role, RoleGateway, RoleResult, SummarizeInput, SummarizeOutput,
    Tool, ToolContext, ToolOutput, ToolSpec, ToolWireMode, VisionDetail, validate_reflect_output,
    validate_review, validate_summarize,
};
use silian_protocol::{
    AuthMode, CURRENT_SCHEMA_VERSION, GlobalLimitsDto, GlobalProxyMode, HubHealthSummary,
    LIMITS_SLOT_KEY, ModelCapability, ModelInstanceRow, ModelInstanceUpsertReq, ModelInstanceView,
    ModelRoutingSlotRow, NetworkProxyConfigDto, ProviderProtocol, ProviderSourceRow,
    ProviderSourceUpsertReq, ProviderSourceView, ProviderStoreState, ProviderTestReq,
    ProviderTestResp, ProvidersOverviewResp, ProxyMode, RoutingSlotView, RoutingUpdateReq,
    SecretStatus, SlotBindingMode, all_slot_metas, is_valid_provider_identifier, slot_meta,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_TEST_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_DRAW_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DRAW_IMAGE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct MediaPayloadItem {
    pub mime_type: String,
    pub base64_data: String,
}

#[derive(Clone, Debug)]
pub struct ImageGenOutcome {
    pub image_bytes: Vec<u8>,
    pub model: String,
    pub revised_prompt: String,
    pub size: String,
}

#[derive(Clone, Debug)]
pub enum ImageGenError {
    Unconfigured,
    Forbidden(String),
    Timeout(String),
    Transport(String),
    Execution(String),
}

enum ResolvedTextSlot {
    Client(Box<RoleClient>),
    Inherit(Role),
    Disabled,
}

enum ResolvedMediaSlot {
    Target(Arc<MediaTarget>),
    Disabled,
}

struct MediaTarget {
    endpoint: String,
    model: String,
    api_key: String,
    allow_private_data: bool,
    max_output_tokens: u32,
    stream: bool,
    extra_body: BTreeMap<String, Value>,
    headers: HeaderMap,
    client: reqwest::blocking::Client,
}

struct ImageGenTarget {
    protocol: ProviderProtocol,
    generate_url: String,
    edit_url: String,
    model: String,
    api_key: String,
    allow_private_data: bool,
    allow_private_endpoint: bool,
    headers: HeaderMap,
    client: reqwest::blocking::Client,
}

/// Immutable compiled Provider Hub snapshot swapped atomically on configuration changes.
/// Implements `RoleGateway` directly with zero lock acquisition during model I/O.
pub struct ProviderHubSnapshot {
    pub health: HubHealthSummary,
    pub limits: LimitsPolicy,
    pub network: NetworkProxyConfigDto,
    roles: BTreeMap<Role, RoleClient>,
    text_slots: BTreeMap<String, ResolvedTextSlot>,
    pub vision: Option<Arc<VisionClient>>,
    pub embedding: Option<Arc<EmbeddingClient>>,
    pub rerank: Option<Arc<RerankClient>>,
    pub search: Option<Arc<DeepSeekWebSearchTool>>,
    image_gen: Option<Arc<ImageGenTarget>>,
    media_slots: BTreeMap<String, ResolvedMediaSlot>,
    source_statuses: BTreeMap<String, SecretStatus>,
    effective_routing: BTreeMap<String, Option<String>>,
    run_calls: Arc<AtomicU32>,
}

impl ProviderHubSnapshot {
    pub fn calls_used(&self) -> u32 {
        self.run_calls.load(Ordering::SeqCst)
    }

    pub fn has_image_gen(&self) -> bool {
        self.image_gen.is_some()
    }

    pub fn startup_summary(&self) -> Value {
        let mut role_map = Map::new();
        for role in Role::ALL {
            if let Some(rc) = self.roles.get(&role) {
                role_map.insert(role.as_str().into(), rc.policy.effective_config_summary());
            }
        }
        let vision_summary = match &self.vision {
            Some(v) => v.runtime_summary(),
            None => json!({ "provider_configured": false }),
        };
        let search_summary = match &self.search {
            Some(s) => json!({
                "provider_configured": true,
                "endpoint": s.endpoint(),
                "api_key_env": s.api_key_env(),
                "api_key_configured": s.api_key_configured(),
            }),
            None => json!({ "provider_configured": false }),
        };
        json!({
            "adapter_version": ADAPTER_VERSION,
            "template_version": TEMPLATE_VERSION,
            "model_table_version": MODEL_TABLE_VERSION,
            "health": self.health,
            "limits": self.limits,
            "roles": role_map,
            "vision": vision_summary,
            "search": search_summary,
            "image_gen_configured": self.image_gen.is_some(),
        })
    }

    /// Execute a neutral text completion on a named slot (or `role.summarize` when `None`).
    pub fn complete_slot_with_meta(
        &self,
        slot: Option<&str>,
        system_prompt: &str,
        user_prompt: &str,
        contains_private_data: bool,
        max_tokens: Option<u32>,
    ) -> Result<(String, String, CallMeta), ModelError> {
        let target_rc = match slot.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("role.summarize") => self
                .roles
                .get(&Role::Summarize)
                .ok_or(ModelError::Unconfigured)?,
            Some("role.deliberate") => self
                .roles
                .get(&Role::Deliberate)
                .ok_or(ModelError::Unconfigured)?,
            Some("role.express") => self
                .roles
                .get(&Role::Express)
                .ok_or(ModelError::Unconfigured)?,
            Some("role.review") => self
                .roles
                .get(&Role::Review)
                .ok_or(ModelError::Unconfigured)?,
            Some("role.reflect") => self
                .roles
                .get(&Role::Reflect)
                .ok_or(ModelError::Unconfigured)?,
            Some(slot_key) => match self.text_slots.get(slot_key) {
                Some(ResolvedTextSlot::Disabled) => {
                    return Err(ModelError::SlotDisabled(slot_key.to_owned()));
                }
                Some(ResolvedTextSlot::Client(rc)) => rc.as_ref(),
                Some(ResolvedTextSlot::Inherit(role)) => {
                    self.roles.get(role).ok_or(ModelError::Unconfigured)?
                }
                None => self
                    .roles
                    .get(&Role::Summarize)
                    .ok_or(ModelError::Unconfigured)?,
            },
        };
        complete_neutral_on_client(
            target_rc,
            &self.run_calls,
            self.limits.max_calls_per_run,
            system_prompt,
            user_prompt,
            contains_private_data,
            max_tokens,
        )
    }

    /// Execute multimodal completion (`media.omni` / `media.audio` / `media.video`) inside the Rust host.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_media(
        &self,
        slot: &str,
        system_prompt: &str,
        user_prompt: &str,
        media_items: &[MediaPayloadItem],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        contains_private_data: bool,
    ) -> Result<(String, String, String), ModelError> {
        let norm_slot = slot.trim();
        let target = match self.media_slots.get(norm_slot) {
            Some(ResolvedMediaSlot::Target(t)) => t,
            Some(ResolvedMediaSlot::Disabled) => {
                return Err(ModelError::SlotDisabled(norm_slot.to_owned()));
            }
            None => return Err(ModelError::Unconfigured),
        };
        if contains_private_data && !target.allow_private_data {
            return Err(ModelError::Unauthorized);
        }
        let usr = user_prompt.trim();
        if usr.is_empty() && media_items.is_empty() {
            return Err(ModelError::InvalidOutput);
        }

        let mut content_parts: Vec<Value> = Vec::with_capacity(1 + media_items.len());
        if !usr.is_empty() {
            content_parts.push(json!({ "type": "text", "text": usr }));
        }
        for item in media_items {
            let mime = item.mime_type.trim().to_ascii_lowercase();
            let b64 = item.base64_data.trim();
            if mime.is_empty() || b64.is_empty() {
                continue;
            }
            if mime.starts_with("audio/") {
                let fmt = audio_format_from_mime(&mime);
                content_parts.push(json!({
                    "type": "input_audio",
                    "input_audio": {
                        "data": format!("data:{mime};base64,{b64}"),
                        "format": fmt,
                    }
                }));
            } else if mime.starts_with("video/") {
                content_parts.push(json!({
                    "type": "video_url",
                    "video_url": {
                        "url": format!("data:{mime};base64,{b64}"),
                    }
                }));
            } else {
                content_parts.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{mime};base64,{b64}"),
                    }
                }));
            }
        }
        if content_parts.is_empty() {
            return Err(ModelError::InvalidOutput);
        }

        let mut messages = Vec::new();
        let sys = system_prompt.trim();
        if !sys.is_empty() {
            messages.push(json!({ "role": "system", "content": sys }));
        }
        messages.push(json!({ "role": "user", "content": content_parts }));

        let eff_max = max_tokens
            .unwrap_or(target.max_output_tokens)
            .clamp(32, target.max_output_tokens.max(32));
        let mut body = Map::new();
        body.insert("model".into(), Value::String(target.model.clone()));
        body.insert("messages".into(), Value::Array(messages));
        body.insert("max_tokens".into(), Value::Number(eff_max.into()));
        body.insert("stream".into(), Value::Bool(target.stream));
        if target.model.to_ascii_lowercase().contains("omni")
            && !target.extra_body.contains_key("modalities")
        {
            body.insert("modalities".into(), json!(["text"]));
        }
        if let Some(t) = temperature
            && t.is_finite()
            && (0.0..=2.0).contains(&t)
            && let Some(n) = serde_json::Number::from_f64(t)
        {
            body.insert("temperature".into(), Value::Number(n));
        }
        for (k, v) in &target.extra_body {
            body.insert(k.clone(), v.clone());
        }

        let mut req = target
            .client
            .post(&target.endpoint)
            .json(&Value::Object(body));
        if !target.api_key.is_empty() {
            req = req.bearer_auth(&target.api_key);
        }
        if !target.headers.is_empty() {
            req = req.headers(target.headers.clone());
        }

        let resp = req.send().map_err(|e| {
            let (err_kind, detail) = crate::summarize_reqwest_error(&e, &target.api_key);
            tracing::warn!(
                slot = norm_slot,
                model = %target.model,
                error_kind = err_kind,
                detail = %detail,
                "media completion HTTP transport request failed"
            );
            if e.is_timeout() {
                ModelError::Timeout
            } else {
                ModelError::Unavailable
            }
        })?;
        let status = resp.status().as_u16();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut bytes = Vec::new();
        resp.take((MAX_RESPONSE_BYTES as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| {
                let detail =
                    crate::sanitize_transport_error_text(&e.to_string(), &target.api_key, 200);
                tracing::warn!(
                    slot = norm_slot,
                    model = %target.model,
                    http_status = status,
                    detail = %detail,
                    "media completion HTTP response body read failed"
                );
                ModelError::Unavailable
            })?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(ModelError::InvalidOutput);
        }
        if !(200..=299).contains(&status) {
            if let Some(reason) = detect_content_filter_http_error(status, &bytes) {
                tracing::warn!(
                    slot = norm_slot,
                    model = %target.model,
                    status,
                    reason = %reason,
                    "media completion endpoint rejected request via content filter"
                );
                return Err(ModelError::ContentFiltered {
                    status: Some(status),
                    reason: Some(reason),
                });
            }
            tracing::warn!(
                slot = norm_slot,
                model = %target.model,
                status,
                "media completion endpoint returned non-2xx"
            );
            return Err(match status {
                401 | 403 => ModelError::Unauthorized,
                408 => ModelError::Timeout,
                400..=499 => ModelError::EndpointRejected {
                    status,
                    field: None,
                },
                _ => ModelError::Unavailable,
            });
        }
        let raw_text = String::from_utf8_lossy(&bytes);
        let extracted = extract_openai_or_sse_text(&raw_text, &ctype)
            .map(|s| strip_think_blocks(&s))
            .filter(|s| !s.is_empty())
            .ok_or(ModelError::InvalidOutput)?;
        Ok((extracted, target.model.clone(), norm_slot.to_owned()))
    }

    /// Execute image generation on the `plugin.image_gen` slot (zero automatic retries).
    /// Supports all 3 protocols:
    /// 1. `ProviderProtocol::MinimaxImage` (JSON `/v1/images/generations` & `/v1/images/edits`)
    /// 2. `ProviderProtocol::OpenaiImage` / `OpenaiCompatible` (JSON generations & RFC 7578 multipart `/v1/images/edits`)
    /// 3. `ProviderProtocol::GeminiCompatible` (native `:generateContent` with `inlineData` references & response)
    pub fn generate_image(
        &self,
        prompt: &str,
        aspect_ratio: &str,
        area: &str,
        highspeed: bool,
        reference_data_uris: &[String],
        contains_private_data: bool,
    ) -> Result<ImageGenOutcome, ImageGenError> {
        let Some(target) = &self.image_gen else {
            return Err(ImageGenError::Unconfigured);
        };
        if contains_private_data && !target.allow_private_data {
            return Err(ImageGenError::Forbidden(
                "image_gen source does not allow private data".into(),
            ));
        }

        let used_reference = !reference_data_uris.is_empty();
        let model_name = if highspeed
            && target.protocol == ProviderProtocol::MinimaxImage
            && target.model == "MiniMax-H3-Image"
        {
            "MiniMax-H3-Image-Highspeed".to_owned()
        } else {
            target.model.clone()
        };

        match target.protocol {
            ProviderProtocol::GeminiCompatible => generate_image_gemini(
                target,
                &model_name,
                prompt,
                aspect_ratio,
                reference_data_uris,
            ),
            ProviderProtocol::OpenaiImage | ProviderProtocol::OpenaiCompatible => {
                generate_image_openai(
                    target,
                    &model_name,
                    prompt,
                    aspect_ratio,
                    reference_data_uris,
                )
            }
            _ => generate_image_minimax(
                target,
                &model_name,
                prompt,
                aspect_ratio,
                area,
                used_reference,
                reference_data_uris,
            ),
        }
    }
}

fn openai_size_from_aspect_ratio(aspect_ratio: &str) -> &'static str {
    match aspect_ratio.trim() {
        "1:1" => "1024x1024",
        "3:4" | "2:3" | "9:16" => "1024x1536",
        "4:3" | "3:2" | "16:9" => "1536x1024",
        _ => "1024x1024",
    }
}

fn parse_data_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.trim().strip_prefix("data:")?;
    let (mime_raw, b64_raw) = rest.split_once(";base64,")?;
    let mime = mime_raw.trim().to_ascii_lowercase();
    let b64 = b64_raw.trim();
    if mime.is_empty() || b64.is_empty() {
        return None;
    }
    Some((mime, b64.to_owned()))
}

fn sniff_image_magic(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(("image/png", "png"));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", "jpg"));
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        return Some(("image/webp", "webp"));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(("image/gif", "gif"));
    }
    if bytes.starts_with(b"BM") {
        return Some(("image/bmp", "bmp"));
    }
    None
}

fn read_bounded_image_response(
    resp: reqwest::blocking::Response,
) -> Result<(u16, Vec<u8>), ImageGenError> {
    let status = resp.status().as_u16();
    let mut raw_body = Vec::new();
    resp.take((MAX_DRAW_RESPONSE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut raw_body)
        .map_err(|_| ImageGenError::Transport("failed to read image response".into()))?;
    if raw_body.len() > MAX_DRAW_RESPONSE_BYTES {
        return Err(ImageGenError::Transport(
            "image response exceeded safety limit".into(),
        ));
    }
    Ok((status, raw_body))
}

fn parse_openai_or_minimax_image_response(
    target: &ImageGenTarget,
    model_name: String,
    default_size: &str,
    raw_body: &[u8],
) -> Result<ImageGenOutcome, ImageGenError> {
    let body: Value = serde_json::from_slice(raw_body).unwrap_or_else(|_| json!({}));
    let item = body
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .cloned()
        .unwrap_or_else(|| json!({}));

    if let Some(err_obj) = item.get("error").filter(|v| !v.is_null()) {
        let msg = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("image_failed");
        return Err(ImageGenError::Execution(format!("image error: {msg}")));
    }

    let image_bytes = if let Some(b64) = item
        .get("b64_json")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        BASE64
            .decode(b64.trim())
            .map_err(|_| ImageGenError::Execution("invalid base64 image payload".into()))?
    } else if let Some(url_str) = item
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        validate_endpoint_with_policy("image_download", url_str, target.allow_private_endpoint)
            .map_err(|e| ImageGenError::Execution(format!("image url rejected: {e}")))?;
        let dl_resp = target
            .client
            .get(url_str)
            .send()
            .map_err(|_| ImageGenError::Transport("image download failed".into()))?;
        if !dl_resp.status().is_success() {
            return Err(ImageGenError::Execution(format!(
                "image download http_{}",
                dl_resp.status().as_u16()
            )));
        }
        let mut img = Vec::new();
        dl_resp
            .take((MAX_DRAW_IMAGE_BYTES as u64).saturating_add(1))
            .read_to_end(&mut img)
            .map_err(|_| ImageGenError::Transport("image download read failed".into()))?;
        if img.is_empty() || img.len() > MAX_DRAW_IMAGE_BYTES {
            return Err(ImageGenError::Execution(
                "downloaded image empty or too large".into(),
            ));
        }
        img
    } else {
        return Err(ImageGenError::Execution(
            "image response missing url or b64_json".into(),
        ));
    };

    if image_bytes.is_empty() || image_bytes.len() > MAX_DRAW_IMAGE_BYTES {
        return Err(ImageGenError::Execution(
            "generated image payload empty or exceeds size limit".into(),
        ));
    }

    let revised_prompt = item
        .get("revised_prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let size = item
        .get("size")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_size)
        .to_owned();

    Ok(ImageGenOutcome {
        image_bytes,
        model: model_name,
        revised_prompt,
        size,
    })
}

fn generate_image_minimax(
    target: &ImageGenTarget,
    model_name: &str,
    prompt: &str,
    aspect_ratio: &str,
    area: &str,
    used_reference: bool,
    reference_data_uris: &[String],
) -> Result<ImageGenOutcome, ImageGenError> {
    let mut payload = json!({
        "model": model_name,
        "prompt": prompt,
        "aspect_ratio": aspect_ratio,
        "area": area,
        "n": 1,
        "response_format": "url",
    });

    let target_url = if used_reference {
        let imgs: Vec<Value> = reference_data_uris
            .iter()
            .map(|uri| json!({ "image_url": uri }))
            .collect();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("images".into(), Value::Array(imgs));
            obj.insert("size".into(), json!("auto"));
        }
        target.edit_url.as_str()
    } else {
        target.generate_url.as_str()
    };

    let mut req = target.client.post(target_url).json(&payload);
    if !target.api_key.is_empty() {
        req = req.bearer_auth(&target.api_key);
    }
    if !target.headers.is_empty() {
        req = req.headers(target.headers.clone());
    }

    let resp = req.send().map_err(|e| {
        if e.is_timeout() {
            ImageGenError::Timeout("image generation request timed out".into())
        } else {
            ImageGenError::Transport("image generation transport error".into())
        }
    })?;
    let (status, raw_body) = read_bounded_image_response(resp)?;
    if status >= 400 {
        return Err(ImageGenError::Execution(format!(
            "image provider error: http_{status}"
        )));
    }
    parse_openai_or_minimax_image_response(target, model_name.to_owned(), "", &raw_body)
}

fn push_multipart_field(buf: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    buf.extend_from_slice(b"--");
    buf.extend_from_slice(boundary.as_bytes());
    buf.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
    buf.extend_from_slice(name.as_bytes());
    buf.extend_from_slice(b"\"\r\n\r\n");
    buf.extend_from_slice(value.as_bytes());
    buf.extend_from_slice(b"\r\n");
}

fn build_openai_multipart_edit_body(
    model_name: &str,
    prompt: &str,
    size: &str,
    reference_data_uris: &[String],
) -> Result<(String, Vec<u8>), ImageGenError> {
    let boundary = format!("----SilianMultipart{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(4096);

    push_multipart_field(&mut body, &boundary, "model", model_name);
    push_multipart_field(&mut body, &boundary, "prompt", prompt);
    push_multipart_field(&mut body, &boundary, "size", size);
    push_multipart_field(&mut body, &boundary, "n", "1");
    push_multipart_field(&mut body, &boundary, "response_format", "b64_json");

    let mut attached = 0usize;
    for (idx, uri) in reference_data_uris.iter().enumerate() {
        let Some((declared_mime, b64)) = parse_data_uri(uri) else {
            continue;
        };
        let Ok(raw) = BASE64.decode(&b64) else {
            continue;
        };
        let Some((sniffed_mime, ext)) = sniff_image_magic(&raw) else {
            continue;
        };
        let content_type = if declared_mime.starts_with("image/") {
            declared_mime.as_str()
        } else {
            sniffed_mime
        };
        let filename = format!("ref_{}.{ext}", idx + 1);
        body.extend_from_slice(b"--");
        body.extend_from_slice(boundary.as_bytes());
        body.extend_from_slice(
            format!(
                "\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&raw);
        body.extend_from_slice(b"\r\n");
        attached += 1;
    }
    if attached == 0 {
        return Err(ImageGenError::Execution(
            "no valid reference images available for multipart edit".into(),
        ));
    }

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");
    Ok((boundary, body))
}

fn generate_image_openai(
    target: &ImageGenTarget,
    model_name: &str,
    prompt: &str,
    aspect_ratio: &str,
    reference_data_uris: &[String],
) -> Result<ImageGenOutcome, ImageGenError> {
    let size = openai_size_from_aspect_ratio(aspect_ratio);
    let mut req = if reference_data_uris.is_empty() {
        let payload = json!({
            "model": model_name,
            "prompt": prompt,
            "n": 1,
            "size": size,
            "response_format": "b64_json",
        });
        target.client.post(&target.generate_url).json(&payload)
    } else {
        let (boundary, multipart_bytes) =
            build_openai_multipart_edit_body(model_name, prompt, size, reference_data_uris)?;
        target
            .client
            .post(&target.edit_url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(multipart_bytes)
    };

    if !target.api_key.is_empty() {
        req = req.bearer_auth(&target.api_key);
    }
    if !target.headers.is_empty() {
        req = req.headers(target.headers.clone());
    }

    let resp = req.send().map_err(|e| {
        if e.is_timeout() {
            ImageGenError::Timeout("openai image request timed out".into())
        } else {
            ImageGenError::Transport("openai image transport error".into())
        }
    })?;
    let (status, raw_body) = read_bounded_image_response(resp)?;
    if status >= 400 {
        return Err(ImageGenError::Execution(format!(
            "image provider error: http_{status}"
        )));
    }
    parse_openai_or_minimax_image_response(target, model_name.to_owned(), size, &raw_body)
}

fn generate_image_gemini(
    target: &ImageGenTarget,
    model_name: &str,
    prompt: &str,
    aspect_ratio: &str,
    reference_data_uris: &[String],
) -> Result<ImageGenOutcome, ImageGenError> {
    let mut parts: Vec<Value> = Vec::with_capacity(reference_data_uris.len() + 1);
    for uri in reference_data_uris {
        if let Some((mime, b64)) = parse_data_uri(uri) {
            parts.push(json!({
                "inlineData": {
                    "mimeType": mime,
                    "data": b64,
                }
            }));
        }
    }
    parts.push(json!({ "text": prompt }));

    let payload = json!({
        "contents": [{
            "role": "user",
            "parts": parts,
        }],
        "generationConfig": {
            "responseModalities": ["IMAGE", "TEXT"],
            "imageConfig": {
                "aspectRatio": aspect_ratio,
            }
        }
    });

    let mut req = target.client.post(&target.generate_url).json(&payload);
    // Send both official Gemini `x-goog-api-key` and standard `Authorization: Bearer` for relays.
    if !target.api_key.is_empty() {
        req = req
            .header("x-goog-api-key", &target.api_key)
            .bearer_auth(&target.api_key);
    }
    if !target.headers.is_empty() {
        req = req.headers(target.headers.clone());
    }

    let resp = req.send().map_err(|e| {
        if e.is_timeout() {
            ImageGenError::Timeout("gemini image request timed out".into())
        } else {
            ImageGenError::Transport("gemini image transport error".into())
        }
    })?;
    let (status, raw_body) = read_bounded_image_response(resp)?;
    if status >= 400 {
        return Err(ImageGenError::Execution(format!(
            "gemini image provider error: http_{status}"
        )));
    }

    let body: Value = serde_json::from_slice(&raw_body)
        .map_err(|_| ImageGenError::Execution("invalid gemini image JSON response".into()))?;
    let resp_parts = body
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ImageGenError::Execution(
                "gemini image response missing candidates[].content.parts".into(),
            )
        })?;

    let mut image_bytes_opt: Option<Vec<u8>> = None;
    let mut revised_parts: Vec<String> = Vec::new();
    for part in resp_parts {
        if image_bytes_opt.is_none()
            && let Some(inline) = part.get("inlineData").or_else(|| part.get("inline_data"))
            && let Some(b64) = inline
                .get("data")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        {
            let decoded = BASE64.decode(b64.trim()).map_err(|_| {
                ImageGenError::Execution("invalid base64 in gemini inlineData".into())
            })?;
            if sniff_image_magic(&decoded).is_none() {
                return Err(ImageGenError::Execution(
                    "gemini inlineData payload failed image magic-byte check".into(),
                ));
            }
            image_bytes_opt = Some(decoded);
        } else if let Some(txt) = part
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            revised_parts.push(txt.to_owned());
        }
    }

    let Some(image_bytes) = image_bytes_opt else {
        return Err(ImageGenError::Execution(
            "gemini response missing image inlineData".into(),
        ));
    };

    Ok(ImageGenOutcome {
        image_bytes,
        model: model_name.to_owned(),
        revised_prompt: revised_parts.join("\n"),
        size: aspect_ratio.to_owned(),
    })
}

fn resolve_gemini_image_url(base_url: &str, remote_model: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with(":generateContent") {
        return trimmed.to_owned();
    }
    let clean_model = remote_model.trim().trim_start_matches("models/");
    if trimmed.ends_with(&format!("/models/{clean_model}")) {
        format!("{trimmed}:generateContent")
    } else if trimmed.ends_with("/models") {
        format!("{trimmed}/{clean_model}:generateContent")
    } else {
        format!("{trimmed}/models/{clean_model}:generateContent")
    }
}

impl RoleGateway for ProviderHubSnapshot {
    fn limits(&self) -> &LimitsPolicy {
        &self.limits
    }

    fn policy(&self, role: Role) -> &EndpointPolicy {
        self.roles
            .get(&role)
            .map(|r| &r.policy)
            .unwrap_or_else(|| unconfigured_fallback_policy(role))
    }

    fn policy_for_slot(&self, slot: &str, fallback: Role) -> &EndpointPolicy {
        match self.text_slots.get(slot) {
            Some(ResolvedTextSlot::Client(rc)) => &rc.policy,
            Some(ResolvedTextSlot::Inherit(r)) => self.policy(*r),
            _ => self.policy(fallback),
        }
    }

    fn deliberate_system_prompt(&self, input: &DeliberateInput) -> Option<String> {
        Some(render_deliberate_system_prompt(input))
    }

    fn express_system_prompt(&self, input: &ExpressInput) -> Option<String> {
        Some(render_express_system_prompt(input))
    }

    fn review_system_prompt(&self, input: &ReviewInput) -> Option<String> {
        Some(render_review_system_prompt(input))
    }

    fn reflect_system_prompt(&self, input: &ReflectInput) -> Option<String> {
        Some(render_reflect_system_prompt(input))
    }

    fn deliberate(
        &self,
        _ctx: &CallContext,
        input: &DeliberateInput,
    ) -> Result<RoleResult<Proposal>, ModelError> {
        let rc = self
            .roles
            .get(&Role::Deliberate)
            .ok_or(ModelError::Unconfigured)?;
        let use_native_tools = !input.available_tools.is_empty()
            && match rc.policy.tool_mode {
                ToolWireMode::Native => true,
                ToolWireMode::Json => false,
                ToolWireMode::Auto => rc.response_format.is_none(),
            };
        let system_prompt = render_deliberate_system_prompt(input);
        let mut task_input = input.clone();
        task_input.persona = None;
        let mut tail = Vec::with_capacity(1 + input.active_tool_exchange.len());
        if use_native_tools {
            task_input.available_tools.clear();
            task_input.tool_results.clear();
            tail.push(silian_kernel::WireMessage::User {
                content: json!({ "kind": "deliberate_task", "data": task_input }).to_string(),
            });
            tail.extend(input.active_tool_exchange.iter().cloned());
        } else {
            tail.push(silian_kernel::WireMessage::User {
                content: json!({ "kind": "deliberate_task", "data": task_input }).to_string(),
            });
        }
        let deliberate_history = format_classifier_history(&input.history);
        let native_specs = use_native_tools.then_some(input.available_tools.as_slice());
        let schema_overhead = if use_native_tools {
            96u32.saturating_add((input.available_tools.len() as u32).saturating_mul(64))
        } else {
            96
        };
        let out = execute_wire_on_client(
            rc,
            self.roles.get(&Role::Summarize),
            self.limits.max_calls_per_run,
            &self.run_calls,
            Role::Deliberate,
            system_prompt,
            &deliberate_history,
            tail,
            schema_overhead,
            &input.audience_kind,
            "",
            native_specs,
        )?;
        if let Some(calls) = out.tool_calls {
            return Ok(RoleResult {
                value: Proposal::ToolCalls { calls },
                meta: out.meta,
            });
        }
        let Some(raw) = out.content else {
            return Err(ModelError::InvalidOutput);
        };
        let value: Proposal = decode_role_json(&raw).map_err(|_| ModelError::InvalidOutput)?;
        Ok(RoleResult {
            value,
            meta: out.meta,
        })
    }

    fn express(
        &self,
        _ctx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        let rc = self
            .roles
            .get(&Role::Express)
            .ok_or(ModelError::Unconfigured)?;
        self.run_express_with_rc(rc, input)
    }

    fn express_slot(
        &self,
        slot: &str,
        ctx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        match self.text_slots.get(slot) {
            Some(ResolvedTextSlot::Disabled) => Err(ModelError::SlotDisabled(slot.to_owned())),
            Some(ResolvedTextSlot::Client(rc)) => self.run_express_with_rc(rc, input),
            Some(ResolvedTextSlot::Inherit(r)) => {
                let rc = self.roles.get(r).ok_or(ModelError::Unconfigured)?;
                self.run_express_with_rc(rc, input)
            }
            None => self.express(ctx, input),
        }
    }

    fn review(
        &self,
        _ctx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        let rc = self
            .roles
            .get(&Role::Review)
            .ok_or(ModelError::Unconfigured)?;
        self.run_review_with_rc(rc, input)
    }

    fn review_slot(
        &self,
        slot: &str,
        ctx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        match self.text_slots.get(slot) {
            Some(ResolvedTextSlot::Disabled) => Err(ModelError::SlotDisabled(slot.to_owned())),
            Some(ResolvedTextSlot::Client(rc)) => self.run_review_with_rc(rc, input),
            Some(ResolvedTextSlot::Inherit(r)) => {
                let rc = self.roles.get(r).ok_or(ModelError::Unconfigured)?;
                self.run_review_with_rc(rc, input)
            }
            None => self.review(ctx, input),
        }
    }

    fn reflect(
        &self,
        _ctx: &CallContext,
        input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, ModelError> {
        let rc = self
            .roles
            .get(&Role::Reflect)
            .ok_or(ModelError::Unconfigured)?;
        let task_msg = silian_kernel::WireMessage::User {
            content: json!({ "kind": "reflect_task", "data": input }).to_string(),
        };
        let system_prompt = render_reflect_system_prompt(input);
        let res: RoleResult<ReflectOutput> = execute_role_on_client(
            rc,
            self.roles.get(&Role::Summarize),
            self.limits.max_calls_per_run,
            &self.run_calls,
            Role::Reflect,
            system_prompt,
            &[],
            vec![task_msg],
            96,
            &input.audience_kind,
            "",
        )?;
        validate_reflect_output(input, &res.value)?;
        Ok(res)
    }

    fn summarize(
        &self,
        _ctx: &CallContext,
        input: &SummarizeInput,
    ) -> Result<RoleResult<SummarizeOutput>, ModelError> {
        let rc = self
            .roles
            .get(&Role::Summarize)
            .ok_or(ModelError::Unconfigured)?;
        let task_msg = silian_kernel::WireMessage::User {
            content: json!({ "kind": "summarize_task", "data": input }).to_string(),
        };
        let res: RoleResult<SummarizeOutput> = execute_role_on_client(
            rc,
            None,
            self.limits.max_calls_per_run,
            &self.run_calls,
            Role::Summarize,
            render_role_system_prompt(Role::Summarize),
            &[],
            vec![task_msg],
            64,
            &input.audience_kind,
            &input.room,
        )?;
        let _ = validate_summarize(input, &res.value)?;
        Ok(res)
    }

    fn complete_neutral(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        contains_private_data: bool,
        max_tokens: Option<u32>,
    ) -> Result<String, ModelError> {
        self.complete_slot_with_meta(
            None,
            system_prompt,
            user_prompt,
            contains_private_data,
            max_tokens,
        )
        .map(|(text, _, _)| text)
    }

    fn complete_slot(
        &self,
        slot: &str,
        system_prompt: &str,
        user_prompt: &str,
        contains_private_data: bool,
        max_tokens: Option<u32>,
    ) -> Result<String, ModelError> {
        self.complete_slot_with_meta(
            Some(slot),
            system_prompt,
            user_prompt,
            contains_private_data,
            max_tokens,
        )
        .map(|(text, _, _)| text)
    }

    fn probe_content_filter(
        &self,
        role: Role,
        text: &str,
        contains_private_data: bool,
    ) -> Result<bool, ModelError> {
        let rc = self.roles.get(&role).ok_or(ModelError::Unconfigured)?;
        probe_content_filter_on_client(
            rc,
            &self.run_calls,
            self.limits.max_calls_per_run,
            text,
            contains_private_data,
        )
    }
}

impl ProviderHubSnapshot {
    fn run_express_with_rc(
        &self,
        rc: &RoleClient,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, ModelError> {
        execute_express_on_client(
            rc,
            self.roles.get(&Role::Summarize),
            self.limits.max_calls_per_run,
            &self.run_calls,
            input,
        )
    }

    fn run_review_with_rc(
        &self,
        rc: &RoleClient,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, ModelError> {
        let task_msg = silian_kernel::WireMessage::User {
            content: json!({ "kind": "review_task", "data": input }).to_string(),
        };
        let system_prompt = render_review_system_prompt(input);
        let res: RoleResult<ReviewDecision> = execute_role_on_client(
            rc,
            self.roles.get(&Role::Summarize),
            self.limits.max_calls_per_run,
            &self.run_calls,
            Role::Review,
            system_prompt,
            &[],
            vec![task_msg],
            48,
            &input.audience_kind,
            "",
        )?;
        validate_review(&res.value)?;
        Ok(res)
    }
}

/// Thread-safe hot-swappable Provider Hub managing Master Key and atomic `ProviderHubSnapshot` replacement.
pub struct ProviderHub {
    master_key: MasterKeyStore,
    current: RwLock<Arc<ProviderHubSnapshot>>,
    run_calls: Arc<AtomicU32>,
}

impl ProviderHub {
    /// Initialize `ProviderHub` from `data_dir` (loading/creating `master.key`) and persisted `v19` state.
    /// Never fails fatally on empty/degraded configs; starts in Setup/Degraded-Ready mode when incomplete.
    pub fn open(data_dir: &Path, initial_state: &ProviderStoreState) -> Self {
        let master_key = MasterKeyStore::load_or_init(data_dir);
        let run_calls = Arc::new(AtomicU32::new(0));
        let snap = build_snapshot_inner(initial_state, &master_key, run_calls.clone(), false)
            .unwrap_or_else(|_| empty_degraded_snapshot(&master_key, run_calls.clone()));
        Self {
            master_key,
            current: RwLock::new(snap),
            run_calls,
        }
    }

    /// Construct with an explicit `MasterKeyStore` (for deterministic tests).
    pub fn with_master_key(master_key: MasterKeyStore, initial_state: &ProviderStoreState) -> Self {
        let run_calls = Arc::new(AtomicU32::new(0));
        let snap = build_snapshot_inner(initial_state, &master_key, run_calls.clone(), false)
            .unwrap_or_else(|_| empty_degraded_snapshot(&master_key, run_calls.clone()));
        Self {
            master_key,
            current: RwLock::new(snap),
            run_calls,
        }
    }

    /// Acquire the latest immutable `Arc<ProviderHubSnapshot>` via microsecond read lock.
    /// Callers MUST drop any lock before network/DB I/O — this method already releases the lock on return.
    pub fn snapshot(&self) -> Arc<ProviderHubSnapshot> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn master_key(&self) -> &MasterKeyStore {
        &self.master_key
    }

    /// Reset the process/daily model invocation counter (e.g. at local midnight) and return the
    /// previous count.
    pub fn reset_run_calls(&self) -> u32 {
        self.run_calls.swap(0, Ordering::SeqCst)
    }

    /// Atomically replace the active snapshot after a SQLite commit succeeds.
    pub fn swap_snapshot(&self, next: Arc<ProviderHubSnapshot>) {
        let mut guard = self.current.write().unwrap_or_else(|e| e.into_inner());
        *guard = next;
    }

    /// Leniently recompile the active snapshot from `ProviderStoreState` (entering Degraded-Ready if incomplete).
    pub fn reload_from_state(&self, state: &ProviderStoreState) {
        if let Ok(snap) =
            build_snapshot_inner(state, &self.master_key, self.run_calls.clone(), false)
        {
            self.swap_snapshot(snap);
        }
    }

    /// Two-phase pre-compilation: validate & build candidate snapshot strictly outside any SQLite transaction.
    pub fn build_candidate_snapshot(
        &self,
        candidate_state: &ProviderStoreState,
    ) -> Result<Arc<ProviderHubSnapshot>, ConfigError> {
        build_snapshot_inner(
            candidate_state,
            &self.master_key,
            self.run_calls.clone(),
            true,
        )
    }

    /// Build sanitized `ProvidersOverviewResp` (all API keys & proxy credentials masked).
    pub fn build_overview(&self, state: &ProviderStoreState) -> ProvidersOverviewResp {
        let snap = self.snapshot();
        let sources: Vec<ProviderSourceView> = state
            .sources
            .iter()
            .map(|s| {
                let status = snap
                    .source_statuses
                    .get(&s.source_id)
                    .copied()
                    .unwrap_or_else(|| resolve_source_secret(s, &self.master_key).1);
                let headers =
                    serde_json::from_str::<BTreeMap<String, String>>(&s.custom_headers_json)
                        .unwrap_or_default();
                ProviderSourceView {
                    source_id: s.source_id.clone(),
                    display_name: s.display_name.clone(),
                    protocol: s.protocol,
                    base_url: s.base_url.clone(),
                    auth_mode: s.auth_mode,
                    api_key_env: s.api_key_env.clone(),
                    api_key_hint: s.api_key_hint.clone(),
                    secret_status: status,
                    proxy_mode: s.proxy_mode,
                    proxy_url: redact_proxy_url(&s.proxy_url),
                    allow_private_endpoint: s.allow_private_endpoint,
                    allow_private_data: s.allow_private_data,
                    default_timeout_ms: s.default_timeout_ms,
                    custom_headers: headers,
                    enabled: s.enabled,
                    created_at_ms: s.created_at_ms,
                    updated_at_ms: s.updated_at_ms,
                }
            })
            .collect();

        let models: Vec<ModelInstanceView> = state
            .models
            .iter()
            .map(|m| ModelInstanceView {
                model_id: m.model_id.clone(),
                source_id: m.source_id.clone(),
                display_name: m.display_name.clone(),
                remote_model: m.remote_model.clone(),
                capability: m.capability,
                max_context_tokens: m.max_context_tokens,
                max_output_tokens: m.max_output_tokens,
                embedding_dimension: m.embedding_dimension,
                default_params: serde_json::from_str(&m.default_params_json)
                    .unwrap_or_else(|_| json!({})),
                enabled: m.enabled,
                created_at_ms: m.created_at_ms,
                updated_at_ms: m.updated_at_ms,
            })
            .collect();

        let slot_rows_by_key: BTreeMap<&str, &ModelRoutingSlotRow> = state
            .routing
            .iter()
            .map(|r| (r.slot_key.as_str(), r))
            .collect();

        let routing: Vec<RoutingSlotView> = all_slot_metas()
            .iter()
            .map(|meta| {
                let row = slot_rows_by_key.get(meta.slot_key).copied();
                let (binding_mode, model_id, overrides, updated_at_ms, updated_by) = match row {
                    Some(r) => (
                        r.binding_mode,
                        r.model_id.clone(),
                        serde_json::from_str(&r.overrides_json).unwrap_or_else(|_| json!({})),
                        r.updated_at_ms,
                        r.updated_by.clone(),
                    ),
                    None => (meta.default_mode, None, json!({}), 0, "default".to_owned()),
                };
                let effective_model_id =
                    snap.effective_routing.get(meta.slot_key).cloned().flatten();
                RoutingSlotView {
                    slot_key: meta.slot_key.to_owned(),
                    binding_mode,
                    model_id,
                    effective_model_id,
                    inherit_target: meta.inherit_target.map(str::to_owned),
                    overrides,
                    updated_at_ms,
                    updated_by,
                }
            })
            .collect();

        let limits = parse_limits_from_rows(&state.routing);
        let mut network = state.network.clone();
        network.default_proxy_url = redact_proxy_url(&network.default_proxy_url);

        ProvidersOverviewResp {
            health: snap.health.clone(),
            sources,
            models,
            routing,
            limits,
            calls_used: snap.calls_used(),
            network,
        }
    }

    /// Validate and prepare a `ProviderSourceRow` (encrypting plaintext key or preserving old ciphertext).
    pub fn prepare_source_row(
        &self,
        req: &ProviderSourceUpsertReq,
        explicit_id: Option<&str>,
        existing: Option<&ProviderSourceRow>,
        now_ms: i64,
    ) -> Result<ProviderSourceRow, ConfigError> {
        let source_id = explicit_id
            .or(req.source_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ConfigError("source_id is required".into()))?
            .to_owned();
        if !is_valid_provider_identifier(&source_id) {
            return Err(ConfigError(
                "source_id must match [a-zA-Z0-9._-]{1,64}".into(),
            ));
        }
        let display_name = req.display_name.trim().to_owned();
        if display_name.is_empty() || display_name.chars().count() > 120 {
            return Err(ConfigError("display_name must be 1..=120 chars".into()));
        }
        let base_url = req.base_url.trim().to_owned();
        validate_endpoint_with_policy(&source_id, &base_url, req.allow_private_endpoint)?;

        let timeout_ms = req.default_timeout_ms.unwrap_or(30_000);
        if !(1_000..=900_000).contains(&timeout_ms) {
            return Err(ConfigError(
                "default_timeout_ms must be in 1000..=900000".into(),
            ));
        }

        // Validate custom headers against strict whitelist
        let _ = validate_custom_headers(&source_id, req.custom_headers.clone())?;
        let custom_headers_json = match &req.custom_headers {
            Some(map) => serde_json::to_string(map)
                .map_err(|_| ConfigError("failed to serialize custom_headers".into()))?,
            None => existing
                .map(|e| e.custom_headers_json.clone())
                .unwrap_or_else(|| "{}".to_owned()),
        };

        // Resolve proxy URL (preserve old unredacted URL if admin submitted the redacted placeholder back)
        let proxy_url = match req.proxy_mode {
            ProxyMode::Explicit => {
                let raw_p = req.proxy_url.as_deref().unwrap_or("").trim();
                let eff = if let Some(prev) = existing
                    && !prev.proxy_url.is_empty()
                    && raw_p == redact_proxy_url(&prev.proxy_url)
                {
                    prev.proxy_url.clone()
                } else {
                    raw_p.to_owned()
                };
                validate_proxy_url(&eff)?;
                eff
            }
            _ => String::new(),
        };

        // Resolve auth credentials (encrypt plaintext or preserve old ciphertext)
        let (api_key_env, api_key_ciphertext, api_key_nonce, api_key_hint) = match req.auth_mode {
            AuthMode::None => (String::new(), None, None, String::new()),
            AuthMode::EnvRef => {
                let env_name = req
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ConfigError("api_key_env is required when auth_mode='env_ref'".into())
                    })?;
                if !is_valid_env_name(env_name) {
                    return Err(ConfigError(format!("invalid api_key_env '{env_name}'")));
                }
                (env_name.to_owned(), None, None, String::new())
            }
            AuthMode::Encrypted => {
                let plain_opt = req
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(plain) = plain_opt {
                    let (ct, nonce, hint) = self
                        .master_key
                        .encrypt_secret(&source_id, plain)
                        .map_err(ConfigError)?;
                    (String::new(), Some(ct), Some(nonce), hint)
                } else if !req.clear_api_key
                    && let Some(prev) = existing
                    && prev.auth_mode == AuthMode::Encrypted
                    && prev.api_key_ciphertext.is_some()
                    && prev.api_key_nonce.is_some()
                {
                    (
                        String::new(),
                        prev.api_key_ciphertext.clone(),
                        prev.api_key_nonce.clone(),
                        prev.api_key_hint.clone(),
                    )
                } else {
                    return Err(ConfigError(
                        "api_key is required when auth_mode='encrypted'".into(),
                    ));
                }
            }
        };

        Ok(ProviderSourceRow {
            source_id,
            display_name,
            protocol: req.protocol,
            base_url,
            auth_mode: req.auth_mode,
            api_key_env,
            api_key_ciphertext,
            api_key_nonce,
            api_key_hint,
            proxy_mode: req.proxy_mode,
            proxy_url,
            allow_private_endpoint: req.allow_private_endpoint,
            allow_private_data: req.allow_private_data,
            default_timeout_ms: timeout_ms,
            custom_headers_json,
            enabled: req.enabled.unwrap_or(true),
            created_at_ms: existing.map_or(now_ms, |e| e.created_at_ms),
            updated_at_ms: now_ms,
        })
    }

    /// Validate and prepare a `ModelInstanceRow` against the existing `ProviderStoreState`.
    pub fn prepare_model_row(
        &self,
        req: &ModelInstanceUpsertReq,
        explicit_id: Option<&str>,
        state: &ProviderStoreState,
        existing: Option<&ModelInstanceRow>,
        now_ms: i64,
    ) -> Result<ModelInstanceRow, ConfigError> {
        let model_id = explicit_id
            .or(req.model_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ConfigError("model_id is required".into()))?
            .to_owned();
        if !is_valid_provider_identifier(&model_id) {
            return Err(ConfigError(
                "model_id must match [a-zA-Z0-9._-]{1,64}".into(),
            ));
        }
        let source_id = req.source_id.trim().to_owned();
        let source = state
            .sources
            .iter()
            .find(|s| s.source_id == source_id)
            .ok_or_else(|| ConfigError(format!("unknown source_id '{source_id}'")))?;
        if !source.protocol.supports_capability(req.capability) {
            return Err(ConfigError(format!(
                "source protocol '{}' does not support capability '{}'",
                source.protocol.as_str(),
                req.capability.as_str()
            )));
        }
        let display_name = req.display_name.trim().to_owned();
        if display_name.is_empty() || display_name.chars().count() > 120 {
            return Err(ConfigError("display_name must be 1..=120 chars".into()));
        }
        let remote_model = req.remote_model.trim().to_owned();
        if remote_model.is_empty() || remote_model.chars().count() > 160 {
            return Err(ConfigError("remote_model must be 1..=160 chars".into()));
        }
        let max_context_tokens = req.max_context_tokens.unwrap_or(0);
        let max_output_tokens = req.max_output_tokens.unwrap_or(2048);
        if max_output_tokens > 65_536 {
            return Err(ConfigError("max_output_tokens must be <= 65536".into()));
        }
        let embedding_dimension = req.embedding_dimension.unwrap_or(0);
        if req.capability == ModelCapability::Embedding
            && (embedding_dimension == 0 || embedding_dimension > 8192)
        {
            return Err(ConfigError(
                "embedding_dimension must be in 1..=8192 for embedding models".into(),
            ));
        }
        let default_params = req.default_params.clone().unwrap_or_else(|| json!({}));
        if !default_params.is_object() {
            return Err(ConfigError("default_params must be a JSON object".into()));
        }
        let default_params_json = serde_json::to_string(&default_params)
            .map_err(|_| ConfigError("failed to serialize default_params".into()))?;

        Ok(ModelInstanceRow {
            model_id,
            source_id,
            display_name,
            remote_model,
            capability: req.capability,
            max_context_tokens,
            max_output_tokens,
            embedding_dimension,
            default_params_json,
            enabled: req.enabled.unwrap_or(true),
            created_at_ms: existing.map_or(now_ms, |e| e.created_at_ms),
            updated_at_ms: now_ms,
        })
    }

    /// Validate routing patches & `_limits` and return rows to upsert atomically.
    pub fn prepare_routing_rows(
        &self,
        req: &RoutingUpdateReq,
        state: &ProviderStoreState,
        now_ms: i64,
    ) -> Result<Vec<ModelRoutingSlotRow>, ConfigError> {
        let models_by_id: BTreeMap<&str, &ModelInstanceRow> = state
            .models
            .iter()
            .map(|m| (m.model_id.as_str(), m))
            .collect();

        let mut out = Vec::with_capacity(req.slots.len() + 1);
        let mut seen = BTreeSet::new();

        for patch in &req.slots {
            let key = patch.slot_key.trim();
            if !seen.insert(key.to_owned()) {
                return Err(ConfigError(format!("duplicate slot_key '{key}'")));
            }
            let meta = slot_meta(key)
                .ok_or_else(|| ConfigError(format!("unknown routing slot_key '{key}'")))?;

            if patch.binding_mode == SlotBindingMode::Disabled && !meta.allow_disabled {
                return Err(ConfigError(format!("core slot '{key}' cannot be disabled")));
            }
            if patch.binding_mode == SlotBindingMode::Inherit && meta.inherit_target.is_none() {
                return Err(ConfigError(format!(
                    "slot '{key}' does not support inherit mode"
                )));
            }

            let model_id = match patch.binding_mode {
                SlotBindingMode::Explicit => {
                    let mid = patch
                        .model_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            ConfigError(format!("slot '{key}' requires model_id in explicit mode"))
                        })?;
                    let model = models_by_id.get(mid).copied().ok_or_else(|| {
                        ConfigError(format!("slot '{key}' references unknown model_id '{mid}'"))
                    })?;
                    if !meta.accepts_capability(model.capability) {
                        return Err(ConfigError(format!(
                            "slot '{key}' is incompatible with model '{mid}' capability '{}'",
                            model.capability.as_str()
                        )));
                    }
                    Some(mid.to_owned())
                }
                SlotBindingMode::Inherit | SlotBindingMode::Disabled => None,
            };

            let overrides_val = patch.overrides.clone().unwrap_or_else(|| json!({}));
            if !overrides_val.is_object() {
                return Err(ConfigError(format!(
                    "slot '{key}': overrides must be a JSON object"
                )));
            }
            let overrides_json = serde_json::to_string(&overrides_val)
                .map_err(|_| ConfigError(format!("slot '{key}': invalid overrides JSON")))?;

            out.push(ModelRoutingSlotRow {
                slot_key: key.to_owned(),
                binding_mode: patch.binding_mode,
                model_id,
                overrides_json,
                updated_at_ms: now_ms,
                updated_by: "admin".to_owned(),
            });
        }

        if let Some(lim) = req.limits {
            if !(1_000..=600_000).contains(&lim.turn_timeout_ms)
                || !(1..=100).contains(&lim.max_calls_per_turn)
                || lim.max_calls_per_run > 1_000_000
            {
                return Err(ConfigError(
                    "invalid limits: turn_timeout_ms in 1000..=600000, max_calls_per_turn in 1..=100, max_calls_per_run in 0..=1000000 (0 = unlimited)"
                        .into(),
                ));
            }
            let overrides_json = serde_json::to_string(&lim)
                .map_err(|_| ConfigError("failed to serialize limits".into()))?;
            out.push(ModelRoutingSlotRow {
                slot_key: LIMITS_SLOT_KEY.to_owned(),
                binding_mode: SlotBindingMode::Disabled,
                model_id: None,
                overrides_json,
                updated_at_ms: now_ms,
                updated_by: "admin".to_owned(),
            });
        }

        Ok(out)
    }

    /// Validate global `NetworkProxyConfigDto` (preserving stored unredacted URL when redacted placeholder echoed).
    pub fn validate_network_config(
        &self,
        incoming: &NetworkProxyConfigDto,
        existing: &NetworkProxyConfigDto,
        now_ms: i64,
    ) -> Result<NetworkProxyConfigDto, ConfigError> {
        let default_proxy_url = match incoming.default_proxy_mode {
            GlobalProxyMode::Explicit => {
                let raw = incoming.default_proxy_url.trim();
                let eff = if !existing.default_proxy_url.is_empty()
                    && raw == redact_proxy_url(&existing.default_proxy_url)
                {
                    existing.default_proxy_url.clone()
                } else {
                    raw.to_owned()
                };
                validate_proxy_url(&eff)?;
                eff
            }
            GlobalProxyMode::Direct | GlobalProxyMode::Env => String::new(),
        };
        let no_proxy = incoming.no_proxy.trim().to_owned();
        if no_proxy.len() > 2048 || no_proxy.chars().any(char::is_control) {
            return Err(ConfigError(
                "no_proxy must be single-line and <= 2048 bytes".into(),
            ));
        }
        Ok(NetworkProxyConfigDto {
            default_proxy_mode: incoming.default_proxy_mode,
            default_proxy_url,
            no_proxy,
            sidecar_forward_env: incoming.sidecar_forward_env,
            updated_at_ms: now_ms,
            updated_by: "admin".to_owned(),
        })
    }

    /// Execute an off-transaction bounded connectivity probe (never returns plaintext keys).
    pub fn test_connection(
        &self,
        state: &ProviderStoreState,
        req: &ProviderTestReq,
    ) -> ProviderTestResp {
        let t0 = Instant::now();
        let make_err = |code: &str, summary: String, proxy_used: String, model: Option<String>| {
            ProviderTestResp {
                ok: false,
                status_code: None,
                latency_ms: t0.elapsed().as_millis() as u64,
                resolved_model: model,
                proxy_used,
                error_code: Some(code.to_owned()),
                error_summary: Some(truncate_chars(&summary, 240)),
            }
        };

        // 1. Resolve target source (draft > saved by source_id > saved by model_id)
        let saved_model = req
            .model_id
            .as_deref()
            .and_then(|mid| state.models.iter().find(|m| m.model_id == mid));

        let saved_source_id = req
            .source_id
            .as_deref()
            .or_else(|| {
                req.draft_source
                    .as_ref()
                    .and_then(|d| d.source_id.as_deref())
            })
            .or_else(|| req.draft_model.as_ref().map(|d| d.source_id.as_str()))
            .or_else(|| saved_model.map(|m| m.source_id.as_str()));

        let saved_source =
            saved_source_id.and_then(|sid| state.sources.iter().find(|s| s.source_id == sid));

        let (
            protocol,
            base_url,
            allow_private_endpoint,
            proxy_mode,
            proxy_url,
            timeout_ms,
            headers_map,
            api_key,
        ) = if let Some(draft) = &req.draft_source {
            let p_url = match draft.proxy_mode {
                ProxyMode::Explicit => {
                    let raw = draft.proxy_url.as_deref().unwrap_or("").trim();
                    if let Some(prev) = saved_source
                        && !prev.proxy_url.is_empty()
                        && raw == redact_proxy_url(&prev.proxy_url)
                    {
                        prev.proxy_url.clone()
                    } else {
                        raw.to_owned()
                    }
                }
                _ => String::new(),
            };
            let key = match draft.auth_mode {
                AuthMode::None => String::new(),
                AuthMode::EnvRef => {
                    let env_name = draft.api_key_env.as_deref().unwrap_or("").trim();
                    if !is_valid_env_name(env_name) {
                        return make_err(
                            "invalid_env_var",
                            format!("invalid api_key_env '{env_name}'"),
                            "direct".into(),
                            None,
                        );
                    }
                    match std::env::var(env_name)
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                    {
                        Some(k) => k,
                        None => {
                            return make_err(
                                "env_missing",
                                format!("environment variable '{env_name}' is not set"),
                                "direct".into(),
                                None,
                            );
                        }
                    }
                }
                AuthMode::Encrypted => {
                    if let Some(plain) = draft
                        .api_key
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        plain.to_owned()
                    } else if let Some(prev) = saved_source {
                        let (opt_key, status) = resolve_source_secret(prev, &self.master_key);
                        match opt_key {
                            Some(k) => k,
                            None => {
                                return make_err(
                                    status.as_str(),
                                    "stored secret cannot be decrypted".into(),
                                    "direct".into(),
                                    None,
                                );
                            }
                        }
                    } else {
                        return make_err(
                            "missing_api_key",
                            "api_key is required for encrypted draft test".into(),
                            "direct".into(),
                            None,
                        );
                    }
                }
            };
            let hdrs = match validate_custom_headers("test", draft.custom_headers.clone()) {
                Ok((h, _)) => h,
                Err(e) => return make_err("invalid_headers", e.to_string(), "direct".into(), None),
            };
            (
                draft.protocol,
                draft.base_url.trim().to_owned(),
                draft.allow_private_endpoint,
                draft.proxy_mode,
                p_url,
                draft.default_timeout_ms.unwrap_or(15_000),
                hdrs,
                key,
            )
        } else if let Some(src) = saved_source {
            let (opt_key, status) = resolve_source_secret(src, &self.master_key);
            let key = match (src.auth_mode, opt_key) {
                (AuthMode::None, _) => String::new(),
                (_, Some(k)) => k,
                (_, None) => {
                    return make_err(
                        status.as_str(),
                        format!(
                            "source '{}' credential unavailable ({})",
                            src.source_id,
                            status.as_str()
                        ),
                        "direct".into(),
                        None,
                    );
                }
            };
            let raw_hdrs =
                serde_json::from_str::<BTreeMap<String, String>>(&src.custom_headers_json).ok();
            let hdrs = validate_custom_headers(&src.source_id, raw_hdrs)
                .map(|(h, _)| h)
                .unwrap_or_default();
            (
                src.protocol,
                src.base_url.clone(),
                src.allow_private_endpoint,
                src.proxy_mode,
                src.proxy_url.clone(),
                src.default_timeout_ms,
                hdrs,
                key,
            )
        } else {
            return make_err(
                "source_not_found",
                "no source_id or draft_source provided".into(),
                "direct".into(),
                None,
            );
        };

        let (capability, remote_model) = if let Some(dm) = &req.draft_model {
            (dm.capability, dm.remote_model.trim().to_owned())
        } else if let Some(sm) = saved_model {
            (sm.capability, sm.remote_model.clone())
        } else {
            let cap = default_capability_for_protocol(protocol);
            (cap, "probe".to_owned())
        };

        let endpoint_url = if protocol == ProviderProtocol::GeminiCompatible
            && matches!(
                capability,
                ModelCapability::Chat
                    | ModelCapability::Vision
                    | ModelCapability::Omni
                    | ModelCapability::Audio
                    | ModelCapability::Video
            ) {
            resolve_gemini_generate_url(&base_url, &remote_model)
        } else {
            resolve_endpoint_url(&base_url, protocol, capability)
        };
        if let Err(e) = validate_endpoint_with_policy("test", &endpoint_url, allow_private_endpoint)
        {
            return make_err(
                "endpoint_rejected",
                e.to_string(),
                "direct".into(),
                Some(remote_model),
            );
        }

        let effective_proxy =
            match resolve_effective_proxy(&state.network, proxy_mode, &proxy_url, &endpoint_url) {
                Ok(p) => p,
                Err(e) => {
                    return make_err(
                        "invalid_proxy",
                        e.to_string(),
                        redact_proxy_url(&proxy_url),
                        Some(remote_model),
                    );
                }
            };
        let proxy_used = effective_proxy.display_redacted();

        let total_ms = timeout_ms.clamp(1_000, 15_000);
        let connect_ms = total_ms.min(5_000);
        let client = match build_blocking_client(&HttpClientSpec {
            connect_timeout: Duration::from_millis(connect_ms),
            timeout: Duration::from_millis(total_ms),
            proxy: effective_proxy,
        }) {
            Ok(c) => c,
            Err(e) => {
                return make_err(
                    "client_build_failed",
                    e.to_string(),
                    proxy_used,
                    Some(remote_model),
                );
            }
        };

        // Construct minimal non-destructive probe per capability
        let is_gemini_native_chat = protocol == ProviderProtocol::GeminiCompatible
            && matches!(
                capability,
                ModelCapability::Chat
                    | ModelCapability::Vision
                    | ModelCapability::Omni
                    | ModelCapability::Audio
                    | ModelCapability::Video
            );
        let req_builder = match capability {
            ModelCapability::Chat
            | ModelCapability::Vision
            | ModelCapability::Omni
            | ModelCapability::Audio
            | ModelCapability::Video => {
                if is_gemini_native_chat {
                    client.post(&endpoint_url).json(&json!({
                        "contents": [{ "role": "user", "parts": [{ "text": "ping" }] }],
                        "generationConfig": { "maxOutputTokens": 4 }
                    }))
                } else {
                    client.post(&endpoint_url).json(&json!({
                        "model": remote_model,
                        "messages": [{ "role": "user", "content": "ping" }],
                        "max_tokens": 1,
                        "stream": false
                    }))
                }
            }
            ModelCapability::Embedding => client.post(&endpoint_url).json(&json!({
                "model": remote_model,
                "input": "ping"
            })),
            ModelCapability::Rerank => client.post(&endpoint_url).json(&json!({
                "model": remote_model,
                "query": "ping",
                "documents": ["ping"],
                "top_n": 1
            })),
            ModelCapability::WebSearch => client.post(&endpoint_url).json(&json!({
                "query": "ping",
                "max_results": 1
            })),
            ModelCapability::ImageGen => {
                if req.allow_paid_probe {
                    client.post(&endpoint_url).json(&json!({
                        "model": remote_model,
                        "prompt": "minimal solid gray square",
                        "n": 1
                    }))
                } else {
                    // Non-billed endpoint/auth probe (GET /models on same origin or base_url)
                    let probe_url = derive_models_probe_url(&base_url);
                    client.get(&probe_url)
                }
            }
        };

        let mut final_req = req_builder;
        if !api_key.is_empty() {
            final_req = if is_gemini_native_chat {
                final_req.header("x-goog-api-key", &api_key)
            } else {
                final_req.bearer_auth(&api_key)
            };
        }
        if !headers_map.is_empty() {
            final_req = final_req.headers(headers_map);
        }

        match final_req.send() {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let mut body = Vec::new();
                let _ = resp
                    .take((MAX_TEST_RESPONSE_BYTES as u64).saturating_add(1))
                    .read_to_end(&mut body);
                let ok = (200..300).contains(&status);
                let mut summary = if ok {
                    None
                } else {
                    let raw = String::from_utf8_lossy(&body);
                    let cleaned = scrub_secret_text(&raw, &api_key);
                    Some(truncate_chars(&cleaned, 200))
                };
                if !ok && summary.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    summary = Some(format!("HTTP {status}"));
                }
                ProviderTestResp {
                    ok,
                    status_code: Some(status),
                    latency_ms: t0.elapsed().as_millis() as u64,
                    resolved_model: Some(remote_model),
                    proxy_used,
                    error_code: (!ok).then(|| format!("http_{status}")),
                    error_summary: summary,
                }
            }
            Err(err) => {
                let code = if err.is_timeout() {
                    "timeout"
                } else if err.is_connect() {
                    "connect_error"
                } else {
                    "transport_error"
                };
                let sanitized = scrub_secret_text(&err.to_string(), &api_key);
                make_err(code, sanitized, proxy_used, Some(remote_model))
            }
        }
    }

    /// Convert a legacy `format = 2` TOML string into two-layer `v19` `ProviderStoreState`
    /// for one-time seed import (encrypts plaintext `api_key`, preserves `api_key_env`,
    /// auto-enables `allow_private_endpoint` for `127.0.0.1`/`[::1]`).
    pub fn convert_legacy_toml_to_store_state(
        &self,
        raw_text: &str,
        now_ms: i64,
    ) -> Result<ProviderStoreState, ConfigError> {
        let parsed: RawProvidersFile = toml::from_str(raw_text).map_err(|e| {
            ConfigError(format!(
                "invalid legacy provider config syntax/fields: {}",
                sanitize_toml_err(&e)
            ))
        })?;
        if parsed.format != Some(2) {
            return Err(ConfigError(
                "legacy providers seed requires format = 2".into(),
            ));
        }
        let limits_raw = parsed
            .limits
            .ok_or_else(|| ConfigError("missing required [limits] section".into()))?;
        if limits_raw.turn_timeout_ms == 0 || limits_raw.max_calls_per_turn == 0 {
            return Err(ConfigError(
                "[limits] turn_timeout_ms and max_calls_per_turn must be > 0".into(),
            ));
        }

        let mut sources: Vec<ProviderSourceRow> = Vec::new();
        let mut source_dedup: BTreeMap<(String, String, String, String), String> = BTreeMap::new();
        let mut models: Vec<ModelInstanceRow> = Vec::new();
        let mut routing: Vec<ModelRoutingSlotRow> = Vec::new();

        let ensure_source = |sources: &mut Vec<ProviderSourceRow>,
                             dedup: &mut BTreeMap<(String, String, String, String), String>,
                             protocol: ProviderProtocol,
                             endpoint: &str,
                             api_key: Option<&str>,
                             api_key_env: Option<&str>,
                             allow_private_data: bool,
                             timeout_ms: u64,
                             custom_headers: Option<&BTreeMap<String, String>>,
                             label_hint: &str|
         -> Result<String, ConfigError> {
            let trimmed_ep = endpoint.trim().to_owned();
            let allow_priv_ep = is_loopback_http_url(&trimmed_ep);
            validate_endpoint_with_policy(label_hint, &trimmed_ep, allow_priv_ep)?;

            let lit = api_key.map(str::trim).filter(|s| !s.is_empty());
            let env_ref = api_key_env.map(str::trim).filter(|s| !s.is_empty());
            let (auth_mode, key_tag) = if let Some(e) = env_ref {
                (AuthMode::EnvRef, format!("env:{e}"))
            } else if let Some(k) = lit {
                (AuthMode::Encrypted, format!("lit:{}", mask_secret(k)))
            } else {
                (AuthMode::None, "none".to_owned())
            };

            let dedup_key = (
                trimmed_ep.clone(),
                protocol.as_str().to_owned(),
                auth_mode.as_str().to_owned(),
                key_tag,
            );
            if let Some(existing_id) = dedup.get(&dedup_key) {
                if allow_private_data
                    && let Some(row) = sources.iter_mut().find(|s| &s.source_id == existing_id)
                {
                    row.allow_private_data = true;
                }
                return Ok(existing_id.clone());
            }

            let source_id = format!("seed_{}_{}", label_hint, sources.len() + 1);
            let (ct, nonce, hint, env_str) = match auth_mode {
                AuthMode::None => (None, None, String::new(), String::new()),
                AuthMode::EnvRef => {
                    let e = env_ref.unwrap_or("");
                    if !is_valid_env_name(e) {
                        return Err(ConfigError(format!(
                            "{label_hint}: invalid api_key_env '{e}'"
                        )));
                    }
                    (None, None, String::new(), e.to_owned())
                }
                AuthMode::Encrypted => {
                    let plain = lit.unwrap_or("");
                    let (c, n, h) = self
                        .master_key
                        .encrypt_secret(&source_id, plain)
                        .map_err(ConfigError)?;
                    (Some(c), Some(n), h, String::new())
                }
            };
            let hdr_json = custom_headers
                .and_then(|m| serde_json::to_string(m).ok())
                .unwrap_or_else(|| "{}".to_owned());

            sources.push(ProviderSourceRow {
                source_id: source_id.clone(),
                display_name: format!("Seeded {label_hint}"),
                protocol,
                base_url: trimmed_ep,
                auth_mode,
                api_key_env: env_str,
                api_key_ciphertext: ct,
                api_key_nonce: nonce,
                api_key_hint: hint,
                proxy_mode: ProxyMode::Inherit,
                proxy_url: String::new(),
                allow_private_endpoint: allow_priv_ep,
                allow_private_data,
                default_timeout_ms: timeout_ms.clamp(1_000, 900_000),
                custom_headers_json: hdr_json,
                enabled: true,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            });
            dedup.insert(dedup_key, source_id.clone());
            Ok(source_id)
        };

        // 1. Five required core roles
        for role in Role::ALL {
            let key = role.as_str();
            let val = parsed.providers.get(key).ok_or_else(|| {
                ConfigError(format!("missing required role section '[providers.{key}]'"))
            })?;
            let raw_role: RawRoleProvider =
                val.clone().try_into().map_err(|e: toml::de::Error| {
                    ConfigError(format!("role {key}: {}", sanitize_toml_err(&e)))
                })?;
            let wire_proto =
                ChatWireProtocol::detect(raw_role.protocol.as_deref(), &raw_role.endpoint)?;
            let src_proto = match wire_proto {
                ChatWireProtocol::GeminiNative => ProviderProtocol::GeminiCompatible,
                ChatWireProtocol::OpenaiCompatible => ProviderProtocol::OpenaiCompatible,
            };
            let source_id = ensure_source(
                &mut sources,
                &mut source_dedup,
                src_proto,
                &raw_role.endpoint,
                raw_role.api_key.as_deref(),
                raw_role.api_key_env.as_deref(),
                raw_role.allow_private,
                raw_role.timeout_ms,
                raw_role.custom_headers.as_ref(),
                key,
            )?;
            let model_id = format!("seed_model_{key}");
            models.push(ModelInstanceRow {
                model_id: model_id.clone(),
                source_id,
                display_name: format!("{key} ({})", raw_role.model),
                remote_model: raw_role.model.trim().to_owned(),
                capability: ModelCapability::Chat,
                max_context_tokens: raw_role.max_context_tokens,
                max_output_tokens: raw_role.max_output_tokens,
                embedding_dimension: 0,
                default_params_json: "{}".to_owned(),
                enabled: true,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            });

            let mut ov = Map::new();
            ov.insert("timeout_ms".into(), json!(raw_role.timeout_ms));
            ov.insert(
                "max_output_tokens".into(),
                json!(raw_role.max_output_tokens),
            );
            ov.insert("allow_private_data".into(), json!(raw_role.allow_private));
            if let Some(ref re) = raw_role.reasoning_effort {
                ov.insert("reasoning_effort".into(), json!(re));
            }
            if let Some(ref rf) = raw_role.response_format {
                ov.insert("response_format".into(), json!(rf));
            }
            if let Some(t) = raw_role.temperature {
                ov.insert("temperature".into(), json!(t));
            }
            if let Some(tp) = raw_role.top_p {
                ov.insert("top_p".into(), json!(tp));
            }
            if let Some(fp) = raw_role.frequency_penalty {
                ov.insert("frequency_penalty".into(), json!(fp));
            }
            if let Some(pp) = raw_role.presence_penalty {
                ov.insert("presence_penalty".into(), json!(pp));
            }
            if let Some(co) = raw_role.context_overflow {
                ov.insert("context_overflow".into(), json!(co));
            }
            if let Some(kr) = raw_role.keep_recent_rounds {
                ov.insert("keep_recent_rounds".into(), json!(kr));
            }
            if let Some(tm) = raw_role.tool_mode {
                ov.insert("tool_mode".into(), json!(tm));
            }
            if let Some(ref eb) = raw_role.custom_extra_body {
                ov.insert("custom_extra_body".into(), json!(eb));
            }

            routing.push(ModelRoutingSlotRow {
                slot_key: format!("role.{key}"),
                binding_mode: SlotBindingMode::Explicit,
                model_id: Some(model_id),
                overrides_json: Value::Object(ov).to_string(),
                updated_at_ms: now_ms,
                updated_by: "seed_import".to_owned(),
            });
        }

        // 2. Optional vision
        if let Some(val) = parsed.providers.get("vision") {
            let raw_vis: crate::vision::RawVisionProvider =
                val.clone().try_into().map_err(|e: toml::de::Error| {
                    ConfigError(format!("role vision: {}", sanitize_toml_err(&e)))
                })?;
            if !raw_vis.endpoint.trim().is_empty() && !raw_vis.model.trim().is_empty() {
                let source_id = ensure_source(
                    &mut sources,
                    &mut source_dedup,
                    ProviderProtocol::OpenaiCompatible,
                    &raw_vis.endpoint,
                    raw_vis.api_key.as_deref(),
                    raw_vis
                        .api_key_env
                        .as_deref()
                        .or(if raw_vis.api_key.is_none() {
                            Some(silian_protocol::DEFAULT_VISION_API_KEY_ENV)
                        } else {
                            None
                        }),
                    raw_vis.allow_private,
                    raw_vis.timeout_ms,
                    raw_vis.custom_headers.as_ref(),
                    "vision",
                )?;
                let model_id = "seed_model_vision".to_owned();
                models.push(ModelInstanceRow {
                    model_id: model_id.clone(),
                    source_id,
                    display_name: format!("vision ({})", raw_vis.model),
                    remote_model: raw_vis.model.trim().to_owned(),
                    capability: ModelCapability::Vision,
                    max_context_tokens: 0,
                    max_output_tokens: raw_vis.max_output_tokens,
                    embedding_dimension: 0,
                    default_params_json: "{}".to_owned(),
                    enabled: true,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                });
                let mut ov = Map::new();
                ov.insert("timeout_ms".into(), json!(raw_vis.timeout_ms));
                ov.insert("max_output_tokens".into(), json!(raw_vis.max_output_tokens));
                if let Some(d) = raw_vis.detail {
                    ov.insert("detail".into(), json!(d));
                }
                if let Some(ref re) = raw_vis.reasoning_effort {
                    ov.insert("reasoning_effort".into(), json!(re));
                }
                if let Some(ref rf) = raw_vis.response_format {
                    ov.insert("response_format".into(), json!(rf));
                }
                if let Some(t) = raw_vis.temperature {
                    ov.insert("temperature".into(), json!(t));
                }
                if let Some(tp) = raw_vis.top_p {
                    ov.insert("top_p".into(), json!(tp));
                }
                if let Some(ref eb) = raw_vis.custom_extra_body {
                    ov.insert("custom_extra_body".into(), json!(eb));
                }
                routing.push(ModelRoutingSlotRow {
                    slot_key: "aux.vision".into(),
                    binding_mode: SlotBindingMode::Explicit,
                    model_id: Some(model_id),
                    overrides_json: Value::Object(ov).to_string(),
                    updated_at_ms: now_ms,
                    updated_by: "seed_import".into(),
                });
            }
        }

        // 3. Optional search
        if let Some(val) = parsed.providers.get("search") {
            let raw_search: crate::search::RawSearchProvider =
                val.clone().try_into().map_err(|e: toml::de::Error| {
                    ConfigError(format!("role search: {}", sanitize_toml_err(&e)))
                })?;
            if !raw_search.endpoint.trim().is_empty() {
                let source_id = ensure_source(
                    &mut sources,
                    &mut source_dedup,
                    ProviderProtocol::SearchDeepseek,
                    &raw_search.endpoint,
                    raw_search.api_key.as_deref(),
                    raw_search
                        .api_key_env
                        .as_deref()
                        .or(if raw_search.api_key.is_none() {
                            Some(silian_protocol::DEFAULT_SEARCH_API_KEY_ENV)
                        } else {
                            None
                        }),
                    false,
                    15_000,
                    None,
                    "search",
                )?;
                let model_id = "seed_model_search".to_owned();
                models.push(ModelInstanceRow {
                    model_id: model_id.clone(),
                    source_id,
                    display_name: "DeepSeek Search".into(),
                    remote_model: raw_search.provider.trim().to_owned(),
                    capability: ModelCapability::WebSearch,
                    max_context_tokens: 0,
                    max_output_tokens: 0,
                    embedding_dimension: 0,
                    default_params_json: "{}".to_owned(),
                    enabled: true,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                });
                routing.push(ModelRoutingSlotRow {
                    slot_key: "aux.web_search".into(),
                    binding_mode: SlotBindingMode::Explicit,
                    model_id: Some(model_id),
                    overrides_json: "{}".into(),
                    updated_at_ms: now_ms,
                    updated_by: "seed_import".into(),
                });
            }
        }

        // 4. Optional embedding
        if let Some(emb) = &parsed.embedding
            && validate_optional_embedding(emb)?
        {
            let source_id = ensure_source(
                &mut sources,
                &mut source_dedup,
                ProviderProtocol::OpenaiCompatible,
                &emb.endpoint,
                emb.api_key.as_deref(),
                emb.api_key_env.as_deref(),
                emb.allow_private,
                15_000,
                None,
                "embedding",
            )?;
            let model_id = "seed_model_embedding".to_owned();
            models.push(ModelInstanceRow {
                model_id: model_id.clone(),
                source_id,
                display_name: format!("embedding ({})", emb.model),
                remote_model: emb.model.trim().to_owned(),
                capability: ModelCapability::Embedding,
                max_context_tokens: 0,
                max_output_tokens: 0,
                embedding_dimension: emb.dimension,
                default_params_json: "{}".to_owned(),
                enabled: true,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            });
            routing.push(ModelRoutingSlotRow {
                slot_key: "aux.embedding".into(),
                binding_mode: SlotBindingMode::Explicit,
                model_id: Some(model_id),
                overrides_json: "{}".into(),
                updated_at_ms: now_ms,
                updated_by: "seed_import".into(),
            });
        }

        // 5. Optional rerank
        if let Some(rr) = &parsed.rerank
            && validate_optional_rerank(rr)?
        {
            let source_id = ensure_source(
                &mut sources,
                &mut source_dedup,
                ProviderProtocol::RerankHttp,
                &rr.endpoint,
                rr.api_key.as_deref(),
                rr.api_key_env.as_deref(),
                rr.allow_private,
                rr.timeout_ms,
                None,
                "rerank",
            )?;
            let model_id = "seed_model_rerank".to_owned();
            models.push(ModelInstanceRow {
                model_id: model_id.clone(),
                source_id,
                display_name: format!("rerank ({})", rr.model),
                remote_model: rr.model.trim().to_owned(),
                capability: ModelCapability::Rerank,
                max_context_tokens: 0,
                max_output_tokens: 0,
                embedding_dimension: 0,
                default_params_json: json!({ "top_n": rr.top_n, "timeout_ms": rr.timeout_ms })
                    .to_string(),
                enabled: true,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            });
            routing.push(ModelRoutingSlotRow {
                slot_key: "aux.rerank".into(),
                binding_mode: SlotBindingMode::Explicit,
                model_id: Some(model_id),
                overrides_json: json!({ "top_n": rr.top_n, "timeout_ms": rr.timeout_ms })
                    .to_string(),
                updated_at_ms: now_ms,
                updated_by: "seed_import".into(),
            });
        }

        // 6. Limits record
        routing.push(ModelRoutingSlotRow {
            slot_key: LIMITS_SLOT_KEY.into(),
            binding_mode: SlotBindingMode::Disabled,
            model_id: None,
            overrides_json: json!({
                "turn_timeout_ms": limits_raw.turn_timeout_ms,
                "max_calls_per_turn": limits_raw.max_calls_per_turn,
                "max_calls_per_run": limits_raw.max_calls_per_run,
            })
            .to_string(),
            updated_at_ms: now_ms,
            updated_by: "seed_import".into(),
        });

        Ok(ProviderStoreState {
            sources,
            models,
            routing,
            network: NetworkProxyConfigDto::default(),
        })
    }
}

/// Dynamic `web_search` tool wrapper that reads the hot-swappable `ProviderHub` snapshot
/// on every execution (falling back to startup `DeepSeekWebSearchTool` when unconfigured).
pub struct HotWebSearchTool {
    hub: Arc<ProviderHub>,
    fallback: Arc<DeepSeekWebSearchTool>,
}

impl HotWebSearchTool {
    pub fn new(hub: Arc<ProviderHub>, fallback: Arc<DeepSeekWebSearchTool>) -> Self {
        Self { hub, fallback }
    }

    pub fn active_tool(&self) -> Arc<DeepSeekWebSearchTool> {
        self.hub
            .snapshot()
            .search
            .clone()
            .unwrap_or_else(|| self.fallback.clone())
    }
}

impl Tool for HotWebSearchTool {
    fn spec(&self) -> ToolSpec {
        self.fallback.spec()
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        self.active_tool().is_available(ctx)
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        self.active_tool().execute(ctx, arguments)
    }
}

// ---------- Internal Snapshot Compiler ----------

fn empty_degraded_snapshot(
    master_key: &MasterKeyStore,
    run_calls: Arc<AtomicU32>,
) -> Arc<ProviderHubSnapshot> {
    let mut degraded_reasons = Vec::new();
    if let Some(mk) = master_key.degraded_reason() {
        degraded_reasons.push(mk);
    }
    degraded_reasons.push("core_roles_unconfigured".to_owned());
    Arc::new(ProviderHubSnapshot {
        health: HubHealthSummary {
            schema_version: CURRENT_SCHEMA_VERSION,
            providers_configured: false,
            ready_for_chat: false,
            degraded: !master_key.is_available(),
            master_key_status: master_key.status_label().to_owned(),
            degraded_reasons,
        },
        limits: LimitsPolicy::default(),
        network: NetworkProxyConfigDto::default(),
        roles: BTreeMap::new(),
        text_slots: BTreeMap::new(),
        vision: None,
        embedding: None,
        rerank: None,
        search: None,
        image_gen: None,
        media_slots: BTreeMap::new(),
        source_statuses: BTreeMap::new(),
        effective_routing: BTreeMap::new(),
        run_calls,
    })
}

fn parse_limits_from_rows(rows: &[ModelRoutingSlotRow]) -> GlobalLimitsDto {
    let Some(row) = rows.iter().find(|r| r.slot_key == LIMITS_SLOT_KEY) else {
        return GlobalLimitsDto::default();
    };
    serde_json::from_str::<GlobalLimitsDto>(&row.overrides_json).unwrap_or_default()
}

fn resolve_source_secret(
    src: &ProviderSourceRow,
    master_key: &MasterKeyStore,
) -> (Option<String>, SecretStatus) {
    match src.auth_mode {
        AuthMode::None => (Some(String::new()), SecretStatus::None),
        AuthMode::EnvRef => {
            let env_name = src.api_key_env.trim();
            if env_name.is_empty() || !is_valid_env_name(env_name) {
                return (None, SecretStatus::EnvMissing);
            }
            match std::env::var(env_name)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                Some(k) => (Some(k), SecretStatus::Ok),
                None => (None, SecretStatus::EnvMissing),
            }
        }
        AuthMode::Encrypted => {
            let (Some(ct), Some(nonce)) = (&src.api_key_ciphertext, &src.api_key_nonce) else {
                return (None, SecretStatus::KeyUnavailable);
            };
            match master_key.decrypt_secret(&src.source_id, ct, nonce) {
                Ok(plain) => (Some(plain), SecretStatus::Ok),
                Err(_) => (None, SecretStatus::KeyUnavailable),
            }
        }
    }
}

pub(crate) fn resolve_endpoint_url(
    base_url: &str,
    protocol: ProviderProtocol,
    cap: ModelCapability,
) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    match protocol {
        ProviderProtocol::GeminiCompatible => match cap {
            ModelCapability::Embedding => {
                if trimmed.ends_with("/embeddings") {
                    trimmed.to_owned()
                } else {
                    format!("{trimmed}/embeddings")
                }
            }
            _ => trimmed.to_owned(),
        },
        ProviderProtocol::OpenaiCompatible => match cap {
            ModelCapability::Embedding => {
                if trimmed.ends_with("/embeddings") {
                    trimmed.to_owned()
                } else {
                    format!("{trimmed}/embeddings")
                }
            }
            ModelCapability::ImageGen => {
                if trimmed.ends_with("/images/generations") {
                    trimmed.to_owned()
                } else {
                    format!("{trimmed}/images/generations")
                }
            }
            _ => {
                if trimmed.ends_with("/chat/completions") {
                    trimmed.to_owned()
                } else {
                    format!("{trimmed}/chat/completions")
                }
            }
        },
        ProviderProtocol::RerankHttp => {
            if trimmed.ends_with("/rerank") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/rerank")
            }
        }
        ProviderProtocol::SearchDeepseek => trimmed.to_owned(),
        ProviderProtocol::MinimaxImage | ProviderProtocol::OpenaiImage => {
            if trimmed.ends_with("/images/generations") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/images/generations")
            }
        }
    }
}

fn derive_edit_url(generate_url: &str) -> String {
    if generate_url.contains("/images/generations") {
        generate_url.replace("/images/generations", "/images/edits")
    } else {
        format!("{}/edits", generate_url.trim_end_matches('/'))
    }
}

fn derive_models_probe_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    for suffix in [
        "/images/generations",
        "/images/edits",
        "/chat/completions",
        "/embeddings",
        "/rerank",
    ] {
        if let Some(prefix) = trimmed.strip_suffix(suffix) {
            return format!("{prefix}/models");
        }
    }
    format!("{trimmed}/models")
}

fn default_capability_for_protocol(proto: ProviderProtocol) -> ModelCapability {
    match proto {
        ProviderProtocol::OpenaiCompatible | ProviderProtocol::GeminiCompatible => {
            ModelCapability::Chat
        }
        ProviderProtocol::RerankHttp => ModelCapability::Rerank,
        ProviderProtocol::SearchDeepseek => ModelCapability::WebSearch,
        ProviderProtocol::MinimaxImage | ProviderProtocol::OpenaiImage => ModelCapability::ImageGen,
    }
}

fn merge_json_objects(base_json: &str, overrides_json: &str) -> Map<String, Value> {
    let mut merged = serde_json::from_str::<Value>(base_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let Ok(Value::Object(ov)) = serde_json::from_str::<Value>(overrides_json) {
        for (k, v) in ov {
            merged.insert(k, v);
        }
    }
    merged
}

fn build_role_client_for_binding(
    slot_key: &str,
    role: Role,
    src: &ProviderSourceRow,
    model: &ModelInstanceRow,
    api_key: String,
    overrides_json: &str,
    network: &NetworkProxyConfigDto,
) -> Result<RoleClient, ConfigError> {
    let endpoint = resolve_endpoint_url(&src.base_url, src.protocol, model.capability);
    let url = validate_endpoint_with_policy(slot_key, &endpoint, src.allow_private_endpoint)?;
    let proxy = resolve_effective_proxy(network, src.proxy_mode, &src.proxy_url, &endpoint)?;
    let params = merge_json_objects(&model.default_params_json, overrides_json);

    let timeout_ms = params
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(src.default_timeout_ms);
    let max_output_tokens = params
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(model.max_output_tokens)
        .max(1);
    let max_context_tokens = params
        .get("max_context_tokens")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(model.max_context_tokens);
    let allow_private_data = params
        .get("allow_private_data")
        .and_then(Value::as_bool)
        .unwrap_or(src.allow_private_data);
    let reasoning_effort = params
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let response_format = params
        .get("response_format")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let temperature = params.get("temperature").and_then(Value::as_f64);
    let top_p = params.get("top_p").and_then(Value::as_f64);
    let frequency_penalty = params.get("frequency_penalty").and_then(Value::as_f64);
    let presence_penalty = params.get("presence_penalty").and_then(Value::as_f64);
    let context_overflow = params
        .get("context_overflow")
        .and_then(|v| serde_json::from_value::<OverflowPolicy>(v.clone()).ok());
    let keep_recent_rounds = params
        .get("keep_recent_rounds")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok());
    let tool_mode = params
        .get("tool_mode")
        .and_then(|v| serde_json::from_value::<ToolWireMode>(v.clone()).ok());
    let raw_extra_body = params
        .get("custom_extra_body")
        .and_then(|v| serde_json::from_value::<BTreeMap<String, Value>>(v.clone()).ok());
    let custom_extra_body = merge_sampling_penalties(
        slot_key,
        raw_extra_body,
        frequency_penalty,
        presence_penalty,
    )?;
    let custom_headers =
        serde_json::from_str::<BTreeMap<String, String>>(&src.custom_headers_json).ok();

    let wire_protocol = match src.protocol {
        ProviderProtocol::GeminiCompatible => ChatWireProtocol::GeminiNative,
        _ => ChatWireProtocol::OpenaiCompatible,
    };

    RoleClient::build_from_hub(
        slot_key,
        role,
        wire_protocol,
        endpoint,
        &url,
        model.remote_model.clone(),
        api_key,
        allow_private_data,
        timeout_ms,
        max_output_tokens,
        max_context_tokens,
        reasoning_effort,
        response_format,
        temperature,
        top_p,
        context_overflow,
        keep_recent_rounds,
        custom_headers,
        custom_extra_body,
        tool_mode,
        proxy,
    )
}

fn build_snapshot_inner(
    state: &ProviderStoreState,
    master_key: &MasterKeyStore,
    run_calls: Arc<AtomicU32>,
    strict_validation: bool,
) -> Result<Arc<ProviderHubSnapshot>, ConfigError> {
    let mut degraded_reasons: Vec<String> = Vec::new();
    if let Some(mk_reason) = master_key.degraded_reason() {
        degraded_reasons.push(mk_reason);
    }

    // Validate global network config
    if state.network.default_proxy_mode == GlobalProxyMode::Explicit {
        let res = validate_proxy_url(&state.network.default_proxy_url);
        if let Err(e) = res {
            if strict_validation {
                return Err(e);
            }
            degraded_reasons.push("invalid_global_proxy".to_owned());
        }
    }

    let mut source_statuses: BTreeMap<String, SecretStatus> = BTreeMap::new();
    let mut resolved_keys: BTreeMap<String, String> = BTreeMap::new();
    let mut sources_by_id: BTreeMap<&str, &ProviderSourceRow> = BTreeMap::new();

    for src in &state.sources {
        sources_by_id.insert(src.source_id.as_str(), src);
        let (key_opt, status) = resolve_source_secret(src, master_key);
        source_statuses.insert(src.source_id.clone(), status);
        if let Some(k) = key_opt {
            resolved_keys.insert(src.source_id.clone(), k);
        } else if src.enabled {
            degraded_reasons.push(format!("source:{}:{}", src.source_id, status.as_str()));
        }
        if strict_validation && src.enabled {
            validate_endpoint_with_policy(
                &src.source_id,
                &src.base_url,
                src.allow_private_endpoint,
            )?;
            if src.proxy_mode == ProxyMode::Explicit {
                validate_proxy_url(&src.proxy_url)?;
            }
        }
    }

    let models_by_id: BTreeMap<&str, &ModelInstanceRow> = state
        .models
        .iter()
        .map(|m| (m.model_id.as_str(), m))
        .collect();

    let slot_rows: BTreeMap<&str, &ModelRoutingSlotRow> = state
        .routing
        .iter()
        .map(|r| (r.slot_key.as_str(), r))
        .collect();

    let limits_dto = parse_limits_from_rows(&state.routing);
    let limits = LimitsPolicy {
        turn_timeout_ms: limits_dto.turn_timeout_ms,
        max_calls_per_turn: limits_dto.max_calls_per_turn,
        max_calls_per_run: limits_dto.max_calls_per_run,
    };

    let mut effective_routing: BTreeMap<String, Option<String>> = BTreeMap::new();

    // 1. Build 5 core cognitive roles
    let mut roles: BTreeMap<Role, RoleClient> = BTreeMap::new();
    for role in Role::ALL {
        let slot_key = format!("role.{}", role.as_str());
        let Some(row) = slot_rows.get(slot_key.as_str()).copied() else {
            effective_routing.insert(slot_key, None);
            continue;
        };
        if row.binding_mode != SlotBindingMode::Explicit {
            if strict_validation {
                return Err(ConfigError(format!(
                    "core slot '{slot_key}' must use binding_mode='explicit'"
                )));
            }
            effective_routing.insert(slot_key, None);
            continue;
        }
        let Some(mid) = row.model_id.as_deref() else {
            effective_routing.insert(slot_key, None);
            continue;
        };
        let Some(model) = models_by_id.get(mid).copied() else {
            if strict_validation {
                return Err(ConfigError(format!(
                    "slot '{slot_key}' references missing model '{mid}'"
                )));
            }
            degraded_reasons.push(format!("slot:{slot_key}:missing_model"));
            effective_routing.insert(slot_key, None);
            continue;
        };
        if !model.enabled {
            effective_routing.insert(slot_key, None);
            continue;
        }
        let Some(src) = sources_by_id.get(model.source_id.as_str()).copied() else {
            if strict_validation {
                return Err(ConfigError(format!(
                    "model '{mid}' references missing source '{}'",
                    model.source_id
                )));
            }
            effective_routing.insert(slot_key, None);
            continue;
        };
        if !src.enabled {
            effective_routing.insert(slot_key, None);
            continue;
        }
        let Some(api_key) = resolved_keys.get(&src.source_id).cloned() else {
            if strict_validation {
                let status = source_statuses
                    .get(&src.source_id)
                    .copied()
                    .unwrap_or(SecretStatus::KeyUnavailable);
                return Err(ConfigError(format!(
                    "slot '{slot_key}' source '{}' credential unavailable ({})",
                    src.source_id,
                    status.as_str()
                )));
            }
            effective_routing.insert(slot_key, None);
            continue;
        };
        let rc = match build_role_client_for_binding(
            &slot_key,
            role,
            src,
            model,
            api_key,
            &row.overrides_json,
            &state.network,
        ) {
            Ok(c) => c,
            Err(e) => {
                if strict_validation {
                    return Err(e);
                }
                degraded_reasons.push(format!("slot:{slot_key}:build_failed"));
                effective_routing.insert(slot_key, None);
                continue;
            }
        };
        effective_routing.insert(slot_key, Some(model.model_id.clone()));
        roles.insert(role, rc);
    }

    // Helper to resolve an optional explicit slot to `(src, model, api_key, overrides_json)`
    let resolve_explicit_aux = |slot_key: &str,
                                allowed_caps: &[ModelCapability],
                                degraded_reasons: &mut Vec<String>|
     -> Result<
        Option<(&ProviderSourceRow, &ModelInstanceRow, String, &str)>,
        ConfigError,
    > {
        let Some(row) = slot_rows.get(slot_key).copied() else {
            return Ok(None);
        };
        if row.binding_mode != SlotBindingMode::Explicit {
            return Ok(None);
        }
        let Some(mid) = row.model_id.as_deref() else {
            return Ok(None);
        };
        let Some(model) = models_by_id.get(mid).copied() else {
            if strict_validation {
                return Err(ConfigError(format!(
                    "slot '{slot_key}' references missing model '{mid}'"
                )));
            }
            degraded_reasons.push(format!("slot:{slot_key}:missing_model"));
            return Ok(None);
        };
        if !allowed_caps.contains(&model.capability) {
            if strict_validation {
                return Err(ConfigError(format!(
                    "slot '{slot_key}' incompatible with capability '{}'",
                    model.capability.as_str()
                )));
            }
            return Ok(None);
        }
        if !model.enabled {
            return Ok(None);
        }
        let Some(src) = sources_by_id.get(model.source_id.as_str()).copied() else {
            return Ok(None);
        };
        if !src.enabled {
            return Ok(None);
        }
        let Some(api_key) = resolved_keys.get(&src.source_id).cloned() else {
            if strict_validation {
                let status = source_statuses
                    .get(&src.source_id)
                    .copied()
                    .unwrap_or(SecretStatus::KeyUnavailable);
                return Err(ConfigError(format!(
                    "slot '{slot_key}' source '{}' credential unavailable ({})",
                    src.source_id,
                    status.as_str()
                )));
            }
            return Ok(None);
        };
        Ok(Some((src, model, api_key, row.overrides_json.as_str())))
    };

    // 2. Build 4 core auxiliary capabilities
    let vision = if let Some((src, model, api_key, ov_json)) = resolve_explicit_aux(
        "aux.vision",
        &[ModelCapability::Vision, ModelCapability::Omni],
        &mut degraded_reasons,
    )? {
        let endpoint = resolve_endpoint_url(&src.base_url, src.protocol, model.capability);
        let url =
            validate_endpoint_with_policy("aux.vision", &endpoint, src.allow_private_endpoint)?;
        let proxy =
            resolve_effective_proxy(&state.network, src.proxy_mode, &src.proxy_url, &endpoint)?;
        let params = merge_json_objects(&model.default_params_json, ov_json);
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(src.default_timeout_ms);
        let max_output_tokens = params
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(model.max_output_tokens.clamp(64, 4096));
        let detail = params
            .get("detail")
            .and_then(|v| serde_json::from_value::<VisionDetail>(v.clone()).ok());
        let reasoning_effort = params
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let response_format = params
            .get("response_format")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let temperature = params.get("temperature").and_then(Value::as_f64);
        let top_p = params.get("top_p").and_then(Value::as_f64);
        let raw_hdrs =
            serde_json::from_str::<BTreeMap<String, String>>(&src.custom_headers_json).ok();
        let (headers, _) = validate_custom_headers("aux.vision", raw_hdrs)?;
        let raw_eb = params
            .get("custom_extra_body")
            .and_then(|v| serde_json::from_value::<BTreeMap<String, Value>>(v.clone()).ok());
        let (extra_body, _) = validate_custom_extra_body("aux.vision", raw_eb)?;
        let (lit_key, env_key) = match src.auth_mode {
            AuthMode::EnvRef => (Some(api_key), Some(src.api_key_env.clone())),
            _ => (Some(api_key), None),
        };
        let vc = VisionClient::from_hub_parts(
            endpoint,
            sanitize_provider_id("vision", &url),
            model.remote_model.clone(),
            lit_key,
            env_key,
            timeout_ms,
            max_output_tokens,
            src.allow_private_data,
            detail,
            reasoning_effort,
            response_format,
            temperature,
            top_p,
            headers,
            extra_body,
            proxy,
        )?;
        effective_routing.insert("aux.vision".into(), Some(model.model_id.clone()));
        Some(Arc::new(vc))
    } else {
        effective_routing.insert("aux.vision".into(), None);
        None
    };

    let embedding = if let Some((src, model, api_key, ov_json)) = resolve_explicit_aux(
        "aux.embedding",
        &[ModelCapability::Embedding],
        &mut degraded_reasons,
    )? {
        let endpoint = resolve_endpoint_url(&src.base_url, src.protocol, model.capability);
        validate_endpoint_with_policy("aux.embedding", &endpoint, src.allow_private_endpoint)?;
        let proxy =
            resolve_effective_proxy(&state.network, src.proxy_mode, &src.proxy_url, &endpoint)?;
        let params = merge_json_objects(&model.default_params_json, ov_json);
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(src.default_timeout_ms);
        let ec = EmbeddingClient::from_hub_parts(
            endpoint,
            model.remote_model.clone(),
            model.embedding_dimension.max(1),
            src.allow_private_data,
            (!api_key.is_empty()).then_some(api_key),
            timeout_ms,
            proxy,
        )?;
        effective_routing.insert("aux.embedding".into(), Some(model.model_id.clone()));
        Some(Arc::new(ec))
    } else {
        effective_routing.insert("aux.embedding".into(), None);
        None
    };

    let rerank = if let Some((src, model, api_key, ov_json)) = resolve_explicit_aux(
        "aux.rerank",
        &[ModelCapability::Rerank],
        &mut degraded_reasons,
    )? {
        let endpoint = resolve_endpoint_url(&src.base_url, src.protocol, model.capability);
        validate_endpoint_with_policy("aux.rerank", &endpoint, src.allow_private_endpoint)?;
        let proxy =
            resolve_effective_proxy(&state.network, src.proxy_mode, &src.proxy_url, &endpoint)?;
        let params = merge_json_objects(&model.default_params_json, ov_json);
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(src.default_timeout_ms);
        let top_n = params
            .get("top_n")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(20);
        let rc = RerankClient::from_hub_parts(
            endpoint,
            model.remote_model.clone(),
            api_key,
            timeout_ms,
            top_n,
            src.allow_private_data,
            proxy,
        )?;
        effective_routing.insert("aux.rerank".into(), Some(model.model_id.clone()));
        Some(Arc::new(rc))
    } else {
        effective_routing.insert("aux.rerank".into(), None);
        None
    };

    let search = if let Some((src, model, api_key, ov_json)) = resolve_explicit_aux(
        "aux.web_search",
        &[ModelCapability::WebSearch],
        &mut degraded_reasons,
    )? {
        let endpoint = resolve_endpoint_url(&src.base_url, src.protocol, model.capability);
        validate_endpoint_with_policy("aux.web_search", &endpoint, src.allow_private_endpoint)?;
        let proxy =
            resolve_effective_proxy(&state.network, src.proxy_mode, &src.proxy_url, &endpoint)?;
        let params = merge_json_objects(&model.default_params_json, ov_json);
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(src.default_timeout_ms);
        let env_opt = (src.auth_mode == AuthMode::EnvRef && !src.api_key_env.is_empty())
            .then(|| src.api_key_env.clone());
        let tool = DeepSeekWebSearchTool::from_hub_parts(
            endpoint,
            env_opt,
            (!api_key.is_empty()).then_some(api_key),
            timeout_ms,
            proxy,
        )?;
        effective_routing.insert("aux.web_search".into(), Some(model.model_id.clone()));
        Some(Arc::new(tool))
    } else {
        effective_routing.insert("aux.web_search".into(), None);
        None
    };

    // 3. Plugin multimodal slots: `plugin.image_gen` & `media.{omni,audio,video}`
    let image_gen = if let Some((src, model, api_key, ov_json)) = resolve_explicit_aux(
        "plugin.image_gen",
        &[ModelCapability::ImageGen],
        &mut degraded_reasons,
    )? {
        let (generate_url, edit_url) = if src.protocol == ProviderProtocol::GeminiCompatible {
            let url = resolve_gemini_image_url(&src.base_url, &model.remote_model);
            (url.clone(), url)
        } else {
            let gen_url = resolve_endpoint_url(&src.base_url, src.protocol, model.capability);
            let edit_url = derive_edit_url(&gen_url);
            (gen_url, edit_url)
        };
        validate_endpoint_with_policy(
            "plugin.image_gen",
            &generate_url,
            src.allow_private_endpoint,
        )?;
        let proxy = resolve_effective_proxy(
            &state.network,
            src.proxy_mode,
            &src.proxy_url,
            &generate_url,
        )?;
        let params = merge_json_objects(&model.default_params_json, ov_json);
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(src.default_timeout_ms)
            .clamp(5_000, 900_000);
        let raw_hdrs =
            serde_json::from_str::<BTreeMap<String, String>>(&src.custom_headers_json).ok();
        let (headers, _) = validate_custom_headers("plugin.image_gen", raw_hdrs)?;
        let client = build_blocking_client(&HttpClientSpec::with_proxy(
            Duration::from_millis(timeout_ms),
            proxy,
        ))?;
        effective_routing.insert("plugin.image_gen".into(), Some(model.model_id.clone()));
        Some(Arc::new(ImageGenTarget {
            protocol: src.protocol,
            generate_url,
            edit_url,
            model: model.remote_model.clone(),
            api_key,
            allow_private_data: src.allow_private_data,
            allow_private_endpoint: src.allow_private_endpoint,
            headers,
            client,
        }))
    } else {
        effective_routing.insert("plugin.image_gen".into(), None);
        None
    };

    let build_media_target = |slot_key: &str,
                              src: &ProviderSourceRow,
                              model: &ModelInstanceRow,
                              api_key: String,
                              ov_json: &str|
     -> Result<Arc<MediaTarget>, ConfigError> {
        let endpoint = resolve_endpoint_url(&src.base_url, src.protocol, model.capability);
        validate_endpoint_with_policy(slot_key, &endpoint, src.allow_private_endpoint)?;
        let proxy =
            resolve_effective_proxy(&state.network, src.proxy_mode, &src.proxy_url, &endpoint)?;
        let params = merge_json_objects(&model.default_params_json, ov_json);
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(src.default_timeout_ms)
            .clamp(1_000, 300_000);
        let max_output_tokens = params
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(model.max_output_tokens.max(512));
        let stream = params
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let raw_extra: Option<BTreeMap<String, Value>> = params
            .get("custom_extra_body")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let (extra_body, _) = validate_custom_extra_body(slot_key, raw_extra)?;
        let raw_hdrs =
            serde_json::from_str::<BTreeMap<String, String>>(&src.custom_headers_json).ok();
        let (headers, _) = validate_custom_headers(slot_key, raw_hdrs)?;
        let client = build_blocking_client(&HttpClientSpec::with_proxy(
            Duration::from_millis(timeout_ms),
            proxy,
        ))?;
        Ok(Arc::new(MediaTarget {
            endpoint,
            model: model.remote_model.clone(),
            api_key,
            allow_private_data: src.allow_private_data,
            max_output_tokens,
            stream,
            extra_body,
            headers,
            client,
        }))
    };

    let mut media_slots: BTreeMap<String, ResolvedMediaSlot> = BTreeMap::new();
    let omni_target: Option<(Arc<MediaTarget>, String)> = if let Some((src, model, api_key, ov)) =
        resolve_explicit_aux(
            "media.omni",
            &[ModelCapability::Omni],
            &mut degraded_reasons,
        )? {
        let t = build_media_target("media.omni", src, model, api_key, ov)?;
        effective_routing.insert("media.omni".into(), Some(model.model_id.clone()));
        media_slots.insert("media.omni".into(), ResolvedMediaSlot::Target(t.clone()));
        Some((t, model.model_id.clone()))
    } else {
        effective_routing.insert("media.omni".into(), None);
        if slot_rows
            .get("media.omni")
            .is_some_and(|r| r.binding_mode == SlotBindingMode::Disabled)
        {
            media_slots.insert("media.omni".into(), ResolvedMediaSlot::Disabled);
        }
        None
    };

    for (slot_key, allowed) in [
        (
            "media.audio",
            &[ModelCapability::Audio, ModelCapability::Omni][..],
        ),
        (
            "media.video",
            &[ModelCapability::Video, ModelCapability::Omni][..],
        ),
    ] {
        let mode = slot_rows
            .get(slot_key)
            .map_or(SlotBindingMode::Inherit, |r| r.binding_mode);
        match mode {
            SlotBindingMode::Disabled => {
                effective_routing.insert(slot_key.into(), None);
                media_slots.insert(slot_key.into(), ResolvedMediaSlot::Disabled);
            }
            SlotBindingMode::Inherit => {
                if let Some((ref omni_t, ref omni_mid)) = omni_target {
                    effective_routing.insert(slot_key.into(), Some(omni_mid.clone()));
                    media_slots.insert(slot_key.into(), ResolvedMediaSlot::Target(omni_t.clone()));
                } else {
                    effective_routing.insert(slot_key.into(), None);
                }
            }
            SlotBindingMode::Explicit => {
                if let Some((src, model, api_key, ov)) =
                    resolve_explicit_aux(slot_key, allowed, &mut degraded_reasons)?
                {
                    let t = build_media_target(slot_key, src, model, api_key, ov)?;
                    effective_routing.insert(slot_key.into(), Some(model.model_id.clone()));
                    media_slots.insert(slot_key.into(), ResolvedMediaSlot::Target(t));
                } else {
                    effective_routing.insert(slot_key.into(), None);
                }
            }
        }
    }

    // 4. Build 9 text subtasks (`life.*`, `divination.interpret`, `media.annotate`, `draw.scene_expand`, `social_feed.*`)
    let mut text_slots: BTreeMap<String, ResolvedTextSlot> = BTreeMap::new();
    for meta in all_slot_metas() {
        let Some(inherit_key) = meta.inherit_target else {
            continue;
        };
        if meta.slot_key.starts_with("media.") && meta.slot_key != "media.annotate" {
            continue;
        }
        let inherit_role = match inherit_key {
            "role.deliberate" => Role::Deliberate,
            "role.express" => Role::Express,
            "role.review" => Role::Review,
            "role.reflect" => Role::Reflect,
            _ => Role::Summarize,
        };
        let row = slot_rows.get(meta.slot_key).copied();
        let mode = row.map_or(meta.default_mode, |r| r.binding_mode);
        match mode {
            SlotBindingMode::Disabled => {
                effective_routing.insert(meta.slot_key.into(), None);
                text_slots.insert(meta.slot_key.into(), ResolvedTextSlot::Disabled);
            }
            SlotBindingMode::Inherit => {
                let eff = effective_routing.get(inherit_key).cloned().flatten();
                effective_routing.insert(meta.slot_key.into(), eff);
                text_slots.insert(
                    meta.slot_key.into(),
                    ResolvedTextSlot::Inherit(inherit_role),
                );
            }
            SlotBindingMode::Explicit => {
                if let Some((src, model, api_key, ov)) = resolve_explicit_aux(
                    meta.slot_key,
                    &[ModelCapability::Chat],
                    &mut degraded_reasons,
                )? {
                    let rc = build_role_client_for_binding(
                        meta.slot_key,
                        inherit_role,
                        src,
                        model,
                        api_key,
                        ov,
                        &state.network,
                    )?;
                    effective_routing.insert(meta.slot_key.into(), Some(model.model_id.clone()));
                    text_slots.insert(meta.slot_key.into(), ResolvedTextSlot::Client(Box::new(rc)));
                } else {
                    effective_routing.insert(meta.slot_key.into(), None);
                    text_slots.insert(
                        meta.slot_key.into(),
                        ResolvedTextSlot::Inherit(inherit_role),
                    );
                }
            }
        }
    }

    let all_core_ready = Role::ALL.iter().all(|r| roles.contains_key(r));
    if !all_core_ready {
        degraded_reasons.push("core_roles_unconfigured".to_owned());
    }
    let providers_configured = !state.sources.is_empty() && all_core_ready;
    let ready_for_chat = all_core_ready;
    let degraded = !degraded_reasons.is_empty();

    Ok(Arc::new(ProviderHubSnapshot {
        health: HubHealthSummary {
            schema_version: CURRENT_SCHEMA_VERSION,
            providers_configured,
            ready_for_chat,
            degraded,
            master_key_status: master_key.status_label().to_owned(),
            degraded_reasons,
        },
        limits,
        network: state.network.clone(),
        roles,
        text_slots,
        vision,
        embedding,
        rerank,
        search,
        image_gen,
        media_slots,
        source_statuses,
        effective_routing,
        run_calls,
    }))
}

fn audio_format_from_mime(mime: &str) -> &'static str {
    if mime.contains("wav") {
        "wav"
    } else if mime.contains("ogg") {
        "ogg"
    } else if mime.contains("flac") {
        "flac"
    } else if mime.contains("mp4") || mime.contains("m4a") || mime.contains("aac") {
        "m4a"
    } else {
        "mp3"
    }
}

fn extract_openai_or_sse_text(raw: &str, ctype: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if ctype.contains("text/event-stream") || trimmed.starts_with("data:") {
        let mut chunks = String::new();
        for line in trimmed.lines() {
            let ln = line.trim();
            let Some(rest) = ln.strip_prefix("data:") else {
                continue;
            };
            let payload_str = rest.trim();
            if payload_str.is_empty() || payload_str == "[DONE]" {
                continue;
            }
            if let Ok(evt) = serde_json::from_str::<Value>(payload_str)
                && let Some(delta) = evt.pointer("/choices/0/delta/content")
            {
                if let Some(s) = delta.as_str() {
                    chunks.push_str(s);
                } else if let Some(arr) = delta.as_array() {
                    for part in arr {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            chunks.push_str(t);
                        }
                    }
                }
            }
        }
        let res = chunks.trim().to_owned();
        return (!res.is_empty()).then_some(res);
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let content = parsed.pointer("/choices/0/message/content")?;
    if let Some(s) = content.as_str() {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_owned());
    }
    if let Some(arr) = content.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            return Some(parts.join(" "));
        }
    }
    None
}

fn scrub_secret_text(text: &str, api_key: &str) -> String {
    if api_key.len() >= 4 {
        text.replace(api_key, "[REDACTED]")
    } else {
        text.to_owned()
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_state_starts_in_setup_mode_without_panic_and_returns_unconfigured() {
        let mk = MasterKeyStore::from_raw_key([0x55; 32]);
        let hub = ProviderHub::with_master_key(mk, &ProviderStoreState::default());
        let snap = hub.snapshot();
        assert!(!snap.health.providers_configured);
        assert!(!snap.health.ready_for_chat);
        assert!(
            snap.health
                .degraded_reasons
                .contains(&"core_roles_unconfigured".to_owned())
        );

        let res = snap.complete_neutral("sys", "hi", false, Some(32));
        assert_eq!(res, Err(ModelError::Unconfigured));
    }

    #[test]
    fn wrong_master_key_marks_source_key_unavailable_without_panic() {
        let mk1 = MasterKeyStore::from_raw_key([0x11; 32]);
        let mk2 = MasterKeyStore::from_raw_key([0x22; 32]);
        let (ct, nonce, hint) = mk1.encrypt_secret("src1", "sk-secret-value-9999").unwrap();
        let state = ProviderStoreState {
            sources: vec![ProviderSourceRow {
                source_id: "src1".into(),
                display_name: "Test".into(),
                protocol: ProviderProtocol::OpenaiCompatible,
                base_url: "https://api.example.com/v1".into(),
                auth_mode: AuthMode::Encrypted,
                api_key_env: String::new(),
                api_key_ciphertext: Some(ct),
                api_key_nonce: Some(nonce),
                api_key_hint: hint,
                proxy_mode: ProxyMode::Inherit,
                proxy_url: String::new(),
                allow_private_endpoint: false,
                allow_private_data: true,
                default_timeout_ms: 15_000,
                custom_headers_json: "{}".into(),
                enabled: true,
                created_at_ms: 1,
                updated_at_ms: 1,
            }],
            models: Vec::new(),
            routing: Vec::new(),
            network: NetworkProxyConfigDto::default(),
        };
        let hub = ProviderHub::with_master_key(mk2, &state);
        let overview = hub.build_overview(&state);
        assert!(overview.health.degraded);
        assert_eq!(
            overview.sources[0].secret_status,
            SecretStatus::KeyUnavailable
        );
        assert_eq!(overview.sources[0].api_key_hint, "sk-...9999");
    }

    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    fn spawn_single_shot_http_server(
        response_body: String,
    ) -> (String, std::thread::JoinHandle<(String, String, Vec<u8>)>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                    for line in hdr_str.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(hend) = header_end
                    && buf.len() >= hend + content_len
                {
                    break;
                }
            }
            let hend = header_end.unwrap_or(buf.len());
            let hdr_str = String::from_utf8_lossy(&buf[..hend]).into_owned();
            let req_line = hdr_str.lines().next().unwrap_or("").to_owned();
            let body_bytes = buf.get(hend..).unwrap_or(&[]).to_vec();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(resp.as_bytes());
            (req_line, hdr_str, body_bytes)
        });
        (format!("http://{addr}"), handle)
    }

    fn hub_with_image_gen(
        protocol: ProviderProtocol,
        base_url: String,
        remote_model: &str,
    ) -> ProviderHub {
        let mk = MasterKeyStore::from_raw_key([0x33; 32]);
        let (ct, nonce, hint) = mk.encrypt_secret("img_src", "sk-test-img-1234").unwrap();
        let state = ProviderStoreState {
            sources: vec![ProviderSourceRow {
                source_id: "img_src".into(),
                display_name: "Mock Image".into(),
                protocol,
                base_url,
                auth_mode: AuthMode::Encrypted,
                api_key_env: String::new(),
                api_key_ciphertext: Some(ct),
                api_key_nonce: Some(nonce),
                api_key_hint: hint,
                proxy_mode: ProxyMode::Direct,
                proxy_url: String::new(),
                allow_private_endpoint: true,
                allow_private_data: true,
                default_timeout_ms: 10_000,
                custom_headers_json: "{}".into(),
                enabled: true,
                created_at_ms: 1,
                updated_at_ms: 1,
            }],
            models: vec![ModelInstanceRow {
                model_id: "img_model".into(),
                source_id: "img_src".into(),
                display_name: "Mock Img Model".into(),
                remote_model: remote_model.into(),
                capability: ModelCapability::ImageGen,
                max_context_tokens: 0,
                max_output_tokens: 0,
                embedding_dimension: 0,
                default_params_json: "{}".into(),
                enabled: true,
                created_at_ms: 1,
                updated_at_ms: 1,
            }],
            routing: vec![ModelRoutingSlotRow {
                slot_key: "plugin.image_gen".into(),
                binding_mode: SlotBindingMode::Explicit,
                model_id: Some("img_model".into()),
                overrides_json: "{}".into(),
                updated_at_ms: 1,
                updated_by: "test".into(),
            }],
            network: NetworkProxyConfigDto::default(),
        };
        ProviderHub::with_master_key(mk, &state)
    }

    #[test]
    fn image_gen_supports_minimax_openai_multipart_and_gemini_native_protocols() {
        let png_b64 = BASE64.encode(TINY_PNG);
        let ref_uri = format!("data:image/png;base64,{png_b64}");

        // 1. MiniMax JSON /v1/images/edits
        let (mm_base, mm_srv) = spawn_single_shot_http_server(
            json!({ "data": [{ "b64_json": png_b64, "revised_prompt": "mm ok" }] }).to_string(),
        );
        let mm_hub = hub_with_image_gen(
            ProviderProtocol::MinimaxImage,
            format!("{mm_base}/v1"),
            "MiniMax-H3-Image",
        );
        let mm_out = mm_hub
            .snapshot()
            .generate_image(
                "画一张窗边喝茶",
                "3:4",
                "2K",
                false,
                std::slice::from_ref(&ref_uri),
                false,
            )
            .unwrap();
        assert_eq!(mm_out.image_bytes, TINY_PNG);
        let (mm_line, _, mm_body) = mm_srv.join().unwrap();
        assert!(mm_line.contains("/v1/images/edits"));
        let mm_json: Value = serde_json::from_slice(&mm_body).unwrap();
        assert_eq!(mm_json["images"][0]["image_url"], json!(ref_uri));

        // 2. OpenAI Image RFC 7578 multipart/form-data /v1/images/edits
        let (oa_base, oa_srv) = spawn_single_shot_http_server(
            json!({ "data": [{ "b64_json": png_b64, "size": "1024x1536" }] }).to_string(),
        );
        let oa_hub = hub_with_image_gen(
            ProviderProtocol::OpenaiImage,
            format!("{oa_base}/v1"),
            "gpt-image-1",
        );
        let oa_out = oa_hub
            .snapshot()
            .generate_image(
                "参考图对应关系：图1是全身三视图",
                "3:4",
                "2K",
                false,
                &[ref_uri.clone(), ref_uri.clone()],
                false,
            )
            .unwrap();
        assert_eq!(oa_out.image_bytes, TINY_PNG);
        assert_eq!(oa_out.size, "1024x1536");
        let (oa_line, oa_hdr, oa_body) = oa_srv.join().unwrap();
        assert!(oa_line.contains("/v1/images/edits"));
        assert!(
            oa_hdr
                .to_ascii_lowercase()
                .contains("content-type: multipart/form-data; boundary=")
        );
        let oa_body_lossy = String::from_utf8_lossy(&oa_body);
        assert!(oa_body_lossy.contains("name=\"image[]\"; filename=\"ref_1.png\""));
        assert!(oa_body_lossy.contains("name=\"image[]\"; filename=\"ref_2.png\""));
        assert!(oa_body_lossy.contains("1024x1536"));

        // 3. Gemini native :generateContent with inlineData input + output
        let (gm_base, gm_srv) = spawn_single_shot_http_server(
            json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            { "text": "gemini ok" },
                            { "inlineData": { "mimeType": "image/png", "data": png_b64 } }
                        ]
                    }
                }]
            })
            .to_string(),
        );
        let gm_hub = hub_with_image_gen(
            ProviderProtocol::GeminiCompatible,
            format!("{gm_base}/v1beta"),
            "gemini-2.5-flash-image-preview",
        );
        let gm_out = gm_hub
            .snapshot()
            .generate_image("户外高马尾散步", "16:9", "2K", false, &[ref_uri], false)
            .unwrap();
        assert_eq!(gm_out.image_bytes, TINY_PNG);
        assert_eq!(gm_out.revised_prompt, "gemini ok");
        let (gm_line, gm_hdr, gm_body) = gm_srv.join().unwrap();
        assert!(gm_line.contains("/v1beta/models/gemini-2.5-flash-image-preview:generateContent"));
        assert!(
            gm_hdr
                .to_ascii_lowercase()
                .contains("x-goog-api-key: sk-test-img-1234")
        );
        let gm_json: Value = serde_json::from_slice(&gm_body).unwrap();
        assert_eq!(
            gm_json["contents"][0]["parts"][0]["inlineData"]["mimeType"],
            json!("image/png")
        );
        assert_eq!(
            gm_json["generationConfig"]["imageConfig"]["aspectRatio"],
            json!("16:9")
        );
    }

    #[test]
    fn ws_b_c_hub_express_plain_text_and_complete_media_strip_think() {
        let mk = MasterKeyStore::from_raw_key([0x77; 32]);
        let (ct, nonce, hint) = mk.encrypt_secret("chat_src", "sk-test-hub-1234").unwrap();
        let (omni_ct, omni_nonce, omni_hint) =
            mk.encrypt_secret("omni_src", "sk-test-omni-5678").unwrap();

        // 1. ProviderHubSnapshot::express: no response_format=json_object, plain-text history,
        //    natural Chinese user prompt, sampling penalties + thinking forwarded, CoT stripped.
        let (exp_base, exp_srv) = spawn_single_shot_http_server(
            json!({
                "id": "hub-exp-1",
                "choices": [{
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "<think>思考一下</think>行，回头聊。" }
                }]
            })
            .to_string(),
        );
        // 2. ProviderHubSnapshot::complete_media strips <think>...</think>
        let (med_base, med_srv) = spawn_single_shot_http_server(
            json!({
                "id": "hub-med-1",
                "choices": [{
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "<THINK>媒体推理</THINK>这是一段吉他独奏" }
                }]
            })
            .to_string(),
        );

        let state = ProviderStoreState {
            sources: vec![
                ProviderSourceRow {
                    source_id: "chat_src".into(),
                    display_name: "Chat Mock".into(),
                    protocol: ProviderProtocol::OpenaiCompatible,
                    base_url: format!("{exp_base}/v1"),
                    auth_mode: AuthMode::Encrypted,
                    api_key_env: String::new(),
                    api_key_ciphertext: Some(ct.clone()),
                    api_key_nonce: Some(nonce.clone()),
                    api_key_hint: hint.clone(),
                    proxy_mode: ProxyMode::Direct,
                    proxy_url: String::new(),
                    allow_private_endpoint: true,
                    allow_private_data: true,
                    default_timeout_ms: 10_000,
                    custom_headers_json: "{}".into(),
                    enabled: true,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                ProviderSourceRow {
                    source_id: "omni_src".into(),
                    display_name: "Omni Mock".into(),
                    protocol: ProviderProtocol::OpenaiCompatible,
                    base_url: format!("{med_base}/v1"),
                    auth_mode: AuthMode::Encrypted,
                    api_key_env: String::new(),
                    api_key_ciphertext: Some(omni_ct),
                    api_key_nonce: Some(omni_nonce),
                    api_key_hint: omni_hint,
                    proxy_mode: ProxyMode::Direct,
                    proxy_url: String::new(),
                    allow_private_endpoint: true,
                    allow_private_data: true,
                    default_timeout_ms: 10_000,
                    custom_headers_json: "{}".into(),
                    enabled: true,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
            ],
            models: vec![
                ModelInstanceRow {
                    model_id: "chat_m".into(),
                    source_id: "chat_src".into(),
                    display_name: "Chat".into(),
                    remote_model: "deepseek-flash".into(),
                    capability: ModelCapability::Chat,
                    max_context_tokens: 32_768,
                    max_output_tokens: 512,
                    embedding_dimension: 0,
                    default_params_json: "{}".into(),
                    enabled: true,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                ModelInstanceRow {
                    model_id: "omni_m".into(),
                    source_id: "omni_src".into(),
                    display_name: "Omni".into(),
                    remote_model: "qwen-omni".into(),
                    capability: ModelCapability::Omni,
                    max_context_tokens: 32_768,
                    max_output_tokens: 512,
                    embedding_dimension: 0,
                    default_params_json: "{}".into(),
                    enabled: true,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
            ],
            routing: vec![
                ModelRoutingSlotRow {
                    slot_key: "role.express".into(),
                    binding_mode: SlotBindingMode::Explicit,
                    model_id: Some("chat_m".into()),
                    overrides_json: json!({
                        "response_format": "json_object",
                        "temperature": 0.8,
                        "top_p": 0.9,
                        "frequency_penalty": 0.4,
                        "presence_penalty": 0.2,
                        "custom_extra_body": { "thinking": { "type": "disabled" } }
                    })
                    .to_string(),
                    updated_at_ms: 1,
                    updated_by: "test".into(),
                },
                ModelRoutingSlotRow {
                    slot_key: "media.omni".into(),
                    binding_mode: SlotBindingMode::Explicit,
                    model_id: Some("omni_m".into()),
                    overrides_json: "{}".into(),
                    updated_at_ms: 1,
                    updated_by: "test".into(),
                },
            ],
            network: NetworkProxyConfigDto::default(),
        };

        let hub = ProviderHub::with_master_key(mk, &state);
        let snap = hub.snapshot();
        let ctx = CallContext {
            id: "hub-exp-ctx".into(),
            deadline: 100_000,
        };
        let exp_in = ExpressInput {
            act: "answer".into(),
            intent_kind: "answer".into(),
            presented: vec!["晚上见".into()],
            presented_messages: Vec::new(),
            group_thread_context: Vec::new(),
            target_speaker_id: None,
            stance_hint: silian_kernel::StanceHint::Normal,
            retry_guidance: None,
            facts: Vec::new(),
            audience_kind: "private".into(),
            current_group_name: None,
            shared_groups: Vec::new(),
            tone: "warm".into(),
            current_local_time: None,
            persona: None,
            speakers: Vec::new(),
            adversarial_flags: Vec::new(),
            cross_chat_context: Vec::new(),
            working_memory: Vec::new(),
            history: vec![silian_kernel::HistoryRound {
                seq_start: 1,
                seq_end: 2,
                messages: vec![
                    silian_kernel::WireMessage::User {
                        content: "早".into(),
                    },
                    silian_kernel::WireMessage::Assistant {
                        content: Some("早啊".into()),
                        tool_calls: Vec::new(),
                    },
                ],
                leaf_refs: Vec::new(),
                time_label: None,
            }],
        };

        let exp_res = snap.express(&ctx, &exp_in).unwrap();
        assert_eq!(exp_res.value.text, "行，回头聊。");
        let (_, _, exp_req_bytes) = exp_srv.join().unwrap();
        let exp_req: Value = serde_json::from_slice(&exp_req_bytes).unwrap();
        assert!(exp_req.get("response_format").is_none());
        assert_eq!(exp_req["temperature"], json!(0.8));
        assert_eq!(exp_req["top_p"], json!(0.9));
        assert_eq!(exp_req["frequency_penalty"], json!(0.4));
        assert_eq!(exp_req["presence_penalty"], json!(0.2));
        assert_eq!(exp_req["thinking"], json!({"type": "disabled"}));
        let msgs = exp_req["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "早啊");
        let last_user = msgs[3]["content"].as_str().unwrap();
        assert!(!last_user.contains("express_task"));
        assert!(last_user.contains("晚上见"));

        let (media_text, _, _) = snap
            .complete_media(
                "media.omni",
                "听一下",
                "这段音频是什么",
                &[MediaPayloadItem {
                    mime_type: "video/mp4".into(),
                    base64_data: "AAAAFGZ0eXBpc29t".into(),
                }],
                Some(64),
                None,
                false,
            )
            .unwrap();
        assert_eq!(media_text, "这是一段吉他独奏");
        let (_, _, med_req_bytes) = med_srv.join().unwrap();
        let med_req: Value = serde_json::from_slice(&med_req_bytes).unwrap();
        let parts = med_req["messages"][1]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "video_url");
        assert_eq!(
            parts[1]["video_url"]["url"],
            "data:video/mp4;base64,AAAAFGZ0eXBpc29t"
        );
    }

    #[test]
    fn provider_hub_limits_allow_zero_and_reset_run_calls_unblocks_budget() {
        let mk = MasterKeyStore::from_raw_key([0x77; 32]);
        let state = ProviderStoreState::default();
        let hub = ProviderHub::with_master_key(mk, &state);

        // 1. Validation accepts 0 (unlimited) and 1_000_000, rejects 1_000_001.
        let ok_zero = hub.prepare_routing_rows(
            &RoutingUpdateReq {
                slots: Vec::new(),
                limits: Some(GlobalLimitsDto {
                    turn_timeout_ms: 60_000,
                    max_calls_per_turn: 12,
                    max_calls_per_run: 0,
                }),
            },
            &state,
            1_000,
        );
        assert!(
            ok_zero.is_ok(),
            "0 must be accepted as unlimited: {ok_zero:?}"
        );

        let ok_max = hub.prepare_routing_rows(
            &RoutingUpdateReq {
                slots: Vec::new(),
                limits: Some(GlobalLimitsDto {
                    turn_timeout_ms: 60_000,
                    max_calls_per_turn: 12,
                    max_calls_per_run: 1_000_000,
                }),
            },
            &state,
            1_000,
        );
        assert!(ok_max.is_ok());

        let too_high = hub.prepare_routing_rows(
            &RoutingUpdateReq {
                slots: Vec::new(),
                limits: Some(GlobalLimitsDto {
                    turn_timeout_ms: 60_000,
                    max_calls_per_turn: 12,
                    max_calls_per_run: 1_000_001,
                }),
            },
            &state,
            1_000,
        );
        assert!(too_high.is_err());

        // 2. reset_run_calls resets calls_used to 0 and build_overview reflects live calls_used.
        assert_eq!(crate::reserve_budget_counter(&hub.run_calls, 2), Ok(()));
        assert_eq!(crate::reserve_budget_counter(&hub.run_calls, 2), Ok(()));
        assert_eq!(
            crate::reserve_budget_counter(&hub.run_calls, 2),
            Err(ModelError::BudgetExhausted)
        );
        assert_eq!(hub.build_overview(&state).calls_used, 2);

        let prev = hub.reset_run_calls();
        assert_eq!(prev, 2);
        assert_eq!(hub.build_overview(&state).calls_used, 0);
        assert_eq!(crate::reserve_budget_counter(&hub.run_calls, 2), Ok(()));
        assert_eq!(hub.build_overview(&state).calls_used, 1);
    }
}

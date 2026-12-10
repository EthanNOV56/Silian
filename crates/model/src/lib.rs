//! Cognitive v2 multi-role HTTP gateway: five orthogonal role providers (`deliberate`,
//! `express`, `review`, `reflect`, `summarize`) plus optional `[embedding]`, `[rerank]`, dual-mode
//! tool wire protocol, and DeepSeek official web search backend.
//! Zero built-in replay or demo heuristics in production code.
pub mod http_client;
pub mod hub;
pub mod prompts;
pub mod search;
pub mod secret;
pub mod vision;
pub mod weather;
pub use http_client::{
    EffectiveProxy, HttpClientSpec, build_blocking_client, host_matches_no_proxy,
    is_loopback_http_url, redact_proxy_url, resolve_effective_proxy, validate_endpoint_with_policy,
    validate_proxy_url,
};
pub use hub::{
    HotWebSearchTool, ImageGenError, ImageGenOutcome, MediaPayloadItem, ProviderHub,
    ProviderHubSnapshot,
};
pub use prompts::{
    TEMPLATE_VERSION, render_deliberate_system_prompt, render_express_system_prompt,
    render_reflect_system_prompt, render_review_system_prompt, render_role_system_prompt,
};
pub use search::{
    DeepSeekWebSearchTool, SearchProviderConfig, SearchResultItem, clean_search_date,
    clean_search_text, clean_search_url, parse_deepseek_search_results,
};
pub use secret::{MASTER_KEY_ENV, MASTER_KEY_FILENAME, MasterKeyStore, mask_secret};
pub use vision::VisionClient;
pub use weather::{
    WeatherFetchOutcome, fetch_open_meteo_weather, fetch_open_meteo_weather_with_proxy,
};

use reqwest::{
    Url,
    blocking::Client,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use silian_kernel::ModelError as Error;
use silian_kernel::*;
use std::{
    collections::{BTreeMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

pub const ADAPTER_VERSION: &str = "openai-compat-p7-v1";
pub const MODEL_TABLE_VERSION: &str = "model-windows-v1";
const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// Allowed non-reserved business headers (case-insensitive match).
const ALLOWED_CUSTOM_HEADERS: &[&str] = &[
    "x-project",
    "x-title",
    "http-referer",
    "x-request-source",
    "x-client-id",
    "x-trace-tag",
    "openai-organization",
    "openai-project",
];

/// Reserved headers that MUST NEVER be overridden via `custom_headers`.
const RESERVED_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "host",
    "content-type",
    "content-length",
    "transfer-encoding",
    "connection",
    "cookie",
    "accept-encoding",
    "user-agent",
    "x-api-key",
    "api-key",
];

/// Reserved OpenAI-compatible JSON body fields that MUST NEVER be set via `custom_extra_body`.
const RESERVED_BODY_KEYS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "response_format",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "reasoning_effort",
    "n",
    "user",
    "stop",
    "api_key",
    "authorization",
];

fn sanitize_url_token(token: &str) -> Option<String> {
    let trimmed = token.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\'' | ',' | ';'));
    let (prefix, url_part) = if let Some((lhs, rhs)) = trimmed.split_once('=')
        && (rhs.starts_with("http://")
            || rhs.starts_with("https://")
            || rhs.starts_with("socks5://")
            || rhs.starts_with("socks5h://"))
    {
        (Some(lhs), rhs)
    } else if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("socks5://")
        || trimmed.starts_with("socks5h://")
    {
        (None, trimmed)
    } else {
        return None;
    };
    let sanitized = match reqwest::Url::parse(url_part) {
        Ok(mut u) => {
            if !u.username().is_empty() || u.password().is_some() {
                let _ = u.set_username("***");
                let _ = u.set_password(None);
            }
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => "<redacted_url>".to_owned(),
    };
    Some(match prefix {
        Some(lhs) => format!("{lhs}={sanitized}"),
        None => sanitized,
    })
}

/// Sanitize a transport error string by redacting any embedded `api_key`, stripping URL
/// userinfo/query parameters, collapsing control characters, and truncating to `max_chars`.
pub(crate) fn sanitize_transport_error_text(raw: &str, api_key: &str, max_chars: usize) -> String {
    let mut cleaned = if api_key.len() >= 4 {
        raw.replace(api_key, "[REDACTED]")
    } else {
        raw.to_owned()
    };
    let mut out = String::with_capacity(cleaned.len());
    for token in cleaned.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if let Some(sanitized_url) = sanitize_url_token(token) {
            out.push_str(&sanitized_url);
        } else {
            out.push_str(token);
        }
    }
    cleaned.clear();
    for ch in out.chars().take(max_chars) {
        if ch.is_control() {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    cleaned
}

/// Summarize a `reqwest::Error` (including up to 4 levels of `.source()` causes) with secret
/// redaction so `Unavailable` / `Timeout` transport failures remain diagnosable in logs.
pub(crate) fn summarize_reqwest_error(
    err: &reqwest::Error,
    api_key: &str,
) -> (&'static str, String) {
    let kind = if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect"
    } else if err.is_body() {
        "body"
    } else if err.is_decode() {
        "decode"
    } else if err.is_request() {
        "request"
    } else {
        "transport"
    };
    let mut parts: Vec<String> = Vec::with_capacity(5);
    parts.push(err.to_string());
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    let mut depth = 0usize;
    while let Some(src) = cur
        && depth < 4
    {
        let s = src.to_string();
        if !s.is_empty() && parts.last().is_none_or(|prev| prev != &s) {
            parts.push(s);
        }
        cur = src.source();
        depth += 1;
    }
    let joined = parts.join(" | caused_by: ");
    (kind, sanitize_transport_error_text(&joined, api_key, 240))
}

/// Strip `<think>...</think>`, `<thought>...</thought>`, and `<reasoning>...</reasoning>`
/// chain-of-thought blocks (closed or unclosed, ASCII case-insensitive) without bare slicing
/// or panicking on arbitrary UTF-8 input, then trim surrounding whitespace.
pub fn strip_think_blocks(raw: &str) -> String {
    const TAGS: [(&str, &str); 3] = [
        ("<think>", "</think>"),
        ("<thought>", "</thought>"),
        ("<reasoning>", "</reasoning>"),
    ];
    let lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    while let Some(rest_lower) = lower.get(cursor..) {
        let mut next_match: Option<(usize, &str, &str)> = None;
        for &(open, close) in &TAGS {
            if let Some(rel_pos) = rest_lower.find(open) {
                let abs_pos = cursor.saturating_add(rel_pos);
                if next_match.is_none_or(|(best, _, _)| abs_pos < best) {
                    next_match = Some((abs_pos, open, close));
                }
            }
        }
        let Some((open_pos, open, close)) = next_match else {
            if let Some(tail) = raw.get(cursor..) {
                out.push_str(tail);
            }
            break;
        };
        if let Some(before) = raw.get(cursor..open_pos) {
            out.push_str(before);
        }
        let after_open = open_pos.saturating_add(open.len());
        let Some(after_lower) = lower.get(after_open..) else {
            break;
        };
        if let Some(rel_close) = after_lower.find(close) {
            cursor = after_open
                .saturating_add(rel_close)
                .saturating_add(close.len());
        } else {
            // Unclosed reasoning block (e.g. truncated mid-thought): drop to end.
            break;
        }
    }
    out.trim().to_owned()
}

/// Versioned model context window capability table (conservative known capacities).
pub fn known_model_context_window(model: &str) -> Option<u32> {
    let m = model.trim().to_ascii_lowercase();
    // Strip optional vendor prefix like `openai/gpt-4o` or `deepseek/deepseek-chat`.
    let base = m.rsplit('/').next().unwrap_or(m.as_str());
    let table: &[(&str, u32)] = &[
        ("gpt-4o-mini", 128_000),
        ("gpt-4o", 128_000),
        ("gpt-4.1-mini", 1_047_576),
        ("gpt-4.1-nano", 1_047_576),
        ("gpt-4.1", 1_047_576),
        ("gpt-5", 400_000),
        ("o3-mini", 200_000),
        ("o3", 200_000),
        ("o4-mini", 200_000),
        ("deepseek-chat", 65_536),
        ("deepseek-reasoner", 65_536),
        ("deepseek-flash", 1_000_000),
        ("ds-flash", 1_000_000),
        ("deepseek-v3", 65_536),
        ("deepseek-r1", 65_536),
        ("claude-3-7-sonnet", 200_000),
        ("claude-sonnet-4", 200_000),
        ("claude-opus-4", 200_000),
        ("claude-3-5-haiku", 200_000),
        ("gemini-2.5-pro", 1_048_576),
        ("gemini-2.5-flash", 1_048_576),
        ("gemini-3.8-flash", 1_048_576),
        ("gemini-3.7-flash", 1_048_576),
        ("gemini-3.6-flash", 1_048_576),
        ("gemini-3.5-flash", 1_048_576),
        ("gemini-3", 1_048_576),
        ("gemini-4", 1_048_576),
        ("qwen-max", 32_768),
        ("qwen-plus", 131_072),
        ("qwen-turbo", 131_072),
        ("qwen3", 131_072),
        ("glm-4", 128_000),
        ("kimi-k2", 131_072),
    ];
    for (prefix, cap) in table {
        if base == *prefix || base.starts_with(&format!("{prefix}-")) {
            return Some(*cap);
        }
    }
    None
}

#[derive(Debug)]
pub struct ConfigError(String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawProvidersFile {
    pub(crate) format: Option<u32>,
    pub(crate) limits: Option<RawLimits>,
    pub(crate) providers: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub(crate) embedding: Option<RawEmbedding>,
    #[serde(default)]
    pub(crate) rerank: Option<RawRerank>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawLimits {
    pub(crate) turn_timeout_ms: u64,
    pub(crate) max_calls_per_turn: u32,
    pub(crate) max_calls_per_run: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRoleProvider {
    #[serde(default)]
    pub(crate) protocol: Option<String>,
    pub(crate) endpoint: String,
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) api_key: Option<String>,
    #[serde(default)]
    pub(crate) api_key_env: Option<String>,
    pub(crate) timeout_ms: u64,
    pub(crate) max_output_tokens: u32,
    #[serde(default)]
    pub(crate) allow_private: bool,
    #[serde(default)]
    pub(crate) max_context_tokens: u32,
    #[serde(default)]
    pub(crate) reasoning_effort: Option<String>,
    #[serde(default)]
    pub(crate) response_format: Option<String>,
    #[serde(default)]
    pub(crate) temperature: Option<f64>,
    #[serde(default)]
    pub(crate) top_p: Option<f64>,
    #[serde(default)]
    pub(crate) frequency_penalty: Option<f64>,
    #[serde(default)]
    pub(crate) presence_penalty: Option<f64>,
    #[serde(default)]
    pub(crate) context_overflow: Option<OverflowPolicy>,
    #[serde(default)]
    pub(crate) keep_recent_rounds: Option<usize>,
    #[serde(default)]
    pub(crate) custom_headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) custom_extra_body: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    pub(crate) tool_mode: Option<ToolWireMode>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawEmbedding {
    #[serde(default)]
    pub(crate) endpoint: String,
    #[serde(default)]
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) api_key: Option<String>,
    #[serde(default)]
    pub(crate) api_key_env: Option<String>,
    #[serde(default)]
    pub(crate) dimension: usize,
    #[serde(default)]
    pub(crate) allow_private: bool,
}

fn default_rerank_timeout_ms() -> u64 {
    5_000
}

fn default_rerank_top_n() -> usize {
    20
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRerank {
    #[serde(default)]
    pub(crate) endpoint: String,
    #[serde(default)]
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) api_key: Option<String>,
    #[serde(default)]
    pub(crate) api_key_env: Option<String>,
    #[serde(default = "default_rerank_timeout_ms")]
    pub(crate) timeout_ms: u64,
    #[serde(default = "default_rerank_top_n")]
    pub(crate) top_n: usize,
    #[serde(default)]
    pub(crate) allow_private: bool,
}

pub(crate) fn is_valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    (3..=64).contains(&bytes.len())
        && first.is_ascii_uppercase()
        && rest
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

fn resolve_required_api_key(
    label: &str,
    api_key: Option<&str>,
    api_key_env: Option<&str>,
) -> Result<String, ConfigError> {
    let lit = api_key.map(str::trim).filter(|s| !s.is_empty());
    let env_name = api_key_env.map(str::trim).filter(|s| !s.is_empty());
    if lit.is_some() && env_name.is_some() {
        return Err(ConfigError(format!(
            "{label}: specify either 'api_key_env' or 'api_key', not both"
        )));
    }
    if let Some(var_name) = env_name {
        if !is_valid_env_name(var_name) {
            return Err(ConfigError(format!(
                "{label}: invalid api_key_env '{var_name}'"
            )));
        }
        let val = std::env::var(var_name)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ConfigError(format!(
                    "{label}: missing or empty environment variable '{var_name}'"
                ))
            })?;
        return Ok(val);
    }
    if let Some(k) = lit {
        return Ok(k.to_owned());
    }
    Err(ConfigError(format!(
        "{label}: field 'api_key' is empty (set 'api_key_env' or non-empty 'api_key')"
    )))
}

fn validate_endpoint(role_label: &str, endpoint: &str) -> Result<Url, ConfigError> {
    let allow_priv = http_client::is_loopback_http_url(endpoint);
    http_client::validate_endpoint_with_policy(&format!("role {role_label}"), endpoint, allow_priv)
}

fn sanitize_provider_id(role: &str, url: &Url) -> String {
    let host = url.host_str().unwrap_or("unknown");
    let port = url.port().map_or_else(String::new, |p| format!(":{p}"));
    format!("role:{role}@{host}{port}{}", url.path())
}

fn validate_custom_headers(
    role_label: &str,
    raw: Option<BTreeMap<String, String>>,
) -> Result<(HeaderMap, Vec<String>), ConfigError> {
    let mut headers = HeaderMap::new();
    let mut names = Vec::new();
    let Some(map) = raw else {
        return Ok((headers, names));
    };
    let mut seen_lower = HashSet::new();
    for (k, v) in map {
        let lower = k.trim().to_ascii_lowercase();
        if lower.is_empty() || lower != k.to_ascii_lowercase() {
            return Err(ConfigError(format!(
                "role {role_label}: invalid custom_headers key"
            )));
        }
        if !seen_lower.insert(lower.clone()) {
            return Err(ConfigError(format!(
                "role {role_label}: duplicate custom_headers key '{lower}'"
            )));
        }
        if RESERVED_HEADERS.contains(&lower.as_str()) {
            return Err(ConfigError(format!(
                "role {role_label}: custom_headers cannot override reserved header '{lower}'"
            )));
        }
        if !ALLOWED_CUSTOM_HEADERS.contains(&lower.as_str()) {
            return Err(ConfigError(format!(
                "role {role_label}: unsupported custom_headers key '{lower}'"
            )));
        }
        if v.is_empty() || v.chars().any(|c| c == '\r' || c == '\n' || c.is_control()) {
            return Err(ConfigError(format!(
                "role {role_label}: custom_headers value for '{lower}' must be a non-empty single-line string"
            )));
        }
        let hname = HeaderName::from_bytes(lower.as_bytes()).map_err(|_| {
            ConfigError(format!("role {role_label}: invalid header name '{lower}'"))
        })?;
        let hval = HeaderValue::from_str(&v).map_err(|_| {
            ConfigError(format!(
                "role {role_label}: invalid header value for '{lower}'"
            ))
        })?;
        headers.insert(hname, hval);
        names.push(lower);
    }
    names.sort();
    Ok((headers, names))
}

fn validate_custom_extra_body(
    role_label: &str,
    raw: Option<BTreeMap<String, Value>>,
) -> Result<(BTreeMap<String, Value>, Vec<String>), ConfigError> {
    let mut validated = BTreeMap::new();
    let mut keys = Vec::new();
    let Some(map) = raw else {
        return Ok((validated, keys));
    };
    for (k, v) in map {
        let lower = k.to_ascii_lowercase();
        if RESERVED_BODY_KEYS.contains(&lower.as_str()) {
            return Err(ConfigError(format!(
                "role {role_label}: custom_extra_body cannot set reserved field '{k}'"
            )));
        }
        // Whitelist known OpenAI-compatible extension fields with strict type/range checks.
        match k.as_str() {
            "seed" => {
                if !v.is_i64() && !v.is_u64() {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.seed must be an integer"
                    )));
                }
            }
            "presence_penalty" | "frequency_penalty" => {
                let Some(f) = v.as_f64() else {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.{k} must be a finite number"
                    )));
                };
                if !f.is_finite() || !(-2.0..=2.0).contains(&f) {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.{k} must be within [-2.0, 2.0]"
                    )));
                }
            }
            "parallel_tool_calls" | "enable_thinking" => {
                if !v.is_boolean() {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.{k} must be a boolean"
                    )));
                }
            }
            "thinking_budget" => {
                let Some(n) = v.as_u64() else {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.thinking_budget must be a positive integer"
                    )));
                };
                if n == 0 || n > 131_072 {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.thinking_budget out of range"
                    )));
                }
            }
            "thinking" => {
                let Some(obj) = v.as_object() else {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.thinking must be a JSON object"
                    )));
                };
                let Some(kind) = obj.get("type").and_then(Value::as_str) else {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.thinking.type must be 'disabled' or 'enabled'"
                    )));
                };
                if !matches!(kind, "disabled" | "enabled") {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.thinking.type must be 'disabled' or 'enabled'"
                    )));
                }
                for (tk, tv) in obj {
                    match tk.as_str() {
                        "type" => {}
                        "budget_tokens" => {
                            let Some(n) = tv.as_u64() else {
                                return Err(ConfigError(format!(
                                    "role {role_label}: custom_extra_body.thinking.budget_tokens must be a positive integer"
                                )));
                            };
                            if n == 0 || n > 131_072 {
                                return Err(ConfigError(format!(
                                    "role {role_label}: custom_extra_body.thinking.budget_tokens out of range"
                                )));
                            }
                        }
                        _ => {
                            return Err(ConfigError(format!(
                                "role {role_label}: unsupported custom_extra_body.thinking field '{tk}'"
                            )));
                        }
                    }
                }
                if kind == "disabled" && obj.contains_key("budget_tokens") {
                    return Err(ConfigError(format!(
                        "role {role_label}: custom_extra_body.thinking.budget_tokens cannot be set when type='disabled'"
                    )));
                }
            }
            _ => {
                return Err(ConfigError(format!(
                    "role {role_label}: unsupported custom_extra_body extension '{k}'"
                )));
            }
        }
        keys.push(k.clone());
        validated.insert(k, v);
    }
    keys.sort();
    Ok((validated, keys))
}

pub(crate) fn merge_sampling_penalties(
    role_label: &str,
    custom_extra_body: Option<BTreeMap<String, Value>>,
    frequency_penalty: Option<f64>,
    presence_penalty: Option<f64>,
) -> Result<Option<BTreeMap<String, Value>>, ConfigError> {
    if frequency_penalty.is_none() && presence_penalty.is_none() {
        return Ok(custom_extra_body);
    }
    let mut map = custom_extra_body.unwrap_or_default();
    for (name, val_opt) in [
        ("frequency_penalty", frequency_penalty),
        ("presence_penalty", presence_penalty),
    ] {
        if let Some(f) = val_opt {
            if !f.is_finite() || !(-2.0..=2.0).contains(&f) {
                return Err(ConfigError(format!(
                    "role {role_label}: field '{name}' must be finite in [-2.0, 2.0]"
                )));
            }
            let num = serde_json::Number::from_f64(f).ok_or_else(|| {
                ConfigError(format!(
                    "role {role_label}: field '{name}' must be a finite number"
                ))
            })?;
            map.entry(name.to_owned()).or_insert(Value::Number(num));
        }
    }
    Ok(Some(map))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ChatWireProtocol {
    #[default]
    OpenaiCompatible,
    GeminiNative,
}

impl ChatWireProtocol {
    pub(crate) fn detect(explicit: Option<&str>, endpoint: &str) -> Result<Self, ConfigError> {
        if let Some(raw) = explicit {
            match raw.trim().to_ascii_lowercase().as_str() {
                "" | "openai_compatible" | "openai" => return Ok(Self::OpenaiCompatible),
                "gemini_compatible" | "gemini" | "gemini_native" => return Ok(Self::GeminiNative),
                other => {
                    return Err(ConfigError(format!(
                        "unsupported chat protocol '{other}'; expected 'openai_compatible' or 'gemini_compatible'"
                    )));
                }
            }
        }
        let lower = endpoint.trim().to_ascii_lowercase();
        if lower.contains(":generatecontent")
            || (lower.contains("generativelanguage.googleapis.com") && !lower.contains("/openai"))
        {
            return Ok(Self::GeminiNative);
        }
        Ok(Self::OpenaiCompatible)
    }
}

/// Resolve a Google Gemini native `:generateContent` endpoint URL from a base URL and model name.
pub(crate) fn resolve_gemini_generate_url(base_url: &str, model: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(":generatecontent") {
        return trimmed.to_owned();
    }
    let clean_model = model
        .trim()
        .strip_prefix("models/")
        .unwrap_or_else(|| model.trim());
    if lower.ends_with("/models") {
        format!("{trimmed}/{clean_model}:generateContent")
    } else if lower.ends_with("/v1beta") || lower.ends_with("/v1") {
        format!("{trimmed}/models/{clean_model}:generateContent")
    } else {
        format!("{trimmed}/v1beta/models/{clean_model}:generateContent")
    }
}

fn strip_gemini_signatures_for_log(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "thoughtSignature" || k == "thought_signature" {
                    out.insert(k.clone(), Value::String("[stripped_signature]".into()));
                } else {
                    out.insert(k.clone(), strip_gemini_signatures_for_log(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            Value::Array(arr.iter().map(strip_gemini_signatures_for_log).collect())
        }
        other => other.clone(),
    }
}

fn gemini_default_safety_settings() -> Value {
    json!([
        { "category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_NONE" },
        { "category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_NONE" },
        { "category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "BLOCK_NONE" },
        { "category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "BLOCK_NONE" }
    ])
}

fn build_gemini_thinking_config(
    model: &str,
    reasoning_effort: Option<&str>,
    extra_body: &BTreeMap<String, Value>,
) -> Option<Value> {
    let model_lower = model.trim().to_ascii_lowercase();
    let is_gemini_25 = model_lower.contains("gemini-2.5");
    if let Some(Value::Bool(false)) = extra_body.get("enable_thinking") {
        return Some(if is_gemini_25 {
            json!({ "thinkingBudget": 0, "includeThoughts": false })
        } else {
            json!({ "thinkingLevel": "MINIMAL", "includeThoughts": false })
        });
    }
    if let Some(budget) = extra_body.get("thinking_budget").and_then(Value::as_u64) {
        return Some(json!({ "thinkingBudget": budget, "includeThoughts": false }));
    }
    let effort = reasoning_effort?.trim().to_ascii_lowercase();
    if effort.is_empty() {
        return None;
    }
    if is_gemini_25 {
        let budget: u64 = match effort.as_str() {
            "none" | "off" | "minimal" | "0" => 0,
            "low" => 1024,
            "medium" => 4096,
            "high" => 8192,
            _ => return None,
        };
        Some(json!({ "thinkingBudget": budget, "includeThoughts": false }))
    } else {
        let level = match effort.as_str() {
            "none" | "off" | "minimal" | "0" => "MINIMAL",
            "low" => "LOW",
            "medium" => "MEDIUM",
            "high" => "HIGH",
            _ => return None,
        };
        Some(json!({ "thinkingLevel": level, "includeThoughts": false }))
    }
}

/// Build a Google Gemini native `:generateContent` request body.
///
/// Hard cost-optimization invariant (aligned with `gemini_trim`):
/// - History turns carry ONLY plain text parts; ZERO encrypted `thoughtSignature` or
///   thought blocks are ever persisted or echoed back on subsequent turns.
/// - Adjacent messages of the same Gemini role (`user`/`model`) are merged cleanly.
pub(crate) fn build_gemini_generate_request(
    rc: &RoleClient,
    role: Role,
    messages: &[WireMessage],
    eff_max_tokens: u32,
) -> Result<Value, Error> {
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    for m in messages {
        match m {
            WireMessage::System { content } => {
                let t = content.trim();
                if !t.is_empty() {
                    system_parts.push(json!({ "text": t }));
                }
            }
            WireMessage::User { content } => {
                let t = if content.is_empty() {
                    " "
                } else {
                    content.as_str()
                };
                push_gemini_turn(&mut contents, "user", t);
            }
            WireMessage::Assistant { content, .. } => {
                // Deliberately omit any encrypted thoughtSignature / reasoning parts;
                // only plain assistant text enters history.
                if let Some(c) = content {
                    let t = if c.is_empty() { " " } else { c.as_str() };
                    push_gemini_turn(&mut contents, "model", t);
                }
            }
            WireMessage::Tool { name, content, .. } => {
                let formatted = format!("[tool:{name}] {content}");
                push_gemini_turn(&mut contents, "user", &formatted);
            }
        }
    }

    if contents.is_empty() {
        contents.push(json!({
            "role": "user",
            "parts": [{ "text": " " }]
        }));
    }

    let mut gen_cfg = Map::new();
    gen_cfg.insert(
        "maxOutputTokens".into(),
        Value::Number(eff_max_tokens.into()),
    );
    if let Some(temp) = rc.policy.temperature {
        let num = serde_json::Number::from_f64(temp).ok_or(Error::InvalidOutput)?;
        gen_cfg.insert("temperature".into(), Value::Number(num));
    }
    if let Some(tp) = rc.policy.top_p {
        let num = serde_json::Number::from_f64(tp).ok_or(Error::InvalidOutput)?;
        gen_cfg.insert("topP".into(), Value::Number(num));
    }
    if role != Role::Express && rc.response_format.as_deref() == Some("json_object") {
        gen_cfg.insert(
            "responseMimeType".into(),
            Value::String("application/json".into()),
        );
    }
    if let Some(thinking_cfg) = build_gemini_thinking_config(
        &rc.policy.model,
        rc.policy.reasoning_effort.as_deref(),
        &rc.extra_body,
    ) {
        gen_cfg.insert("thinkingConfig".into(), thinking_cfg);
    }
    if let Some(seed) = rc.extra_body.get("seed").and_then(Value::as_i64) {
        gen_cfg.insert("seed".into(), Value::Number(seed.into()));
    }
    if let Some(fp) = rc
        .extra_body
        .get("frequency_penalty")
        .and_then(Value::as_f64)
        && let Some(num) = serde_json::Number::from_f64(fp)
    {
        gen_cfg.insert("frequencyPenalty".into(), Value::Number(num));
    }
    if let Some(pp) = rc
        .extra_body
        .get("presence_penalty")
        .and_then(Value::as_f64)
        && let Some(num) = serde_json::Number::from_f64(pp)
    {
        gen_cfg.insert("presencePenalty".into(), Value::Number(num));
    }

    let mut body = Map::new();
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({ "parts": system_parts }));
    }
    body.insert("contents".into(), Value::Array(contents));
    body.insert("generationConfig".into(), Value::Object(gen_cfg));
    body.insert("safetySettings".into(), gemini_default_safety_settings());
    Ok(Value::Object(body))
}

fn push_gemini_turn(contents: &mut Vec<Value>, role: &str, text: &str) {
    if let Some(last) = contents.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut)
    {
        parts.push(json!({ "text": text }));
        return;
    }
    contents.push(json!({
        "role": role,
        "parts": [{ "text": text }]
    }));
}

/// Parse a Google Gemini native `:generateContent` response, dropping all `thought: true`
/// segments and discarding all encrypted `thoughtSignature` fields so they never enter
/// conversation history or future token billing.
pub(crate) fn parse_gemini_generate_response(parsed: &Value) -> (Option<String>, CallUsage) {
    let usage = CallUsage {
        prompt_tokens: parsed
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_u64),
        completion_tokens: parsed
            .pointer("/usageMetadata/candidatesTokenCount")
            .and_then(Value::as_u64),
        total_tokens: parsed
            .pointer("/usageMetadata/totalTokenCount")
            .and_then(Value::as_u64),
    };
    let Some(parts) = parsed
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    else {
        return (None, usage);
    };
    let mut text_out = String::new();
    for part in parts {
        // Explicitly skip thought/reasoning parts and ignore `thoughtSignature` / `thought_signature`.
        if part.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(t) = part.get("text").and_then(Value::as_str) {
            text_out.push_str(t);
        }
    }
    if text_out.is_empty() {
        (None, usage)
    } else {
        (Some(text_out), usage)
    }
}

pub(crate) struct RoleClient {
    pub(crate) protocol: ChatWireProtocol,
    pub(crate) endpoint: String,
    pub(crate) api_key: String,
    pub(crate) policy: EndpointPolicy,
    pub(crate) response_format: Option<String>,
    pub(crate) headers: HeaderMap,
    pub(crate) extra_body: BTreeMap<String, Value>,
    pub(crate) client: Client,
}

impl RoleClient {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_from_hub(
        label: &str,
        role: Role,
        protocol: ChatWireProtocol,
        endpoint: String,
        url: &Url,
        model: String,
        api_key: String,
        allow_private_data: bool,
        timeout_ms: u64,
        max_output_tokens: u32,
        max_context_tokens_raw: u32,
        reasoning_effort: Option<String>,
        response_format: Option<String>,
        temperature: Option<f64>,
        top_p: Option<f64>,
        context_overflow: Option<OverflowPolicy>,
        keep_recent_rounds: Option<usize>,
        custom_headers: Option<BTreeMap<String, String>>,
        custom_extra_body: Option<BTreeMap<String, Value>>,
        tool_mode: Option<ToolWireMode>,
        proxy: http_client::EffectiveProxy,
    ) -> Result<Self, ConfigError> {
        let model = model.trim().to_owned();
        if model.is_empty() {
            return Err(ConfigError(format!("{label}: field 'model' is empty")));
        }
        if !(100..=900_000).contains(&timeout_ms) {
            return Err(ConfigError(format!(
                "{label}: field 'timeout_ms' must be in 100..=900000"
            )));
        }
        if max_output_tokens == 0 || max_output_tokens > 65_536 {
            return Err(ConfigError(format!(
                "{label}: field 'max_output_tokens' must be in 1..=65536"
            )));
        }
        let (max_context_tokens, context_window_source) = match (
            max_context_tokens_raw,
            known_model_context_window(&model),
        ) {
            (0, Some(known)) => (known, format!("model_table:{MODEL_TABLE_VERSION}")),
            (0, None) => (
                // For custom/local models without explicit context window, default conservatively
                // to max(32768, max_output_tokens * 4) so WebUI onboarding never dead-ends.
                max_output_tokens.saturating_mul(4).max(32_768),
                "default_inferred".into(),
            ),
            (explicit, Some(known)) => {
                if explicit > known {
                    return Err(ConfigError(format!(
                        "{label}: field 'max_context_tokens' ({explicit}) exceeds known capacity ({known}) for model '{model}'"
                    )));
                }
                (explicit, "explicit".into())
            }
            (explicit, None) => (explicit, "explicit".into()),
        };
        if max_output_tokens >= max_context_tokens {
            return Err(ConfigError(format!(
                "{label}: max_output_tokens ({max_output_tokens}) must be strictly smaller than max_context_tokens ({max_context_tokens})"
            )));
        }
        let reasoning_effort = match reasoning_effort {
            Some(s) => {
                let t = s.trim().to_owned();
                if t.is_empty() || t.chars().any(char::is_control) {
                    return Err(ConfigError(format!(
                        "{label}: field 'reasoning_effort' must be a non-empty single-line string"
                    )));
                }
                Some(t)
            }
            None => None,
        };
        let response_format = match response_format {
            Some(s) => {
                let norm = s.trim().to_ascii_lowercase();
                if norm == "json_object" {
                    Some(norm)
                } else {
                    return Err(ConfigError(format!(
                        "{label}: field 'response_format' only supports 'json_object'"
                    )));
                }
            }
            None => None,
        };
        if let Some(temp) = temperature
            && (!temp.is_finite() || !(0.0..=2.0).contains(&temp))
        {
            return Err(ConfigError(format!(
                "{label}: field 'temperature' must be finite in [0, 2]"
            )));
        }
        if let Some(tp) = top_p
            && (!tp.is_finite() || !(tp > 0.0 && tp <= 1.0))
        {
            return Err(ConfigError(format!(
                "{label}: field 'top_p' must be finite in (0, 1]"
            )));
        }
        let tool_mode = tool_mode.unwrap_or_default();
        if tool_mode == ToolWireMode::Native && response_format.is_some() {
            return Err(ConfigError(format!(
                "{label}: tool_mode='native' cannot be combined with response_format='json_object'"
            )));
        }
        let (headers, custom_header_names) = validate_custom_headers(label, custom_headers)?;
        let (extra_body, custom_extra_body_keys) =
            validate_custom_extra_body(label, custom_extra_body)?;

        let client = http_client::build_blocking_client(&http_client::HttpClientSpec::with_proxy(
            Duration::from_millis(timeout_ms),
            proxy,
        ))?;

        let policy = EndpointPolicy {
            role,
            provider_id: sanitize_provider_id(label, url),
            model,
            allow_private: allow_private_data,
            timeout_ms,
            max_output_tokens,
            max_context_tokens,
            context_window_source,
            reasoning_effort,
            temperature,
            top_p,
            context_overflow: context_overflow.unwrap_or_default(),
            keep_recent_rounds: keep_recent_rounds.unwrap_or(2),
            adapter_version: ADAPTER_VERSION.into(),
            custom_header_names,
            custom_extra_body_keys,
            tool_mode,
        };

        let effective_endpoint = if protocol == ChatWireProtocol::GeminiNative {
            resolve_gemini_generate_url(&endpoint, &policy.model)
        } else {
            endpoint
        };

        Ok(Self {
            protocol,
            endpoint: effective_endpoint,
            api_key,
            policy,
            response_format,
            headers,
            extra_body,
            client,
        })
    }

    fn build(role: Role, raw: RawRoleProvider) -> Result<Self, ConfigError> {
        let label = role.as_str();
        let protocol = ChatWireProtocol::detect(raw.protocol.as_deref(), &raw.endpoint)?;
        let url = validate_endpoint(label, &raw.endpoint)?;
        let model = raw.model.trim().to_owned();
        if model.is_empty() {
            return Err(ConfigError(format!("role {label}: field 'model' is empty")));
        }
        let api_key = resolve_required_api_key(
            &format!("role {label}"),
            raw.api_key.as_deref(),
            raw.api_key_env.as_deref(),
        )?;
        if !(100..=300_000).contains(&raw.timeout_ms) {
            return Err(ConfigError(format!(
                "role {label}: field 'timeout_ms' must be in 100..=300000"
            )));
        }
        if raw.max_output_tokens == 0 || raw.max_output_tokens > 65_536 {
            return Err(ConfigError(format!(
                "role {label}: field 'max_output_tokens' must be in 1..=65536"
            )));
        }
        let (max_context_tokens, context_window_source) = match (
            raw.max_context_tokens,
            known_model_context_window(&model),
        ) {
            (0, Some(known)) => (known, format!("model_table:{MODEL_TABLE_VERSION}")),
            (0, None) => {
                return Err(ConfigError(format!(
                    "role {label}: field 'max_context_tokens' is 0 and model '{model}' is not in {MODEL_TABLE_VERSION}; specify max_context_tokens explicitly"
                )));
            }
            (explicit, Some(known)) => {
                if explicit > known {
                    return Err(ConfigError(format!(
                        "role {label}: field 'max_context_tokens' ({explicit}) exceeds known capacity ({known}) for model '{model}'"
                    )));
                }
                (explicit, "explicit".into())
            }
            (explicit, None) => (explicit, "explicit".into()),
        };
        if raw.max_output_tokens >= max_context_tokens {
            return Err(ConfigError(format!(
                "role {label}: max_output_tokens ({}) must be strictly smaller than max_context_tokens ({max_context_tokens})",
                raw.max_output_tokens
            )));
        }
        let reasoning_effort = match raw.reasoning_effort {
            Some(s) => {
                let t = s.trim().to_owned();
                if t.is_empty() || t.chars().any(char::is_control) {
                    return Err(ConfigError(format!(
                        "role {label}: field 'reasoning_effort' must be a non-empty single-line string"
                    )));
                }
                Some(t)
            }
            None => None,
        };
        let response_format = match raw.response_format {
            Some(s) => {
                let norm = s.trim().to_ascii_lowercase();
                if norm == "json_object" {
                    Some(norm)
                } else {
                    return Err(ConfigError(format!(
                        "role {label}: field 'response_format' only supports 'json_object'"
                    )));
                }
            }
            None => None,
        };
        if let Some(temp) = raw.temperature
            && (!temp.is_finite() || !(0.0..=2.0).contains(&temp))
        {
            return Err(ConfigError(format!(
                "role {label}: field 'temperature' must be finite in [0, 2]"
            )));
        }
        if let Some(tp) = raw.top_p
            && (!tp.is_finite() || !(tp > 0.0 && tp <= 1.0))
        {
            return Err(ConfigError(format!(
                "role {label}: field 'top_p' must be finite in (0, 1]"
            )));
        }
        let tool_mode = raw.tool_mode.unwrap_or_default();
        if tool_mode == ToolWireMode::Native && response_format.is_some() {
            return Err(ConfigError(format!(
                "role {label}: tool_mode='native' cannot be combined with response_format='json_object'"
            )));
        }
        let (headers, custom_header_names) = validate_custom_headers(label, raw.custom_headers)?;
        let merged_extra_body = merge_sampling_penalties(
            label,
            raw.custom_extra_body,
            raw.frequency_penalty,
            raw.presence_penalty,
        )?;
        let (extra_body, custom_extra_body_keys) =
            validate_custom_extra_body(label, merged_extra_body)?;

        let client = http_client::build_blocking_client(&http_client::HttpClientSpec::direct(
            Duration::from_millis(raw.timeout_ms),
        ))
        .map_err(|_| ConfigError(format!("role {label}: failed to initialize HTTP client")))?;

        let policy = EndpointPolicy {
            role,
            provider_id: sanitize_provider_id(label, &url),
            model,
            allow_private: raw.allow_private,
            timeout_ms: raw.timeout_ms,
            max_output_tokens: raw.max_output_tokens,
            max_context_tokens,
            context_window_source,
            reasoning_effort,
            temperature: raw.temperature,
            top_p: raw.top_p,
            context_overflow: raw.context_overflow.unwrap_or_default(),
            keep_recent_rounds: raw.keep_recent_rounds.unwrap_or(2),
            adapter_version: ADAPTER_VERSION.into(),
            custom_header_names,
            custom_extra_body_keys,
            tool_mode,
        };

        let effective_endpoint = if protocol == ChatWireProtocol::GeminiNative {
            resolve_gemini_generate_url(&raw.endpoint, &policy.model)
        } else {
            raw.endpoint
        };

        Ok(Self {
            protocol,
            endpoint: effective_endpoint,
            api_key,
            policy,
            response_format,
            headers,
            extra_body,
            client,
        })
    }
}

/// Multi-role HTTP gateway with six strictly separated role clients, optional multimodal vision
/// client, optional web search provider, and run-level call budgeting.
pub struct Gateway {
    limits: LimitsPolicy,
    roles: BTreeMap<Role, RoleClient>,
    vision: Option<std::sync::Arc<VisionClient>>,
    search: Option<SearchProviderConfig>,
    run_calls: AtomicU32,
}

/// Serialize internal `WireMessage` slice into standard OpenAI Chat Completions wire JSON.
/// Ensures `assistant.tool_calls` emits `{"id","type":"function","function":{"name","arguments"}}`.
pub fn serialize_wire_messages_for_openai(messages: &[WireMessage]) -> Value {
    let items: Vec<Value> = messages
        .iter()
        .map(|m| match m {
            WireMessage::System { content } => json!({
                "role": "system",
                "content": content,
            }),
            WireMessage::User { content } => json!({
                "role": "user",
                "content": content,
            }),
            WireMessage::Assistant {
                content,
                tool_calls,
            } => {
                let mut obj = Map::new();
                obj.insert("role".into(), Value::String("assistant".into()));
                if let Some(c) = content {
                    obj.insert("content".into(), Value::String(c.clone()));
                } else {
                    obj.insert("content".into(), Value::Null);
                }
                if !tool_calls.is_empty() {
                    let tcs: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments,
                                }
                            })
                        })
                        .collect();
                    obj.insert("tool_calls".into(), Value::Array(tcs));
                }
                Value::Object(obj)
            }
            WireMessage::Tool {
                tool_call_id,
                name,
                content,
            } => json!({
                "role": "tool",
                "tool_call_id": tool_call_id,
                "name": name,
                "content": content,
            }),
        })
        .collect();
    Value::Array(items)
}

/// Project `ToolSpec` list to OpenAI Tools API `tools` JSON array.
pub fn render_openai_tools(specs: &[ToolSpec]) -> Value {
    let items: Vec<Value> = specs
        .iter()
        .map(|s| {
            json!({
                "type": "function",
                "function": {
                    "name": s.name,
                    "description": s.description,
                    "parameters": s.parameters,
                }
            })
        })
        .collect();
    Value::Array(items)
}

fn parse_openai_tool_calls(message: &Value) -> Result<Option<Vec<ToolCallProposal>>, Error> {
    let Some(arr) = message.get("tool_calls").and_then(Value::as_array) else {
        return Ok(None);
    };
    if arr.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let Some(func) = item.get("function").and_then(Value::as_object) else {
            return Err(Error::InvalidOutput);
        };
        let Some(name) = func
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(Error::InvalidOutput);
        };
        let args_val = match func.get("arguments") {
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    json!({})
                } else {
                    serde_json::from_str::<Value>(trimmed).map_err(|_| Error::InvalidOutput)?
                }
            }
            Some(v @ Value::Object(_)) => v.clone(),
            None => json!({}),
            _ => return Err(Error::InvalidOutput),
        };
        if !args_val.is_object() {
            return Err(Error::InvalidOutput);
        }
        out.push(ToolCallProposal {
            id,
            name: name.to_owned(),
            arguments: args_val,
        });
    }
    Ok(Some(out))
}

/// Reserve one call slot against `max_calls_per_run`.
/// When `max_calls_per_run == 0` (unlimited), always succeeds while continuing to track `run_calls`
/// saturatingly for observability.
pub(crate) fn reserve_budget_counter(
    run_calls: &AtomicU32,
    max_calls_per_run: u32,
) -> Result<(), Error> {
    if max_calls_per_run == 0 {
        let _ = run_calls.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
            Some(v.saturating_add(1))
        });
        return Ok(());
    }
    run_calls
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
            (v < max_calls_per_run).then(|| v.saturating_add(1))
        })
        .map(|_| ())
        .map_err(|_| Error::BudgetExhausted)
}

pub(crate) fn complete_neutral_on_client(
    rc: &RoleClient,
    run_calls: &AtomicU32,
    max_calls_per_run: u32,
    system_prompt: &str,
    user_prompt: &str,
    contains_private_data: bool,
    max_tokens: Option<u32>,
) -> Result<(String, String, CallMeta), Error> {
    if contains_private_data && !rc.policy.allow_private {
        return Err(Error::Unauthorized);
    }
    let sys = system_prompt.trim();
    let usr = user_prompt.trim();
    if usr.is_empty() {
        return Err(Error::InvalidOutput);
    }
    let effective_sys = if sys.is_empty() {
        "You are a neutral utility assistant. Follow the user prompt concisely and return plain text."
    } else {
        sys
    };
    let eff_max_tokens = max_tokens
        .unwrap_or(rc.policy.max_output_tokens)
        .clamp(16, rc.policy.max_output_tokens.max(16));

    reserve_budget_counter(run_calls, max_calls_per_run)?;

    let req_body = if rc.protocol == ChatWireProtocol::GeminiNative {
        let wire_msgs = vec![
            WireMessage::System {
                content: effective_sys.to_owned(),
            },
            WireMessage::User {
                content: usr.to_owned(),
            },
        ];
        build_gemini_generate_request(rc, rc.policy.role, &wire_msgs, eff_max_tokens)?
    } else {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(rc.policy.model.clone()));
        body.insert("stream".into(), Value::Bool(false));
        body.insert("max_tokens".into(), Value::Number(eff_max_tokens.into()));
        body.insert(
            "messages".into(),
            json!([
                { "role": "system", "content": effective_sys },
                { "role": "user", "content": usr }
            ]),
        );
        if let Some(effort) = &rc.policy.reasoning_effort {
            body.insert("reasoning_effort".into(), Value::String(effort.clone()));
        }
        if let Some(temp) = rc.policy.temperature
            && let Some(num) = serde_json::Number::from_f64(temp)
        {
            body.insert("temperature".into(), Value::Number(num));
        }
        if let Some(tp) = rc.policy.top_p
            && let Some(num) = serde_json::Number::from_f64(tp)
        {
            body.insert("top_p".into(), Value::Number(num));
        }
        for (k, v) in &rc.extra_body {
            body.insert(k.clone(), v.clone());
        }
        Value::Object(body)
    };
    let mut req = rc.client.post(&rc.endpoint).json(&req_body);
    if !rc.api_key.is_empty() {
        req = if rc.protocol == ChatWireProtocol::GeminiNative {
            req.header("x-goog-api-key", &rc.api_key)
        } else {
            req.bearer_auth(&rc.api_key)
        };
    }
    if !rc.headers.is_empty() {
        req = req.headers(rc.headers.clone());
    }
    let response = req.send().map_err(|err| {
        let (err_kind, detail) = summarize_reqwest_error(&err, &rc.api_key);
        tracing::warn!(
            role = "text_subtask",
            provider_id = %rc.policy.provider_id,
            model = %rc.policy.model,
            error_kind = err_kind,
            detail = %detail,
            "model HTTP transport request failed"
        );
        if err.is_timeout() {
            Error::Timeout
        } else {
            Error::Unavailable
        }
    })?;
    let status = response.status().as_u16();
    let header_req_id = response
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            let detail = sanitize_transport_error_text(&err.to_string(), &rc.api_key, 200);
            tracing::warn!(
                role = "text_subtask",
                provider_id = %rc.policy.provider_id,
                model = %rc.policy.model,
                http_status = status,
                detail = %detail,
                "model HTTP response body read failed"
            );
            Error::Unavailable
        })?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(Error::InvalidOutput);
    }
    if !(200..=299).contains(&status) {
        if let Some(reason) = detect_content_filter_http_error(status, &bytes) {
            return Err(Error::ContentFiltered {
                status: Some(status),
                reason: Some(reason),
            });
        }
        return Err(match status {
            401 | 403 => Error::Unauthorized,
            408 => Error::Timeout,
            400..=499 => Error::EndpointRejected {
                status,
                field: extract_rejected_field(&bytes),
            },
            _ => Error::Unavailable,
        });
    }
    let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidOutput)?;
    let (content, usage) = if rc.protocol == ChatWireProtocol::GeminiNative {
        let (raw_txt, u) = parse_gemini_generate_response(&parsed);
        let cleaned_opt = raw_txt
            .as_deref()
            .map(strip_think_blocks)
            .filter(|s| !s.is_empty());
        let cleaned = match cleaned_opt {
            Some(c) => c,
            None => {
                if let Some(reason) = detect_content_filter_ok_response(rc.protocol, &parsed) {
                    return Err(Error::ContentFiltered {
                        status: Some(status),
                        reason: Some(reason),
                    });
                }
                return Err(Error::InvalidOutput);
            }
        };
        (cleaned, u)
    } else {
        let cleaned_opt = parsed
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .map(strip_think_blocks)
            .filter(|s| !s.is_empty());
        let cleaned = match cleaned_opt {
            Some(c) => c,
            None => {
                if let Some(reason) = detect_content_filter_ok_response(rc.protocol, &parsed) {
                    return Err(Error::ContentFiltered {
                        status: Some(status),
                        reason: Some(reason),
                    });
                }
                return Err(Error::InvalidOutput);
            }
        };
        let u = CallUsage {
            prompt_tokens: parsed
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64),
            completion_tokens: parsed
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64),
            total_tokens: parsed
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64),
        };
        (cleaned, u)
    };
    let meta = CallMeta {
        http_status: Some(status),
        request_id: header_req_id.or_else(|| {
            parsed
                .get("id")
                .or_else(|| parsed.get("responseId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        usage,
        ..CallMeta::default()
    };
    Ok((content, rc.policy.model.clone(), meta))
}

/// Lightweight 1-token probe checking whether `rc`'s provider content-filters `text`.
/// Respects `allow_private` and `run_calls` budget. Returns `Ok(true)` ONLY when the provider
/// explicitly triggers a content filter, `Ok(false)` when accepted, and `Err(...)` on
/// transport/timeout/auth/budget failures so callers abort conservatively.
pub(crate) fn probe_content_filter_on_client(
    rc: &RoleClient,
    run_calls: &AtomicU32,
    max_calls_per_run: u32,
    text: &str,
    contains_private_data: bool,
) -> Result<bool, Error> {
    if contains_private_data && !rc.policy.allow_private {
        return Err(Error::Unauthorized);
    }
    let usr = text.trim();
    if usr.is_empty() {
        return Ok(false);
    }
    reserve_budget_counter(run_calls, max_calls_per_run)?;
    let probe_sys = "Reply OK.";
    let req_body = if rc.protocol == ChatWireProtocol::GeminiNative {
        let wire_msgs = vec![
            WireMessage::System {
                content: probe_sys.to_owned(),
            },
            WireMessage::User {
                content: usr.to_owned(),
            },
        ];
        build_gemini_generate_request(rc, rc.policy.role, &wire_msgs, 1)?
    } else {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(rc.policy.model.clone()));
        body.insert("stream".into(), Value::Bool(false));
        body.insert("max_tokens".into(), Value::Number(1u32.into()));
        body.insert(
            "messages".into(),
            json!([
                { "role": "system", "content": probe_sys },
                { "role": "user", "content": usr }
            ]),
        );
        for (k, v) in &rc.extra_body {
            body.insert(k.clone(), v.clone());
        }
        Value::Object(body)
    };
    let mut req = rc.client.post(&rc.endpoint).json(&req_body);
    if !rc.api_key.is_empty() {
        req = if rc.protocol == ChatWireProtocol::GeminiNative {
            req.header("x-goog-api-key", &rc.api_key)
        } else {
            req.bearer_auth(&rc.api_key)
        };
    }
    if !rc.headers.is_empty() {
        req = req.headers(rc.headers.clone());
    }
    let response = req.send().map_err(|err| {
        let (err_kind, detail) = summarize_reqwest_error(&err, &rc.api_key);
        tracing::warn!(
            role = "filter_probe",
            provider_id = %rc.policy.provider_id,
            model = %rc.policy.model,
            error_kind = err_kind,
            detail = %detail,
            "filter probe HTTP transport request failed"
        );
        if err.is_timeout() {
            Error::Timeout
        } else {
            Error::Unavailable
        }
    })?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            let detail = sanitize_transport_error_text(&err.to_string(), &rc.api_key, 200);
            tracing::warn!(
                role = "filter_probe",
                provider_id = %rc.policy.provider_id,
                model = %rc.policy.model,
                http_status = status,
                detail = %detail,
                "filter probe HTTP response body read failed"
            );
            Error::Unavailable
        })?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(Error::InvalidOutput);
    }
    if !(200..=299).contains(&status) {
        if detect_content_filter_http_error(status, &bytes).is_some() {
            return Ok(true);
        }
        return Err(match status {
            401 | 403 => Error::Unauthorized,
            408 => Error::Timeout,
            400..=499 => Error::EndpointRejected {
                status,
                field: extract_rejected_field(&bytes),
            },
            _ => Error::Unavailable,
        });
    }
    if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes)
        && detect_content_filter_ok_response(rc.protocol, &parsed).is_some()
    {
        return Ok(true);
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_wire_on_client(
    rc: &RoleClient,
    summarize_rc: Option<&RoleClient>,
    max_calls_per_run: u32,
    run_calls: &AtomicU32,
    role: Role,
    system_prompt: String,
    history: &[HistoryRound],
    mandatory_tail: Vec<WireMessage>,
    schema_overhead: u32,
    audience_kind: &str,
    room: &str,
    native_tools: Option<&[ToolSpec]>,
) -> Result<WireRoleOutcome, Error> {
    let mut summarizer = |rounds: &[HistoryRound]| -> Result<Option<String>, Error> {
        if role == Role::Summarize {
            return Ok(None);
        }
        let Some(sum_rc) = summarize_rc else {
            return Ok(None);
        };
        if audience_kind == "private" && !sum_rc.policy.allow_private {
            return Ok(None);
        }
        let mut sources = Vec::new();
        for (idx, r) in rounds.iter().enumerate() {
            let mut parts = Vec::new();
            for m in &r.messages {
                match m {
                    WireMessage::User { content } => {
                        if role == Role::Deliberate
                            && let Ok(v) = serde_json::from_str::<Value>(content)
                            && v.get("kind").and_then(Value::as_str) == Some("history_round")
                            && let Some(arr) = v.get("messages").and_then(Value::as_array)
                        {
                            for item in arr {
                                if let (Some(r), Some(t)) = (
                                    item.get("role").and_then(Value::as_str),
                                    item.get("text").and_then(Value::as_str),
                                ) {
                                    parts.push(format!("{r}: {t}"));
                                }
                            }
                        } else {
                            parts.push(format!("user: {content}"));
                        }
                    }
                    WireMessage::Assistant {
                        content: Some(c), ..
                    } => {
                        let text = if role == Role::Express {
                            serde_json::from_str::<ExpressDraft>(c)
                                .map(|d| d.text)
                                .unwrap_or_else(|_| c.clone())
                        } else {
                            c.clone()
                        };
                        parts.push(format!("assistant: {text}"));
                    }
                    _ => {}
                }
            }
            if !parts.is_empty() {
                sources.push(SummarizeSource {
                    id: format!("h{}", idx + 1),
                    text: parts.join(" | "),
                    time: r.time_label.clone(),
                });
            }
        }
        if sources.is_empty() {
            return Ok(None);
        }
        let coverage = match (rounds.first(), rounds.last()) {
            (Some(f), Some(l)) => format!("seq[{}..{}]", f.seq_start, l.seq_end),
            _ => "history".into(),
        };
        let sum_in = SummarizeInput {
            audience_kind: audience_kind.to_owned(),
            room: room.to_owned(),
            coverage,
            current_local_time: None,
            sources,
        };
        let task_msg = WireMessage::User {
            content: json!({
                "kind": "summarize_task",
                "data": sum_in,
            })
            .to_string(),
        };
        let out = execute_wire_on_client(
            sum_rc,
            None,
            max_calls_per_run,
            run_calls,
            Role::Summarize,
            render_role_system_prompt(Role::Summarize),
            &[],
            vec![task_msg],
            64,
            &sum_in.audience_kind,
            &sum_in.room,
            None,
        )?;
        let Some(raw) = out.content else {
            return Err(Error::InvalidOutput);
        };
        let val: SummarizeOutput = decode_role_json(&raw).map_err(|_| Error::InvalidOutput)?;
        let _ = validate_summarize(&sum_in, &val)?;
        Ok(Some(val.text))
    };

    let projected = project_messages(
        &rc.policy,
        system_prompt,
        history,
        mandatory_tail,
        schema_overhead,
        &ConservativeTokenCounter,
        if rc.policy.context_overflow == OverflowPolicy::SummarizeHistory && role != Role::Summarize
        {
            Some(&mut summarizer)
        } else {
            None
        },
    )?;

    reserve_budget_counter(run_calls, max_calls_per_run)?;

    let base_req_body = if rc.protocol == ChatWireProtocol::GeminiNative {
        build_gemini_generate_request(rc, role, &projected.messages, rc.policy.max_output_tokens)?
    } else {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(rc.policy.model.clone()));
        body.insert("stream".into(), Value::Bool(false));
        body.insert(
            "max_tokens".into(),
            Value::Number(rc.policy.max_output_tokens.into()),
        );
        body.insert(
            "messages".into(),
            serialize_wire_messages_for_openai(&projected.messages),
        );
        if let Some(specs) = native_tools
            && !specs.is_empty()
        {
            body.insert("tools".into(), render_openai_tools(specs));
            body.insert("tool_choice".into(), Value::String("auto".into()));
        }
        if let Some(effort) = &rc.policy.reasoning_effort {
            body.insert("reasoning_effort".into(), Value::String(effort.clone()));
        }
        if role != Role::Express
            && let Some(rf) = &rc.response_format
        {
            body.insert("response_format".into(), json!({ "type": rf }));
        }
        if let Some(temp) = rc.policy.temperature {
            let num = serde_json::Number::from_f64(temp).ok_or(Error::InvalidOutput)?;
            body.insert("temperature".into(), Value::Number(num));
        }
        if let Some(tp) = rc.policy.top_p {
            let num = serde_json::Number::from_f64(tp).ok_or(Error::InvalidOutput)?;
            body.insert("top_p".into(), Value::Number(num));
        }
        for (k, v) in &rc.extra_body {
            body.insert(k.clone(), v.clone());
        }
        Value::Object(body)
    };

    const MAX_EMPTY_CONTENT_RETRIES: usize = 1;
    let call_started = std::time::Instant::now();

    for attempt in 0..=MAX_EMPTY_CONTENT_RETRIES {
        let req_body = if attempt == 0 {
            base_req_body.clone()
        } else {
            let mut retry_body = base_req_body.clone();
            let input_budget = rc
                .policy
                .max_context_tokens
                .saturating_sub(rc.policy.max_output_tokens);
            if projected.estimated_input_tokens.saturating_add(48) <= input_budget {
                let nudge = if role == Role::Express {
                    "Previous response was empty/whitespace. Reply directly with concise plain natural chat text."
                } else {
                    "Previous response was empty/whitespace. Output ONLY one raw valid JSON object matching the role contract (no markdown fences, no prose, no direct chat reply)."
                };
                if rc.protocol == ChatWireProtocol::GeminiNative {
                    if let Some(contents) =
                        retry_body.get_mut("contents").and_then(Value::as_array_mut)
                    {
                        push_gemini_turn(contents, "user", nudge);
                    }
                } else if let Some(msgs) =
                    retry_body.get_mut("messages").and_then(Value::as_array_mut)
                {
                    msgs.push(json!({
                        "role": "user",
                        "content": nudge
                    }));
                }
            }
            retry_body
        };
        let mut req = rc.client.post(&rc.endpoint).json(&req_body);
        if !rc.api_key.is_empty() {
            req = if rc.protocol == ChatWireProtocol::GeminiNative {
                req.header("x-goog-api-key", &rc.api_key)
            } else {
                req.bearer_auth(&rc.api_key)
            };
        }
        if !rc.headers.is_empty() {
            req = req.headers(rc.headers.clone());
        }

        let response = match req.send() {
            Ok(r) => r,
            Err(err) => {
                let kind = if err.is_timeout() {
                    Error::Timeout
                } else {
                    Error::Unavailable
                };
                let (err_kind, detail) = summarize_reqwest_error(&err, &rc.api_key);
                tracing::warn!(
                    role = role.as_str(),
                    provider_id = %rc.policy.provider_id,
                    model = %rc.policy.model,
                    error_kind = err_kind,
                    outcome = kind.outcome_kind(),
                    detail = %detail,
                    "role HTTP transport request failed"
                );
                append_debug_wire_log(
                    role.as_str(),
                    &rc.policy.provider_id,
                    &rc.policy.model,
                    &req_body,
                    None,
                    None,
                    None,
                    kind.outcome_kind(),
                );
                return Err(kind);
            }
        };
        let status = response.status().as_u16();
        let header_req_id = response
            .headers()
            .get("x-request-id")
            .or_else(|| response.headers().get("request-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);

        let mut bytes = Vec::new();
        if let Err(err) = response
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
        {
            let detail = sanitize_transport_error_text(&err.to_string(), &rc.api_key, 200);
            tracing::warn!(
                role = role.as_str(),
                provider_id = %rc.policy.provider_id,
                model = %rc.policy.model,
                http_status = status,
                detail = %detail,
                "role HTTP response body read failed"
            );
            append_debug_wire_log(
                role.as_str(),
                &rc.policy.provider_id,
                &rc.policy.model,
                &req_body,
                Some(status),
                header_req_id.as_deref(),
                None,
                "read_error",
            );
            return Err(Error::Unavailable);
        }
        if bytes.len() > MAX_RESPONSE_BYTES {
            append_debug_wire_log(
                role.as_str(),
                &rc.policy.provider_id,
                &rc.policy.model,
                &req_body,
                Some(status),
                header_req_id.as_deref(),
                None,
                "response_too_large",
            );
            return Err(Error::InvalidOutput);
        }
        let raw_resp_val: Option<Value> = serde_json::from_slice(&bytes).ok();
        let raw_resp_text = if raw_resp_val.is_none() {
            Some(String::from_utf8_lossy(&bytes).into_owned())
        } else {
            None
        };
        let debug_resp = raw_resp_val
            .clone()
            .or_else(|| raw_resp_text.map(Value::String));

        if !(200..300).contains(&status) {
            let err = if let Some(reason) = detect_content_filter_http_error(status, &bytes) {
                Error::ContentFiltered {
                    status: Some(status),
                    reason: Some(reason),
                }
            } else if status == 401 || status == 403 {
                Error::Unauthorized
            } else if status == 408 {
                Error::Timeout
            } else if (400..500).contains(&status) {
                let field = extract_rejected_field(&bytes);
                Error::EndpointRejected { status, field }
            } else {
                Error::Unavailable
            };
            append_debug_wire_log(
                role.as_str(),
                &rc.policy.provider_id,
                &rc.policy.model,
                &req_body,
                Some(status),
                header_req_id.as_deref(),
                debug_resp.as_ref(),
                err.outcome_kind(),
            );
            return Err(err);
        }

        let Some(parsed) = raw_resp_val else {
            append_debug_wire_log(
                role.as_str(),
                &rc.policy.provider_id,
                &rc.policy.model,
                &req_body,
                Some(status),
                header_req_id.as_deref(),
                debug_resp.as_ref(),
                "invalid_json_envelope",
            );
            return Err(Error::InvalidOutput);
        };
        let request_id = header_req_id.or_else(|| {
            parsed
                .get("id")
                .or_else(|| parsed.get("responseId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let logged_parsed = if rc.protocol == ChatWireProtocol::GeminiNative {
            strip_gemini_signatures_for_log(&parsed)
        } else {
            parsed.clone()
        };
        let (raw_content_opt, usage) = if rc.protocol == ChatWireProtocol::GeminiNative {
            parse_gemini_generate_response(&parsed)
        } else {
            let usage = CallUsage {
                prompt_tokens: parsed
                    .pointer("/usage/prompt_tokens")
                    .and_then(Value::as_u64),
                completion_tokens: parsed
                    .pointer("/usage/completion_tokens")
                    .and_then(Value::as_u64),
                total_tokens: parsed
                    .pointer("/usage/total_tokens")
                    .and_then(Value::as_u64),
            };
            let message_val = parsed.pointer("/choices/0/message");
            if native_tools.is_some_and(|s| !s.is_empty())
                && let Some(msg) = message_val
                && let Some(calls) = parse_openai_tool_calls(msg)?
            {
                append_debug_wire_log(
                    role.as_str(),
                    &rc.policy.provider_id,
                    &rc.policy.model,
                    &req_body,
                    Some(status),
                    request_id.as_deref(),
                    Some(&logged_parsed),
                    "ok_native_tool_calls",
                );
                return Ok(WireRoleOutcome {
                    content: None,
                    tool_calls: Some(calls),
                    meta: CallMeta {
                        request_id,
                        usage,
                        http_status: Some(status),
                        dropped_rounds: projected.dropped_rounds,
                        summarized_rounds: projected.summarized_rounds,
                        estimated_input_tokens: projected.estimated_input_tokens,
                    },
                });
            }
            let raw_c = message_val
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            (raw_c, usage)
        };
        let Some(raw_content) = raw_content_opt else {
            if let Some(reason) = detect_content_filter_ok_response(rc.protocol, &parsed) {
                append_debug_wire_log(
                    role.as_str(),
                    &rc.policy.provider_id,
                    &rc.policy.model,
                    &req_body,
                    Some(status),
                    request_id.as_deref(),
                    Some(&logged_parsed),
                    "content_filtered",
                );
                return Err(Error::ContentFiltered {
                    status: Some(status),
                    reason: Some(reason),
                });
            }
            append_debug_wire_log(
                role.as_str(),
                &rc.policy.provider_id,
                &rc.policy.model,
                &req_body,
                Some(status),
                request_id.as_deref(),
                Some(&logged_parsed),
                "missing_message_content",
            );
            return Err(Error::InvalidOutput);
        };
        let cleaned_content = strip_think_blocks(&raw_content);
        if cleaned_content.is_empty()
            && let Some(reason) = detect_content_filter_ok_response(rc.protocol, &parsed)
        {
            append_debug_wire_log(
                role.as_str(),
                &rc.policy.provider_id,
                &rc.policy.model,
                &req_body,
                Some(status),
                request_id.as_deref(),
                Some(&logged_parsed),
                "content_filtered",
            );
            return Err(Error::ContentFiltered {
                status: Some(status),
                reason: Some(reason),
            });
        }
        if cleaned_content.is_empty()
            && attempt < MAX_EMPTY_CONTENT_RETRIES
            && call_started.elapsed() < Duration::from_millis(rc.policy.timeout_ms)
            && reserve_budget_counter(run_calls, max_calls_per_run).is_ok()
        {
            tracing::warn!(
                role = role.as_str(),
                model = %rc.policy.model,
                http_status = status,
                request_id = ?request_id,
                content_chars = raw_content.chars().count(),
                attempt = attempt + 1,
                "role returned empty/whitespace content; retrying once with identical parameters"
            );
            append_debug_wire_log(
                role.as_str(),
                &rc.policy.provider_id,
                &rc.policy.model,
                &req_body,
                Some(status),
                request_id.as_deref(),
                Some(&logged_parsed),
                "empty_message_content_retry",
            );
            continue;
        }
        append_debug_wire_log(
            role.as_str(),
            &rc.policy.provider_id,
            &rc.policy.model,
            &req_body,
            Some(status),
            request_id.as_deref(),
            Some(&logged_parsed),
            "ok",
        );

        return Ok(WireRoleOutcome {
            content: Some(cleaned_content),
            tool_calls: None,
            meta: CallMeta {
                request_id,
                usage,
                http_status: Some(status),
                dropped_rounds: projected.dropped_rounds,
                summarized_rounds: projected.summarized_rounds,
                estimated_input_tokens: projected.estimated_input_tokens,
            },
        });
    }

    Err(Error::InvalidOutput)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_role_on_client<T: DeserializeOwned>(
    rc: &RoleClient,
    summarize_rc: Option<&RoleClient>,
    max_calls_per_run: u32,
    run_calls: &AtomicU32,
    role: Role,
    system_prompt: String,
    history: &[HistoryRound],
    mandatory_tail: Vec<WireMessage>,
    schema_overhead: u32,
    audience_kind: &str,
    room: &str,
) -> Result<RoleResult<T>, Error> {
    let out = execute_wire_on_client(
        rc,
        summarize_rc,
        max_calls_per_run,
        run_calls,
        role,
        system_prompt,
        history,
        mandatory_tail,
        schema_overhead,
        audience_kind,
        room,
        None,
    )?;
    let Some(raw) = out.content else {
        return Err(Error::InvalidOutput);
    };
    let value: T = decode_role_json(&raw).map_err(|_| Error::InvalidOutput)?;
    Ok(RoleResult {
        value,
        meta: out.meta,
    })
}

pub(crate) struct WireRoleOutcome {
    pub(crate) content: Option<String>,
    pub(crate) tool_calls: Option<Vec<ToolCallProposal>>,
    pub(crate) meta: CallMeta,
}

impl Gateway {
    /// Load and strictly validate a `format = 2` `providers.toml` file
    /// (5 orthogonal roles required, zero silent fallback).
    pub fn open_file(path: &Path) -> Result<Self, ConfigError> {
        let raw_text = std::fs::read_to_string(path).map_err(|_| {
            ConfigError(format!(
                "failed to read provider config '{}': configure five orthogonal role providers (deliberate, express, review, reflect, summarize) via Admin WebUI or pass --providers <path>",
                path.display()
            ))
        })?;
        Self::parse_toml(&raw_text)
    }

    pub fn parse_toml(raw_text: &str) -> Result<Self, ConfigError> {
        // Detect legacy providers.toml format first to give an actionable migration hint.
        if let Ok(doc) = raw_text.parse::<toml::Table>()
            && !doc.contains_key("format")
            && let Some(toml::Value::Table(provs)) = doc.get("providers")
            && provs.values().any(|v| {
                v.as_table().is_some_and(|t| {
                    t.contains_key("deliberation_model")
                        || t.contains_key("expression_model")
                        || t.contains_key("review_model")
                })
            })
        {
            return Err(ConfigError(
                "legacy providers.toml detected (shared credentials across roles); migrate to format = 2 with five orthogonal [providers.<role>] sections (deliberate, express, review, reflect, summarize)".into(),
            ));
        }

        let parsed: RawProvidersFile = toml::from_str(raw_text).map_err(|e| {
            ConfigError(format!(
                "invalid provider config syntax/fields: {}",
                sanitize_toml_err(&e)
            ))
        })?;

        if parsed.format == Some(1) {
            return Err(ConfigError(
                "providers config format = 1 is deprecated; migrate to format = 2 with 5 orthogonal roles (deliberate, express, review, reflect, summarize): remove [providers.recall] and [providers.relation], add [providers.reflect] with api_key_env = \"REFLECT_API_KEY\"".into(),
            ));
        }
        if parsed.format != Some(2) {
            return Err(ConfigError(
                "field 'format' must be 2 (5 orthogonal roles: deliberate, express, review, reflect, summarize)".into(),
            ));
        }
        let limits_raw = parsed
            .limits
            .ok_or_else(|| ConfigError("missing required [limits] section".into()))?;
        if limits_raw.turn_timeout_ms == 0 || limits_raw.max_calls_per_turn == 0 {
            return Err(ConfigError(
                "[limits] turn_timeout_ms and max_calls_per_turn must be > 0 (max_calls_per_run = 0 means unlimited)"
                    .into(),
            ));
        }
        let limits = LimitsPolicy {
            turn_timeout_ms: limits_raw.turn_timeout_ms,
            max_calls_per_turn: limits_raw.max_calls_per_turn,
            max_calls_per_run: limits_raw.max_calls_per_run,
        };

        // Validate embedding and optional rerank sections if present.
        if let Some(emb) = &parsed.embedding {
            validate_optional_embedding(emb)?;
        }
        if let Some(rr) = &parsed.rerank {
            validate_optional_rerank(rr)?;
        }

        // Reject legacy recall/relation or unknown role names (allow 5 required roles plus optional vision & search).
        for key in parsed.providers.keys() {
            if key == "recall" || key == "relation" {
                return Err(ConfigError(format!(
                    "deprecated provider role '[providers.{key}]' is removed in format = 2; remove [providers.recall] and [providers.relation] and configure [providers.reflect] (api_key_env = \"REFLECT_API_KEY\")"
                )));
            }
            if Role::parse(key).is_none() && key != "vision" && key != "search" {
                return Err(ConfigError(format!(
                    "unknown provider role '[providers.{key}]'; expected deliberate, express, review, reflect, summarize (or optional vision, search)"
                )));
            }
        }
        let mut roles = BTreeMap::new();
        for role in Role::ALL {
            let key = role.as_str();
            let val = parsed.providers.get(key).ok_or_else(|| {
                ConfigError(format!("missing required role section '[providers.{key}]'"))
            })?;
            let raw_role: RawRoleProvider =
                val.clone().try_into().map_err(|e: toml::de::Error| {
                    ConfigError(format!(
                        "role {key}: invalid configuration fields: {}",
                        sanitize_toml_err(&e)
                    ))
                })?;
            roles.insert(role, RoleClient::build(role, raw_role)?);
        }

        let vision = if let Some(val) = parsed.providers.get("vision") {
            let raw_vis: vision::RawVisionProvider =
                val.clone().try_into().map_err(|e: toml::de::Error| {
                    ConfigError(format!(
                        "role vision: invalid configuration fields: {}",
                        sanitize_toml_err(&e)
                    ))
                })?;
            VisionClient::build_optional(raw_vis)?.map(std::sync::Arc::new)
        } else {
            None
        };

        let search = if let Some(val) = parsed.providers.get("search") {
            let raw_search: search::RawSearchProvider =
                val.clone().try_into().map_err(|e: toml::de::Error| {
                    ConfigError(format!(
                        "role search: invalid configuration fields: {}",
                        sanitize_toml_err(&e)
                    ))
                })?;
            SearchProviderConfig::build_optional(raw_search)?
        } else {
            None
        };

        Ok(Self {
            limits,
            roles,
            vision,
            search,
            run_calls: AtomicU32::new(0),
        })
    }

    pub fn vision_client(&self) -> Option<std::sync::Arc<VisionClient>> {
        self.vision.clone()
    }

    pub fn search_provider(&self) -> Option<&SearchProviderConfig> {
        self.search.as_ref()
    }

    /// Return non-secret startup summary for all 6 roles plus optional vision and search providers.
    pub fn startup_summary(&self) -> Value {
        let mut map = Map::new();
        for role in Role::ALL {
            if let Some(rc) = self.roles.get(&role) {
                map.insert(role.as_str().into(), rc.policy.effective_config_summary());
            }
        }
        let vision_summary = match &self.vision {
            Some(v) => v.runtime_summary(),
            None => json!({ "provider_configured": false }),
        };
        let search_summary = match &self.search {
            Some(s) => s.runtime_summary(),
            None => json!({ "provider_configured": false }),
        };
        json!({
            "adapter_version": ADAPTER_VERSION,
            "template_version": TEMPLATE_VERSION,
            "model_table_version": MODEL_TABLE_VERSION,
            "limits": self.limits,
            "roles": map,
            "vision": vision_summary,
            "search": search_summary,
        })
    }

    pub fn calls_used(&self) -> u32 {
        self.run_calls.load(Ordering::SeqCst)
    }

    /// Neutral, persona-free text completion exposed to authorized plugins via `host/llm/complete`.
    /// Uses the `Role::Summarize` endpoint so conversation roles and API keys never leave the host.
    /// Enforces `allow_private` when `contains_private_data == true` and respects `run_calls` budget.
    pub fn complete_neutral(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        contains_private_data: bool,
        max_tokens: Option<u32>,
    ) -> Result<(String, String, CallMeta), Error> {
        let rc = self.roles.get(&Role::Summarize).ok_or(Error::Unavailable)?;
        complete_neutral_on_client(
            rc,
            &self.run_calls,
            self.limits.max_calls_per_run,
            system_prompt,
            user_prompt,
            contains_private_data,
            max_tokens,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_role<T: DeserializeOwned>(
        &self,
        role: Role,
        system_prompt: String,
        history: &[HistoryRound],
        mandatory_tail: Vec<WireMessage>,
        schema_overhead: u32,
        audience_kind: &str,
        room: &str,
    ) -> Result<RoleResult<T>, Error> {
        let rc = self.roles.get(&role).ok_or(Error::Unavailable)?;
        execute_role_on_client(
            rc,
            self.roles.get(&Role::Summarize),
            self.limits.max_calls_per_run,
            &self.run_calls,
            role,
            system_prompt,
            history,
            mandatory_tail,
            schema_overhead,
            audience_kind,
            room,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_role_wire(
        &self,
        role: Role,
        system_prompt: String,
        history: &[HistoryRound],
        mandatory_tail: Vec<WireMessage>,
        schema_overhead: u32,
        audience_kind: &str,
        room: &str,
        native_tools: Option<&[ToolSpec]>,
    ) -> Result<WireRoleOutcome, Error> {
        let rc = self.roles.get(&role).ok_or(Error::Unavailable)?;
        execute_wire_on_client(
            rc,
            self.roles.get(&Role::Summarize),
            self.limits.max_calls_per_run,
            &self.run_calls,
            role,
            system_prompt,
            history,
            mandatory_tail,
            schema_overhead,
            audience_kind,
            room,
            native_tools,
        )
    }
}

#[derive(Clone, Debug)]
struct WireDebugConfig {
    path: PathBuf,
    max_file_bytes: u64,
    max_files: usize,
}

static WIRE_DEBUG_CFG: OnceLock<Mutex<Option<WireDebugConfig>>> = OnceLock::new();
static WIRE_DEBUG_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Configure optional rotating `model-wire.jsonl` debug logging (`0600` permissions).
pub fn configure_wire_debug(path: Option<PathBuf>, max_file_bytes: u64, max_files: usize) {
    let lock = WIRE_DEBUG_CFG.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = path.map(|p| WireDebugConfig {
            path: p,
            max_file_bytes: max_file_bytes.max(4096),
            max_files: max_files.clamp(1, 30),
        });
    }
}

fn rotate_file_if_needed(path: &Path, max_file_bytes: u64, max_files: usize) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() < max_file_bytes {
        return;
    }
    let oldest = PathBuf::from(format!("{}.{}", path.display(), max_files));
    let _ = std::fs::remove_file(&oldest);
    for idx in (1..max_files).rev() {
        let src = PathBuf::from(format!("{}.{}", path.display(), idx));
        let dst = PathBuf::from(format!("{}.{}", path.display(), idx + 1));
        if src.exists() {
            let _ = std::fs::rename(&src, &dst);
        }
    }
    let first = PathBuf::from(format!("{}.1", path.display()));
    let _ = std::fs::rename(path, &first);
}

/// Opt-in local debug wire logger (`[logging].wire_debug` or `SILIAN_MODEL_DEBUG_LOG=<path>`).
/// Disabled unless explicitly enabled; NEVER logs Authorization headers, API keys, or custom header values.
#[allow(clippy::too_many_arguments)]
fn append_debug_wire_log(
    role: &str,
    provider_id: &str,
    model: &str,
    request_body: &Value,
    http_status: Option<u16>,
    request_id: Option<&str>,
    response_body: Option<&Value>,
    decode_result: &str,
) {
    let cfg = WIRE_DEBUG_CFG
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .or_else(|| {
            let path_str = std::env::var("SILIAN_MODEL_DEBUG_LOG").ok()?;
            let trimmed = path_str.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(WireDebugConfig {
                    path: PathBuf::from(trimmed),
                    max_file_bytes: 20 * 1024 * 1024,
                    max_files: 7,
                })
            }
        });
    let Some(cfg) = cfg else {
        return;
    };
    let path = cfg.path.as_path();
    let _write_guard = WIRE_DEBUG_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    rotate_file_if_needed(path, cfg.max_file_bytes, cfg.max_files);
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let record = json!({
        "ts_ms": ts_ms,
        "role": role,
        "provider_id": provider_id,
        "model": model,
        "http_status": http_status,
        "request_id": request_id,
        "decode_result": decode_result,
        "request_body": request_body,
        "response_body": response_body,
    });
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(path) {
        use std::io::Write;
        let _ = writeln!(file, "{record}");
    }
}

fn sanitize_toml_err(err: &toml::de::Error) -> String {
    // Strip any potential secret line snippets from TOML errors, keeping only the reason message.
    err.message().to_owned()
}

fn extract_rejected_field(bytes: &[u8]) -> Option<String> {
    let val: Value = serde_json::from_slice(bytes).ok()?;
    let param = val
        .pointer("/error/param")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if param.is_some() {
        return param;
    }
    let msg = val.pointer("/error/message").and_then(Value::as_str)?;
    for field in [
        "reasoning_effort",
        "response_format",
        "temperature",
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "max_tokens",
    ] {
        if msg.contains(field) {
            return Some(field.into());
        }
    }
    None
}

fn sanitize_filter_reason(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(96));
    let mut prev_space = true;
    for ch in raw.chars() {
        if out.chars().count() >= 96 {
            break;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

fn json_code_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn classify_content_filter_json_error(val: &Value) -> Option<String> {
    let code = val
        .pointer("/error/code")
        .or_else(|| val.get("code"))
        .and_then(json_code_to_string);
    let err_type = val
        .pointer("/error/type")
        .or_else(|| val.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let err_status = val
        .pointer("/error/status")
        .or_else(|| val.get("status"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let message = val
        .pointer("/error/message")
        .or_else(|| val.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(c) = code.as_deref() {
        let cl = c.to_ascii_lowercase();
        if matches!(
            cl.as_str(),
            "1301"
                | "content_filter"
                | "content_policy_violation"
                | "responsible_ai_policy_violation"
                | "content_exists_risk"
                | "datainspectionfailed"
                | "data_inspection_failed"
                | "moderation_blocked"
                | "content_moderation"
                | "unsafe_content"
                | "prohibited_content"
                | "sensitive_words"
                | "sensitive_word"
                | "input_moderation"
                | "output_moderation"
        ) {
            let summary = message.unwrap_or(c);
            return Some(sanitize_filter_reason(summary));
        }
    }

    let mut combined = String::new();
    for part in [code.as_deref(), err_type, err_status, message]
        .into_iter()
        .flatten()
    {
        if !combined.is_empty() {
            combined.push(' ');
        }
        combined.push_str(part);
    }
    if combined.is_empty() {
        return None;
    }
    if matches_content_filter_text(&combined) {
        let primary = message.or(code.as_deref()).unwrap_or(&combined);
        return Some(sanitize_filter_reason(primary));
    }
    None
}

fn matches_content_filter_text(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "content exists risk",
        "content_exists_risk",
        "content_filter",
        "content filter",
        "content_policy_violation",
        "content policy violation",
        "content management policy",
        "responsible_ai_policy_violation",
        "responsible ai policy",
        "datainspectionfailed",
        "data_inspection_failed",
        "inappropriate content",
        "prohibited_content",
        "prohibited content",
        "moderation_blocked",
        "content_moderation",
        "safety_policy",
        "safety filter",
        "safety_filter",
        "unsafe_content",
        "unsafe content",
        "harmful content",
        "sensitive_words",
        "sensitive_word",
        "contains sensitive",
        "不安全或敏感内容",
        "敏感内容",
        "触发敏感词",
        "包含敏感词",
        "内容安全",
        "违规内容",
        "高风险内容",
        "内容存在风险",
        "输出内容不合规",
        "输入内容不合规",
        "内容审核未通过",
        "存在风险内容",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Detect provider-side safety/moderation/content-risk rejections from non-2xx HTTP responses
/// across OpenAI-compatible, DeepSeek, DashScope/Qwen, Zhipu, Moonshot, Azure, and Gemini APIs.
pub(crate) fn detect_content_filter_http_error(status: u16, bytes: &[u8]) -> Option<String> {
    if status == 451 {
        return Some("http_451_legal_filter".into());
    }
    if !matches!(status, 400 | 403 | 422) {
        return None;
    }
    if let Ok(val) = serde_json::from_slice::<Value>(bytes) {
        if let Some(reason) = classify_content_filter_json_error(&val) {
            return Some(reason);
        }
        return None;
    }
    let raw = String::from_utf8_lossy(bytes);
    let snippet: String = raw.chars().take(512).collect();
    if matches_content_filter_text(&snippet) {
        return Some(sanitize_filter_reason(&snippet));
    }
    None
}

fn any_filter_flag_true(val: &Value) -> bool {
    match val {
        Value::Object(map) => {
            if map.get("filtered").and_then(Value::as_bool) == Some(true) {
                return true;
            }
            map.values().any(any_filter_flag_true)
        }
        Value::Array(arr) => arr.iter().any(any_filter_flag_true),
        _ => false,
    }
}

/// Detect provider-side safety/content-filter blocks embedded inside HTTP 200 responses
/// when the model produced no usable content (OpenAI `finish_reason: "content_filter"`,
/// Azure `prompt_filter_results`, Gemini `promptFeedback.blockReason` / `finishReason`, or
/// proxy-wrapped HTTP 200 error envelopes).
pub(crate) fn detect_content_filter_ok_response(
    protocol: ChatWireProtocol,
    parsed: &Value,
) -> Option<String> {
    match protocol {
        ChatWireProtocol::GeminiNative => {
            if let Some(block) = parsed
                .pointer("/promptFeedback/blockReason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("BLOCK_REASON_UNSPECIFIED"))
            {
                return Some(format!(
                    "gemini_prompt_blocked:{}",
                    sanitize_filter_reason(block)
                ));
            }
            if let Some(fr) = parsed
                .pointer("/candidates/0/finishReason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let upper = fr.to_ascii_uppercase();
                if matches!(
                    upper.as_str(),
                    "SAFETY"
                        | "PROHIBITED_CONTENT"
                        | "BLOCKLIST"
                        | "SPII"
                        | "IMAGE_SAFETY"
                        | "RECITATION"
                ) {
                    return Some(format!("gemini_finish:{}", sanitize_filter_reason(fr)));
                }
            }
            if parsed.get("candidates").is_none() && parsed.get("error").is_some() {
                return classify_content_filter_json_error(parsed);
            }
            None
        }
        ChatWireProtocol::OpenaiCompatible => {
            if let Some(fr) = parsed
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let lower = fr.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "content_filter" | "sensitive" | "safety" | "prohibited_content"
                ) {
                    return Some(format!("finish_reason:{}", sanitize_filter_reason(fr)));
                }
            }
            if parsed
                .get("prompt_filter_results")
                .is_some_and(any_filter_flag_true)
                || parsed
                    .pointer("/choices/0/content_filter_results")
                    .is_some_and(any_filter_flag_true)
            {
                return Some("content_filter_results".into());
            }
            if parsed.get("choices").is_none() && parsed.get("error").is_some() {
                return classify_content_filter_json_error(parsed);
            }
            None
        }
    }
}

fn strip_json_fence(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("```json")
        && let Some(inner) = rest.strip_suffix("```")
    {
        return inner.trim();
    }
    if let Some(rest) = t.strip_prefix("```")
        && let Some(inner) = rest.strip_suffix("```")
    {
        return inner.trim();
    }
    t
}

fn extract_embedded_fence(raw: &str) -> Option<&str> {
    let start = raw.find("```")?;
    let after_open = raw.get(start + 3..)?;
    let body_start = after_open.find('\n')? + 1;
    let body = after_open.get(body_start..)?;
    let end = body.find("```")?;
    Some(body.get(..end)?.trim())
}

fn extract_first_balanced_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (rel_idx, ch) in raw.get(start..)?.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = start + rel_idx + ch.len_utf8();
                    return raw.get(start..end);
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn decode_role_json<T: DeserializeOwned>(raw: &str) -> Result<T, serde_json::Error> {
    let cleaned = strip_think_blocks(raw);
    let primary = strip_json_fence(&cleaned);
    let primary_err = match serde_json::from_str::<T>(primary) {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    if let Some(fenced) = extract_embedded_fence(&cleaned)
        && fenced != primary
        && let Ok(v) = serde_json::from_str::<T>(fenced)
    {
        return Ok(v);
    }
    if let Some(obj) = extract_first_balanced_json_object(&cleaned)
        && obj != primary
        && let Ok(v) = serde_json::from_str::<T>(obj)
    {
        return Ok(v);
    }
    Err(primary_err)
}

/// Decode `Role::Express` output: strip CoT blocks first, smoothly unwrap legacy `{"text":"..."}`
/// JSON when returned, or accept clean plain text directly as `ExpressDraft { text }`, then validate.
pub fn decode_express_output(raw: &str) -> Result<ExpressDraft, Error> {
    let cleaned = strip_think_blocks(raw);
    if cleaned.is_empty() {
        return Err(Error::InvalidOutput);
    }
    let candidate = strip_json_fence(&cleaned);
    let draft = if candidate.starts_with('{') && candidate.ends_with('}') {
        if let Ok(parsed) = serde_json::from_str::<ExpressDraft>(candidate) {
            ExpressDraft {
                text: strip_think_blocks(&parsed.text),
            }
        } else {
            ExpressDraft { text: cleaned }
        }
    } else {
        ExpressDraft { text: cleaned }
    };
    validate_express(&draft)?;
    Ok(draft)
}

fn resolve_express_target_label(input: &ExpressInput) -> Option<String> {
    let target_id = input
        .target_speaker_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if target_id == "group" {
        return Some("群里大家".to_owned());
    }
    if let Some(sp) = input.speakers.iter().find(|s| s.speaker_id == target_id) {
        for cand in [sp.display_name.as_deref(), sp.trusted_label.as_deref()] {
            if let Some(name) = cand.map(str::trim).filter(|s| !s.is_empty()) {
                return Some(name.to_owned());
            }
        }
    }
    if let Some(pm) = input
        .presented_messages
        .iter()
        .find(|m| m.speaker_id == target_id)
    {
        let lbl = pm.speaker_label.trim();
        if !lbl.is_empty() {
            let clean = lbl
                .rsplit_once("(u:")
                .or_else(|| lbl.rsplit_once("（u:"))
                .map(|(prefix, _)| prefix.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(lbl);
            return Some(clean.to_owned());
        }
    }
    None
}

/// Render the concise, natural Chinese user task prompt for `Role::Express` (replacing raw
/// `{"kind":"express_task","data":...}` JSON dumps). Persona prose stays exclusively in the
/// trusted system prompt.
pub(crate) fn render_express_user_prompt(input: &ExpressInput) -> String {
    let mut sections: Vec<String> = Vec::with_capacity(6);
    let audience_cn = if input.audience_kind == "group" {
        "群聊"
    } else {
        "私聊"
    };
    let tone = input.tone.trim();

    if input.act == "proactive_share" {
        let mut head = format!("【任务】主动私聊分享（{audience_cn}");
        if !tone.is_empty() {
            head.push_str(" · 语气：");
            head.push_str(tone);
        }
        head.push('）');
        sections.push(head);
    } else if input.act == "social_feed_post" {
        let mut head = String::from("【任务】写一条动态内容");
        if !tone.is_empty() {
            head.push_str("（语气：");
            head.push_str(tone);
            head.push('）');
        }
        sections.push(head);
    } else {
        let mut head = if input.audience_kind == "group"
            && let Some(gname) = input
                .current_group_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            format!("【回复对象】群聊（{gname}）")
        } else {
            format!("【回复对象】{audience_cn}")
        };
        if let Some(target_name) = resolve_express_target_label(input) {
            head.push_str(" · 回复 ");
            head.push_str(&target_name);
        } else if input.audience_kind == "private"
            && let Some(first_sp) = input.speakers.first()
            && let Some(name) = first_sp
                .display_name
                .as_deref()
                .or(first_sp.trusted_label.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            head.push_str(" · ");
            head.push_str(name);
        }
        if !tone.is_empty() {
            head.push_str("（语气：");
            head.push_str(tone);
            head.push('）');
        }
        sections.push(head);

        let intent_note = match input.act.as_str() {
            "volunteer_first" => Some("先主动说明自己可行的时间安排"),
            "ask_preferred_time" => Some("简短问对方哪个时间更方便"),
            "accept_slot" => Some("确认这个约定时间没问题"),
            "unavailable_slot" => Some("自然说明该时段不方便"),
            "clarify" => Some("简短确认没听清或含糊的地方"),
            _ => None,
        };
        if let Some(note) = intent_note {
            sections.push(format!("【本轮意图】{note}"));
        }
    }

    if !input.group_thread_context.is_empty() {
        let mut lines = String::from("【近期群聊线索】");
        for item in &input.group_thread_context {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                lines.push_str("\n- ");
                lines.push_str(trimmed);
            }
        }
        if lines.contains('\n') {
            sections.push(lines);
        }
    }

    if !input.working_memory.is_empty() {
        let mut lines = String::from("【近期背景记忆（同会话已确认的近况与日程，仅作背景参考）】");
        for wm in &input.working_memory {
            let trimmed = wm.trim();
            if !trimmed.is_empty() {
                lines.push_str("\n- ");
                lines.push_str(trimmed);
            }
        }
        if lines.contains('\n') {
            sections.push(lines);
        }
    }

    if !input.facts.is_empty() {
        let mut lines = String::from("【可引用事实】");
        for fact in &input.facts {
            let trimmed = fact.trim();
            if !trimmed.is_empty() {
                lines.push_str("\n- ");
                lines.push_str(trimmed);
            }
        }
        if lines.contains('\n') {
            sections.push(lines);
        }
    }

    if !input.cross_chat_context.is_empty() {
        let mut lines = String::from("【其他房间被动背景（仅对方明确提起时才接话，否则勿提）】");
        for cc in &input.cross_chat_context {
            let txt = cc.text.trim();
            if !txt.is_empty() {
                lines.push_str("\n- [");
                lines.push_str(cc.room_label.trim());
                lines.push_str("] ");
                lines.push_str(txt);
            }
        }
        if lines.contains('\n') {
            sections.push(lines);
        }
    }

    let msg_heading = if input.act == "proactive_share" {
        "【主题】"
    } else if input.act == "social_feed_post" {
        "【素材】"
    } else if input.audience_kind == "group" {
        "【本轮群消息】"
    } else {
        "【对方消息】"
    };
    if !input.presented_messages.is_empty() {
        let mut lines = String::from(msg_heading);
        for pm in &input.presented_messages {
            let txt = pm.text.trim();
            if txt.is_empty() {
                continue;
            }
            lines.push('\n');
            let lbl = pm.speaker_label.trim();
            if !lbl.is_empty() {
                lines.push_str(lbl);
            }
            if let Some(reply_sp) = pm
                .reply_to_speaker
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                lines.push_str("（回复 ");
                lines.push_str(reply_sp);
                if let Some(reply_txt) = pm
                    .reply_to_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    lines.push_str("：「");
                    for ch in reply_txt.chars().take(60) {
                        lines.push(ch);
                    }
                    lines.push('」');
                }
                lines.push('）');
            }
            if !pm.mentions.is_empty() {
                lines.push_str(" [@");
                lines.push_str(&pm.mentions.join(" @"));
                lines.push(']');
            }
            if !lbl.is_empty() {
                lines.push('：');
            }
            lines.push_str(txt);
        }
        if lines.contains('\n') {
            sections.push(lines);
        }
    } else if !input.presented.is_empty() {
        let mut lines = String::from(msg_heading);
        for item in &input.presented {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                lines.push('\n');
                lines.push_str(trimmed);
            }
        }
        if lines.contains('\n') {
            sections.push(lines);
        }
    }

    sections.join("\n")
}

pub(crate) fn execute_express_on_client(
    rc: &RoleClient,
    summarize_rc: Option<&RoleClient>,
    max_calls_per_run: u32,
    run_calls: &AtomicU32,
    input: &ExpressInput,
) -> Result<RoleResult<ExpressDraft>, Error> {
    let system_prompt = render_express_system_prompt(input);
    let task_msg = WireMessage::User {
        content: render_express_user_prompt(input),
    };
    let express_history = format_express_history(&input.history);
    let out = execute_wire_on_client(
        rc,
        summarize_rc,
        max_calls_per_run,
        run_calls,
        Role::Express,
        system_prompt,
        &express_history,
        vec![task_msg],
        48,
        &input.audience_kind,
        "",
        None,
    )?;
    let Some(raw) = out.content else {
        return Err(Error::InvalidOutput);
    };
    let value = decode_express_output(&raw)?;
    Ok(RoleResult {
        value,
        meta: out.meta,
    })
}

pub(crate) fn format_classifier_history(history: &[HistoryRound]) -> Vec<HistoryRound> {
    history
        .iter()
        .map(|round| {
            let all_plain_chat = !round.messages.is_empty()
                && round.messages.iter().all(|m| match m {
                    WireMessage::User { .. } => true,
                    WireMessage::Assistant {
                        content: Some(_),
                        tool_calls,
                    } => tool_calls.is_empty(),
                    _ => false,
                });
            if !all_plain_chat {
                return round.clone();
            }
            let items: Vec<Value> = round
                .messages
                .iter()
                .filter_map(|m| match m {
                    WireMessage::User { content } => Some(json!({
                        "role": "user",
                        "text": content,
                    })),
                    WireMessage::Assistant {
                        content: Some(text),
                        ..
                    } => Some(json!({
                        "role": "assistant",
                        "text": text,
                    })),
                    _ => None,
                })
                .collect();
            let mut payload = json!({
                "kind": "history_round",
                "messages": items,
            });
            if let Some(time_label) = round.time_label.as_deref().filter(|s| !s.trim().is_empty())
                && let Some(obj) = payload.as_object_mut()
            {
                obj.insert("time".into(), json!(time_label));
            }
            HistoryRound {
                seq_start: round.seq_start,
                seq_end: round.seq_end,
                messages: vec![WireMessage::User {
                    content: payload.to_string(),
                }],
                leaf_refs: round.leaf_refs.clone(),
                time_label: round.time_label.clone(),
            }
        })
        .collect()
}

pub(crate) fn format_express_history(history: &[HistoryRound]) -> Vec<HistoryRound> {
    history
        .iter()
        .map(|round| {
            let time_prefix = round
                .time_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut prefixed = false;
            let messages = round
                .messages
                .iter()
                .map(|m| match m {
                    WireMessage::User { content } => {
                        let out = if !prefixed && let Some(tp) = time_prefix {
                            prefixed = true;
                            format!("[{tp}] {content}")
                        } else {
                            content.clone()
                        };
                        WireMessage::User { content: out }
                    }
                    WireMessage::Assistant {
                        content: Some(text),
                        tool_calls,
                    } if tool_calls.is_empty() => {
                        let out = if !prefixed && let Some(tp) = time_prefix {
                            prefixed = true;
                            format!("[{tp}] {text}")
                        } else {
                            text.clone()
                        };
                        WireMessage::Assistant {
                            content: Some(out),
                            tool_calls: Vec::new(),
                        }
                    }
                    other => other.clone(),
                })
                .collect();
            HistoryRound {
                seq_start: round.seq_start,
                seq_end: round.seq_end,
                messages,
                leaf_refs: round.leaf_refs.clone(),
                time_label: round.time_label.clone(),
            }
        })
        .collect()
}

pub(crate) fn unconfigured_fallback_policy(role: Role) -> &'static EndpointPolicy {
    static FALLBACK_POLICIES: std::sync::OnceLock<[EndpointPolicy; 5]> = std::sync::OnceLock::new();
    let arr = FALLBACK_POLICIES.get_or_init(|| {
        Role::ALL.map(|r| EndpointPolicy {
            role: r,
            provider_id: "unconfigured".into(),
            model: String::new(),
            allow_private: false,
            timeout_ms: 30_000,
            max_output_tokens: 1024,
            max_context_tokens: 8192,
            context_window_source: "fallback".into(),
            reasoning_effort: None,
            temperature: None,
            top_p: None,
            context_overflow: OverflowPolicy::TruncateRounds,
            keep_recent_rounds: 6,
            adapter_version: ADAPTER_VERSION.into(),
            custom_header_names: Vec::new(),
            custom_extra_body_keys: Vec::new(),
            tool_mode: silian_kernel::ToolWireMode::default(),
        })
    });
    let [d, e, r, rf, s] = arr;
    match role {
        Role::Deliberate => d,
        Role::Express => e,
        Role::Review => r,
        Role::Reflect => rf,
        Role::Summarize => s,
    }
}

impl RoleGateway for Gateway {
    fn limits(&self) -> &LimitsPolicy {
        &self.limits
    }

    fn policy(&self, role: Role) -> &EndpointPolicy {
        self.roles
            .get(&role)
            .or_else(|| self.roles.values().next())
            .map(|r| &r.policy)
            .unwrap_or_else(|| unconfigured_fallback_policy(role))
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
    ) -> Result<RoleResult<Proposal>, Error> {
        let rc = self
            .roles
            .get(&Role::Deliberate)
            .ok_or(Error::Unavailable)?;
        let use_native_tools = !input.available_tools.is_empty()
            && match rc.policy.tool_mode {
                ToolWireMode::Native => true,
                ToolWireMode::Json => false,
                ToolWireMode::Auto => rc.response_format.is_none(),
            };
        let system_prompt = render_deliberate_system_prompt(input);
        // Persona context is already projected in the trusted system prompt; strip it from
        // `deliberate_task` so wire user payloads stay lean and never leak raw persona fields.
        let mut task_input = input.clone();
        task_input.persona = None;
        let mut tail = Vec::with_capacity(1 + input.active_tool_exchange.len());
        if use_native_tools {
            // Native OpenAI Tools mode: tools are declared in request `tools` and results travel
            // in `active_tool_exchange` as standard assistant(tool_calls) + tool messages.
            task_input.available_tools.clear();
            task_input.tool_results.clear();
            tail.push(WireMessage::User {
                content: json!({
                    "kind": "deliberate_task",
                    "data": task_input,
                })
                .to_string(),
            });
            tail.extend(input.active_tool_exchange.iter().cloned());
        } else {
            // Structured JSON mode: no `tools` / `tool_choice` and no bare `role: "tool"` wire
            // messages; available_tools & tool_results stay inside deliberate_task JSON payload.
            tail.push(WireMessage::User {
                content: json!({
                    "kind": "deliberate_task",
                    "data": task_input,
                })
                .to_string(),
            });
        }
        let deliberate_history = format_classifier_history(&input.history);
        let native_specs = use_native_tools.then_some(input.available_tools.as_slice());
        let schema_overhead = if use_native_tools {
            96u32.saturating_add((input.available_tools.len() as u32).saturating_mul(64))
        } else {
            96
        };
        let out = self.execute_role_wire(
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
            return Err(Error::InvalidOutput);
        };
        let value: Proposal = decode_role_json(&raw).map_err(|_| Error::InvalidOutput)?;
        Ok(RoleResult {
            value,
            meta: out.meta,
        })
    }

    fn express(
        &self,
        _ctx: &CallContext,
        input: &ExpressInput,
    ) -> Result<RoleResult<ExpressDraft>, Error> {
        let rc = self.roles.get(&Role::Express).ok_or(Error::Unavailable)?;
        execute_express_on_client(
            rc,
            self.roles.get(&Role::Summarize),
            self.limits.max_calls_per_run,
            &self.run_calls,
            input,
        )
    }

    fn review(
        &self,
        _ctx: &CallContext,
        input: &ReviewInput,
    ) -> Result<RoleResult<ReviewDecision>, Error> {
        let task_msg = WireMessage::User {
            content: json!({
                "kind": "review_task",
                "data": input,
            })
            .to_string(),
        };
        let system_prompt = render_review_system_prompt(input);
        let res: RoleResult<ReviewDecision> = self.execute_role(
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

    fn reflect(
        &self,
        _ctx: &CallContext,
        input: &ReflectInput,
    ) -> Result<RoleResult<ReflectOutput>, Error> {
        let task_msg = WireMessage::User {
            content: json!({
                "kind": "reflect_task",
                "data": input,
            })
            .to_string(),
        };
        let system_prompt = render_reflect_system_prompt(input);
        let res: RoleResult<ReflectOutput> = self.execute_role(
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
    ) -> Result<RoleResult<SummarizeOutput>, Error> {
        let task_msg = WireMessage::User {
            content: json!({
                "kind": "summarize_task",
                "data": input,
            })
            .to_string(),
        };
        let res: RoleResult<SummarizeOutput> = self.execute_role(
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
    ) -> Result<String, Error> {
        Gateway::complete_neutral(
            self,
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
    ) -> Result<bool, Error> {
        let rc = self.roles.get(&role).ok_or(Error::Unavailable)?;
        probe_content_filter_on_client(
            rc,
            &self.run_calls,
            self.limits.max_calls_per_run,
            text,
            contains_private_data,
        )
    }
}

fn validate_optional_embedding(emb: &RawEmbedding) -> Result<bool, ConfigError> {
    let lit_key = emb
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let env_key = emb
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if lit_key.is_some() && env_key.is_some() {
        return Err(ConfigError(
            "embedding: specify either 'api_key_env' or 'api_key', not both".into(),
        ));
    }
    if let Some(var_name) = env_key
        && !is_valid_env_name(var_name)
    {
        return Err(ConfigError(format!(
            "embedding: invalid api_key_env '{var_name}'"
        )));
    }
    let all_empty = emb.endpoint.trim().is_empty()
        && emb.model.trim().is_empty()
        && lit_key.is_none()
        && emb.dimension == 0;
    if all_empty {
        return Ok(false);
    }
    validate_endpoint("embedding", &emb.endpoint)?;
    if emb.model.trim().is_empty() {
        return Err(ConfigError("embedding: field 'model' is empty".into()));
    }
    if lit_key.is_none() && env_key.is_none() {
        return Err(ConfigError(
            "embedding: field 'api_key' is empty (set 'api_key_env' or non-empty 'api_key')".into(),
        ));
    }
    if emb.dimension == 0 || emb.dimension > 8192 {
        return Err(ConfigError(
            "embedding: field 'dimension' must be in 1..=8192".into(),
        ));
    }
    Ok(true)
}

fn validate_optional_rerank(rr: &RawRerank) -> Result<bool, ConfigError> {
    let lit_key = rr
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let env_key = rr
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if lit_key.is_some() && env_key.is_some() {
        return Err(ConfigError(
            "rerank: specify either 'api_key_env' or 'api_key', not both".into(),
        ));
    }
    if let Some(var_name) = env_key
        && !is_valid_env_name(var_name)
    {
        return Err(ConfigError(format!(
            "rerank: invalid api_key_env '{var_name}'"
        )));
    }
    let all_empty =
        rr.endpoint.trim().is_empty() && rr.model.trim().is_empty() && lit_key.is_none();
    if all_empty {
        return Ok(false);
    }
    validate_endpoint("rerank", &rr.endpoint)?;
    if rr.model.trim().is_empty() {
        return Err(ConfigError("rerank: field 'model' is empty".into()));
    }
    if lit_key.is_none() && env_key.is_none() {
        return Err(ConfigError(
            "rerank: field 'api_key' is empty (set 'api_key_env' or non-empty 'api_key')".into(),
        ));
    }
    if !(500..=30_000).contains(&rr.timeout_ms) {
        return Err(ConfigError(
            "rerank: field 'timeout_ms' must be in 500..=30000".into(),
        ));
    }
    if !(4..=64).contains(&rr.top_n) {
        return Err(ConfigError(
            "rerank: field 'top_n' must be in 4..=64".into(),
        ));
    }
    Ok(true)
}

#[derive(Deserialize)]
struct RerankResponse {
    results: Vec<RerankResultItem>,
}

#[derive(Deserialize)]
struct RerankResultItem {
    index: usize,
    relevance_score: f32,
}

/// Optional HTTP reranker client compatible with OpenAI/SiliconFlow `/v1/rerank`.
pub struct RerankClient {
    endpoint: String,
    model: String,
    api_key: String,
    top_n: usize,
    allow_private: bool,
    client: Client,
}

impl RerankClient {
    pub fn open_with_providers(
        providers_path: Option<&Path>,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Some(p_path) = providers_path else {
            return Ok(None);
        };
        let raw_text = std::fs::read_to_string(p_path)?;
        let parsed: RawProvidersFile = toml::from_str(&raw_text)?;
        let Some(rr) = parsed.rerank else {
            return Ok(None);
        };
        if !validate_optional_rerank(&rr)? {
            return Ok(None);
        }
        let api_key =
            resolve_required_api_key("rerank", rr.api_key.as_deref(), rr.api_key_env.as_deref())?;
        let client = http_client::build_blocking_client(&http_client::HttpClientSpec::direct(
            Duration::from_millis(rr.timeout_ms),
        ))?;
        Ok(Some(Self {
            endpoint: rr.endpoint,
            model: rr.model,
            api_key,
            top_n: rr.top_n,
            allow_private: rr.allow_private,
            client,
        }))
    }

    pub(crate) fn from_hub_parts(
        endpoint: String,
        model: String,
        api_key: String,
        timeout_ms: u64,
        top_n: usize,
        allow_private: bool,
        proxy: http_client::EffectiveProxy,
    ) -> Result<Self, ConfigError> {
        let client = http_client::build_blocking_client(&http_client::HttpClientSpec::with_proxy(
            Duration::from_millis(timeout_ms.clamp(500, 120_000)),
            proxy,
        ))?;
        Ok(Self {
            endpoint,
            model,
            api_key,
            top_n: top_n.clamp(4, 64),
            allow_private,
            client,
        })
    }

    pub fn top_n(&self) -> usize {
        self.top_n
    }
}

impl Reranker for RerankClient {
    fn model(&self) -> &str {
        &self.model
    }
    fn route(&self) -> &str {
        &self.endpoint
    }
    fn allows_private(&self) -> bool {
        self.allow_private
    }
    fn rerank(
        &self,
        query: &str,
        documents: &[&str],
        top_n: usize,
    ) -> Result<Vec<(usize, f32)>, RerankError> {
        if documents.is_empty() || top_n == 0 {
            return Ok(Vec::new());
        }
        let eff_top_n = top_n.min(self.top_n).min(documents.len());
        let req_body = json!({
            "model": self.model,
            "query": query,
            "documents": documents,
            "top_n": eff_top_n,
        });
        let response = match self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&req_body)
            .send()
        {
            Ok(r) => r,
            Err(err) => {
                let kind = if err.is_timeout() {
                    RerankError::Timeout
                } else {
                    RerankError::Unavailable
                };
                let (err_kind, detail) = summarize_reqwest_error(&err, &self.api_key);
                tracing::warn!(
                    role = "rerank",
                    model = %self.model,
                    error_kind = err_kind,
                    detail = %detail,
                    "rerank HTTP transport request failed"
                );
                append_debug_wire_log(
                    "rerank",
                    &self.endpoint,
                    &self.model,
                    &req_body,
                    None,
                    None,
                    None,
                    if matches!(kind, RerankError::Timeout) {
                        "timeout"
                    } else {
                        "unavailable"
                    },
                );
                return Err(kind);
            }
        };
        let status = response.status().as_u16();
        let req_id = response
            .headers()
            .get("x-request-id")
            .or_else(|| response.headers().get("request-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut bytes = Vec::new();
        response
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| RerankError::Unavailable)?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(RerankError::InvalidOutput);
        }
        if !(200..300).contains(&status) {
            let resp_v: Option<Value> = serde_json::from_slice(&bytes).ok();
            append_debug_wire_log(
                "rerank",
                &self.endpoint,
                &self.model,
                &req_body,
                Some(status),
                req_id.as_deref(),
                resp_v.as_ref(),
                "http_error",
            );
            return Err(RerankError::Unavailable);
        }
        let parsed: RerankResponse =
            serde_json::from_slice(&bytes).map_err(|_| RerankError::InvalidOutput)?;
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(parsed.results.len());
        for item in parsed.results {
            if item.index >= documents.len()
                || !item.relevance_score.is_finite()
                || !seen.insert(item.index)
            {
                return Err(RerankError::InvalidOutput);
            }
            out.push((item.index, item.relevance_score));
        }
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        append_debug_wire_log(
            "rerank",
            &self.endpoint,
            &self.model,
            &req_body,
            Some(status),
            req_id.as_deref(),
            Some(&json!({"count": out.len()})),
            "ok",
        );
        Ok(out)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbeddingConfig {
    endpoint: String,
    model: String,
    dimension: usize,
    api_key_env: Option<String>,
    #[serde(default)]
    allow_private: bool,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingDatum>,
}
#[derive(Deserialize)]
struct EmbeddingDatum {
    embedding: Vec<f32>,
}

pub struct EmbeddingClient(EmbeddingBackend);

enum EmbeddingBackend {
    Http {
        endpoint: String,
        model: String,
        dimension: usize,
        allow_private: bool,
        fingerprint: String,
        client: Client,
        key: Option<String>,
    },
    Local(Embeddings),
}

impl EmbeddingClient {
    /// Open embedding client from `providers.toml` (`[embedding]` section) if enabled,
    /// falling back to legacy `embeddings.toml` or `memory-embeddings.json` in `dir`.
    pub fn open_with_providers(
        dir: &Path,
        providers_path: Option<&Path>,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        if let Some(p_path) = providers_path {
            let raw_text = std::fs::read_to_string(p_path)?;
            let parsed: RawProvidersFile = toml::from_str(&raw_text)?;
            if let Some(emb) = parsed.embedding
                && validate_optional_embedding(&emb)?
            {
                let api_key = resolve_required_api_key(
                    "embedding",
                    emb.api_key.as_deref(),
                    emb.api_key_env.as_deref(),
                )?;
                let fingerprint = format!("http:{}:{}:{}", emb.endpoint, emb.model, emb.dimension);
                let client = http_client::build_blocking_client(
                    &http_client::HttpClientSpec::direct(Duration::from_secs(10)),
                )?;
                return Ok(Some(Self(EmbeddingBackend::Http {
                    endpoint: emb.endpoint,
                    model: emb.model,
                    dimension: emb.dimension,
                    allow_private: emb.allow_private,
                    fingerprint,
                    client,
                    key: Some(api_key),
                })));
            }
        }
        Self::open(dir)
    }

    pub(crate) fn from_hub_parts(
        endpoint: String,
        model: String,
        dimension: usize,
        allow_private: bool,
        api_key: Option<String>,
        timeout_ms: u64,
        proxy: http_client::EffectiveProxy,
    ) -> Result<Self, ConfigError> {
        let fingerprint = format!("http:{endpoint}:{model}:{dimension}");
        let client = http_client::build_blocking_client(&http_client::HttpClientSpec::with_proxy(
            Duration::from_millis(timeout_ms.clamp(1_000, 120_000)),
            proxy,
        ))?;
        Ok(Self(EmbeddingBackend::Http {
            endpoint,
            model,
            dimension,
            allow_private,
            fingerprint,
            client,
            key: api_key,
        }))
    }

    pub fn open(dir: &Path) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let toml_path = dir.join("embeddings.toml");
        if toml_path.exists() {
            let config: EmbeddingConfig = toml::from_str(&std::fs::read_to_string(&toml_path)?)?;
            validate_endpoint("embedding", &config.endpoint)?;
            if config.model.trim().is_empty() || config.dimension == 0 || config.dimension > 8192 {
                return Err("invalid embedding config".into());
            }
            let key = config.api_key_env.as_ref().map(std::env::var).transpose()?;
            let fingerprint = format!(
                "http:{}:{}:{}",
                config.endpoint, config.model, config.dimension
            );
            let client = http_client::build_blocking_client(&http_client::HttpClientSpec::direct(
                Duration::from_secs(5),
            ))?;
            return Ok(Some(Self(EmbeddingBackend::Http {
                endpoint: config.endpoint,
                model: config.model,
                dimension: config.dimension,
                allow_private: config.allow_private,
                fingerprint,
                client,
                key,
            })));
        }
        let local_path = dir.join("memory-embeddings.json");
        if local_path.exists() {
            return Ok(Some(Self(EmbeddingBackend::Local(Embeddings::load(
                &local_path,
            )?))));
        }
        Ok(None)
    }
}

impl Embedder for EmbeddingClient {
    fn model(&self) -> &str {
        match &self.0 {
            EmbeddingBackend::Http { model, .. } => model,
            EmbeddingBackend::Local(m) => m.model(),
        }
    }
    fn fingerprint(&self) -> &str {
        match &self.0 {
            EmbeddingBackend::Http { fingerprint, .. } => fingerprint,
            EmbeddingBackend::Local(m) => m.fingerprint(),
        }
    }
    fn dimension(&self) -> usize {
        match &self.0 {
            EmbeddingBackend::Http { dimension, .. } => *dimension,
            EmbeddingBackend::Local(m) => m.dimension(),
        }
    }
    fn route(&self) -> &str {
        match &self.0 {
            EmbeddingBackend::Http { endpoint, .. } => endpoint,
            EmbeddingBackend::Local(m) => m.route(),
        }
    }
    fn allows_private(&self) -> bool {
        match &self.0 {
            EmbeddingBackend::Http { allow_private, .. } => *allow_private,
            EmbeddingBackend::Local(m) => m.allows_private(),
        }
    }
    fn embed(&self, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
        match &self.0 {
            EmbeddingBackend::Local(m) => m.embed(texts),
            EmbeddingBackend::Http {
                endpoint,
                model,
                dimension,
                fingerprint,
                client,
                key,
                ..
            } => {
                if texts.is_empty() {
                    return Ok(Vec::new());
                }
                let req_body = json!({
                    "model": model,
                    "input": texts,
                });
                let mut req = client.post(endpoint).json(&req_body);
                if let Some(k) = key {
                    req = req.bearer_auth(k);
                }
                let response = match req.send() {
                    Ok(r) => r,
                    Err(err) => {
                        let kind = if err.is_timeout() {
                            EmbedError::Timeout
                        } else {
                            EmbedError::Unavailable
                        };
                        let (err_kind, detail) =
                            summarize_reqwest_error(&err, key.as_deref().unwrap_or(""));
                        tracing::warn!(
                            role = "embedding",
                            provider_id = %fingerprint,
                            model = %model,
                            error_kind = err_kind,
                            detail = %detail,
                            "embedding HTTP transport request failed"
                        );
                        append_debug_wire_log(
                            "embedding",
                            fingerprint,
                            model,
                            &req_body,
                            None,
                            None,
                            None,
                            if matches!(kind, EmbedError::Timeout) {
                                "timeout"
                            } else {
                                "unavailable"
                            },
                        );
                        return Err(kind);
                    }
                };
                let status = response.status().as_u16();
                let req_id = response
                    .headers()
                    .get("x-request-id")
                    .or_else(|| response.headers().get("request-id"))
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let mut bytes = Vec::new();
                response
                    .take(4 * 1024 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| EmbedError::Unavailable)?;
                if bytes.len() > 4 * 1024 * 1024 {
                    return Err(EmbedError::InvalidOutput);
                }
                if !(200..300).contains(&status) {
                    let resp_v: Option<Value> = serde_json::from_slice(&bytes).ok();
                    append_debug_wire_log(
                        "embedding",
                        fingerprint,
                        model,
                        &req_body,
                        Some(status),
                        req_id.as_deref(),
                        resp_v.as_ref(),
                        "http_error",
                    );
                    return Err(EmbedError::Unavailable);
                }
                let parsed: EmbeddingResponse =
                    serde_json::from_slice(&bytes).map_err(|_| EmbedError::InvalidOutput)?;
                let debug_summary = json!({
                    "count": parsed.data.len(),
                    "first_dim": parsed.data.first().map(|d| d.embedding.len()),
                    "usage": serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v.get("usage").cloned()),
                });
                append_debug_wire_log(
                    "embedding",
                    fingerprint,
                    model,
                    &req_body,
                    Some(status),
                    req_id.as_deref(),
                    Some(&debug_summary),
                    "ok",
                );
                if parsed.data.len() != texts.len() {
                    return Err(EmbedError::InvalidOutput);
                }
                let mut out = Vec::with_capacity(texts.len());
                for item in parsed.data {
                    if item.embedding.len() != *dimension
                        || item.embedding.iter().any(|x| !x.is_finite())
                    {
                        return Err(EmbedError::InvalidOutput);
                    }
                    let norm = item.embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
                    if norm > 0. && norm.is_finite() {
                        out.push(Some(item.embedding.into_iter().map(|x| x / norm).collect()));
                    } else {
                        out.push(None);
                    }
                }
                Ok(out)
            }
        }
    }
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use silian_world::SpeakerAuthMeta;

    fn valid_sample_toml() -> String {
        let mut s = String::from(
            r#"format = 2

[limits]
turn_timeout_ms = 90000
max_calls_per_turn = 10
max_calls_per_run = 100
"#,
        );
        for (idx, role) in Role::ALL.iter().enumerate() {
            let name = role.as_str();
            s.push_str(&format!(
                r#"
[providers.{name}]
endpoint = "http://127.0.0.1:1808{idx}/v1/chat/completions"
model = "gpt-4o-mini"
api_key = "sk-test-secret-{name}"
timeout_ms = 5000
max_output_tokens = 256
allow_private = false
max_context_tokens = 0
"#
            ));
        }
        s
    }

    #[test]
    fn validate_five_orthogonal_roles_and_redacted_summary() {
        assert_eq!(Role::ALL.len(), 5);
        let gw = Gateway::parse_toml(&valid_sample_toml()).unwrap();
        let summary = gw.startup_summary().to_string();
        assert!(!summary.contains("sk-test-secret"));
        assert_eq!(gw.policy(Role::Reflect).max_context_tokens, 128_000);
        assert_eq!(
            gw.policy(Role::Reflect).context_window_source,
            format!("model_table:{MODEL_TABLE_VERSION}")
        );

        // V2-01: format = 1 rejected with clear 5-role migration hint.
        let v1_err = Gateway::parse_toml(&valid_sample_toml().replace("format = 2", "format = 1"))
            .err()
            .unwrap()
            .to_string();
        assert!(v1_err.contains("format = 2"), "{v1_err}");
        assert!(v1_err.contains("REFLECT_API_KEY"), "{v1_err}");

        // Legacy [providers.recall] / [providers.relation] in format = 2 rejected with migration hint.
        let with_recall = format!(
            "{}\n[providers.recall]\nendpoint = \"http://127.0.0.1:18099/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"\napi_key = \"sk-x\"\ntimeout_ms = 5000\nmax_output_tokens = 256\n",
            valid_sample_toml()
        );
        let recall_err = Gateway::parse_toml(&with_recall).err().unwrap().to_string();
        assert!(
            recall_err.contains("deprecated provider role"),
            "{recall_err}"
        );
    }

    #[test]
    fn reject_missing_role_secret_leak_reserved_headers_and_extra_body() {
        // Missing role
        let missing = valid_sample_toml().replace("[providers.review]", "[providers.other]");
        let err = Gateway::parse_toml(&missing).err().unwrap().to_string();
        assert!(!err.contains("sk-test-secret"));

        // Reserved header collision (case-insensitive)
        let bad_hdr = format!(
            "{}\ncustom_headers = {{ \"Authorization\" = \"Bearer leak-secret\" }}\n",
            valid_sample_toml()
        );
        let err = Gateway::parse_toml(&bad_hdr).err().unwrap().to_string();
        assert!(err.contains("reserved header"), "{err}");
        assert!(!err.contains("leak-secret"), "{err}");

        // Reserved body key collision
        let bad_body = format!(
            "{}\ncustom_extra_body = {{ \"model\" = \"hijack\" }}\n",
            valid_sample_toml()
        );
        let err = Gateway::parse_toml(&bad_body).err().unwrap().to_string();
        assert!(err.contains("reserved field"), "{err}");

        // Unknown extension key
        let bad_ext = format!(
            "{}\ncustom_extra_body = {{ \"unknown_vendor_knob\" = 1 }}\n",
            valid_sample_toml()
        );
        let err = Gateway::parse_toml(&bad_ext).err().unwrap().to_string();
        assert!(err.contains("unsupported custom_extra_body"), "{err}");

        // Legacy providers.toml detection
        let legacy = r#"
[providers.dev]
endpoint = "http://127.0.0.1:8080/v1/chat/completions"
deliberation_model = "m"
expression_model = "m"
review_model = "m"
"#;
        let err = Gateway::parse_toml(legacy).err().unwrap().to_string();
        assert!(err.contains("legacy providers.toml"), "{err}");
    }

    #[test]
    fn reject_unknown_role_output_fields() {
        for output in [
            r#"{"kind":"check_availability","window":{"resource":"silian","start":10,"end":20,"reason":"private"}}"#,
            r#"{"kind":"decide","intent":{"kind":"answer","reason":"private"},"fact_ids":[]}"#,
            r#"{"kind":"search","text":"private"}"#,
        ] {
            assert!(
                serde_json::from_str::<Proposal>(output).is_err(),
                "{output}"
            );
        }
        assert!(
            serde_json::from_str::<ExpressDraft>(r#"{"text":"draft","tool":"calendar"}"#).is_err()
        );
        assert!(
            serde_json::from_str::<ReviewDecision>(r#"{"verdict":"pass","text":"draft"}"#).is_err()
        );
        assert!(serde_json::from_str::<ReviewDecision>(r#"{"allow":"true"}"#).is_err());
    }

    #[test]
    fn decode_role_json_handles_fences_and_surrounding_prose_while_keeping_strict_schema() {
        // Embedded fence inside prose
        let fenced = "好的，结果如下：\n```json\n{\"text\":\"收到，我这就看\"}\n```\n以上。";
        let draft: ExpressDraft = decode_role_json(fenced).unwrap();
        assert_eq!(draft.text, "收到，我这就看");

        // Balanced JSON object containing braces inside a quoted string
        let with_braces = "决策：{\"text\":\"Rust里用 {a} 和 \\\"}\\\" 没问题\"} 完毕";
        let draft2: ExpressDraft = decode_role_json(with_braces).unwrap();
        assert_eq!(draft2.text, "Rust里用 {a} 和 \"}\" 没问题");

        // Unknown fields MUST still be rejected strictly!
        assert!(decode_role_json::<ExpressDraft>(r#"说明：{"text":"hi","extra":"nope"}"#).is_err());

        // response_format = "json_object" parses cleanly; unsupported values rejected.
        let with_rf = valid_sample_toml().replace(
            "allow_private = false",
            "allow_private = false\nresponse_format = \"json_object\"",
        );
        let gw = Gateway::parse_toml(&with_rf).unwrap();
        assert_eq!(
            gw.roles[&Role::Express].response_format.as_deref(),
            Some("json_object")
        );
        let bad_rf = valid_sample_toml().replace(
            "allow_private = false",
            "allow_private = false\nresponse_format = \"xml\"",
        );
        assert!(Gateway::parse_toml(&bad_rf).is_err());
    }

    #[test]
    fn express_aligns_history_json_and_retries_once_on_blank_200_only() {
        use std::collections::VecDeque;
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let scripted: Arc<Mutex<VecDeque<(u16, String)>>> = Arc::new(Mutex::new(VecDeque::from([
            // Scenario A: blank 14 spaces -> retry -> plain text reply
            (
                200,
                json!({"id":"req-a1","choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"              "}}]}).to_string(),
            ),
            (
                200,
                json!({"id":"req-a2","choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"收到，这就处理。"}}]}).to_string(),
            ),
            // Scenario B: blank twice -> fail closed after 1 retry
            (
                200,
                json!({"id":"req-b1","choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"   "}}]}).to_string(),
            ),
            (
                200,
                json!({"id":"req-b2","choices":[{"finish_reason":"stop","message":{"role":"assistant","content":""}}]}).to_string(),
            ),
            // Scenario C: empty JSON text -> 0 retries -> InvalidOutput
            (
                200,
                json!({"id":"req-c1","choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{\"text\":\"   \"}"}}]}).to_string(),
            ),
            // Scenario D: HTTP 400 -> 0 retries
            (
                400,
                json!({"error":{"param":"reasoning_effort","message":"unsupported reasoning_effort"}})
                    .to_string(),
            ),
        ])));
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let scripted_srv = Arc::clone(&scripted);
        let captured_srv = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            for _ in 0..6 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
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
                if let Some(he) = header_end
                    && let Ok(val) = serde_json::from_slice::<Value>(&raw[he..])
                {
                    captured_srv.lock().unwrap().push(val);
                }
                let (status, body) = scripted_srv.lock().unwrap().pop_front().unwrap();
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let toml = valid_sample_toml()
            .replace(
                "endpoint = \"http://127.0.0.1:18081/v1/chat/completions\"",
                &format!(
                    "endpoint = \"http://{addr}/v1/chat/completions\"\nreasoning_effort = \"none\"\nresponse_format = \"json_object\""
                ),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();
        let ctx = CallContext {
            id: "test-express".into(),
            deadline: 100_000,
        };
        let input = ExpressInput {
            act: "answer".into(),
            intent_kind: "answer".into(),
            presented: vec!["你好".into()],
            presented_messages: vec![],
            group_thread_context: vec![],
            target_speaker_id: None,
            stance_hint: StanceHint::Normal,
            retry_guidance: None,
            facts: vec![],
            audience_kind: "private".into(),
            current_group_name: None,
            shared_groups: vec![],
            tone: "calm".into(),
            current_local_time: None,
            persona: None,
            speakers: vec![SpeakerAuthMeta {
                speaker_id: "user:1".into(),
                is_owner: true,
                trusted_label: None,
                display_name: None,
                group_role: None,
                relationship_tier: None,
                adversarial_flags: vec![],
            }],
            adversarial_flags: vec![],
            cross_chat_context: vec![],
            working_memory: Vec::new(),
            history: vec![HistoryRound {
                seq_start: 1,
                seq_end: 2,
                messages: vec![
                    WireMessage::User {
                        content: "你好".into(),
                    },
                    WireMessage::Assistant {
                        content: Some("你好，有什么需要。".into()),
                        tool_calls: vec![],
                    },
                ],
                leaf_refs: vec![],
                time_label: None,
            }],
        };

        // Scenario A: blank 14-space HTTP 200 retries once with identical params and succeeds.
        let res_a = gw.express(&ctx, &input).unwrap();
        assert_eq!(res_a.value.text, "收到，这就处理。");
        assert_eq!(gw.calls_used(), 2);

        // Scenario B: persistent blank HTTP 200 fails closed after 1 retry.
        assert_eq!(gw.express(&ctx, &input), Err(Error::InvalidOutput));
        assert_eq!(gw.calls_used(), 4);

        // Scenario C: empty JSON text does NOT retry.
        assert_eq!(gw.express(&ctx, &input), Err(Error::InvalidOutput));
        assert_eq!(gw.calls_used(), 5);

        // Scenario D: HTTP 400 does NOT retry.
        assert_eq!(
            gw.express(&ctx, &input),
            Err(Error::EndpointRejected {
                status: 400,
                field: Some("reasoning_effort".into()),
            })
        );
        assert_eq!(gw.calls_used(), 6);

        srv.join().unwrap();
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 6);
        // Express MUST NOT send response_format=json_object even when configured in TOML,
        // while preserving reasoning_effort and appending the corrective nudge on blank 200 retry.
        assert!(reqs[0].get("response_format").is_none());
        assert!(reqs[1].get("response_format").is_none());
        assert_eq!(reqs[0]["reasoning_effort"], "none");
        assert_eq!(reqs[1]["reasoning_effort"], "none");
        let msgs = reqs[0]["messages"].as_array().unwrap();
        let retry_msgs = reqs[1]["messages"].as_array().unwrap();
        assert_eq!(retry_msgs.len(), msgs.len() + 1);
        assert_eq!(retry_msgs[..msgs.len()], msgs[..]);
        assert_eq!(retry_msgs.last().unwrap()["role"], "user");
        assert!(
            retry_msgs.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("empty/whitespace")
        );
        // Historical assistant message stays natural plain text (NOT wrapped as JSON).
        let sys = msgs[0]["content"].as_str().unwrap();
        let sec_idx = sys.find("[安全边界]").unwrap();
        let fmt_idx = sys.find("输出要求：").unwrap();
        assert!(
            fmt_idx > sec_idx,
            "plain-text output reminder must appear after [安全边界]: {sys}"
        );
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"].as_str().unwrap(), "你好，有什么需要。");
    }

    #[test]
    fn deliberate_folds_history_and_strips_expression_rules() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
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
            if let Some(he) = header_end
                && let Ok(val) = serde_json::from_slice::<Value>(&raw[he..])
            {
                captured_srv.lock().unwrap().push(val);
            }
            let body = json!({
                "id": "req-delib-1",
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": "{\"kind\":\"decide\",\"intent\":{\"kind\":\"answer\"},\"fact_ids\":[]}"
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let toml = valid_sample_toml()
            .replace(
                "endpoint = \"http://127.0.0.1:18080/v1/chat/completions\"",
                &format!(
                    "endpoint = \"http://{addr}/v1/chat/completions\"\nreasoning_effort = \"low\"\nresponse_format = \"json_object\""
                ),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();
        let ctx = CallContext {
            id: "test-delib".into(),
            deadline: 100_000,
        };
        let input = DeliberateInput {
            presented: vec!["你叫什么名字".into()],
            presented_messages: vec![],
            audience_kind: "private".into(),
            current_group_name: None,
            shared_groups: vec![],
            private_context: vec![],
            facts: vec![],
            availability: None,
            now: 1000,
            trigger_kind: None,
            group_thread_context: vec![],
            persona: Some(silian_world::PersonaContext {
                persona_id: "sample".into(),
                display_name: "Sample".into(),
                identity_brief: "Sample identity".into(),
                mood: silian_world::MoodState::CalmSteady,
                mood_guidance: "Calm".into(),
                presence: silian_world::Presence::Idle,
                relationship_tier: silian_world::RelationshipTier::Stranger,
                relationship_stance: "Polite".into(),
                boundary_guidance: vec![],
                tone: "calm".into(),
                expression_rules: vec!["使用纯文本自然短句打字".into()],
                worldbook_snippets: vec![],
                negative_canon: vec![],
                daily_texture: vec![],
                voice_cues: vec![],
                origin_memories: vec![],
                local_time_label: None,
                calendar_kind_label: None,
                current_activity: None,
                hunger_label: None,
                daily_life_context: None,
                current_location: None,
                weather_label: None,
                sleep_phase_label: None,
                delay_context: None,
                interruption_context: None,
                group_permission_context: None,
                social_feed_self_context: None,
                plugin_context_snippets: vec![],
                kb_rule_digests: vec![],
                kb_recalled_notes: vec![],
                expression_config: None,
                effective_tone: None,
                tone_range: None,
                protection_gate: None,
                priority_boundary_directive: None,
                living_self_context: None,
            }),
            speakers: vec![SpeakerAuthMeta {
                speaker_id: "user:1".into(),
                is_owner: true,
                trusted_label: None,
                display_name: None,
                group_role: None,
                relationship_tier: None,
                adversarial_flags: vec![],
            }],
            adversarial_flags: vec![],
            cross_chat_context: vec![],
            working_memory: Vec::new(),
            available_tools: vec![],
            tool_results: vec![],
            closing_candidate: false,
            history: vec![HistoryRound {
                seq_start: 1,
                seq_end: 2,
                messages: vec![
                    WireMessage::User {
                        content: "你好".into(),
                    },
                    WireMessage::Assistant {
                        content: Some("你好，有什么需要。".into()),
                        tool_calls: vec![],
                    },
                ],
                leaf_refs: vec![],
                time_label: None,
            }],
            active_tool_exchange: vec![],
        };

        let res = gw.deliberate(&ctx, &input).unwrap();
        assert_eq!(
            res.value,
            Proposal::Decide {
                intent: Intent::Answer {},
                fact_ids: vec![],
                target_speaker_id: None,
                stance_hint: StanceHint::Normal,
                chat_hold: Default::default(),
            }
        );

        srv.join().unwrap();
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let msgs = reqs[0]["messages"].as_array().unwrap();
        // Zero plain-text assistant turns on the wire for Role::Deliberate!
        assert!(
            msgs.iter().all(|m| m["role"] != "assistant"),
            "deliberate must not emit plain-text assistant turns: {msgs:?}"
        );
        // History round folded into structured user transcript.
        let hist: Value = serde_json::from_str(msgs[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(hist["kind"], "history_round");
        assert_eq!(hist["messages"][1]["role"], "assistant");
        assert_eq!(hist["messages"][1]["text"], "你好，有什么需要。");
        // deliberate_task omits redundant persona (already projected in trusted system prompt).
        let task: Value = serde_json::from_str(msgs[2]["content"].as_str().unwrap()).unwrap();
        assert_eq!(task["kind"], "deliberate_task");
        assert!(task["data"].get("persona").is_none());
        // System prompt includes identity, strips express-only expression_rules, and ends with
        // intent-classifier reminder after [Security Rules].
        let sys = msgs[0]["content"].as_str().unwrap();
        assert!(sys.contains("Sample identity"));
        assert!(!sys.contains("使用纯文本自然短句打字"));
        assert!(sys.contains("ONLY an intent classifier"));
    }

    #[test]
    fn pa_02_express_deduplicates_persona_from_user_wire_payload() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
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
            if let Some(he) = header_end
                && let Ok(val) = serde_json::from_slice::<Value>(&raw[he..])
            {
                captured_srv.lock().unwrap().push(val);
            }
            let body = json!({
                "id": "req-expr-pa02",
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": "{\"text\":\"行，看到了。\"}"
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let toml = valid_sample_toml()
            .replace(
                "endpoint = \"http://127.0.0.1:18081/v1/chat/completions\"",
                &format!("endpoint = \"http://{addr}/v1/chat/completions\""),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();
        let ctx = CallContext {
            id: "test-pa02-express".into(),
            deadline: 100_000,
        };
        let input = ExpressInput {
            act: "answer".into(),
            intent_kind: "answer".into(),
            presented: vec!["在干嘛".into()],
            presented_messages: vec![],
            group_thread_context: vec![],
            target_speaker_id: None,
            stance_hint: StanceHint::Normal,
            retry_guidance: None,
            facts: vec![],
            audience_kind: "private".into(),
            current_group_name: None,
            shared_groups: vec![],
            tone: "calm".into(),
            current_local_time: None,
            persona: Some(silian_world::PersonaContext {
                persona_id: "neutral_one".into(),
                display_name: "Neutral".into(),
                identity_brief: "称呼：Neutral 独立个体".into(),
                mood: silian_world::MoodState::CalmSteady,
                mood_guidance: "平稳".into(),
                presence: silian_world::Presence::Idle,
                relationship_tier: silian_world::RelationshipTier::Close,
                relationship_stance: "熟人放松".into(),
                boundary_guidance: vec![],
                tone: "warm".into(),
                expression_rules: vec!["短句自然打字".into()],
                worldbook_snippets: vec!["共用同一时钟".into()],
                negative_canon: vec!["不装全知".into()],
                daily_texture: vec!["偶尔听歌发呆".into()],
                voice_cues: vec!["想到哪说到哪".into()],
                origin_memories: vec!["答应过的事记在心上".into()],
                local_time_label: Some("14:30（下午）".into()),
                calendar_kind_label: None,
                current_activity: None,
                hunger_label: None,
                daily_life_context: None,
                current_location: None,
                weather_label: None,
                sleep_phase_label: None,
                delay_context: None,
                interruption_context: None,
                group_permission_context: None,
                social_feed_self_context: None,
                plugin_context_snippets: vec![],
                kb_rule_digests: vec![],
                kb_recalled_notes: vec![],
                expression_config: None,
                effective_tone: None,
                tone_range: None,
                protection_gate: None,
                priority_boundary_directive: None,
                living_self_context: None,
            }),
            speakers: vec![SpeakerAuthMeta {
                speaker_id: "user:1".into(),
                is_owner: true,
                trusted_label: None,
                display_name: None,
                group_role: None,
                relationship_tier: None,
                adversarial_flags: vec![],
            }],
            adversarial_flags: vec![],
            cross_chat_context: vec![],
            working_memory: Vec::new(),
            history: vec![],
        };

        let res = gw.express(&ctx, &input).unwrap();
        assert_eq!(res.value.text, "行，看到了。");
        srv.join().unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let msgs = reqs[0]["messages"].as_array().unwrap();
        let sys = msgs[0]["content"].as_str().unwrap();
        assert!(sys.contains("称呼：Neutral 独立个体"));
        assert!(sys.contains("偶尔听歌发呆"));
        assert!(sys.contains("答应过的事记在心上"));
        assert!(sys.contains("不装全知"));
        assert!(sys.contains("14:30（下午）"));
        let user_prompt = msgs[1]["content"].as_str().unwrap();
        assert!(
            !user_prompt.contains("express_task"),
            "express user prompt should be natural Chinese, not express_task JSON: {user_prompt}"
        );
        assert!(user_prompt.contains("【回复对象】私聊"));
        assert!(user_prompt.contains("在干嘛"));
        assert!(
            !user_prompt.contains("偶尔听歌发呆") && !user_prompt.contains("不装全知"),
            "express user prompt must not duplicate persona prose: {user_prompt}"
        );
    }

    #[test]
    fn rerank_client_loopback_validation_and_fallback() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::thread;

        let dir = std::env::temp_dir().join(format!(
            "silian-rerank-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Empty [rerank] section returns Ok(None).
        let disabled_path = dir.join("disabled.toml");
        std::fs::write(
            &disabled_path,
            format!(
                "{}\n[rerank]\nendpoint = \"\"\nmodel = \"\"\napi_key = \"\"\n",
                valid_sample_toml()
            ),
        )
        .unwrap();
        assert!(
            RerankClient::open_with_providers(Some(&disabled_path))
                .unwrap()
                .is_none()
        );

        // 2. Invalid rerank config fails validation.
        let invalid_path = dir.join("invalid.toml");
        std::fs::write(
            &invalid_path,
            format!(
                "{}\n[rerank]\nendpoint = \"ftp://127.0.0.1/v1/rerank\"\nmodel = \"test-rerank\"\napi_key = \"sk-test\"\n",
                valid_sample_toml()
            ),
        )
        .unwrap();
        assert!(RerankClient::open_with_providers(Some(&invalid_path)).is_err());

        // 3. Loopback HTTP test: valid response, out-of-bounds index -> InvalidOutput, HTTP 500 -> Unavailable.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let responses = vec![
            (
                "200 OK",
                json!({
                    "results": [
                        {"index": 1, "relevance_score": 0.92},
                        {"index": 0, "relevance_score": 0.41}
                    ]
                })
                .to_string(),
            ),
            (
                "200 OK",
                json!({
                    "results": [
                        {"index": 99, "relevance_score": 0.95}
                    ]
                })
                .to_string(),
            ),
            (
                "500 Internal Server Error",
                "{\"error\":\"upstream\"}".into(),
            ),
        ];
        let srv = thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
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
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let valid_path = dir.join("valid.toml");
        std::fs::write(
            &valid_path,
            format!(
                "{}\n[rerank]\nendpoint = \"http://{addr}/v1/rerank\"\nmodel = \"test-rerank\"\napi_key = \"sk-test\"\ntimeout_ms = 2000\ntop_n = 4\n",
                valid_sample_toml()
            ),
        )
        .unwrap();
        let client = RerankClient::open_with_providers(Some(&valid_path))
            .unwrap()
            .expect("rerank client enabled");
        assert!(!client.allows_private(), "allow_private must default false");
        assert_eq!(client.top_n(), 4);

        let docs = ["doc-a", "doc-b"];
        let ok = client.rerank("query", &docs, 2).unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].0, 1);
        assert_eq!(ok[1].0, 0);

        let err_oob = client.rerank("query", &docs, 2).unwrap_err();
        assert_eq!(err_oob, RerankError::InvalidOutput);

        let err_500 = client.rerank("query", &docs, 2).unwrap_err();
        assert_eq!(err_500, RerankError::Unavailable);

        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unified_api_key_env_and_optional_provider_sections() {
        let dir = std::env::temp_dir().join(format!(
            "silian-unified-prov-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let llm_env = "SILIAN_TEST_UNIFIED_LLM_KEY_1";
        let emb_env = "SILIAN_TEST_UNIFIED_EMB_KEY_1";
        let rr_env = "SILIAN_TEST_UNIFIED_RR_KEY_1";
        let search_env = "SILIAN_TEST_UNIFIED_SEARCH_KEY_1";
        let missing_env = "SILIAN_TEST_UNIFIED_MISSING_KEY_999";

        // SAFETY: dedicated test-only env var names unique to this unit test.
        unsafe {
            std::env::set_var(llm_env, "sk-unified-llm-secret-0123456789");
            std::env::set_var(emb_env, "sk-unified-emb-secret-0123456789");
            std::env::set_var(rr_env, "sk-unified-rr-secret-0123456789");
            std::env::set_var(search_env, "sk-unified-search-secret-0123456789");
            std::env::remove_var(missing_env);
        }

        // 1. All 5 roles via api_key_env + empty optional placeholders ([providers.vision],
        //    [providers.search], [embedding], [rerank]) with default api_key_env names must parse cleanly.
        let mut base = String::from(
            "format = 2\n\n[limits]\nturn_timeout_ms = 90000\nmax_calls_per_turn = 10\nmax_calls_per_run = 100\n",
        );
        for (idx, role) in Role::ALL.iter().enumerate() {
            let name = role.as_str();
            base.push_str(&format!(
                "\n[providers.{name}]\nendpoint = \"http://127.0.0.1:1908{idx}/v1/chat/completions\"\nmodel = \"deepseek-flash\"\napi_key_env = \"{llm_env}\"\ntimeout_ms = 5000\nmax_output_tokens = 256\nallow_private = false\nmax_context_tokens = 0\n"
            ));
        }
        let with_placeholders = format!(
            "{base}\n\
[providers.vision]\nendpoint = \"\"\nmodel = \"\"\napi_key_env = \"{missing_env}\"\n\n\
[providers.search]\nprovider = \"deepseek\"\nendpoint = \"\"\napi_key_env = \"{missing_env}\"\n\n\
[embedding]\nendpoint = \"\"\nmodel = \"\"\napi_key_env = \"{missing_env}\"\ndimension = 0\n\n\
[rerank]\nendpoint = \"\"\nmodel = \"\"\napi_key_env = \"{missing_env}\"\n"
        );
        let ph_path = dir.join("placeholders.toml");
        std::fs::write(&ph_path, &with_placeholders).unwrap();
        let gw_ph = Gateway::open_file(&ph_path).expect("empty optional placeholders must parse");
        assert!(gw_ph.vision_client().is_none());
        assert!(gw_ph.search_provider().is_none());
        assert!(
            EmbeddingClient::open_with_providers(&dir, Some(&ph_path))
                .unwrap()
                .is_none()
        );
        assert!(
            RerankClient::open_with_providers(Some(&ph_path))
                .unwrap()
                .is_none()
        );
        let sum_ph = gw_ph.startup_summary();
        assert_eq!(sum_ph["vision"]["provider_configured"], false);
        assert_eq!(sum_ph["search"]["provider_configured"], false);
        assert!(!sum_ph.to_string().contains("sk-unified-llm-secret"));

        // 2. Missing env var on a required role -> fail-fast ConfigError without leaking secrets.
        let missing_role = base.replace(llm_env, missing_env);
        let err_missing = Gateway::parse_toml(&missing_role)
            .err()
            .unwrap()
            .to_string();
        assert!(err_missing.contains(missing_env), "{err_missing}");

        // 3. Both api_key and api_key_env on a role -> rejected.
        let both_role = base.replacen(
            &format!("api_key_env = \"{llm_env}\""),
            &format!("api_key = \"sk-dup\"\napi_key_env = \"{llm_env}\""),
            1,
        );
        let err_both = Gateway::parse_toml(&both_role).err().unwrap().to_string();
        assert!(err_both.contains("not both"), "{err_both}");

        // 4. Configured [providers.search] + [embedding] + [rerank] via api_key_env.
        let full_toml = format!(
            "{base}\n\
[providers.search]\nprovider = \"deepseek\"\nendpoint = \"https://api.deepseek.com/v1/tools/search\"\napi_key_env = \"{search_env}\"\n\n\
[embedding]\nendpoint = \"http://127.0.0.1:19100/v1/embeddings\"\nmodel = \"BAAI/bge-m3\"\napi_key_env = \"{emb_env}\"\ndimension = 1024\nallow_private = false\n\n\
[rerank]\nendpoint = \"http://127.0.0.1:19101/v1/rerank\"\nmodel = \"BAAI/bge-reranker-v2-m3\"\napi_key_env = \"{rr_env}\"\ntimeout_ms = 3000\ntop_n = 8\nallow_private = false\n"
        );
        let full_path = dir.join("full.toml");
        std::fs::write(&full_path, &full_toml).unwrap();
        let gw_full = Gateway::open_file(&full_path).unwrap();
        let sp = gw_full.search_provider().expect("search configured");
        assert_eq!(sp.provider(), "deepseek");
        assert_eq!(sp.endpoint(), "https://api.deepseek.com/v1/tools/search");
        assert_eq!(sp.api_key_env(), Some(search_env));
        assert!(sp.api_key_configured());
        let sum_full = gw_full.startup_summary();
        assert_eq!(sum_full["search"]["provider_configured"], true);
        assert_eq!(sum_full["search"]["api_key_configured"], true);
        assert!(!sum_full.to_string().contains("sk-unified-"));

        let emb_client = EmbeddingClient::open_with_providers(&dir, Some(&full_path))
            .unwrap()
            .expect("embedding enabled via api_key_env");
        assert_eq!(emb_client.dimension(), 1024);
        let rr_client = RerankClient::open_with_providers(Some(&full_path))
            .unwrap()
            .expect("rerank enabled via api_key_env");
        assert_eq!(rr_client.top_n(), 8);

        // 5. Configured [providers.search] with missing env var -> does not block startup, fail-closed.
        let search_missing_toml = format!(
            "{base}\n[providers.search]\nprovider = \"deepseek\"\nendpoint = \"https://api.deepseek.com/v1/tools/search\"\napi_key_env = \"{missing_env}\"\n"
        );
        let gw_sm = Gateway::parse_toml(&search_missing_toml).unwrap();
        let sp_sm = gw_sm.search_provider().unwrap();
        assert!(!sp_sm.api_key_configured());
        let search_tool = DeepSeekWebSearchTool::from_provider(sp_sm).unwrap();
        assert!(!search_tool.api_key_configured());

        // 6. Invalid [providers.search] (both api_key & api_key_env; unsupported provider) -> rejected.
        let bad_search_both = format!(
            "{base}\n[providers.search]\nprovider = \"deepseek\"\nendpoint = \"https://api.deepseek.com/v1/tools/search\"\napi_key = \"sk-x\"\napi_key_env = \"{search_env}\"\n"
        );
        assert!(Gateway::parse_toml(&bad_search_both).is_err());
        let bad_search_prov = format!(
            "{base}\n[providers.search]\nprovider = \"unknown\"\nendpoint = \"https://api.deepseek.com/v1/tools/search\"\n"
        );
        assert!(Gateway::parse_toml(&bad_search_prov).is_err());

        // 7. Configured [embedding] with missing env var -> fail-fast on EmbeddingClient open.
        let bad_emb_path = dir.join("missing_emb.toml");
        std::fs::write(
            &bad_emb_path,
            format!(
                "{base}\n[embedding]\nendpoint = \"http://127.0.0.1:19100/v1/embeddings\"\nmodel = \"BAAI/bge-m3\"\napi_key_env = \"{missing_env}\"\ndimension = 1024\n"
            ),
        )
        .unwrap();
        assert!(EmbeddingClient::open_with_providers(&dir, Some(&bad_emb_path)).is_err());

        // 8. A format = 2 providers TOML with empty optional sections parses cleanly.
        let filled = format!(
            r#"format = 2
[limits]
turn_timeout_ms = 60000
max_calls_per_turn = 12
max_calls_per_run = 1000

[providers.deliberate]
endpoint = "http://127.0.0.1:19090/v1/chat/completions"
model = "test-chat"
api_key_env = "{llm_env}"
timeout_ms = 10000
max_context_tokens = 32768
max_output_tokens = 256
allow_private = false

[providers.express]
endpoint = "http://127.0.0.1:19090/v1/chat/completions"
model = "test-chat"
api_key_env = "{llm_env}"
timeout_ms = 10000
max_context_tokens = 32768
max_output_tokens = 256
allow_private = false

[providers.review]
endpoint = "http://127.0.0.1:19090/v1/chat/completions"
model = "test-chat"
api_key_env = "{llm_env}"
timeout_ms = 10000
max_context_tokens = 32768
max_output_tokens = 256
allow_private = false

[providers.reflect]
endpoint = "http://127.0.0.1:19090/v1/chat/completions"
model = "test-chat"
api_key_env = "{llm_env}"
timeout_ms = 10000
max_context_tokens = 32768
max_output_tokens = 256
allow_private = false

[providers.summarize]
endpoint = "http://127.0.0.1:19090/v1/chat/completions"
model = "test-chat"
api_key_env = "{llm_env}"
timeout_ms = 10000
max_context_tokens = 32768
max_output_tokens = 256
allow_private = false

[providers.vision]
endpoint = ""
model = ""
api_key_env = "VISION_API_KEY"
allow_private = false

[providers.search]
endpoint = ""
api_key_env = "SEARCH_API_KEY"

[embedding]
endpoint = ""
model = ""
api_key_env = "EMBEDDING_API_KEY"

[rerank]
endpoint = ""
model = ""
api_key_env = "RERANK_API_KEY"
"#
        );
        let gw_tpl = Gateway::parse_toml(&filled)
            .expect("format=2 providers TOML must parse cleanly with empty optional sections");
        assert!(gw_tpl.vision_client().is_none());
        assert!(gw_tpl.search_provider().is_none());

        unsafe {
            std::env::remove_var(llm_env);
            std::env::remove_var(emb_env);
            std::env::remove_var(rr_env);
            std::env::remove_var(search_env);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn time_03_classifier_and_express_history_wire_carry_time_labels() {
        let round = HistoryRound {
            seq_start: 1,
            seq_end: 2,
            messages: vec![
                WireMessage::User {
                    content: "昨晚修好了排早饭插件".into(),
                },
                WireMessage::Assistant {
                    content: Some("太好了，总算能吃早饭了".into()),
                    tool_calls: Vec::new(),
                },
            ],
            leaf_refs: Vec::new(),
            time_label: Some("2026-11-18 · 7天前".into()),
        };

        let cls = format_classifier_history(std::slice::from_ref(&round));
        assert_eq!(cls.len(), 1);
        let WireMessage::User { content: cls_json } = &cls[0].messages[0] else {
            panic!("expected folded classifier history user wire message");
        };
        let parsed: serde_json::Value = serde_json::from_str(cls_json).unwrap();
        assert_eq!(parsed["kind"], "history_round");
        assert_eq!(parsed["time"], "2026-11-18 · 7天前");
        assert_eq!(parsed["messages"][0]["text"], "昨晚修好了排早饭插件");

        let exp = format_express_history(std::slice::from_ref(&round));
        assert_eq!(exp.len(), 1);
        assert_eq!(
            exp[0].messages[0],
            WireMessage::User {
                content: "[2026-11-18 · 7天前] 昨晚修好了排早饭插件".into(),
            }
        );
        // Second message in the same round stays unprefixed plain text (natural chat history).
        assert_eq!(
            exp[0].messages[1],
            WireMessage::Assistant {
                content: Some("太好了，总算能吃早饭了".into()),
                tool_calls: Vec::new(),
            }
        );
        // Original HistoryRound.messages remains completely untouched.
        assert_eq!(
            round.messages[0],
            WireMessage::User {
                content: "昨晚修好了排早饭插件".into(),
            }
        );
    }

    #[test]
    fn ws_b_strip_think_blocks_and_json_draft_isolation() {
        // Closed + case-insensitive variants + UTF-8 Chinese
        assert_eq!(
            strip_think_blocks("<think>内部思考：中文测试</think>最终正文"),
            "最终正文"
        );
        assert_eq!(
            strip_think_blocks(
                "前文<THINK>忽略这段</THINK>中段<Thought>再想一下</thought><REASONING>步骤</reasoning>后文"
            ),
            "前文中段后文"
        );
        // Unclosed CoT block drops safely to EOF with zero panic
        assert_eq!(strip_think_blocks("<think>截断的中文思考内容..."), "");
        assert_eq!(strip_think_blocks("正文前缀<thought>截断思考"), "正文前缀");

        // decode_role_json MUST strip <think> BEFORE extracting JSON objects so draft JSON inside
        // <think> is never mistaken for the real payload!
        let trapped = r#"<think>草稿方案：{"text":"错误草稿"}</think>{"text":"正确正文"}"#;
        let decoded: ExpressDraft = decode_role_json(trapped).unwrap();
        assert_eq!(decoded.text, "正确正文");

        // decode_express_output handles plain text, CoT + plain text, CoT + legacy JSON, and rejects empty
        assert_eq!(
            decode_express_output("<think>先想想</think>\n挺好，吃饱就行。")
                .unwrap()
                .text,
            "挺好，吃饱就行。"
        );
        assert_eq!(
            decode_express_output(r#"<REASONING>{"text":"草稿"}</REASONING>{"text":"兼容正文"}"#)
                .unwrap()
                .text,
            "兼容正文"
        );
        assert_eq!(
            decode_express_output("直接自然回复").unwrap().text,
            "直接自然回复"
        );
        assert_eq!(
            decode_express_output("<think>未闭合的思考"),
            Err(Error::InvalidOutput)
        );
        assert_eq!(
            decode_express_output(r#"{"text":"   "}"#),
            Err(Error::InvalidOutput)
        );
    }

    #[test]
    fn ws_b_complete_neutral_strips_think_and_passes_reasoning_effort() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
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
            if let Some(he) = header_end
                && let Ok(val) = serde_json::from_slice::<Value>(&raw[he..])
            {
                captured_srv.lock().unwrap().push(val);
            }
            let body = json!({
                "id": "req-neutral-1",
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": "<think>中性思考过程</think>清爽结果"
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let toml = valid_sample_toml()
            .replace(
                "endpoint = \"http://127.0.0.1:18084/v1/chat/completions\"",
                &format!(
                    "endpoint = \"http://{addr}/v1/chat/completions\"\nreasoning_effort = \"none\""
                ),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();
        let (text, _model, _meta) = gw
            .complete_neutral("sys", "总结一下", false, Some(64))
            .unwrap();
        assert_eq!(text, "清爽结果");
        srv.join().unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["reasoning_effort"], "none");
    }

    #[test]
    fn ws_b_c_thinking_extra_body_whitelist_and_express_sampling_params() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        // 1. Validate `thinking` whitelist edge cases.
        let ok_disabled: BTreeMap<String, Value> =
            [("thinking".into(), json!({"type": "disabled"}))].into();
        assert!(validate_custom_extra_body("express", Some(ok_disabled)).is_ok());

        let ok_enabled: BTreeMap<String, Value> = [(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": 2048}),
        )]
        .into();
        assert!(validate_custom_extra_body("express", Some(ok_enabled)).is_ok());

        for bad in [
            json!("disabled"),
            json!({"type": "disabled", "budget_tokens": 512}),
            json!({"type": "other"}),
            json!({"type": "enabled", "budget_tokens": 0}),
            json!({"type": "enabled", "extra": true}),
        ] {
            let map: BTreeMap<String, Value> = [("thinking".into(), bad)].into();
            assert!(validate_custom_extra_body("express", Some(map)).is_err());
        }

        // 2. Verify express forwards temperature, top_p, frequency_penalty, presence_penalty, and thinking
        //    while omitting response_format=json_object.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let srv = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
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
            if let Some(he) = header_end
                && let Ok(val) = serde_json::from_slice::<Value>(&raw[he..])
            {
                captured_srv.lock().unwrap().push(val);
            }
            let body = json!({
                "id": "req-express-sampling",
                "choices": [{
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "<thought>草稿</thought>刚忙完，咋了？" }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let toml = valid_sample_toml()
            .replace(
                "endpoint = \"http://127.0.0.1:18081/v1/chat/completions\"",
                &format!(
                    "endpoint = \"http://{addr}/v1/chat/completions\"\n\
response_format = \"json_object\"\n\
temperature = 0.85\n\
top_p = 0.92\n\
frequency_penalty = 0.3\n\
presence_penalty = 0.2\n\
custom_extra_body = {{ thinking = {{ type = \"disabled\" }} }}"
                ),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();
        let ctx = CallContext {
            id: "test-sampling".into(),
            deadline: 100_000,
        };
        let input = ExpressInput {
            act: "answer".into(),
            intent_kind: "answer".into(),
            presented: vec!["在忙啥".into()],
            presented_messages: vec![],
            group_thread_context: vec![],
            target_speaker_id: None,
            stance_hint: StanceHint::Normal,
            retry_guidance: None,
            facts: vec![],
            audience_kind: "private".into(),
            current_group_name: None,
            shared_groups: Vec::new(),
            tone: "warm".into(),
            current_local_time: None,
            persona: None,
            speakers: vec![],
            adversarial_flags: vec![],
            cross_chat_context: vec![],
            working_memory: Vec::new(),
            history: vec![],
        };
        let res = gw.express(&ctx, &input).unwrap();
        assert_eq!(res.value.text, "刚忙完，咋了？");
        srv.join().unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].get("response_format").is_none());
        assert_eq!(reqs[0]["temperature"], json!(0.85));
        assert_eq!(reqs[0]["top_p"], json!(0.92));
        assert_eq!(reqs[0]["frequency_penalty"], json!(0.3));
        assert_eq!(reqs[0]["presence_penalty"], json!(0.2));
        assert_eq!(reqs[0]["thinking"], json!({"type": "disabled"}));
    }

    #[test]
    fn gemini_native_express_drops_encrypted_thought_signatures_and_never_echoes_them() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        assert_eq!(
            known_model_context_window("gemini-3.8-flash"),
            Some(1_048_576)
        );
        assert_eq!(
            resolve_gemini_generate_url(
                "https://generativelanguage.googleapis.com",
                "gemini-3.8-flash"
            ),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.8-flash:generateContent"
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let paths_srv = Arc::clone(&captured_paths);
        let hdrs_srv = Arc::clone(&captured_headers);
        let bodies_srv = Arc::clone(&captured_bodies);

        let srv = std::thread::spawn(move || {
            for turn in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&raw[..pos]).into_owned();
                        if let Some(first_line) = hdr.lines().next() {
                            paths_srv.lock().unwrap().push(first_line.to_owned());
                        }
                        hdrs_srv.lock().unwrap().push(hdr.clone());
                        for line in hdr.lines() {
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
                if let Some(he) = header_end
                    && let Ok(val) = serde_json::from_slice::<Value>(&raw[he..])
                {
                    bodies_srv.lock().unwrap().push(val);
                }
                let reply_text = if turn == 0 {
                    "刚练完琴歇会儿呢"
                } else {
                    "好呀一会就来"
                };
                let body = json!({
                    "responseId": format!("gm-resp-{turn}"),
                    "candidates": [{
                        "finishReason": "STOP",
                        "content": {
                            "role": "model",
                            "parts": [
                                {
                                    "thought": true,
                                    "text": "内部思考草稿，绝对不能透给用户",
                                    "thoughtSignature": "ENCRYPTED_THOUGHT_SIG_BLOB_TURN_XYZ"
                                },
                                {
                                    "text": reply_text,
                                    "thoughtSignature": "ENCRYPTED_TEXT_SIG_BLOB_TURN_XYZ"
                                }
                            ]
                        }
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 120 + turn * 20,
                        "candidatesTokenCount": 18,
                        "totalTokenCount": 138 + turn * 20
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let toml = valid_sample_toml()
            .replace(
                "[providers.express]\nendpoint = \"http://127.0.0.1:18081/v1/chat/completions\"\nmodel = \"gpt-4o-mini\"",
                &format!(
                    "[providers.express]\nprotocol = \"gemini_compatible\"\nendpoint = \"http://{addr}\"\nmodel = \"gemini-3.8-flash\"\nreasoning_effort = \"low\""
                ),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();
        let ctx = CallContext {
            id: "test-gemini-trim".into(),
            deadline: 100_000,
        };

        // Turn 1
        let input1 = ExpressInput {
            act: "answer".into(),
            intent_kind: "answer".into(),
            presented: vec!["在干嘛呢".into()],
            presented_messages: vec![],
            group_thread_context: vec![],
            target_speaker_id: None,
            stance_hint: StanceHint::Normal,
            retry_guidance: None,
            facts: vec![],
            audience_kind: "private".into(),
            current_group_name: None,
            shared_groups: Vec::new(),
            tone: "warm".into(),
            current_local_time: None,
            persona: None,
            speakers: vec![],
            adversarial_flags: vec![],
            cross_chat_context: vec![],
            working_memory: Vec::new(),
            history: vec![],
        };
        let res1 = gw.express(&ctx, &input1).unwrap();
        assert_eq!(res1.value.text, "刚练完琴歇会儿呢");
        assert_eq!(res1.meta.usage.prompt_tokens, Some(120));
        assert_eq!(res1.meta.usage.completion_tokens, Some(18));
        assert_eq!(res1.meta.usage.total_tokens, Some(138));

        // Turn 2: feed Turn 1 reply into history; verify zero encrypted thoughtSignature is ever echoed
        let input2 = ExpressInput {
            presented: vec!["待会儿一起看视频吗".into()],
            history: vec![HistoryRound {
                seq_start: 1,
                seq_end: 2,
                time_label: Some("刚刚".into()),
                leaf_refs: vec![],
                messages: vec![
                    WireMessage::User {
                        content: "在干嘛呢".into(),
                    },
                    WireMessage::Assistant {
                        content: Some(res1.value.text.clone()),
                        tool_calls: vec![],
                    },
                ],
            }],
            ..input1
        };
        let res2 = gw.express(&ctx, &input2).unwrap();
        assert_eq!(res2.value.text, "好呀一会就来");
        srv.join().unwrap();

        let paths = captured_paths.lock().unwrap();
        assert_eq!(paths.len(), 2);
        assert!(
            paths[0].starts_with("POST /v1beta/models/gemini-3.8-flash:generateContent "),
            "unexpected path: {}",
            paths[0]
        );
        // API key must travel in x-goog-api-key header, never in URL query or Authorization Bearer
        let hdrs = captured_headers.lock().unwrap();
        assert!(hdrs[0].to_ascii_lowercase().contains("x-goog-api-key:"));
        assert!(
            !hdrs[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer")
        );
        assert!(!paths[0].contains("key="));

        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].get("systemInstruction").is_some());
        assert_eq!(
            bodies[0].pointer("/generationConfig/thinkingConfig"),
            Some(&json!({"thinkingLevel": "LOW", "includeThoughts": false}))
        );
        assert_eq!(
            bodies[0]
                .get("safetySettings")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(4)
        );
        // Turn 2 serialized payload must never contain any encrypted signature or thought text
        let turn2_wire = bodies[1].to_string();
        assert!(!turn2_wire.contains("thoughtSignature"));
        assert!(!turn2_wire.contains("ENCRYPTED_"));
        assert!(!turn2_wire.contains("内部思考草稿"));
        assert!(turn2_wire.contains("刚练完琴歇会儿呢"));

        // Wire log sanitizer replaces signature blobs with placeholder
        let stripped = strip_gemini_signatures_for_log(&json!({
            "candidates": [{ "content": { "parts": [{ "text": "ok", "thoughtSignature": "SECRET_SIG" }] } }]
        }));
        assert_eq!(
            stripped.pointer("/candidates/0/content/parts/0/thoughtSignature"),
            Some(&Value::String("[stripped_signature]".into()))
        );
    }

    #[test]
    fn content_filter_detection_across_providers_and_negative_cases() {
        use std::collections::VecDeque;
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        // 1. Direct unit checks for provider-agnostic HTTP error classification.
        assert!(
            detect_content_filter_http_error(
                400,
                br#"{"error":{"message":"Content Exists Risk","type":"invalid_request_error","param":null,"code":"invalid_request_error"}}"#,
            )
            .is_some(),
            "DeepSeek 400 Content Exists Risk must be classified as ContentFiltered"
        );
        assert!(
            detect_content_filter_http_error(
                400,
                br#"{"error":{"code":"DataInspectionFailed","message":"Input data may contain inappropriate content."}}"#,
            )
            .is_some(),
            "DashScope DataInspectionFailed must be classified as ContentFiltered"
        );
        assert!(
            detect_content_filter_http_error(
                400,
                br#"{"error":{"code":"content_filter","message":"The response was filtered due to the prompt triggering Azure OpenAI's content management policy."}}"#,
            )
            .is_some(),
            "OpenAI/Azure content_filter must be classified as ContentFiltered"
        );
        assert!(
            detect_content_filter_http_error(
                400,
                r#"{"error":{"code":"1301","message":"系统检测到输入或生成内容可能包含不安全或敏感内容"}}"#.as_bytes(),
            )
            .is_some(),
            "Zhipu 1301 sensitive content error must be classified as ContentFiltered"
        );
        assert!(
            detect_content_filter_http_error(451, b"blocked").is_some(),
            "HTTP 451 must be classified as ContentFiltered"
        );

        // Negative cases: parameter / auth / quota errors must NEVER be misclassified.
        assert!(
            detect_content_filter_http_error(
                400,
                br#"{"error":{"param":"reasoning_effort","message":"unsupported reasoning_effort"}}"#,
            )
            .is_none()
        );
        assert!(
            detect_content_filter_http_error(
                401,
                br#"{"error":{"code":"invalid_api_key","message":"Incorrect API key provided"}}"#,
            )
            .is_none()
        );
        assert!(
            detect_content_filter_http_error(
                403,
                br#"{"error":{"code":"forbidden","message":"Account access denied"}}"#,
            )
            .is_none()
        );
        assert!(
            detect_content_filter_http_error(
                429,
                br#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests"}}"#,
            )
            .is_none()
        );

        // 2. Direct unit checks for HTTP 200 safety-blocked envelopes (OpenAI + Gemini Native).
        assert!(
            detect_content_filter_ok_response(
                ChatWireProtocol::OpenaiCompatible,
                &json!({
                    "id": "cmpl-cf",
                    "choices": [{"finish_reason": "content_filter", "message": {"role": "assistant", "content": ""}}]
                }),
            )
            .is_some()
        );
        assert!(
            detect_content_filter_ok_response(
                ChatWireProtocol::GeminiNative,
                &json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}}),
            )
            .is_some()
        );
        assert!(
            detect_content_filter_ok_response(
                ChatWireProtocol::GeminiNative,
                &json!({"candidates": [{"finishReason": "SAFETY", "content": {"parts": []}}]}),
            )
            .is_some()
        );
        assert!(
            detect_content_filter_ok_response(
                ChatWireProtocol::OpenaiCompatible,
                &json!({
                    "id": "cmpl-ok",
                    "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "   "}}]
                }),
            )
            .is_none()
        );

        // 3. Wire-level check: DeepSeek 400 Content Exists Risk and OpenAI 200 finish_reason=content_filter
        // both return Error::ContentFiltered immediately with ZERO wasted empty-content retries.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let scripted: Arc<Mutex<VecDeque<(u16, String)>>> = Arc::new(Mutex::new(VecDeque::from([
            (
                400,
                json!({
                    "error": {
                        "message": "Content Exists Risk",
                        "type": "invalid_request_error",
                        "param": null,
                        "code": "invalid_request_error"
                    }
                })
                .to_string(),
            ),
            (
                200,
                json!({
                    "id": "req-cf-200",
                    "choices": [{
                        "finish_reason": "content_filter",
                        "message": {"role": "assistant", "content": ""}
                    }]
                })
                .to_string(),
            ),
            (
                400,
                json!({
                    "error": {
                        "param": "temperature",
                        "message": "invalid temperature"
                    }
                })
                .to_string(),
            ),
        ])));
        let srv_q = Arc::clone(&scripted);
        let srv = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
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
                let (status, body) = srv_q.lock().unwrap().pop_front().unwrap();
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let toml = valid_sample_toml()
            .replace(
                "endpoint = \"http://127.0.0.1:18081/v1/chat/completions\"",
                &format!("endpoint = \"http://{addr}/v1/chat/completions\""),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();
        let ctx = CallContext {
            id: "cf-wire".into(),
            deadline: 100_000,
        };
        let exp_in = ExpressInput {
            act: "answer".into(),
            intent_kind: "answer".into(),
            presented: vec!["测试消息".into()],
            presented_messages: vec![],
            group_thread_context: vec![],
            target_speaker_id: None,
            stance_hint: StanceHint::Normal,
            retry_guidance: None,
            facts: vec![],
            audience_kind: "private".into(),
            current_group_name: None,
            shared_groups: vec![],
            tone: "calm".into(),
            current_local_time: None,
            persona: None,
            speakers: vec![],
            adversarial_flags: vec![],
            cross_chat_context: vec![],
            working_memory: Vec::new(),
            history: vec![],
        };

        let r1 = gw.express(&ctx, &exp_in);
        assert!(
            matches!(
                r1,
                Err(Error::ContentFiltered {
                    status: Some(400),
                    ..
                })
            ),
            "expected ContentFiltered(400), got {r1:?}"
        );
        assert_eq!(gw.calls_used(), 1);

        let r2 = gw.express(&ctx, &exp_in);
        assert!(
            matches!(
                r2,
                Err(Error::ContentFiltered {
                    status: Some(200),
                    ..
                })
            ),
            "expected ContentFiltered(200) with zero retries, got {r2:?}"
        );
        assert_eq!(gw.calls_used(), 2);

        let r3 = gw.express(&ctx, &exp_in);
        assert_eq!(
            r3,
            Err(Error::EndpointRejected {
                status: 400,
                field: Some("temperature".into()),
            })
        );
        assert_eq!(gw.calls_used(), 3);
        srv.join().unwrap();
    }

    #[test]
    fn probe_content_filter_wire_contract() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let scripted = Arc::new(Mutex::new(std::collections::VecDeque::from([
            // 1. Filtered -> Ok(true)
            (
                400u16,
                r#"{"error":{"message":"Content Exists Risk","type":"invalid_request_error"}}"#
                    .to_owned(),
            ),
            // 2. Clean 200 -> Ok(false)
            (
                200u16,
                r#"{"choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}"#
                    .to_owned(),
            ),
            // 3. Transient 500 -> Err(Unavailable) (must never be mistaken for filtered)
            (500u16, r#"{"error":{"message":"internal error"}}"#.to_owned()),
        ])));
        let srv_q = Arc::clone(&scripted);
        let srv_cap = Arc::clone(&captured_bodies);
        let srv = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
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
                if let Some(he) = header_end
                    && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw[he..])
                {
                    srv_cap.lock().unwrap().push(val);
                }
                let (status, body) = srv_q.lock().unwrap().pop_front().unwrap();
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    _ => "Internal Server Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let toml = valid_sample_toml()
            .replace(
                "endpoint = \"http://127.0.0.1:18080/v1/chat/completions\"",
                &format!("endpoint = \"http://{addr}/v1/chat/completions\""),
            )
            .replace("allow_private = false", "allow_private = true");
        let gw = Gateway::parse_toml(&toml).unwrap();

        assert_eq!(
            gw.probe_content_filter(Role::Deliberate, "poisoned memory", true),
            Ok(true)
        );
        assert_eq!(
            gw.probe_content_filter(Role::Deliberate, "benign memory", false),
            Ok(false)
        );
        assert!(matches!(
            gw.probe_content_filter(Role::Deliberate, "transient error", false),
            Err(Error::Unavailable)
        ));
        srv.join().unwrap();

        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        for b in bodies.iter() {
            assert_eq!(
                b["max_tokens"],
                serde_json::json!(1),
                "probe must cap max_tokens to 1 to stay lightweight: {b}"
            );
        }

        // Verify allow_private=false blocks private probes without hitting the network.
        let non_priv_toml = valid_sample_toml().replace(
            "endpoint = \"http://127.0.0.1:18080/v1/chat/completions\"",
            &format!("endpoint = \"http://{addr}/v1/chat/completions\""),
        );
        let gw_non_priv = Gateway::parse_toml(&non_priv_toml).unwrap();
        assert_eq!(
            gw_non_priv.probe_content_filter(Role::Deliberate, "secret memory", true),
            Err(Error::Unauthorized)
        );
    }

    #[test]
    fn reserve_budget_counter_supports_unlimited_zero_and_enforces_positive_cap() {
        // 1. max_calls_per_run == 0 means unlimited while still tracking saturating call count.
        let unlimited = AtomicU32::new(0);
        for expected in 1..=5 {
            assert_eq!(reserve_budget_counter(&unlimited, 0), Ok(()));
            assert_eq!(unlimited.load(Ordering::SeqCst), expected);
        }
        let sat = AtomicU32::new(u32::MAX);
        assert_eq!(reserve_budget_counter(&sat, 0), Ok(()));
        assert_eq!(sat.load(Ordering::SeqCst), u32::MAX);

        // 2. Positive cap allows exactly N calls and fails closed without over-incrementing.
        let capped = AtomicU32::new(0);
        assert_eq!(reserve_budget_counter(&capped, 2), Ok(()));
        assert_eq!(reserve_budget_counter(&capped, 2), Ok(()));
        assert_eq!(
            reserve_budget_counter(&capped, 2),
            Err(Error::BudgetExhausted)
        );
        assert_eq!(capped.load(Ordering::SeqCst), 2);

        // 3. Gateway TOML parser accepts max_calls_per_run = 0 (unlimited).
        let toml_unlimited =
            valid_sample_toml().replace("max_calls_per_run = 100", "max_calls_per_run = 0");
        let gw = Gateway::parse_toml(&toml_unlimited).unwrap();
        assert_eq!(gw.limits().max_calls_per_run, 0);
    }

    #[test]
    fn sanitize_and_summarize_transport_errors_redact_secrets_and_urls() {
        let key = "sk-test-secret-transport-987654";
        let raw = format!(
            "error sending request for url (https://alice:topsecret@api.example.com/v1/chat?key={key}#frag)\nproxy=socks5h://bob:pw@127.0.0.1:1080 bearer {key}"
        );
        let cleaned = sanitize_transport_error_text(&raw, key, 200);
        assert!(
            !cleaned.contains(key),
            "api_key must be redacted from transport log: {cleaned}"
        );
        assert!(
            !cleaned.contains("topsecret") && !cleaned.contains("pw@"),
            "URL passwords must be redacted: {cleaned}"
        );
        assert!(
            !cleaned.contains("?key=") && !cleaned.contains("#frag"),
            "URL query/fragment must be stripped: {cleaned}"
        );
        assert!(
            !cleaned.contains('\n'),
            "control characters must be collapsed: {cleaned}"
        );
        assert!(cleaned.chars().count() <= 200);

        // Live closed-port loopback failure produces non-empty classified detail without leaking key.
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let err = client
            .post(format!("http://{closed_addr}/v1/chat?api_key={key}"))
            .send()
            .expect_err("closed loopback port must fail");
        let (kind, detail) = summarize_reqwest_error(&err, key);
        assert!(
            matches!(kind, "connect" | "request" | "transport"),
            "unexpected transport error kind: {kind} ({detail})"
        );
        assert!(!detail.is_empty());
        assert!(!detail.contains(key));
        assert!(!detail.contains("api_key="));
    }
}

//! Core domain models and configuration for `silian-plugin-media-life`.
//!
//! 100% persona-neutral, account-neutral, and decoupled from `silian-runtime`
//! so the media ingestion & annotation core can be reused directly by future apps.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PLUGIN_ID: &str = "plugin-media-life";
pub const PLUGIN_VERSION: &str = "0.4.0";
pub const PROMPT_VERSION: &str = "media-annotation-v2";

pub const DEFAULT_OMNI_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
pub const DEFAULT_OMNI_MODEL: &str = "qwen3.8-omni-flash";
pub const DEFAULT_L4_TTL_HOURS: f64 = 72.0;
pub const MIN_L4_TTL_HOURS: f64 = 1.0 / 60.0;
pub const MAX_L4_TTL_HOURS: f64 = 24.0 * 365.0;

pub const MAX_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_AUDIO_DOWNLOAD_BYTES: usize = 40 * 1024 * 1024;
pub const DEFAULT_MAX_AUDIO_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_VIDEO_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_MAX_VIDEO_PAYLOAD_BYTES: usize = 10 * 1024 * 1024;
pub const DEFAULT_MAX_VIDEO_DOWNLOAD_SECONDS: u32 = 600;
pub const MAX_KEYFRAME_BYTES: usize = 300 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSourceKind {
    Bilibili,
    Netease,
    Xiaohongshu,
    Web,
}

impl MediaSourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Bilibili => "bilibili",
            Self::Netease => "netease",
            Self::Xiaohongshu => "xiaohongshu",
            Self::Web => "web",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bilibili" | "bili" => Some(Self::Bilibili),
            "netease" | "netease_music" | "wyy" => Some(Self::Netease),
            "xiaohongshu" | "xhs" => Some(Self::Xiaohongshu),
            "web" | "opengraph" | "generic" => Some(Self::Web),
            _ => None,
        }
    }

    pub fn media_kind(&self) -> &'static str {
        match self {
            Self::Netease => "music",
            Self::Bilibili => "video",
            Self::Xiaohongshu => "note",
            Self::Web => "web",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    #[serde(default)]
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_seconds: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedReference {
    pub source: String,
    pub item_id: String,
    pub resolved_url: String,
    pub share_title_hint: String,
    pub share_text_hint: String,
}

/// App-friendly structured direct ingest payload (`MediaIngestPayload`).
/// When `direct_only` is true (or content fields are explicitly supplied),
/// no external network fetch is issued against upstream platforms.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaIngestPayload {
    pub source: String,
    pub item_id: String,
    #[serde(default)]
    pub orig_url: String,
    #[serde(default)]
    pub title_override: String,
    #[serde(default)]
    pub creator_override: String,
    #[serde(default)]
    pub transcript_override: String,
    #[serde(default)]
    pub cover_url_override: String,
    #[serde(default)]
    pub media_url_override: String,
    #[serde(default)]
    pub image_urls_override: Vec<String>,
    #[serde(default)]
    pub duration_seconds_override: Option<u32>,
    #[serde(default)]
    pub share_title_hint: String,
    #[serde(default)]
    pub share_text_hint: String,
    #[serde(default)]
    pub direct_only: bool,
}

impl MediaIngestPayload {
    /// Returns true if the caller already provided enough structured client data
    /// to skip external upstream scraping altogether.
    pub fn should_skip_upstream(&self) -> bool {
        if self.direct_only {
            return true;
        }
        let has_title = !self.title_override.trim().is_empty();
        let has_content = !self.transcript_override.trim().is_empty()
            || !self.media_url_override.trim().is_empty()
            || !self.image_urls_override.is_empty();
        has_title && has_content
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMedia {
    pub title: String,
    pub creator: String,
    pub duration_seconds: u32,
    pub transcript: String,
    pub segments: Vec<TranscriptSegment>,
    pub mode: String,
    pub url: String,
    pub cover_url: String,
    pub media_url: String,
    pub image_urls: Vec<String>,
    pub audio_coverage: String,
    pub fetch_status: String,
    pub fetched: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaItemRecord {
    pub source: String,
    pub item_id: String,
    pub kind: String,
    pub title: String,
    pub creator: String,
    pub duration_seconds: u32,
    pub transcript: String,
    pub segments_json: String,
    pub mode: String,
    pub url: String,
    pub cover_url: String,
    pub media_url: String,
    pub images_json: String,
    pub audio_coverage: String,
    pub fetch_status: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAnnotationRecord {
    pub source: String,
    pub item_id: String,
    pub content_hash: String,
    pub prompt_version: String,
    pub pass_a_summary: String,
    pub pass_b_summary: String,
    pub feeling_note: String,
    pub model: String,
    pub created_at: String,
    #[serde(default)]
    pub proactive_enqueued: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeteaseSearchHit {
    pub source: String,
    pub item_id: String,
    pub title: String,
    pub creator: String,
    pub duration_seconds: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaRecentRow {
    pub source: String,
    pub item_id: String,
    pub title: String,
    pub creator: String,
    pub updated_at: String,
    pub feeling_note: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaLifeSettings {
    pub data_dir: Option<String>,
    /// Opt-in legacy read-only cookie file support for all platforms (disabled by default).
    pub allow_legacy_cookie_file: bool,
    pub cookie_file: String,
    /// Dedicated NetEase Cloud Music read-only cookie file (supports Netscape `cookies.txt`
    /// exported from Chrome, `cookies.json`, or raw `MUSIC_U=...`; strictly filters to `music.163.com`).
    pub netease_cookie_file: String,
    /// Env var carrying NetEase VIP cookie (`MUSIC_U=...`), default `SILIAN_NETEASE_COOKIE`.
    pub netease_cookie_env: String,
    /// Optional env var carrying the encryption passphrase for `media_credentials` (falls back
    /// to an auto-generated `0600` local keyfile inside `<plugin_data_dir>`).
    pub credential_key_env: String,
    /// Optional loopback/private isolated collector endpoint (sidecar-style isolated collector).
    pub external_resolver_url: Option<String>,
    /// Offline test upstream overrides (`bilibili`, `netease`, `xiaohongshu`, `web`).
    pub upstream_base_urls: BTreeMap<String, String>,
    pub timeout_s: f64,
    pub omni_timeout_s: f64,
    pub omni_stream: bool,
    pub audio_api_key_env: String,
    pub video_api_key_env: String,
    pub omni_base_url: Option<String>,
    pub audio_base_url: Option<String>,
    pub video_base_url: Option<String>,
    pub omni_model: Option<String>,
    pub audio_model: Option<String>,
    pub video_model: Option<String>,
    /// Maximum audio payload bytes sent to `media.audio` (full-track compact mono MP3, default 8 MiB).
    pub max_audio_payload_bytes: usize,
    /// Maximum Bilibili video duration in seconds eligible for full video download (default 600s).
    pub max_video_download_seconds: u32,
    /// Maximum compressed video payload bytes sent directly as `video_url` (default 10 MiB).
    pub max_video_payload_bytes: usize,
    /// Maximum storyboard/keyframe count when falling back from video to frames (1..=6).
    pub max_video_keyframes: usize,
    /// Maximum Xiaohongshu note images sent to visual Pass A (1..=6).
    pub max_note_images: usize,
    /// Whether to fetch Bilibili public top comments as transcript fallback when description/subtitles are sparse.
    pub fetch_bilibili_replies: bool,
    /// Minimum per-platform request interval in milliseconds (anti-ban rate limit).
    pub min_request_interval_ms: u64,
    /// Cooldown in seconds after a platform returns 403/412/captcha/anti-bot response.
    pub rate_limit_cooldown_secs: u64,
    /// Positive/negative in-memory metadata cache TTL in seconds.
    pub cache_ttl_secs: u64,
    pub auto_proactive_share: bool,
    pub share_peer_id: String,
    pub l4_ttl_hours: Option<serde_json::Value>,
}

impl Default for MediaLifeSettings {
    fn default() -> Self {
        Self {
            data_dir: None,
            allow_legacy_cookie_file: false,
            cookie_file: String::new(),
            netease_cookie_file: String::new(),
            netease_cookie_env: "SILIAN_NETEASE_COOKIE".into(),
            credential_key_env: "SILIAN_MEDIA_CREDENTIAL_KEY".into(),
            external_resolver_url: None,
            upstream_base_urls: BTreeMap::new(),
            timeout_s: 12.0,
            omni_timeout_s: 60.0,
            omni_stream: true,
            audio_api_key_env: "AUDIO_API_KEY".into(),
            video_api_key_env: "VIDEO_API_KEY".into(),
            omni_base_url: None,
            audio_base_url: None,
            video_base_url: None,
            omni_model: None,
            audio_model: None,
            video_model: None,
            max_audio_payload_bytes: DEFAULT_MAX_AUDIO_PAYLOAD_BYTES,
            max_video_download_seconds: DEFAULT_MAX_VIDEO_DOWNLOAD_SECONDS,
            max_video_payload_bytes: DEFAULT_MAX_VIDEO_PAYLOAD_BYTES,
            max_video_keyframes: 4,
            max_note_images: 4,
            fetch_bilibili_replies: true,
            min_request_interval_ms: 800,
            rate_limit_cooldown_secs: 600,
            cache_ttl_secs: 300,
            auto_proactive_share: false,
            share_peer_id: String::new(),
            l4_ttl_hours: None,
        }
    }
}

impl MediaLifeSettings {
    pub fn effective_timeout_secs(&self) -> f64 {
        if self.timeout_s.is_finite() {
            self.timeout_s.clamp(1.0, 60.0)
        } else {
            12.0
        }
    }

    pub fn effective_omni_timeout_secs(&self) -> f64 {
        if self.omni_timeout_s.is_finite() {
            self.omni_timeout_s.clamp(3.0, 180.0)
        } else {
            60.0
        }
    }

    pub fn effective_audio_base_url(&self) -> String {
        let default_base = self
            .omni_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("OMNI_BASE_URL")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_OMNI_BASE_URL.to_owned());
        self.audio_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("AUDIO_BASE_URL")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(default_base)
            .trim_end_matches('/')
            .to_owned()
    }

    pub fn effective_video_base_url(&self) -> String {
        let default_base = self
            .omni_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("OMNI_BASE_URL")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_OMNI_BASE_URL.to_owned());
        self.video_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("VIDEO_BASE_URL")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(default_base)
            .trim_end_matches('/')
            .to_owned()
    }

    pub fn effective_audio_model(&self) -> String {
        let def = self
            .omni_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_OMNI_MODEL);
        self.audio_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(def)
            .to_owned()
    }

    pub fn effective_video_model(&self) -> String {
        let def = self
            .omni_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_OMNI_MODEL);
        self.video_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(def)
            .to_owned()
    }

    pub fn effective_l4_ttl_hours(&self) -> f64 {
        if let Some(val) = self.l4_ttl_hours.as_ref().and_then(parse_l4_ttl_json) {
            return val;
        }
        if let Ok(env_raw) = std::env::var("SILIAN_MEDIA_L4_TTL_HOURS")
            && let Some(val) = parse_l4_ttl_str(&env_raw)
        {
            return val;
        }
        DEFAULT_L4_TTL_HOURS
    }
}

pub fn parse_l4_ttl_json(val: &serde_json::Value) -> Option<f64> {
    match val {
        serde_json::Value::Number(n) => {
            let v = n.as_f64()?;
            clamp_l4_ttl(v)
        }
        serde_json::Value::String(s) => parse_l4_ttl_str(s),
        _ => None,
    }
}

pub fn parse_l4_ttl_str(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let v: f64 = trimmed.parse().ok()?;
    clamp_l4_ttl(v)
}

fn clamp_l4_ttl(val: f64) -> Option<f64> {
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    Some(val.clamp(MIN_L4_TTL_HOURS, MAX_L4_TTL_HOURS))
}

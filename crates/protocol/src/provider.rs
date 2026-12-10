//! Two-layer Provider Hub (`ProviderSource` -> `ModelInstance`), routing slot matrix,
//! global limits, and explicit network proxy DTOs (`v19`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

pub const CURRENT_SCHEMA_VERSION: i64 = 24;
pub const LIMITS_SLOT_KEY: &str = "_limits";
pub const DEFAULT_NO_PROXY: &str = "127.0.0.1,localhost,::1,host.docker.internal";
pub const DEFAULT_TURN_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_MAX_CALLS_PER_TURN: u32 = 12;
/// `0` means unlimited calls (recommended for long-running daemon mode).
pub const DEFAULT_MAX_CALLS_PER_RUN: u32 = 0;

pub const CORE_ROLE_SLOTS: [&str; 5] = [
    "role.deliberate",
    "role.express",
    "role.review",
    "role.reflect",
    "role.summarize",
];

pub const AUX_SLOTS: [&str; 4] = [
    "aux.vision",
    "aux.embedding",
    "aux.rerank",
    "aux.web_search",
];

pub const MEDIA_SLOTS: [&str; 4] = [
    "plugin.image_gen",
    "media.omni",
    "media.audio",
    "media.video",
];

pub const TEXT_SUBTASK_SLOTS: [&str; 10] = [
    "life.diary",
    "life.intentions",
    "life.meal_taste",
    "life.meal_parse",
    "life.persona_evolve",
    "divination.interpret",
    "media.annotate",
    "draw.scene_expand",
    "social_feed.draft",
    "social_feed.review",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    OpenaiCompatible,
    RerankHttp,
    SearchDeepseek,
    MinimaxImage,
    OpenaiImage,
    GeminiCompatible,
}

impl ProviderProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenaiCompatible => "openai_compatible",
            Self::RerankHttp => "rerank_http",
            Self::SearchDeepseek => "search_deepseek",
            Self::MinimaxImage => "minimax_image",
            Self::OpenaiImage => "openai_image",
            Self::GeminiCompatible => "gemini_compatible",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "openai_compatible" => Some(Self::OpenaiCompatible),
            "rerank_http" => Some(Self::RerankHttp),
            "search_deepseek" => Some(Self::SearchDeepseek),
            "minimax_image" => Some(Self::MinimaxImage),
            "openai_image" => Some(Self::OpenaiImage),
            "gemini_compatible" => Some(Self::GeminiCompatible),
            _ => None,
        }
    }

    pub fn supports_capability(self, cap: ModelCapability) -> bool {
        match self {
            Self::OpenaiCompatible => matches!(
                cap,
                ModelCapability::Chat
                    | ModelCapability::Vision
                    | ModelCapability::Embedding
                    | ModelCapability::Omni
                    | ModelCapability::Audio
                    | ModelCapability::Video
                    | ModelCapability::ImageGen
            ),
            Self::RerankHttp => matches!(cap, ModelCapability::Rerank),
            Self::SearchDeepseek => matches!(cap, ModelCapability::WebSearch),
            Self::MinimaxImage | Self::OpenaiImage => matches!(cap, ModelCapability::ImageGen),
            Self::GeminiCompatible => matches!(
                cap,
                ModelCapability::Chat
                    | ModelCapability::Vision
                    | ModelCapability::Omni
                    | ModelCapability::ImageGen
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    Chat,
    Vision,
    Embedding,
    Rerank,
    WebSearch,
    ImageGen,
    Omni,
    Audio,
    Video,
}

impl ModelCapability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Vision => "vision",
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
            Self::WebSearch => "web_search",
            Self::ImageGen => "image_gen",
            Self::Omni => "omni",
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "chat" => Some(Self::Chat),
            "vision" => Some(Self::Vision),
            "embedding" => Some(Self::Embedding),
            "rerank" => Some(Self::Rerank),
            "web_search" => Some(Self::WebSearch),
            "image_gen" => Some(Self::ImageGen),
            "omni" => Some(Self::Omni),
            "audio" => Some(Self::Audio),
            "video" => Some(Self::Video),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    None,
    EnvRef,
    Encrypted,
}

impl AuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::EnvRef => "env_ref",
            Self::Encrypted => "encrypted",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "none" => Some(Self::None),
            "env_ref" => Some(Self::EnvRef),
            "encrypted" => Some(Self::Encrypted),
            _ => None,
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    #[default]
    Inherit,
    Direct,
    Env,
    Explicit,
}

impl ProxyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Direct => "direct",
            Self::Env => "env",
            Self::Explicit => "explicit",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "inherit" => Some(Self::Inherit),
            "direct" => Some(Self::Direct),
            "env" => Some(Self::Env),
            "explicit" => Some(Self::Explicit),
            _ => None,
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum GlobalProxyMode {
    #[default]
    Direct,
    Env,
    Explicit,
}

impl GlobalProxyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Env => "env",
            Self::Explicit => "explicit",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "direct" => Some(Self::Direct),
            "env" => Some(Self::Env),
            "explicit" => Some(Self::Explicit),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotBindingMode {
    Explicit,
    Inherit,
    Disabled,
}

impl SlotBindingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Inherit => "inherit",
            Self::Disabled => "disabled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "explicit" => Some(Self::Explicit),
            "inherit" => Some(Self::Inherit),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretStatus {
    Ok,
    None,
    EnvMissing,
    KeyUnavailable,
}

impl SecretStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::None => "none",
            Self::EnvMissing => "env_missing",
            Self::KeyUnavailable => "key_unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotMeta {
    pub slot_key: &'static str,
    pub required_core: bool,
    pub allow_disabled: bool,
    pub default_mode: SlotBindingMode,
    pub inherit_target: Option<&'static str>,
    pub allowed_capabilities: &'static [ModelCapability],
}

impl SlotMeta {
    pub fn accepts_capability(&self, cap: ModelCapability) -> bool {
        self.allowed_capabilities.contains(&cap)
    }
}

const CAP_CHAT: &[ModelCapability] = &[ModelCapability::Chat];
const CAP_VISION: &[ModelCapability] = &[ModelCapability::Vision, ModelCapability::Omni];
const CAP_EMBEDDING: &[ModelCapability] = &[ModelCapability::Embedding];
const CAP_RERANK: &[ModelCapability] = &[ModelCapability::Rerank];
const CAP_SEARCH: &[ModelCapability] = &[ModelCapability::WebSearch];
const CAP_IMAGE_GEN: &[ModelCapability] = &[ModelCapability::ImageGen];
const CAP_OMNI: &[ModelCapability] = &[ModelCapability::Omni];
const CAP_AUDIO: &[ModelCapability] = &[ModelCapability::Audio, ModelCapability::Omni];
const CAP_VIDEO: &[ModelCapability] = &[ModelCapability::Video, ModelCapability::Omni];

pub fn all_slot_metas() -> &'static [SlotMeta] {
    static ALL: [SlotMeta; 23] = [
        // A. 5 core cognitive roles
        SlotMeta {
            slot_key: "role.deliberate",
            required_core: true,
            allow_disabled: false,
            default_mode: SlotBindingMode::Explicit,
            inherit_target: None,
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "role.express",
            required_core: true,
            allow_disabled: false,
            default_mode: SlotBindingMode::Explicit,
            inherit_target: None,
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "role.review",
            required_core: true,
            allow_disabled: false,
            default_mode: SlotBindingMode::Explicit,
            inherit_target: None,
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "role.reflect",
            required_core: true,
            allow_disabled: false,
            default_mode: SlotBindingMode::Explicit,
            inherit_target: None,
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "role.summarize",
            required_core: true,
            allow_disabled: false,
            default_mode: SlotBindingMode::Explicit,
            inherit_target: None,
            allowed_capabilities: CAP_CHAT,
        },
        // B. 4 core auxiliary capabilities
        SlotMeta {
            slot_key: "aux.vision",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Disabled,
            inherit_target: None,
            allowed_capabilities: CAP_VISION,
        },
        SlotMeta {
            slot_key: "aux.embedding",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Disabled,
            inherit_target: None,
            allowed_capabilities: CAP_EMBEDDING,
        },
        SlotMeta {
            slot_key: "aux.rerank",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Disabled,
            inherit_target: None,
            allowed_capabilities: CAP_RERANK,
        },
        SlotMeta {
            slot_key: "aux.web_search",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Disabled,
            inherit_target: None,
            allowed_capabilities: CAP_SEARCH,
        },
        // C. Plugin multimodal slots
        SlotMeta {
            slot_key: "plugin.image_gen",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Disabled,
            inherit_target: None,
            allowed_capabilities: CAP_IMAGE_GEN,
        },
        SlotMeta {
            slot_key: "media.omni",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Disabled,
            inherit_target: None,
            allowed_capabilities: CAP_OMNI,
        },
        SlotMeta {
            slot_key: "media.audio",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("media.omni"),
            allowed_capabilities: CAP_AUDIO,
        },
        SlotMeta {
            slot_key: "media.video",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("media.omni"),
            allowed_capabilities: CAP_VIDEO,
        },
        // D. Plugin & life text subtasks
        SlotMeta {
            slot_key: "life.diary",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.summarize"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "life.intentions",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.summarize"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "life.meal_taste",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.summarize"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "life.meal_parse",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.summarize"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "life.persona_evolve",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.reflect"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "divination.interpret",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.summarize"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "media.annotate",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.summarize"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "draw.scene_expand",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.summarize"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "social_feed.draft",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.express"),
            allowed_capabilities: CAP_CHAT,
        },
        SlotMeta {
            slot_key: "social_feed.review",
            required_core: false,
            allow_disabled: true,
            default_mode: SlotBindingMode::Inherit,
            inherit_target: Some("role.review"),
            allowed_capabilities: CAP_CHAT,
        },
    ];
    &ALL
}

pub fn slot_meta(slot_key: &str) -> Option<SlotMeta> {
    all_slot_metas()
        .iter()
        .copied()
        .find(|m| m.slot_key == slot_key)
}

/// Sanitized provider source view exposed via Admin API (never contains plaintext or ciphertext keys).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSourceView {
    pub source_id: String,
    pub display_name: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub auth_mode: AuthMode,
    pub api_key_env: String,
    pub api_key_hint: String,
    pub secret_status: SecretStatus,
    pub proxy_mode: ProxyMode,
    pub proxy_url: String,
    pub allow_private_endpoint: bool,
    pub allow_private_data: bool,
    pub default_timeout_ms: u64,
    pub custom_headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Request payload for creating or updating a provider source.
#[derive(Clone, Serialize, Deserialize)]
pub struct ProviderSourceUpsertReq {
    #[serde(default)]
    pub source_id: Option<String>,
    pub display_name: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub auth_mode: AuthMode,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub proxy_mode: ProxyMode,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub allow_private_endpoint: bool,
    #[serde(default)]
    pub allow_private_data: bool,
    #[serde(default)]
    pub default_timeout_ms: Option<u64>,
    #[serde(default)]
    pub custom_headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl fmt::Debug for ProviderSourceUpsertReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderSourceUpsertReq")
            .field("source_id", &self.source_id)
            .field("display_name", &self.display_name)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("auth_mode", &self.auth_mode)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("proxy_mode", &self.proxy_mode)
            .field("allow_private_endpoint", &self.allow_private_endpoint)
            .field("allow_private_data", &self.allow_private_data)
            .field("default_timeout_ms", &self.default_timeout_ms)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// Model instance view exposed via Admin API.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelInstanceView {
    pub model_id: String,
    pub source_id: String,
    pub display_name: String,
    pub remote_model: String,
    pub capability: ModelCapability,
    pub max_context_tokens: u32,
    pub max_output_tokens: u32,
    pub embedding_dimension: usize,
    pub default_params: Value,
    pub enabled: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Request payload for creating or updating a model instance.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelInstanceUpsertReq {
    #[serde(default)]
    pub model_id: Option<String>,
    pub source_id: String,
    pub display_name: String,
    pub remote_model: String,
    pub capability: ModelCapability,
    #[serde(default)]
    pub max_context_tokens: Option<u32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub embedding_dimension: Option<usize>,
    #[serde(default)]
    pub default_params: Option<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Routing slot view exposed via Admin API.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoutingSlotView {
    pub slot_key: String,
    pub binding_mode: SlotBindingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_target: Option<String>,
    pub overrides: Value,
    pub updated_at_ms: i64,
    pub updated_by: String,
}

/// Single routing slot entry in `PUT /api/admin/providers/routing`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutingSlotPatch {
    pub slot_key: String,
    pub binding_mode: SlotBindingMode,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub overrides: Option<Value>,
}

/// Global model invocation limits stored under `slot_key = '_limits'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalLimitsDto {
    pub turn_timeout_ms: u64,
    pub max_calls_per_turn: u32,
    pub max_calls_per_run: u32,
}

impl Default for GlobalLimitsDto {
    fn default() -> Self {
        Self {
            turn_timeout_ms: DEFAULT_TURN_TIMEOUT_MS,
            max_calls_per_turn: DEFAULT_MAX_CALLS_PER_TURN,
            max_calls_per_run: DEFAULT_MAX_CALLS_PER_RUN,
        }
    }
}

/// Batch routing & limits update payload.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RoutingUpdateReq {
    #[serde(default)]
    pub slots: Vec<RoutingSlotPatch>,
    #[serde(default)]
    pub limits: Option<GlobalLimitsDto>,
}

/// Global network proxy configuration (`network_proxy_config`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkProxyConfigDto {
    #[serde(default)]
    pub default_proxy_mode: GlobalProxyMode,
    #[serde(default)]
    pub default_proxy_url: String,
    #[serde(default = "default_no_proxy_string")]
    pub no_proxy: String,
    #[serde(default = "default_true_flag")]
    pub sidecar_forward_env: bool,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub updated_by: String,
}

fn default_no_proxy_string() -> String {
    DEFAULT_NO_PROXY.to_owned()
}

fn default_true_flag() -> bool {
    true
}

impl Default for NetworkProxyConfigDto {
    fn default() -> Self {
        Self {
            default_proxy_mode: GlobalProxyMode::Direct,
            default_proxy_url: String::new(),
            no_proxy: DEFAULT_NO_PROXY.to_owned(),
            sidecar_forward_env: true,
            updated_at_ms: 0,
            updated_by: "default".to_owned(),
        }
    }
}

impl From<&NetworkProxyConfigDto> for silian_channel_api::ChannelProxyConfig {
    fn from(cfg: &NetworkProxyConfigDto) -> Self {
        Self {
            default_proxy_mode: cfg.default_proxy_mode.as_str().to_owned(),
            default_proxy_url: cfg.default_proxy_url.clone(),
            no_proxy: cfg.no_proxy.clone(),
        }
    }
}

impl From<&silian_channel_api::ChannelProxyConfig> for NetworkProxyConfigDto {
    fn from(cfg: &silian_channel_api::ChannelProxyConfig) -> Self {
        Self {
            default_proxy_mode: GlobalProxyMode::parse(&cfg.default_proxy_mode)
                .unwrap_or(GlobalProxyMode::Direct),
            default_proxy_url: cfg.default_proxy_url.clone(),
            no_proxy: if cfg.no_proxy.trim().is_empty() {
                DEFAULT_NO_PROXY.to_owned()
            } else {
                cfg.no_proxy.clone()
            },
            sidecar_forward_env: true,
            updated_at_ms: 0,
            updated_by: "channel".to_owned(),
        }
    }
}

/// Connectivity test request supporting either saved IDs or unsaved form drafts.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ProviderTestReq {
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub draft_source: Option<ProviderSourceUpsertReq>,
    #[serde(default)]
    pub draft_model: Option<ModelInstanceUpsertReq>,
    #[serde(default)]
    pub allow_paid_probe: bool,
}

impl fmt::Debug for ProviderTestReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderTestReq")
            .field("source_id", &self.source_id)
            .field("model_id", &self.model_id)
            .field("draft_source", &self.draft_source)
            .field("draft_model", &self.draft_model)
            .field("allow_paid_probe", &self.allow_paid_probe)
            .finish()
    }
}

/// Sanitized connectivity probe response (zero secrets).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderTestResp {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    pub proxy_used: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<String>,
}

/// Readiness & degraded state summary for `/healthz` and WebUI setup banner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubHealthSummary {
    pub schema_version: i64,
    pub providers_configured: bool,
    pub ready_for_chat: bool,
    pub degraded: bool,
    pub master_key_status: String,
    pub degraded_reasons: Vec<String>,
}

impl Default for HubHealthSummary {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            providers_configured: false,
            ready_for_chat: false,
            degraded: false,
            master_key_status: "ok".to_owned(),
            degraded_reasons: vec!["core_roles_unconfigured".to_owned()],
        }
    }
}

/// Combined response for `GET /api/admin/providers/overview`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProvidersOverviewResp {
    pub health: HubHealthSummary,
    pub sources: Vec<ProviderSourceView>,
    pub models: Vec<ModelInstanceView>,
    pub routing: Vec<RoutingSlotView>,
    pub limits: GlobalLimitsDto,
    #[serde(default)]
    pub calls_used: u32,
    pub network: NetworkProxyConfigDto,
}

/// Persistence record for `provider_sources` (contains ciphertext/nonce, never plaintext).
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderSourceRow {
    pub source_id: String,
    pub display_name: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub auth_mode: AuthMode,
    pub api_key_env: String,
    pub api_key_ciphertext: Option<Vec<u8>>,
    pub api_key_nonce: Option<Vec<u8>>,
    pub api_key_hint: String,
    pub proxy_mode: ProxyMode,
    pub proxy_url: String,
    pub allow_private_endpoint: bool,
    pub allow_private_data: bool,
    pub default_timeout_ms: u64,
    pub custom_headers_json: String,
    pub enabled: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl fmt::Debug for ProviderSourceRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderSourceRow")
            .field("source_id", &self.source_id)
            .field("display_name", &self.display_name)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("auth_mode", &self.auth_mode)
            .field("api_key_env", &self.api_key_env)
            .field("api_key_hint", &self.api_key_hint)
            .field(
                "has_ciphertext",
                &self
                    .api_key_ciphertext
                    .as_ref()
                    .is_some_and(|b| !b.is_empty()),
            )
            .field("proxy_mode", &self.proxy_mode)
            .field("allow_private_endpoint", &self.allow_private_endpoint)
            .field("allow_private_data", &self.allow_private_data)
            .field("default_timeout_ms", &self.default_timeout_ms)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// Persistence record for `model_instances`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInstanceRow {
    pub model_id: String,
    pub source_id: String,
    pub display_name: String,
    pub remote_model: String,
    pub capability: ModelCapability,
    pub max_context_tokens: u32,
    pub max_output_tokens: u32,
    pub embedding_dimension: usize,
    pub default_params_json: String,
    pub enabled: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Persistence record for `model_routing_slots`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRoutingSlotRow {
    pub slot_key: String,
    pub binding_mode: SlotBindingMode,
    pub model_id: Option<String>,
    pub overrides_json: String,
    pub updated_at_ms: i64,
    pub updated_by: String,
}

/// Full in-memory snapshot of the 4 authoritative `v19` provider/network tables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderStoreState {
    pub sources: Vec<ProviderSourceRow>,
    pub models: Vec<ModelInstanceRow>,
    pub routing: Vec<ModelRoutingSlotRow>,
    pub network: NetworkProxyConfigDto,
}

/// Validate a `source_id` or `model_id` identifier (`[a-zA-Z0-9._-]{1,64}`).
pub fn is_valid_provider_identifier(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 64 || s != raw {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && !s.starts_with('.')
        && !s.starts_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_catalog_covers_all_23_slots_and_capabilities() {
        assert_eq!(all_slot_metas().len(), 23);
        for core in CORE_ROLE_SLOTS {
            let m = slot_meta(core).unwrap();
            assert!(m.required_core);
            assert!(!m.allow_disabled);
            assert!(m.accepts_capability(ModelCapability::Chat));
            assert!(!m.accepts_capability(ModelCapability::ImageGen));
        }
        let audio = slot_meta("media.audio").unwrap();
        assert_eq!(audio.inherit_target, Some("media.omni"));
        assert!(audio.accepts_capability(ModelCapability::Audio));
        assert!(audio.accepts_capability(ModelCapability::Omni));
        assert_eq!(
            slot_meta("social_feed.draft").unwrap().inherit_target,
            Some("role.express")
        );
        assert_eq!(
            slot_meta("social_feed.review").unwrap().inherit_target,
            Some("role.review")
        );
        assert_eq!(
            slot_meta("life.diary").unwrap().inherit_target,
            Some("role.summarize")
        );
        assert_eq!(
            slot_meta("life.persona_evolve").unwrap().inherit_target,
            Some("role.reflect")
        );
        assert!(ProviderProtocol::OpenaiCompatible.supports_capability(ModelCapability::Chat));
        assert!(ProviderProtocol::MinimaxImage.supports_capability(ModelCapability::ImageGen));
        assert!(!ProviderProtocol::MinimaxImage.supports_capability(ModelCapability::Chat));
    }
}

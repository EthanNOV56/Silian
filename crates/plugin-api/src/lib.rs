//! Lightweight, persona-neutral plugin SDK & extended MCP JSON-RPC 2.0 contract (`v17`).
//!
//! Supports two complementary integration modes without unstable `cdylib` ABI:
//! 1. **Compile-time Rust `NativePlugin`** (zero-overhead in-process plugins, e.g. `plugin-meme`, `plugin-draw`).
//! 2. **Out-of-process extended MCP Sidecar** (`managed_stdio`, `managed_uds`, `external_uds`, `external_http`).

pub mod mcp;
pub mod mcp_server;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use silian_protocol::{
    ExternalActivityLockReq, OutboundSegment, ProactiveCandidateCreateReq, ToolSpec,
};
pub use silian_protocol::{KbConfidence, KbNoteDto, KbNoteRevisionDto, KbSearchHit, KbUpsertReq};
use std::fmt;
use std::sync::Arc;

/// Standardized plugin execution error classification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum PluginError {
    InvalidArgs(String),
    Forbidden(String),
    NotSupported(String),
    Timeout(String),
    Transport(String),
    Execution(String),
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgs(m) => write!(f, "invalid_args: {m}"),
            Self::Forbidden(m) => write!(f, "forbidden: {m}"),
            Self::NotSupported(m) => write!(f, "not_supported: {m}"),
            Self::Timeout(m) => write!(f, "timeout: {m}"),
            Self::Transport(m) => write!(f, "transport: {m}"),
            Self::Execution(m) => write!(f, "execution: {m}"),
        }
    }
}

impl std::error::Error for PluginError {}

/// Static metadata declared by a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub version: String,
    pub display_name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_feature: Option<String>,
}

/// Plugin health probe result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHealth {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl PluginHealth {
    pub fn healthy() -> Self {
        Self {
            ok: true,
            detail: None,
        }
    }
    pub fn unhealthy(detail: impl Into<String>) -> Self {
        Self {
            ok: false,
            detail: Some(detail.into()),
        }
    }
}

/// Slash command declaration registered dynamically by a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandSpec {
    /// Primary trigger name (normalized to start with `/`, e.g. `/draw`).
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub owner_only: bool,
    #[serde(default)]
    pub private_only: bool,
    #[serde(default)]
    pub group_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_feature: Option<String>,
}

impl PluginCommandSpec {
    /// Normalize a command trigger name to canonical `/lowercase_or_unicode` form.
    pub fn normalize_trigger(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let body = trimmed.trim_start_matches('/');
        if body.is_empty() || body.chars().count() > 32 {
            return None;
        }
        Some(format!("/{}", body.to_lowercase()))
    }
}

/// Default Asia/Shanghai timezone offset (+08:00), used only when a legacy caller omits `tz_offset_ms`.
pub const DEFAULT_TZ_OFFSET_MS: i64 = 28_800_000;

pub fn default_tz_offset_ms() -> i64 {
    DEFAULT_TZ_OFFSET_MS
}

/// Structured `@mention` entry passed to a plugin slash command when present in group messages.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandMention {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub at_all: bool,
    #[serde(default)]
    pub unresolved: bool,
}

/// Request delivered to a plugin when one of its slash commands matches an inbound message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandRequest {
    pub command: String,
    pub args: String,
    pub conversation: String,
    pub audience_kind: String,
    pub actor: String,
    pub person_id: String,
    pub is_owner: bool,
    pub now_ms: i64,
    #[serde(default = "default_tz_offset_ms")]
    pub tz_offset_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<PluginCommandMention>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_roster: Vec<(String, String)>,
}

/// Result returned by a plugin command handler.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandResponse {
    pub handled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_text: Option<String>,
    #[serde(default)]
    pub outbound_segments: Vec<OutboundSegment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_reason: Option<String>,
}

impl PluginCommandResponse {
    pub fn unhandled() -> Self {
        Self::default()
    }
    pub fn text(reply: impl Into<String>) -> Self {
        Self {
            handled: true,
            reply_text: Some(reply.into()),
            outbound_segments: Vec::new(),
            audit_reason: None,
        }
    }
    pub fn segments(segments: Vec<OutboundSegment>) -> Self {
        Self {
            handled: true,
            reply_text: None,
            outbound_segments: segments,
            audit_reason: None,
        }
    }
}

/// Request delivered to a plugin's read-only L4 situational context hook.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginContextHookRequest {
    pub conversation: String,
    pub audience_kind: String,
    pub actor: String,
    pub person_id: String,
    pub is_owner: bool,
    pub presented_preview: String,
    pub now_ms: i64,
    #[serde(default = "default_tz_offset_ms")]
    pub tz_offset_ms: i64,
}

/// Read-only L4 situational snippets returned by a plugin (strictly bounded by host).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginContextHookResponse {
    #[serde(default)]
    pub snippets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_kb_namespaces: Vec<String>,
}

/// Request delivered to a plugin's tool handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginToolCallRequest {
    pub tool_name: String,
    pub arguments: Value,
    pub conversation: String,
    pub audience_kind: String,
    pub actor: String,
    pub person_id: String,
    pub is_owner: bool,
    pub now_ms: i64,
    #[serde(default = "default_tz_offset_ms")]
    pub tz_offset_ms: i64,
    pub timeout_ms: u64,
}

/// Structured fact returned alongside a plugin tool result so Express can ground claims cleanly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginToolFact {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Result returned by a plugin tool handler.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginToolCallResponse {
    #[serde(default)]
    pub is_error: bool,
    pub text: String,
    #[serde(default)]
    pub disclosable_facts: Vec<PluginToolFact>,
    #[serde(default)]
    pub outbound_segments: Vec<OutboundSegment>,
    #[serde(default)]
    pub result_hosts: Vec<String>,
}

/// Read-only snapshot of Silian's live presence and life state exposed via `host/presence`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPresenceSnapshot {
    pub presence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_external_lock: Option<String>,
    pub now_ms: i64,
    #[serde(default = "default_tz_offset_ms")]
    pub tz_offset_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_indoor: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weather_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lighting_band: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_hour: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_summary: Option<String>,
}

/// Structured visual reference asset descriptor exposed to native drawing plugins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginVisualReference {
    pub asset_id: String,
    pub category: String,
    #[serde(default)]
    pub variant: String,
    pub display_name: String,
    #[serde(default)]
    pub caption_template: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub priority: i32,
    pub mime_type: String,
    pub file_path: String,
}

/// Request sent by a plugin via `host/evolution/evidence` to contribute self-experience
/// evidence for autonomous Living Self persona evolution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEvolutionEvidenceReq {
    #[serde(default = "default_evolution_source_kind")]
    pub source_kind: String,
    #[serde(default)]
    pub source_ref: String,
    pub content: String,
    #[serde(default)]
    pub now_ms: Option<i64>,
}

fn default_evolution_source_kind() -> String {
    "media_life".into()
}

/// Neutral LLM completion request issued by a plugin via `host/llm/complete`.
/// API keys NEVER leave the Silian host process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLlmRequest {
    pub system_prompt: String,
    pub user_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub contains_private_data: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
}

/// Neutral LLM completion response returned to the plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLlmResponse {
    pub text: String,
    pub model: String,
}

/// Multimodal media item attached to `host/media/complete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMediaInput {
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64_data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
}

/// Multimodal completion request issued by a plugin via `host/media/complete`.
/// All HTTP requests and API keys stay strictly inside the Rust host process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginMediaRequest {
    pub slot: String,
    #[serde(default)]
    pub system_prompt: String,
    pub user_prompt: String,
    #[serde(default)]
    pub media_items: Vec<PluginMediaInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub contains_private_data: bool,
}

/// Multimodal completion response returned to the plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMediaResponse {
    pub text: String,
    pub model: String,
    pub slot: String,
}

/// Host-routed image generation request for native drawing plugins (`plugin.image_gen` slot).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginImageGenRequest {
    pub prompt: String,
    pub aspect_ratio: String,
    pub area: String,
    #[serde(default)]
    pub highspeed: bool,
    #[serde(default)]
    pub reference_data_uris: Vec<String>,
    #[serde(default)]
    pub contains_private_data: bool,
}

/// Host-routed image generation result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginImageGenResponse {
    pub image_bytes: Vec<u8>,
    pub model: String,
    #[serde(default)]
    pub revised_prompt: String,
    #[serde(default)]
    pub size: String,
}

/// Read-only inbound media metadata scoped strictly to a single conversation (`host/media/recent`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInboundMediaItem {
    pub media_id: String,
    pub message_id: String,
    pub conversation: String,
    pub audience_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default)]
    pub is_sticker: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_text: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mood: Option<String>,
    pub created_at: i64,
}

/// Inbound external chat message delivered by a plugin via `host/chat/inbound`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInboundChatReq {
    /// External session surface identifier (mapped by host to `plugin:<plugin_id>:<surface_id>`).
    pub surface_id: String,
    /// Sender display/player name (already authenticated by the plugin's allowlist/owner check).
    pub sender_name: String,
    /// Whether the sender has been verified as the owner.
    pub is_owner: bool,
    /// Plaintext message body (<= 512 chars).
    pub text: String,
    pub now_ms: i64,
    #[serde(default = "default_tz_offset_ms")]
    pub tz_offset_ms: i64,
}

/// Reply returned by the host for a `host/chat/inbound` request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInboundChatResp {
    pub replied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppression_reason: Option<String>,
}

/// Full knowledge base read result returned by `host/kb/read`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginKbReadResp {
    #[serde(default)]
    pub note: Option<KbNoteDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_markdown: Option<String>,
}

/// Host callback port implemented by `silian-runtime`.
/// Every method enforces per-plugin `allowed_host_caps` before performing any action.
pub trait PluginHost: Send + Sync {
    fn get_presence(
        &self,
        plugin_id: &str,
        now_ms: i64,
    ) -> Result<PluginPresenceSnapshot, PluginError>;

    fn acquire_external_lock(
        &self,
        plugin_id: &str,
        req: &ExternalActivityLockReq,
        now_ms: i64,
    ) -> Result<Value, PluginError>;

    fn release_external_lock(
        &self,
        plugin_id: &str,
        lock_id: &str,
        now_ms: i64,
    ) -> Result<Value, PluginError>;

    fn is_feature_enabled(
        &self,
        plugin_id: &str,
        scope: &str,
        feature: &str,
    ) -> Result<bool, PluginError>;

    fn enqueue_rich_outbound(
        &self,
        plugin_id: &str,
        conversation: &str,
        segments: &[OutboundSegment],
        now_ms: i64,
    ) -> Result<(String, String), PluginError>;

    fn llm_complete(
        &self,
        plugin_id: &str,
        req: &PluginLlmRequest,
        now_ms: i64,
    ) -> Result<PluginLlmResponse, PluginError>;

    fn recent_conversation_media(
        &self,
        _plugin_id: &str,
        _conversation: &str,
        _limit: usize,
        _now_ms: i64,
    ) -> Result<Vec<PluginInboundMediaItem>, PluginError> {
        Err(PluginError::NotSupported(
            "recent_conversation_media is not supported by this host".into(),
        ))
    }

    fn enqueue_proactive_candidate(
        &self,
        _plugin_id: &str,
        _req: &ProactiveCandidateCreateReq,
        _now_ms: i64,
    ) -> Result<Value, PluginError> {
        Err(PluginError::NotSupported(
            "enqueue_proactive_candidate is not supported by this host".into(),
        ))
    }

    fn media_complete(
        &self,
        _plugin_id: &str,
        _req: &PluginMediaRequest,
        _now_ms: i64,
    ) -> Result<PluginMediaResponse, PluginError> {
        Err(PluginError::NotSupported(
            "media_complete is not supported by this host".into(),
        ))
    }

    fn image_generate(
        &self,
        _plugin_id: &str,
        _req: &PluginImageGenRequest,
        _now_ms: i64,
    ) -> Result<PluginImageGenResponse, PluginError> {
        Err(PluginError::NotSupported(
            "image_generate is not supported by this host".into(),
        ))
    }

    fn list_visual_references(
        &self,
        _plugin_id: &str,
    ) -> Result<Vec<PluginVisualReference>, PluginError> {
        Err(PluginError::NotSupported(
            "list_visual_references is not supported by this host".into(),
        ))
    }

    fn record_evolution_evidence(
        &self,
        _plugin_id: &str,
        _req: &PluginEvolutionEvidenceReq,
    ) -> Result<(), PluginError> {
        Err(PluginError::NotSupported(
            "record_evolution_evidence is not supported by this host".into(),
        ))
    }

    fn inbound_chat(
        &self,
        _plugin_id: &str,
        _req: &PluginInboundChatReq,
    ) -> Result<PluginInboundChatResp, PluginError> {
        Err(PluginError::NotSupported(
            "inbound_chat is not supported by this host".into(),
        ))
    }

    fn kb_search(
        &self,
        _plugin_id: &str,
        _namespace: &str,
        _query: Option<&str>,
        _tag: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<KbSearchHit>, PluginError> {
        Err(PluginError::NotSupported(
            "kb_search is not supported by this host".into(),
        ))
    }

    fn kb_read(
        &self,
        _plugin_id: &str,
        _namespace: &str,
        _slug_or_id: &str,
    ) -> Result<Option<KbNoteDto>, PluginError> {
        Err(PluginError::NotSupported(
            "kb_read is not supported by this host".into(),
        ))
    }

    fn kb_read_full(
        &self,
        plugin_id: &str,
        namespace: &str,
        slug_or_id: &str,
    ) -> Result<PluginKbReadResp, PluginError> {
        let note = self.kb_read(plugin_id, namespace, slug_or_id)?;
        Ok(PluginKbReadResp {
            note,
            rules_markdown: None,
        })
    }

    fn kb_upsert(
        &self,
        _plugin_id: &str,
        _req: &KbUpsertReq,
        _now_ms: i64,
    ) -> Result<KbNoteDto, PluginError> {
        Err(PluginError::NotSupported(
            "kb_upsert is not supported by this host".into(),
        ))
    }

    fn kb_delete(
        &self,
        _plugin_id: &str,
        _namespace: &str,
        _slug_or_id: &str,
        _now_ms: i64,
    ) -> Result<bool, PluginError> {
        Err(PluginError::NotSupported(
            "kb_delete is not supported by this host".into(),
        ))
    }

    fn notify_tools_changed(&self, _plugin_id: &str) -> Result<(), PluginError> {
        Err(PluginError::NotSupported(
            "notify_tools_changed is not supported by this host".into(),
        ))
    }
}

/// Lightweight compile-time Rust plugin trait for in-process native plugins.
pub trait NativePlugin: Send + Sync + 'static {
    fn manifest(&self) -> PluginManifest;

    fn init(&self, _settings: &Value) -> Result<(), PluginError> {
        Ok(())
    }

    fn on_host_ready(&self, _host: Arc<dyn PluginHost>) -> Result<(), PluginError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        Ok(())
    }

    fn health(&self) -> PluginHealth {
        PluginHealth::healthy()
    }

    fn tools(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn call_tool(
        &self,
        _host: &dyn PluginHost,
        _req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        Err(PluginError::NotSupported(
            "plugin does not implement tools".into(),
        ))
    }

    fn commands(&self) -> Vec<PluginCommandSpec> {
        Vec::new()
    }

    fn handle_command(
        &self,
        _host: &dyn PluginHost,
        _req: &PluginCommandRequest,
    ) -> Result<PluginCommandResponse, PluginError> {
        Ok(PluginCommandResponse::unhandled())
    }

    fn collect_l4_context(
        &self,
        _host: &dyn PluginHost,
        _req: &PluginContextHookRequest,
    ) -> Result<PluginContextHookResponse, PluginError> {
        Ok(PluginContextHookResponse::default())
    }

    fn active_kb_namespaces(&self, _req: &PluginContextHookRequest) -> Vec<String> {
        Vec::new()
    }

    fn on_tick(&self, _host: &dyn PluginHost, _now_ms: i64) -> Result<(), PluginError> {
        Ok(())
    }
}

/// Sanitize a single L4 snippet returned by a plugin (strip control chars, bound length).
pub fn sanitize_l4_snippet(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .filter(|c| !c.is_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed.chars().take(max_chars).collect();
    Some(truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_trigger_normalization_and_l4_sanitization() {
        assert_eq!(
            PluginCommandSpec::normalize_trigger("Draw"),
            Some("/draw".into())
        );
        assert_eq!(
            PluginCommandSpec::normalize_trigger("/抽签"),
            Some("/抽签".into())
        );
        assert_eq!(PluginCommandSpec::normalize_trigger("  / "), None);
        assert_eq!(PluginCommandSpec::normalize_trigger("/bad cmd"), None);
        assert_eq!(
            sanitize_l4_snippet("  line1\nline2\x00\tline3  ", 64),
            Some("line1 line2 line3".into())
        );
        assert_eq!(sanitize_l4_snippet("   \n\t ", 64), None);
    }
}

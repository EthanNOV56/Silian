//! Unified in-process tool runtime (`Tool` trait, `ToolRegistry`, `CheckAvailabilityTool`,
//! and thin `McpToolAdapter` extension seam).
//! Enforces `SideEffectClass`, `PrivacyGate`, argument bounds, deadline checks, and body-free
//! audit metadata before any external tool I/O leaves the process.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use silian_memory::sha256_hex;
use silian_policy::{ToolDenyReason, check_tool_privacy_gate_with_presented};
pub use silian_protocol::{
    DEFAULT_DEEPSEEK_SEARCH_ENDPOINT, DEFAULT_SEARCH_API_KEY_ENV, SideEffectClass, ToolConfig,
    ToolSpec, ToolWireMode, WebSearchConfig,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use crate::{Calendar, Window};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallProposal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFact {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcomeStatus {
    Ok,
    Empty,
    FilteredEmpty,
    Disabled,
    DeniedFeature,
    DeniedSensitive,
    DeniedMemoryLeak,
    InvalidArgs,
    RateLimited,
    Timeout,
    Deadline,
    AuthError,
    PaymentRequired,
    Forbidden,
    HttpError,
    Malformed,
    NetworkError,
    NotFound,
    ExecutionError,
}

impl ToolOutcomeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Empty => "empty",
            Self::FilteredEmpty => "filtered_empty",
            Self::Disabled => "disabled",
            Self::DeniedFeature => "denied_feature",
            Self::DeniedSensitive => "denied_sensitive",
            Self::DeniedMemoryLeak => "denied_memory_leak",
            Self::InvalidArgs => "invalid_args",
            Self::RateLimited => "rate_limited",
            Self::Timeout => "timeout",
            Self::Deadline => "deadline",
            Self::AuthError => "auth_error",
            Self::PaymentRequired => "payment_required",
            Self::Forbidden => "forbidden",
            Self::HttpError => "http_error",
            Self::Malformed => "malformed",
            Self::NetworkError => "network_error",
            Self::NotFound => "not_found",
            Self::ExecutionError => "execution_error",
        }
    }
}

/// Strictly non-sensitive audit metadata for one tool invocation.
/// NEVER stores raw query text, API keys, full result URLs, or private memory text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolAuditMeta {
    pub provider: Option<String>,
    pub endpoint: Option<String>,
    pub http_status: Option<u16>,
    pub attempts: u32,
    pub result_count: u32,
    pub input_len: usize,
    pub input_sha256: String,
    pub result_hosts: Vec<String>,
    pub reason: Option<String>,
}

/// Persisted record written to SQLite `tool_audits`.
#[derive(Clone, Debug)]
pub struct ToolAuditRecord {
    pub audit_id: String,
    pub turn: String,
    pub attempt: i64,
    pub conversation: String,
    pub audience_kind: String,
    pub person_id: String,
    pub tool_name: String,
    pub side_effect: SideEffectClass,
    pub via: String,
    pub status: ToolOutcomeStatus,
    pub elapsed_ms: i64,
    pub meta: ToolAuditMeta,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub struct ToolOutput {
    pub status: ToolOutcomeStatus,
    pub content: String,
    pub disclosable_facts: Vec<ToolFact>,
    pub availability_update: Option<(Window, bool)>,
    pub audit: ToolAuditMeta,
}

/// Compact view serialized into `DeliberateInput.tool_results` (for JSON tool wire mode).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultView {
    pub tool_call_id: String,
    pub name: String,
    pub status: ToolOutcomeStatus,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fact_ids: Vec<String>,
}

/// Generic conversation-scoped feature gate checker for built-in and dynamic plugin tools.
pub trait FeatureGateChecker {
    fn is_feature_enabled(&self, scope: &str, feature: &str) -> bool;
}

pub struct ToolContext<'a> {
    pub turn_id: &'a str,
    pub attempt: i64,
    pub conversation: &'a str,
    pub audience_kind: &'a str,
    pub person_id: &'a str,
    pub actor: &'a str,
    /// `"tool"` (model-initiated) or `"command"` (`/搜索 <query>`).
    pub via: &'a str,
    pub now_ms: i64,
    pub deadline_ms: i64,
    pub turn_step: usize,
    pub private_memories: &'a [String],
    pub presented_texts: &'a [String],
    pub search_feature_enabled: bool,
    pub feature_checker: Option<&'a dyn FeatureGateChecker>,
    pub calendar: &'a dyn Calendar,
    pub tool_config: &'a ToolConfig,
}

impl<'a> ToolContext<'a> {
    pub fn check_required_feature(&self, feature: Option<&str>) -> bool {
        match feature {
            None => true,
            Some("search") => self.search_feature_enabled,
            Some(feat) => self
                .feature_checker
                .is_none_or(|chk| chk.is_feature_enabled(self.conversation, feat)),
        }
    }
}

/// Unified in-process Tool interface (OpenAI / MCP isomorphic schema + Silian governance).
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn is_available(&self, _ctx: &ToolContext<'_>) -> bool {
        true
    }
    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput;
}

/// Built-in `check_availability` tool replacing the former hardcoded branch in `cognition.rs`.
pub struct CheckAvailabilityTool;

impl Tool for CheckAvailabilityTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "check_availability".into(),
            description:
                "Check whether Silian is free during a proposed UTC millisecond time window.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "resource": { "type": "string", "const": "silian" },
                    "start": { "type": "integer", "description": "Window start UTC epoch ms" },
                    "end": { "type": "integer", "description": "Window end UTC epoch ms" }
                },
                "required": ["resource", "start", "end"],
                "additionalProperties": false
            }),
            side_effect: SideEffectClass::ReadOnlyLocal,
            allow_private_input: false,
            requires_feature: None,
            mcp_server: None,
        }
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        let Ok(window) = serde_json::from_value::<Window>(arguments.clone()) else {
            return ToolOutput {
                status: ToolOutcomeStatus::InvalidArgs,
                content: json!({"error": "invalid_window_arguments"}).to_string(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some("local_calendar".into()),
                    reason: Some("invalid_window_arguments".into()),
                    ..ToolAuditMeta::default()
                },
            };
        };
        if !window.valid(ctx.now_ms) {
            return ToolOutput {
                status: ToolOutcomeStatus::InvalidArgs,
                content: json!({"error": "window_not_valid_for_current_time"}).to_string(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some("local_calendar".into()),
                    reason: Some("window_invalid_time".into()),
                    ..ToolAuditMeta::default()
                },
            };
        }
        match ctx.calendar.availability(&window) {
            Ok(free) => ToolOutput {
                status: ToolOutcomeStatus::Ok,
                content: json!({
                    "resource": window.resource,
                    "start": window.start,
                    "end": window.end,
                    "free": free,
                })
                .to_string(),
                disclosable_facts: Vec::new(),
                availability_update: Some((window, free)),
                audit: ToolAuditMeta {
                    provider: Some("local_calendar".into()),
                    attempts: 1,
                    result_count: 1,
                    ..ToolAuditMeta::default()
                },
            },
            Err(_) => ToolOutput {
                status: ToolOutcomeStatus::ExecutionError,
                content: json!({"error": "calendar_unavailable"}).to_string(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some("local_calendar".into()),
                    attempts: 1,
                    reason: Some("calendar_unavailable".into()),
                    ..ToolAuditMeta::default()
                },
            },
        }
    }
}

// ---------- Thin MCP Adapter Seam (zero-kernel-change external service onboarding) ----------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpCallResult {
    pub is_error: bool,
    pub text: String,
}

pub trait McpTransport: Send + Sync {
    fn server_name(&self) -> &str;
    fn list_tools(&self) -> Result<Vec<McpToolDescriptor>, String>;
    fn call_tool(
        &self,
        tool_name: &str,
        arguments: &Value,
        timeout_ms: u64,
    ) -> Result<McpCallResult, String>;
}

pub struct McpToolAdapter {
    spec: ToolSpec,
    remote_name: String,
    timeout_ms: u64,
    transport: Arc<dyn McpTransport>,
}

impl McpToolAdapter {
    pub fn new(
        descriptor: McpToolDescriptor,
        side_effect: SideEffectClass,
        allow_private_input: bool,
        requires_feature: Option<String>,
        timeout_ms: u64,
        transport: Arc<dyn McpTransport>,
    ) -> Self {
        let server = transport.server_name().to_owned();
        let remote_name = descriptor.name.clone();
        Self {
            spec: ToolSpec {
                name: descriptor.name,
                description: descriptor.description,
                parameters: descriptor.input_schema,
                side_effect,
                allow_private_input,
                requires_feature,
                mcp_server: Some(server),
            },
            remote_name,
            timeout_ms: timeout_ms.clamp(500, 60_000),
            transport,
        }
    }
}

impl Tool for McpToolAdapter {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        let remaining = ctx.deadline_ms.saturating_sub(ctx.now_ms);
        if remaining <= 0 {
            return ToolOutput {
                status: ToolOutcomeStatus::Deadline,
                content: "[mcp_tool] 调用已超过回合总时限，未能完成。".into(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("mcp:{}", self.transport.server_name())),
                    reason: Some("deadline".into()),
                    ..ToolAuditMeta::default()
                },
            };
        }
        let eff_timeout = self.timeout_ms.min(remaining as u64);
        match self
            .transport
            .call_tool(&self.remote_name, arguments, eff_timeout)
        {
            Ok(res) if !res.is_error => {
                let text: String = res.text.chars().take(4_000).collect();
                let fact = ToolFact {
                    id: String::new(),
                    text: format!("[tool:{}] {}", self.spec.name, text),
                    url: None,
                    label: None,
                };
                ToolOutput {
                    status: ToolOutcomeStatus::Ok,
                    content: text,
                    disclosable_facts: vec![fact],
                    availability_update: None,
                    audit: ToolAuditMeta {
                        provider: Some(format!("mcp:{}", self.transport.server_name())),
                        attempts: 1,
                        result_count: 1,
                        ..ToolAuditMeta::default()
                    },
                }
            }
            Ok(res) => ToolOutput {
                status: ToolOutcomeStatus::ExecutionError,
                content: format!(
                    "[mcp_tool] 外部工具返回错误，请如实说明未能完成：{}",
                    res.text.chars().take(240).collect::<String>()
                ),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("mcp:{}", self.transport.server_name())),
                    attempts: 1,
                    reason: Some("mcp_tool_error".into()),
                    ..ToolAuditMeta::default()
                },
            },
            Err(_) => ToolOutput {
                status: ToolOutcomeStatus::NetworkError,
                content: "[mcp_tool] 外部 MCP 服务调用失败，请如实说明未能完成。".into(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("mcp:{}", self.transport.server_name())),
                    attempts: 1,
                    reason: Some("mcp_transport_error".into()),
                    ..ToolAuditMeta::default()
                },
            },
        }
    }
}

// ---------- Uniform ToolRegistry ----------

fn collect_json_strings<'a>(val: &'a Value, depth: usize, out: &mut Vec<&'a str>) {
    if depth > 8 || out.len() >= 64 {
        return;
    }
    match val {
        Value::String(s) => out.push(s.as_str()),
        Value::Array(arr) => {
            for item in arr {
                collect_json_strings(item, depth + 1, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_json_strings(v, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn sanitize_host_entry(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.len() > 253
        || trimmed.contains('/')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed)
}

#[derive(Default)]
struct ToolRegistryInner {
    builtin_tools: BTreeMap<String, Arc<dyn Tool>>,
    plugin_tools: BTreeMap<String, BTreeMap<String, Arc<dyn Tool>>>,
}

impl ToolRegistryInner {
    fn lookup(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(t) = self.builtin_tools.get(name) {
            return Some(t.clone());
        }
        for map in self.plugin_tools.values() {
            if let Some(t) = map.get(name) {
                return Some(t.clone());
            }
        }
        None
    }

    fn all_tools_sorted(&self) -> Vec<Arc<dyn Tool>> {
        let mut merged: BTreeMap<String, Arc<dyn Tool>> = BTreeMap::new();
        for map in self.plugin_tools.values() {
            for (k, v) in map {
                merged.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        // Built-in tools always win over plugin tools with identical names.
        for (k, v) in &self.builtin_tools {
            merged.insert(k.clone(), v.clone());
        }
        merged.into_values().collect()
    }
}

pub struct ToolRegistry {
    inner: RwLock<ToolRegistryInner>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::with_builtin()
    }
}

impl ToolRegistry {
    pub fn empty() -> Self {
        Self {
            inner: RwLock::new(ToolRegistryInner::default()),
        }
    }

    pub fn with_builtin() -> Self {
        let mut reg = Self::empty();
        reg.register(Arc::new(CheckAvailabilityTool));
        reg
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.builtin_tools.insert(name, tool);
    }

    /// Atomically replace all tools contributed by a dynamic plugin (`plugin_id`).
    /// Built-in tools cannot be shadowed by plugin tools; returns the actually mounted tool names.
    pub fn replace_plugin_tools(&self, plugin_id: &str, tools: Vec<Arc<dyn Tool>>) -> Vec<String> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let mut map = BTreeMap::new();
        let mut mounted = Vec::new();
        for tool in tools {
            let name = tool.spec().name;
            if guard.builtin_tools.contains_key(&name) {
                tracing::warn!(
                    plugin_id,
                    tool = %name,
                    "ignoring plugin tool that attempts to shadow built-in tool"
                );
                continue;
            }
            mounted.push(name.clone());
            map.insert(name, tool);
        }
        if map.is_empty() {
            guard.plugin_tools.remove(plugin_id);
        } else {
            guard.plugin_tools.insert(plugin_id.to_owned(), map);
        }
        mounted
    }

    /// Atomically remove all tools contributed by `plugin_id` (used on stop/crash/hot-restart).
    pub fn remove_plugin_tools(&self, plugin_id: &str) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.plugin_tools.remove(plugin_id);
    }

    pub fn register_mcp_server(
        &mut self,
        transport: Arc<dyn McpTransport>,
        side_effect: SideEffectClass,
        allow_private_input: bool,
        requires_feature: Option<String>,
        timeout_ms: u64,
    ) -> Result<usize, String> {
        let descriptors = transport.list_tools()?;
        let mut count = 0usize;
        for desc in descriptors {
            let adapter = McpToolAdapter::new(
                desc,
                side_effect,
                allow_private_input,
                requires_feature.clone(),
                timeout_ms,
                transport.clone(),
            );
            self.register(Arc::new(adapter));
            count += 1;
        }
        Ok(count)
    }

    pub fn all_specs(&self) -> Vec<ToolSpec> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .all_tools_sorted()
            .into_iter()
            .map(|t| t.spec())
            .collect()
    }

    pub fn side_effect_of(&self, name: &str) -> SideEffectClass {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .lookup(name)
            .map(|t| t.spec().side_effect)
            .unwrap_or(SideEffectClass::ReadOnlyLocal)
    }

    pub fn has_tool(&self, name: &str) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.lookup(name).is_some()
    }

    /// Return tools eligible for the current turn (deterministic name ordering).
    pub fn specs_for_turn(&self, ctx: &ToolContext<'_>) -> Vec<ToolSpec> {
        let snapshot = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            guard.all_tools_sorted()
        };
        let mut out = Vec::new();
        for tool in snapshot {
            let spec = tool.spec();
            if !ctx.tool_config.enabled && spec.side_effect != SideEffectClass::ReadOnlyLocal {
                continue;
            }
            if !ctx.check_required_feature(spec.requires_feature.as_deref()) {
                continue;
            }
            if tool.is_available(ctx) {
                out.push(spec);
            }
        }
        out
    }

    /// Uniform execution pipeline: fingerprint -> lookup -> schema/object check -> feature/enabled
    /// check -> PrivacyGate -> deadline check -> Tool::execute -> host list sanitization.
    pub fn execute(&self, ctx: &ToolContext<'_>, call: &ToolCallProposal) -> ToolOutput {
        let raw_args = serde_json::to_string(&call.arguments).unwrap_or_default();
        let input_len = raw_args.chars().count();
        let input_sha256 = sha256_hex(raw_args.as_bytes());
        let base_audit = |reason: &str| ToolAuditMeta {
            input_len,
            input_sha256: input_sha256.clone(),
            reason: Some(reason.to_owned()),
            ..ToolAuditMeta::default()
        };

        let tool = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            guard.lookup(call.name.as_str())
        };
        let Some(tool) = tool else {
            return ToolOutput {
                status: ToolOutcomeStatus::NotFound,
                content: format!("[tool_error] 未知工具 '{}'，未执行。", call.name),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: base_audit("tool_not_found"),
            };
        };
        let spec = tool.spec();

        if !call.arguments.is_object() {
            return ToolOutput {
                status: ToolOutcomeStatus::InvalidArgs,
                content: "[tool_error] 工具参数必须是 JSON 对象，未执行。".into(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: base_audit("arguments_not_object"),
            };
        }

        if !ctx.tool_config.enabled && spec.side_effect != SideEffectClass::ReadOnlyLocal {
            return ToolOutput {
                status: ToolOutcomeStatus::Disabled,
                content: format!("[tool_disabled] 工具 '{}' 当前未启用，未执行。", spec.name),
                disclosable_facts: vec![ToolFact {
                    id: String::new(),
                    text: format!(
                        "[tool_status:{}] 工具当前未启用（status=disabled），不得编造结果，应如实告知当前无法核实。",
                        spec.name
                    ),
                    url: None,
                    label: None,
                }],
                availability_update: None,
                audit: base_audit("tools_disabled"),
            };
        }

        let feature_ok = ctx.check_required_feature(spec.requires_feature.as_deref());
        let mut arg_texts = Vec::new();
        collect_json_strings(&call.arguments, 0, &mut arg_texts);
        let priv_refs: Vec<&str> = ctx.private_memories.iter().map(String::as_str).collect();
        let pres_refs: Vec<&str> = ctx.presented_texts.iter().map(String::as_str).collect();
        if let Err(deny) = check_tool_privacy_gate_with_presented(
            spec.side_effect,
            spec.allow_private_input,
            feature_ok,
            &arg_texts,
            &priv_refs,
            &pres_refs,
        ) {
            let (status, msg) = match deny {
                ToolDenyReason::FeatureDisabled => (
                    ToolOutcomeStatus::DeniedFeature,
                    "当前会话未开启该功能，未执行外部调用。",
                ),
                ToolDenyReason::SensitiveQuery => (
                    ToolOutcomeStatus::DeniedSensitive,
                    "查询包含敏感信息或个人标识符，已拦截，未执行外部调用。",
                ),
                ToolDenyReason::PrivateMemoryLeak => (
                    ToolOutcomeStatus::DeniedMemoryLeak,
                    "查询包含私域记忆内容，已拦截，未执行外部调用。",
                ),
            };
            return ToolOutput {
                status,
                content: format!(
                    "[tool_denied] {msg} 请不要根据猜测编造结果，应如实告知未能核实。"
                ),
                disclosable_facts: vec![ToolFact {
                    id: String::new(),
                    text: format!(
                        "[tool_status:{}] 外部查询未执行（status={}），不得编造答案，应明确告知当前无法核实。",
                        spec.name,
                        status.as_str()
                    ),
                    url: None,
                    label: None,
                }],
                availability_update: None,
                audit: base_audit(deny.status_str()),
            };
        }

        if ctx.now_ms >= ctx.deadline_ms {
            return ToolOutput {
                status: ToolOutcomeStatus::Deadline,
                content: "[tool_timeout] 本回合已达总时限，未执行工具。".into(),
                disclosable_facts: vec![ToolFact {
                    id: String::new(),
                    text: format!(
                        "[tool_status:{}] 外部查询已达总时限（status=deadline），不得编造答案，应如实告知未能核实。",
                        spec.name
                    ),
                    url: None,
                    label: None,
                }],
                availability_update: None,
                audit: base_audit("turn_deadline_exceeded"),
            };
        }

        let mut out = tool.execute(ctx, &call.arguments);
        out.audit.input_len = input_len;
        out.audit.input_sha256 = input_sha256;
        // Enforce <= 5 deduplicated pure hostnames in audit metadata.
        let mut clean_hosts = Vec::new();
        for h in out.audit.result_hosts {
            if let Some(ch) = sanitize_host_entry(&h)
                && !clean_hosts.contains(&ch)
            {
                clean_hosts.push(ch);
                if clean_hosts.len() >= 5 {
                    break;
                }
            }
        }
        out.audit.result_hosts = clean_hosts;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use silian_protocol::Error;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DummyCal(bool);
    impl Calendar for DummyCal {
        fn availability(&self, _window: &Window) -> Result<bool, Error> {
            Ok(self.0)
        }
    }

    struct FakeMcp {
        calls: AtomicUsize,
    }
    impl McpTransport for FakeMcp {
        fn server_name(&self) -> &str {
            "wiki_mock"
        }
        fn list_tools(&self) -> Result<Vec<McpToolDescriptor>, String> {
            Ok(vec![McpToolDescriptor {
                name: "game_wiki".into(),
                description: "Lookup public wiki item".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"query": {"type": "string"}},
                    "required": ["query"]
                }),
            }])
        }
        fn call_tool(
            &self,
            _tool_name: &str,
            arguments: &Value,
            _timeout_ms: u64,
        ) -> Result<McpCallResult, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let q = arguments.get("query").and_then(Value::as_str).unwrap_or("");
            Ok(McpCallResult {
                is_error: false,
                text: format!("wiki result for {q}"),
            })
        }
    }

    #[test]
    fn registry_executes_builtin_and_mcp_with_privacy_gate() {
        let mut reg = ToolRegistry::with_builtin();
        let mcp = Arc::new(FakeMcp {
            calls: AtomicUsize::new(0),
        });
        let added = reg
            .register_mcp_server(
                mcp.clone(),
                SideEffectClass::ReadOnlyExternal,
                false,
                None,
                5_000,
            )
            .unwrap();
        assert_eq!(added, 1);

        let cal = DummyCal(true);
        let cfg = ToolConfig::default();
        let priv_mems = vec!["秘密计划 project-omega-998877".to_owned()];
        let ctx = ToolContext {
            turn_id: "t1",
            attempt: 1,
            conversation: "c1",
            audience_kind: "group",
            person_id: "person:1",
            actor: "user:1",
            via: "tool",
            now_ms: 1000,
            deadline_ms: 90_000,
            turn_step: 0,
            private_memories: &priv_mems,
            presented_texts: &[],
            search_feature_enabled: true,
            feature_checker: None,
            calendar: &cal,
            tool_config: &cfg,
        };

        // 1. Built-in check_availability works via registry.
        let avail = reg.execute(
            &ctx,
            &ToolCallProposal {
                id: Some("c1".into()),
                name: "check_availability".into(),
                arguments: json!({"resource": "silian", "start": 2000, "end": 3000}),
            },
        );
        assert_eq!(avail.status, ToolOutcomeStatus::Ok);
        assert!(matches!(avail.availability_update, Some((_, true))));
        assert_eq!(avail.audit.input_sha256.len(), 64);

        // 2. MCP tool normal call succeeds.
        let ok = reg.execute(
            &ctx,
            &ToolCallProposal {
                id: Some("c2".into()),
                name: "game_wiki".into(),
                arguments: json!({"query": "太极拳心法"}),
            },
        );
        assert_eq!(ok.status, ToolOutcomeStatus::Ok);
        assert_eq!(mcp.calls.load(Ordering::SeqCst), 1);

        // 3. Sensitive phone query blocked BEFORE McpTransport::call_tool.
        let denied_pii = reg.execute(
            &ctx,
            &ToolCallProposal {
                id: Some("c3".into()),
                name: "game_wiki".into(),
                arguments: json!({"query": "13800138000"}),
            },
        );
        assert_eq!(denied_pii.status, ToolOutcomeStatus::DeniedSensitive);
        assert_eq!(mcp.calls.load(Ordering::SeqCst), 1);

        // 4. Private memory echo blocked BEFORE McpTransport::call_tool.
        let denied_mem = reg.execute(
            &ctx,
            &ToolCallProposal {
                id: Some("c4".into()),
                name: "game_wiki".into(),
                arguments: json!({"query": "project-omega-998877 攻略"}),
            },
        );
        assert_eq!(denied_mem.status, ToolOutcomeStatus::DeniedMemoryLeak);
        assert_eq!(mcp.calls.load(Ordering::SeqCst), 1);
    }
}

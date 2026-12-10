//! Standardized tool runtime protocol types, side-effect classification, wire modes, and configuration.
//! `ToolSpec` is isomorphic with both OpenAI Tools API and MCP `tools/list`, layered with Silian's
//! `SideEffectClass`, `allow_private_input`, and `requires_feature` governance metadata.

use serde::{Deserialize, Serialize};

pub const DEFAULT_DEEPSEEK_SEARCH_ENDPOINT: &str = "https://api.deepseek.com/v1/tools/search";
pub const DEFAULT_SEARCH_API_KEY_ENV: &str = "SEARCH_API_KEY";

const FORBIDDEN_ENDPOINT_QUERY_KEYS: &[&str] =
    &["api_key", "apikey", "key", "token", "secret", "auth"];

/// Side-effect classification governing privacy gates, quotas, and auditing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffectClass {
    /// Local/in-process read-only check (e.g. `check_availability`); never leaves host boundary.
    ReadOnlyLocal,
    /// Outbound read-only network call (e.g. `web_search`); strictly guarded by PrivacyGate & quotas.
    ReadOnlyExternal,
    /// External mutation/write (e.g. MCP sidecar integrations or social feed actions).
    ExternalWrite,
}

impl SideEffectClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnlyLocal => "read_only_local",
            Self::ReadOnlyExternal => "read_only_external",
            Self::ExternalWrite => "external_write",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "read_only_local" => Some(Self::ReadOnlyLocal),
            "read_only_external" => Some(Self::ReadOnlyExternal),
            "external_write" => Some(Self::ExternalWrite),
            _ => None,
        }
    }
}

/// Wire protocol mode for `Role::Deliberate` tool declarations & responses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolWireMode {
    /// Structured JSON proposals inside `deliberate_task` (no `tools`/`tool_choice` on wire).
    /// Default for 100% backward compatibility with P1-P7 & `response_format = "json_object"`.
    #[default]
    Json,
    /// Native OpenAI Tools API (`tools` + `tool_choice: "auto"` + `choices[0].message.tool_calls`).
    /// Cannot be combined with `response_format = "json_object"`.
    Native,
    /// Uses `Native` when available tools are non-empty and `response_format` is unset; else `Json`.
    Auto,
}

impl ToolWireMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Native => "native",
            Self::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "json" => Some(Self::Json),
            "native" => Some(Self::Native),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// Unified tool specification isomorphic with OpenAI Tools API and MCP `tools/list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object (`type = "object"`, `properties`, `required`).
    pub parameters: serde_json::Value,
    pub side_effect: SideEffectClass,
    #[serde(default)]
    pub allow_private_input: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_feature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_server: Option<String>,
}

fn default_true() -> bool {
    true
}
fn default_max_tool_steps_per_turn() -> usize {
    3
}
fn default_max_tool_calls_per_step() -> usize {
    4
}
fn default_search_provider() -> String {
    "deepseek".into()
}
fn default_search_endpoint() -> String {
    DEFAULT_DEEPSEEK_SEARCH_ENDPOINT.into()
}
fn default_search_api_key_env() -> String {
    DEFAULT_SEARCH_API_KEY_ENV.into()
}
fn default_search_timeout_ms() -> u64 {
    10_000
}
fn default_search_total_timeout_ms() -> u64 {
    20_000
}
fn default_search_max_results() -> usize {
    5
}
fn default_search_budget_chars() -> usize {
    4_000
}
fn default_search_max_retries() -> u32 {
    1
}
fn default_search_retry_backoff_ms() -> u64 {
    500
}
fn default_search_person_cooldown_ms() -> i64 {
    3_000
}
fn default_search_person_hourly_limit() -> u32 {
    20
}
fn default_search_global_hourly_limit() -> u32 {
    100
}
fn default_search_turn_limit() -> u32 {
    2
}

/// Top-level tool runtime configuration (`[tools]` in `silian.toml`, hot-tunable in `tools_config`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_max_tool_steps_per_turn")]
    pub max_tool_steps_per_turn: usize,
    #[serde(default = "default_max_tool_calls_per_step")]
    pub max_tool_calls_per_step: usize,
    #[serde(default)]
    pub web_search: WebSearchConfig,
}

impl Default for ToolConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            max_tool_steps_per_turn: default_max_tool_steps_per_turn(),
            max_tool_calls_per_step: default_max_tool_calls_per_step(),
            web_search: WebSearchConfig::default(),
        }
    }
}

/// DeepSeek official web search configuration (`[tools.web_search]`).
/// NEVER stores raw API keys — only the environment variable name `api_key_env`.
/// Enabled by default (consistent with `[vision].enabled = true`): degrades fail-closed
/// with zero outbound HTTP when `[providers.search]` or its key env var is unconfigured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebSearchConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_search_provider")]
    pub provider: String,
    #[serde(default = "default_search_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_search_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_search_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_search_total_timeout_ms")]
    pub total_timeout_ms: u64,
    #[serde(default = "default_search_max_results")]
    pub max_results: usize,
    #[serde(default = "default_search_budget_chars")]
    pub budget_chars: usize,
    #[serde(default = "default_search_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_search_retry_backoff_ms")]
    pub retry_backoff_ms: u64,
    #[serde(default = "default_search_person_cooldown_ms")]
    pub person_cooldown_ms: i64,
    #[serde(default = "default_search_person_hourly_limit")]
    pub person_hourly_limit: u32,
    #[serde(default = "default_search_global_hourly_limit")]
    pub global_hourly_limit: u32,
    #[serde(default = "default_search_turn_limit")]
    pub turn_limit: u32,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            provider: default_search_provider(),
            endpoint: default_search_endpoint(),
            api_key_env: default_search_api_key_env(),
            timeout_ms: default_search_timeout_ms(),
            total_timeout_ms: default_search_total_timeout_ms(),
            max_results: default_search_max_results(),
            budget_chars: default_search_budget_chars(),
            max_retries: default_search_max_retries(),
            retry_backoff_ms: default_search_retry_backoff_ms(),
            person_cooldown_ms: default_search_person_cooldown_ms(),
            person_hourly_limit: default_search_person_hourly_limit(),
            global_hourly_limit: default_search_global_hourly_limit(),
            turn_limit: default_search_turn_limit(),
        }
    }
}

fn validate_env_var_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if !(3..=64).contains(&bytes.len()) {
        return false;
    }
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    rest.iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

fn validate_search_endpoint(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err("tools.web_search.endpoint must be a non-empty trimmed URL".into());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "tools.web_search.endpoint must not contain whitespace or control chars".into(),
        );
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| "tools.web_search.endpoint must include http(s):// scheme".to_owned())?;
    let scheme_lower = scheme.to_ascii_lowercase();
    let (authority_and_path, query_and_frag) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let (authority, _path) = match authority_and_path.split_once('/') {
        Some((a, p)) => (a, p),
        None => (authority_and_path, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(
            "tools.web_search.endpoint must have a valid host without embedded credentials".into(),
        );
    }
    // Extract host without port (supports IPv6 literal `[::1]:port`).
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6_inner, port_part) = after_open
            .split_once(']')
            .ok_or_else(|| "tools.web_search.endpoint has malformed IPv6 host".to_owned())?;
        if !port_part.is_empty() {
            let port_str = port_part
                .strip_prefix(':')
                .ok_or_else(|| "tools.web_search.endpoint has invalid IPv6 port".to_owned())?;
            let port: u16 = port_str
                .parse()
                .map_err(|_| "tools.web_search.endpoint has invalid port".to_owned())?;
            if port == 0 {
                return Err("tools.web_search.endpoint port must be in 1..=65535".into());
            }
        }
        format!("[{ipv6_inner}]")
    } else {
        match authority.rsplit_once(':') {
            Some((h, port_str)) => {
                let port: u16 = port_str
                    .parse()
                    .map_err(|_| "tools.web_search.endpoint has invalid port".to_owned())?;
                if port == 0 {
                    return Err("tools.web_search.endpoint port must be in 1..=65535".into());
                }
                h.to_owned()
            }
            None => authority.to_owned(),
        }
    };
    if host.is_empty() {
        return Err("tools.web_search.endpoint host is empty".into());
    }
    let is_loopback_http = scheme_lower == "http" && matches!(host.as_str(), "127.0.0.1" | "[::1]");
    if !(scheme_lower == "https" || is_loopback_http) {
        return Err(
            "tools.web_search.endpoint must use https:// (or loopback http://127.0.0.1 / http://[::1] for tests)"
                .into(),
        );
    }
    if let Some(qf) = query_and_frag {
        let query_only = qf.split('#').next().unwrap_or("");
        for pair in query_only.split('&') {
            if pair.is_empty() {
                continue;
            }
            let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
            if FORBIDDEN_ENDPOINT_QUERY_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "tools.web_search.endpoint must not carry secret query parameter '{key}'"
                ));
            }
        }
    }
    Ok(())
}

impl WebSearchConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.provider != "deepseek" {
            return Err(format!(
                "tools.web_search.provider '{}' is unsupported (expected 'deepseek')",
                self.provider
            ));
        }
        validate_search_endpoint(&self.endpoint)?;
        if !validate_env_var_name(&self.api_key_env) {
            return Err("tools.web_search.api_key_env must match ^[A-Z][A-Z0-9_]{2,63}$".into());
        }
        if !(1_000..=60_000).contains(&self.timeout_ms) {
            return Err("tools.web_search.timeout_ms must be in 1000..=60000".into());
        }
        if !(2_000..=60_000).contains(&self.total_timeout_ms) {
            return Err("tools.web_search.total_timeout_ms must be in 2000..=60000".into());
        }
        if self.total_timeout_ms < self.timeout_ms {
            return Err("tools.web_search.total_timeout_ms must be >= timeout_ms".into());
        }
        if !(1..=10).contains(&self.max_results) {
            return Err("tools.web_search.max_results must be in 1..=10".into());
        }
        if !(500..=8_000).contains(&self.budget_chars) {
            return Err("tools.web_search.budget_chars must be in 500..=8000".into());
        }
        if self.max_retries > 3 {
            return Err("tools.web_search.max_retries must be in 0..=3".into());
        }
        if self.retry_backoff_ms > 5_000 {
            return Err("tools.web_search.retry_backoff_ms must be in 0..=5000".into());
        }
        if !(0..=300_000).contains(&self.person_cooldown_ms) {
            return Err("tools.web_search.person_cooldown_ms must be in 0..=300000".into());
        }
        if !(1..=1_000).contains(&self.person_hourly_limit) {
            return Err("tools.web_search.person_hourly_limit must be in 1..=1000".into());
        }
        if !(1..=10_000).contains(&self.global_hourly_limit) {
            return Err("tools.web_search.global_hourly_limit must be in 1..=10000".into());
        }
        if !(1..=10).contains(&self.turn_limit) {
            return Err("tools.web_search.turn_limit must be in 1..=10".into());
        }
        Ok(())
    }
}

impl ToolConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=6).contains(&self.max_tool_steps_per_turn) {
            return Err("tools.max_tool_steps_per_turn must be in 1..=6".into());
        }
        if !(1..=8).contains(&self.max_tool_calls_per_step) {
            return Err("tools.max_tool_calls_per_step must be in 1..=8".into());
        }
        self.web_search.validate()
    }
}

/// Query parameters for `GET /api/admin/tools/audits`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ToolAuditQuery {
    pub tool_name: Option<String>,
    pub status: Option<String>,
    pub via: Option<String>,
    pub limit: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tool_config_is_valid_and_fail_closed() {
        let cfg = ToolConfig::default();
        assert!(cfg.validate().is_ok());
        assert!(cfg.enabled);
        assert!(cfg.web_search.enabled);
        assert_eq!(cfg.web_search.api_key_env, "SEARCH_API_KEY");
        assert_eq!(cfg.web_search.endpoint, DEFAULT_DEEPSEEK_SEARCH_ENDPOINT);
    }

    #[test]
    fn web_search_config_rejects_unsafe_endpoints_env_names_and_bounds() {
        let mut cfg = ToolConfig::default();
        cfg.web_search.endpoint = "http://api.deepseek.com/v1/tools/search".into();
        assert!(cfg.validate().is_err());

        cfg.web_search.endpoint = "http://127.0.0.1:8080/v1/tools/search".into();
        assert!(cfg.validate().is_ok());

        cfg.web_search.endpoint = "https://user:pass@api.deepseek.com/v1/tools/search".into();
        assert!(cfg.validate().is_err());

        cfg.web_search.endpoint = "https://api.deepseek.com/v1/tools/search?api_key=abc".into();
        assert!(cfg.validate().is_err());

        cfg.web_search.endpoint = DEFAULT_DEEPSEEK_SEARCH_ENDPOINT.into();
        cfg.web_search.api_key_env = "sk-not-an-env".into();
        assert!(cfg.validate().is_err());

        cfg.web_search.api_key_env = "SEARCH_API_KEY".into();
        cfg.web_search.timeout_ms = 25_000;
        cfg.web_search.total_timeout_ms = 20_000;
        assert!(cfg.validate().is_err());
    }
}

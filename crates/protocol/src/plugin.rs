//! Configuration & admin DTO contracts for Silian's hybrid plugin runtime (`v17`).
//! 100% persona-neutral and account-neutral.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_PLUGIN_ENTRIES: usize = 32;
pub const MAX_PLUGIN_SETTINGS_BYTES: usize = 65_536;

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    10_000
}

fn default_context_timeout_ms() -> u64 {
    1_500
}

fn default_restart_backoff_base_ms() -> u64 {
    1_000
}

fn default_restart_backoff_max_ms() -> u64 {
    30_000
}

fn default_crash_window_ms() -> u64 {
    300_000
}

fn default_max_crashes_in_window() -> u32 {
    5
}

fn default_l4_max_total_chars() -> usize {
    1_200
}

fn default_l4_max_snippets_per_plugin() -> usize {
    3
}

fn default_empty_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// Plugin implementation class (startup-locked; immutable via Admin API).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Native,
    #[default]
    Sidecar,
}

impl PluginKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Sidecar => "sidecar",
        }
    }
}

/// Plugin transport / supervision mode (startup-locked; immutable via Admin API).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginTransport {
    InProcess,
    #[default]
    ManagedStdio,
    ManagedUds,
    ExternalUds,
    ExternalHttp,
}

impl PluginTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::InProcess => "in_process",
            Self::ManagedStdio => "managed_stdio",
            Self::ManagedUds => "managed_uds",
            Self::ExternalUds => "external_uds",
            Self::ExternalHttp => "external_http",
        }
    }
}

/// Explicit host callback capability allowlist per plugin (startup-locked).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginHostCapability {
    PresenceRead,
    ExternalLock,
    FeatureGateRead,
    OutboundMedia,
    LlmComplete,
    MediaRead,
    ProactiveEnqueue,
    InboundChat,
    KnowledgeRead,
    KnowledgeWrite,
}

impl PluginHostCapability {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PresenceRead => "presence_read",
            Self::ExternalLock => "external_lock",
            Self::FeatureGateRead => "feature_gate_read",
            Self::OutboundMedia => "outbound_media",
            Self::LlmComplete => "llm_complete",
            Self::MediaRead => "media_read",
            Self::ProactiveEnqueue => "proactive_enqueue",
            Self::InboundChat => "inbound_chat",
            Self::KnowledgeRead => "knowledge_read",
            Self::KnowledgeWrite => "knowledge_write",
        }
    }
}

/// Runtime lifecycle status of a plugin instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginLifecycleStatus {
    #[default]
    Stopped,
    Starting,
    Running,
    Degraded,
    CircuitOpen,
    Failed,
}

impl PluginLifecycleStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::CircuitOpen => "circuit_open",
            Self::Failed => "failed",
        }
    }
}

pub fn validate_plugin_id(raw: &str) -> Result<(), String> {
    let bytes = raw.as_bytes();
    if !(2..=48).contains(&bytes.len()) {
        return Err(format!(
            "plugin id {raw:?} length must be within 2..=48 characters"
        ));
    }
    if !bytes.first().is_some_and(u8::is_ascii_lowercase) {
        return Err(format!("plugin id {raw:?} must start with [a-z]"));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(format!(
            "plugin id {raw:?} may only contain [a-z0-9_-] characters"
        ));
    }
    Ok(())
}

pub fn validate_env_var_name(raw: &str) -> Result<(), String> {
    let bytes = raw.as_bytes();
    if !(2..=64).contains(&bytes.len()) {
        return Err(format!("invalid env var name length: {raw:?}"));
    }
    if !bytes.first().is_some_and(u8::is_ascii_uppercase) {
        return Err(format!(
            "env var name {raw:?} must start with an uppercase ASCII letter"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
    {
        return Err(format!("invalid env var name: {raw:?}"));
    }
    Ok(())
}

pub fn is_sensitive_env_key(key: &str) -> bool {
    let up = key.to_ascii_uppercase();
    [
        "KEY", "SECRET", "TOKEN", "PASSWORD", "PASSWD", "COOKIE", "AUTH",
    ]
    .iter()
    .any(|needle| up.contains(needle))
}

pub fn validate_feature_name(raw: &str) -> Result<(), String> {
    let bytes = raw.as_bytes();
    if !(1..=48).contains(&bytes.len()) {
        return Err(format!("invalid feature name length: {raw:?}"));
    }
    if !bytes.first().is_some_and(u8::is_ascii_lowercase) {
        return Err(format!("feature name {raw:?} must start with [a-z]"));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(format!("invalid feature name: {raw:?}"));
    }
    Ok(())
}

pub fn validate_loopback_http_endpoint(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!("invalid external_http endpoint: {raw:?}"));
    }
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("external_http endpoint must use loopback http://, got {raw:?}"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return Err("external_http endpoint must not contain userinfo".into());
    }
    let lower_q = trimmed.to_ascii_lowercase();
    if lower_q.contains("token=")
        || lower_q.contains("key=")
        || lower_q.contains("secret=")
        || lower_q.contains("auth=")
    {
        return Err("external_http endpoint must not contain sensitive query params".into());
    }
    let host_ok = authority == "127.0.0.1"
        || authority.starts_with("127.0.0.1:")
        || authority == "[::1]"
        || authority.starts_with("[::1]:")
        || authority == "localhost"
        || authority.starts_with("localhost:");
    if !host_ok {
        return Err(format!(
            "external_http endpoint must target loopback (127.0.0.1 / [::1] / localhost), got {raw:?}"
        ));
    }
    Ok(())
}

/// Single plugin configuration entry (`[[plugins.entries]]` in `silian.toml`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginEntryConfig {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub kind: PluginKind,
    pub transport: PluginTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub env_allowlist: Vec<String>,
    #[serde(default)]
    pub static_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_feature: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub context_hook_enabled: bool,
    #[serde(default = "default_context_timeout_ms")]
    pub context_timeout_ms: u64,
    #[serde(default)]
    pub tick_interval_ms: u64,
    #[serde(default = "default_restart_backoff_base_ms")]
    pub restart_backoff_base_ms: u64,
    #[serde(default = "default_restart_backoff_max_ms")]
    pub restart_backoff_max_ms: u64,
    #[serde(default = "default_crash_window_ms")]
    pub crash_window_ms: u64,
    #[serde(default = "default_max_crashes_in_window")]
    pub max_crashes_in_window: u32,
    #[serde(default)]
    pub allowed_host_caps: Vec<PluginHostCapability>,
    /// Allowed knowledge base namespaces for this plugin (startup-locked; empty denies all).
    #[serde(default)]
    pub allowed_kb_namespaces: Vec<String>,
    #[serde(default = "default_empty_object")]
    pub settings: serde_json::Value,
}

impl Default for PluginEntryConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedStdio,
            command: None,
            args: Vec::new(),
            working_dir: None,
            endpoint: None,
            env_allowlist: Vec::new(),
            static_env: BTreeMap::new(),
            requires_feature: None,
            timeout_ms: default_timeout_ms(),
            context_hook_enabled: false,
            context_timeout_ms: default_context_timeout_ms(),
            tick_interval_ms: 0,
            restart_backoff_base_ms: default_restart_backoff_base_ms(),
            restart_backoff_max_ms: default_restart_backoff_max_ms(),
            crash_window_ms: default_crash_window_ms(),
            max_crashes_in_window: default_max_crashes_in_window(),
            allowed_host_caps: Vec::new(),
            allowed_kb_namespaces: Vec::new(),
            settings: default_empty_object(),
        }
    }
}

impl PluginEntryConfig {
    pub fn validate(&self) -> Result<(), String> {
        validate_plugin_id(&self.id)?;
        match (self.kind, self.transport) {
            (PluginKind::Native, PluginTransport::InProcess) => {}
            (PluginKind::Native, other) => {
                return Err(format!(
                    "plugin {}: native plugin must use transport='in_process', got '{}'",
                    self.id,
                    other.as_str()
                ));
            }
            (PluginKind::Sidecar, PluginTransport::InProcess) => {
                return Err(format!(
                    "plugin {}: sidecar plugin cannot use transport='in_process'",
                    self.id
                ));
            }
            (PluginKind::Sidecar, PluginTransport::ManagedStdio | PluginTransport::ManagedUds) => {
                let cmd = self
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "plugin {}: managed sidecar requires non-empty `command`",
                            self.id
                        )
                    })?;
                if cmd.chars().any(|c| c.is_control()) {
                    return Err(format!(
                        "plugin {}: command contains control characters",
                        self.id
                    ));
                }
            }
            (PluginKind::Sidecar, PluginTransport::ExternalUds) => {
                let ep = self
                    .endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "plugin {}: external_uds requires non-empty socket `endpoint`",
                            self.id
                        )
                    })?;
                if ep.chars().any(|c| c.is_control()) {
                    return Err(format!(
                        "plugin {}: external_uds endpoint contains control characters",
                        self.id
                    ));
                }
            }
            (PluginKind::Sidecar, PluginTransport::ExternalHttp) => {
                let ep = self.endpoint.as_deref().ok_or_else(|| {
                    format!(
                        "plugin {}: external_http requires loopback `endpoint`",
                        self.id
                    )
                })?;
                validate_loopback_http_endpoint(ep)?;
            }
        }
        for var in &self.env_allowlist {
            validate_env_var_name(var)?;
        }
        for (k, v) in &self.static_env {
            validate_env_var_name(k)?;
            if is_sensitive_env_key(k) {
                return Err(format!(
                    "plugin {}: static_env key {k:?} appears sensitive; pass via env_allowlist instead",
                    self.id
                ));
            }
            if v.chars().any(|c| c == '\0' || c == '\n' || c == '\r') {
                return Err(format!(
                    "plugin {}: static_env value for {k:?} contains forbidden control chars",
                    self.id
                ));
            }
        }
        if let Some(feat) = self
            .requires_feature
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_feature_name(feat)?;
        }
        if !(500..=60_000).contains(&self.timeout_ms) {
            return Err(format!(
                "plugin {}: timeout_ms must be in 500..=60000",
                self.id
            ));
        }
        if !(100..=5_000).contains(&self.context_timeout_ms) {
            return Err(format!(
                "plugin {}: context_timeout_ms must be in 100..=5000",
                self.id
            ));
        }
        if self.tick_interval_ms != 0 && !(5_000..=3_600_000).contains(&self.tick_interval_ms) {
            return Err(format!(
                "plugin {}: tick_interval_ms must be 0 or in 5000..=3600000",
                self.id
            ));
        }
        if !(100..=30_000).contains(&self.restart_backoff_base_ms) {
            return Err(format!(
                "plugin {}: restart_backoff_base_ms must be in 100..=30000",
                self.id
            ));
        }
        if !(500..=300_000).contains(&self.restart_backoff_max_ms)
            || self.restart_backoff_max_ms < self.restart_backoff_base_ms
        {
            return Err(format!(
                "plugin {}: restart_backoff_max_ms must be in 500..=300000 and >= base",
                self.id
            ));
        }
        if !(1_000..=3_600_000).contains(&self.crash_window_ms) {
            return Err(format!(
                "plugin {}: crash_window_ms must be in 1000..=3600000",
                self.id
            ));
        }
        if !(1..=50).contains(&self.max_crashes_in_window) {
            return Err(format!(
                "plugin {}: max_crashes_in_window must be in 1..=50",
                self.id
            ));
        }
        let mut seen_kb_namespaces = BTreeSet::new();
        for ns in &self.allowed_kb_namespaces {
            let normalized = crate::validate_kb_namespace(ns).map_err(|e| {
                format!(
                    "plugin {}: invalid allowed_kb_namespaces entry {ns:?}: {e}",
                    self.id
                )
            })?;
            if normalized != *ns {
                return Err(format!(
                    "plugin {}: allowed_kb_namespaces entry {ns:?} must not contain leading/trailing whitespace",
                    self.id
                ));
            }
            if !seen_kb_namespaces.insert(normalized) {
                return Err(format!(
                    "plugin {}: duplicate allowed_kb_namespaces entry {ns:?}",
                    self.id
                ));
            }
        }
        validate_plugin_settings(&self.settings).map_err(|e| format!("plugin {}: {e}", self.id))?;
        Ok(())
    }
}

pub fn validate_plugin_settings(settings: &serde_json::Value) -> Result<(), String> {
    if !settings.is_object() {
        return Err("settings must be a JSON object".into());
    }
    let raw = serde_json::to_vec(settings).map_err(|_| "settings serialization failed")?;
    if raw.len() > MAX_PLUGIN_SETTINGS_BYTES {
        return Err(format!(
            "settings exceeds max size ({MAX_PLUGIN_SETTINGS_BYTES} bytes)"
        ));
    }
    Ok(())
}

/// Top-level `[plugins]` section in `silian.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_l4_max_total_chars")]
    pub l4_max_total_chars: usize,
    #[serde(default = "default_l4_max_snippets_per_plugin")]
    pub l4_max_snippets_per_plugin: usize,
    #[serde(default)]
    pub entries: Vec<PluginEntryConfig>,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            l4_max_total_chars: default_l4_max_total_chars(),
            l4_max_snippets_per_plugin: default_l4_max_snippets_per_plugin(),
            entries: Vec::new(),
        }
    }
}

impl PluginsConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(200..=4_000).contains(&self.l4_max_total_chars) {
            return Err("plugins.l4_max_total_chars must be in 200..=4000".into());
        }
        if !(1..=8).contains(&self.l4_max_snippets_per_plugin) {
            return Err("plugins.l4_max_snippets_per_plugin must be in 1..=8".into());
        }
        if self.entries.len() > MAX_PLUGIN_ENTRIES {
            return Err(format!(
                "plugins.entries exceeds maximum ({MAX_PLUGIN_ENTRIES})"
            ));
        }
        let mut seen = BTreeSet::new();
        for entry in &self.entries {
            entry.validate()?;
            if !seen.insert(entry.id.clone()) {
                return Err(format!("duplicate plugin id: {:?}", entry.id));
            }
        }
        Ok(())
    }
}

/// Safe hot-update request for a single plugin via Admin API.
/// Startup-locked fields (`kind`, `transport`, `command`, `args`, `working_dir`,
/// `endpoint`, `env_allowlist`, `static_env`, `allowed_host_caps`,
/// `allowed_kb_namespaces`) are intentionally excluded and rejected by `deny_unknown_fields`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginHotConfigUpdate {
    pub enabled: bool,
    #[serde(default)]
    pub requires_feature: Option<String>,
    pub timeout_ms: u64,
    pub context_hook_enabled: bool,
    pub context_timeout_ms: u64,
    pub tick_interval_ms: u64,
    #[serde(default = "default_empty_object")]
    pub settings: serde_json::Value,
}

impl PluginHotConfigUpdate {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(feat) = self
            .requires_feature
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_feature_name(feat)?;
        }
        if !(500..=60_000).contains(&self.timeout_ms) {
            return Err("timeout_ms must be in 500..=60000".into());
        }
        if !(100..=5_000).contains(&self.context_timeout_ms) {
            return Err("context_timeout_ms must be in 100..=5000".into());
        }
        if self.tick_interval_ms != 0 && !(5_000..=3_600_000).contains(&self.tick_interval_ms) {
            return Err("tick_interval_ms must be 0 or in 5000..=3600000".into());
        }
        validate_plugin_settings(&self.settings)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AdminPluginAuditsQuery {
    pub plugin_id: Option<String>,
    pub event: Option<String>,
    pub limit: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sidecar_entry() -> PluginEntryConfig {
        PluginEntryConfig {
            id: "demo-plugin".into(),
            kind: PluginKind::Sidecar,
            transport: PluginTransport::ManagedUds,
            command: Some("/usr/local/bin/demo-plugin".into()),
            ..Default::default()
        }
    }

    #[test]
    fn new_host_capabilities_serialize_and_format_as_snake_case() {
        let cases = [
            (PluginHostCapability::InboundChat, "inbound_chat"),
            (PluginHostCapability::KnowledgeRead, "knowledge_read"),
            (PluginHostCapability::KnowledgeWrite, "knowledge_write"),
        ];
        for (cap, expected) in cases {
            assert_eq!(cap.as_str(), expected);
            let serialized = serde_json::to_string(&cap).unwrap();
            assert_eq!(serialized, format!("\"{expected}\""));
            let roundtrip: PluginHostCapability = serde_json::from_str(&serialized).unwrap();
            assert_eq!(roundtrip, cap);
        }
    }

    #[test]
    fn allowed_kb_namespaces_validation_enforces_strict_allowlist() {
        let mut ok_entry = sample_sidecar_entry();
        ok_entry.allowed_host_caps = vec![
            PluginHostCapability::InboundChat,
            PluginHostCapability::KnowledgeRead,
            PluginHostCapability::KnowledgeWrite,
        ];
        ok_entry.allowed_kb_namespaces = vec!["minecraft".into(), "general_01-a".into()];
        assert!(ok_entry.validate().is_ok());

        for bad in [
            "*",
            "../etc",
            "Minecraft",
            "a",
            "1bad",
            "bad/ns",
            " minecraft ",
        ] {
            let mut bad_entry = sample_sidecar_entry();
            bad_entry.allowed_kb_namespaces = vec![bad.into()];
            assert!(
                bad_entry.validate().is_err(),
                "expected allowed_kb_namespaces entry {bad:?} to be rejected"
            );
        }

        let mut dup_entry = sample_sidecar_entry();
        dup_entry.allowed_kb_namespaces = vec!["minecraft".into(), "minecraft".into()];
        assert!(dup_entry.validate().is_err());
    }

    #[test]
    fn hot_config_update_rejects_startup_locked_allowed_kb_namespaces() {
        let raw = serde_json::json!({
            "enabled": true,
            "timeout_ms": 10000,
            "context_hook_enabled": false,
            "context_timeout_ms": 1500,
            "tick_interval_ms": 0,
            "allowed_kb_namespaces": ["minecraft"],
            "settings": {}
        });
        assert!(serde_json::from_value::<PluginHotConfigUpdate>(raw).is_err());
    }
}

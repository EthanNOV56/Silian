//! Hybrid Plugin Runtime & Sidecar Supervisor (`v17`).
//!
//! Supports:
//! - Compile-time `NativePlugin` trait implementations (zero ABI overhead)
//! - Managed out-of-process extended MCP Sidecars (`ManagedStdio`, `ManagedUds`) with:
//!   - Minimal environment variable allowlist (`env_clear()` + safe OS baseline + explicit `env_allowlist`)
//!   - Crash detection, exponential backoff automatic restart, and `circuit_open` protection
//!   - Single-plugin hot start/stop/restart without restarting `silian serve` or dropping OneBot WS
//! - External standalone MCP daemons (`ExternalUds`, `ExternalHttp` loopback-only)
//! - Bidirectional JSON-RPC 2.0 `host/*` callbacks guarded by startup-locked `allowed_host_caps`
//! - Dynamic slash command routing (core reserved commands cannot be hijacked)
//! - Read-only L4 situational context hooks with per-plugin timeout and character budgets
//!
//! Hard invariant: 100% persona-neutral and account-neutral; zero secrets or message bodies in audits.

use crate::knowledge::KnowledgeService;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use silian_kernel::{
    CheckedDecision, Tool, ToolAuditMeta, ToolContext, ToolFact, ToolOutcomeStatus, ToolOutput,
    ToolRegistry, ToolSpec, TurnView,
};
use silian_model::{
    ImageGenError, MediaPayloadItem, ProviderHub,
    http_client::{HttpClientSpec, build_blocking_client, redact_proxy_url},
};
use silian_plugin_api::{
    KbNoteDto, KbSearchHit, KbUpsertReq, NativePlugin, PluginCommandMention, PluginCommandRequest,
    PluginCommandResponse, PluginCommandSpec, PluginContextHookRequest, PluginContextHookResponse,
    PluginError, PluginEvolutionEvidenceReq, PluginHost, PluginImageGenRequest,
    PluginImageGenResponse, PluginInboundChatReq, PluginInboundChatResp, PluginInboundMediaItem,
    PluginKbReadResp, PluginLlmRequest, PluginLlmResponse, PluginMediaRequest, PluginMediaResponse,
    PluginPresenceSnapshot, PluginToolCallRequest, PluginToolCallResponse, PluginVisualReference,
    mcp::{
        HOST_METHOD_CHAT_INBOUND, HOST_METHOD_EVOLUTION_EVIDENCE, HOST_METHOD_KB_DELETE,
        HOST_METHOD_KB_READ, HOST_METHOD_KB_SEARCH, HOST_METHOD_KB_UPSERT, IncomingRpcFrame,
        JSONRPC_FORBIDDEN, JSONRPC_INTERNAL_ERROR, JSONRPC_INVALID_PARAMS,
        JSONRPC_METHOD_NOT_FOUND, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
        MAX_MCP_FRAME_BYTES, MCP_PROTOCOL_VERSION, NOTIFICATION_TOOLS_LIST_CHANGED,
        parse_commands_list, parse_mcp_tool_call_result, parse_mcp_tools_list, parse_rpc_frame,
        read_bounded_ndjson_line,
    },
    sanitize_l4_snippet,
};
use silian_protocol::{
    Error, ExternalActivityLockReq, GlobalProxyMode, ModelCapability, NetworkProxyConfigDto,
    OutboundMediaConfig, OutboundMediaHotConfig, OutboundSegment, PluginEntryConfig,
    PluginHostCapability, PluginHotConfigUpdate, PluginKind, PluginLifecycleStatus,
    PluginTransport, PluginsConfig, ProactiveCandidateCreateReq, slot_meta, validate_kb_namespace,
};
use silian_store_sqlite::{KbStoreError, PluginAuditEntry, PluginStateRow, Store};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

const DUPLEX_WRITER_CHANNEL_CAPACITY: usize = 256;
const MAX_CONCURRENT_HOST_CALLBACKS: usize = 4;
const GRACEFUL_SHUTDOWN_RPC_TIMEOUT_MS: u64 = 2_500;
const GRACEFUL_EXIT_WAIT_MS: u64 = 1_000;
const LEGACY_EXIT_WAIT_MS: u64 = 180;
const MAX_INBOUND_CHAT_TEXT_CHARS: usize = 512;
const MAX_INBOUND_SURFACE_ID_CHARS: usize = 64;
const MAX_INBOUND_SENDER_NAME_CHARS: usize = 64;
const MAX_L4_SNIPPET_CHARS: usize = 300;
const MAX_MEDIA_ITEMS_PER_CALL: usize = 8;
const MAX_MEDIA_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const SAFE_BASELINE_ENV_VARS: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR", "USER"];

/// Core built-in slash command prefixes that plugins are NEVER allowed to shadow or hijack.
const RESERVED_CORE_COMMANDS: &[&str] = &[
    "/帮助",
    "/help",
    "/状态",
    "/status",
    "/life",
    "/生活",
    "/reset",
    "/重置",
    "/debug",
    "/provider",
    "/搜索",
    "/search",
    "/群管",
    "/禁言",
    "/解禁",
    "/全禁",
    "/踢人",
    "/撤回",
    "/改名片",
    "/我的说说",
    "/预演说说",
    "/写说说",
    "/发说说",
    "/删说说",
    "/允许",
    "/禁止",
    "/忘记",
    "/开启",
    "/关闭",
    "/总结",
    "/摘要",
    "/回忆",
];

static PLUGIN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_audit_id(prefix: &str, now_ms: i64) -> String {
    let n = PLUGIN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{now_ms}-{n}")
}

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn is_reserved_core_command(normalized_trigger: &str) -> bool {
    RESERVED_CORE_COMMANDS.contains(&normalized_trigger)
}

/// Validate outbound media segments against startup-locked `OutboundMediaConfig` sandbox.
pub fn validate_outbound_segments_sandbox(
    cfg: &OutboundMediaConfig,
    segments: &[OutboundSegment],
) -> Result<(), PluginError> {
    if segments.is_empty() {
        return Err(PluginError::InvalidArgs(
            "outbound_segments is empty".into(),
        ));
    }
    if segments.len() > cfg.max_segments_per_message {
        return Err(PluginError::InvalidArgs(format!(
            "too many outbound segments (max {})",
            cfg.max_segments_per_message
        )));
    }
    let mut image_count = 0usize;
    let canon_roots: Vec<PathBuf> = cfg
        .allowed_outbound_roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect();
    for seg in segments {
        match seg {
            OutboundSegment::Text { text } => {
                if text.chars().count() > 4_000 {
                    return Err(PluginError::InvalidArgs(
                        "text segment exceeds 4000 chars".into(),
                    ));
                }
            }
            OutboundSegment::At { qq } => {
                if qq.is_empty() || qq.starts_with('0') || !qq.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(PluginError::InvalidArgs("invalid @qq target".into()));
                }
            }
            OutboundSegment::Reply { message_id } => {
                if message_id.trim().is_empty() {
                    return Err(PluginError::InvalidArgs("empty reply message_id".into()));
                }
            }
            OutboundSegment::Image { local_path, .. } => {
                if !cfg.enabled {
                    return Err(PluginError::Forbidden("outbound_media is disabled".into()));
                }
                image_count += 1;
                if image_count > cfg.max_images_per_message {
                    return Err(PluginError::InvalidArgs(format!(
                        "too many outbound images (max {})",
                        cfg.max_images_per_message
                    )));
                }
                if canon_roots.is_empty() {
                    return Err(PluginError::Forbidden(
                        "outbound_media.allowed_outbound_roots is empty".into(),
                    ));
                }
                let p = Path::new(local_path);
                let canon = std::fs::canonicalize(p).map_err(|_| {
                    PluginError::Forbidden(
                        "outbound image path does not exist or cannot resolve".into(),
                    )
                })?;
                if !canon_roots.iter().any(|root| canon.starts_with(root)) {
                    return Err(PluginError::Forbidden(
                        "outbound image path escapes allowed_outbound_roots".into(),
                    ));
                }
                let meta = std::fs::metadata(&canon)
                    .map_err(|_| PluginError::Forbidden("unable to stat outbound image".into()))?;
                if !meta.is_file() {
                    return Err(PluginError::Forbidden(
                        "outbound image is not a regular file".into(),
                    ));
                }
                if meta.len() as usize > cfg.max_image_bytes {
                    return Err(PluginError::InvalidArgs(format!(
                        "outbound image exceeds max_image_bytes ({})",
                        cfg.max_image_bytes
                    )));
                }
            }
        }
    }
    Ok(())
}

// ---------- Host Callback Port Implementation ----------

/// Callback bridge attached by `Runtime` so plugins granted `InboundChat` can route
/// authenticated external chat messages through Silian's standard L0 decision pipeline.
pub trait InboundChatHandler: Send + Sync {
    fn handle_inbound_chat(
        &self,
        plugin_id: &str,
        req: &PluginInboundChatReq,
    ) -> Result<PluginInboundChatResp, PluginError>;
}

fn sanitize_inbound_surface_id(raw: &str) -> Result<String, PluginError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_INBOUND_SURFACE_ID_CHARS {
        return Err(PluginError::InvalidArgs(format!(
            "surface_id must be 1..={MAX_INBOUND_SURFACE_ID_CHARS} characters"
        )));
    }
    if trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
    {
        return Err(PluginError::InvalidArgs(
            "surface_id contains invalid characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn sanitize_inbound_sender_name(raw: &str) -> Result<String, PluginError> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    if cleaned.is_empty() || cleaned.chars().count() > MAX_INBOUND_SENDER_NAME_CHARS {
        return Err(PluginError::InvalidArgs(format!(
            "sender_name must be 1..={MAX_INBOUND_SENDER_NAME_CHARS} characters"
        )));
    }
    Ok(cleaned)
}

fn sanitize_inbound_chat_text(raw: &str) -> Result<String, PluginError> {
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
    let trimmed = cleaned.trim();
    let char_len = trimmed.chars().count();
    if char_len == 0 || char_len > MAX_INBOUND_CHAT_TEXT_CHARS {
        return Err(PluginError::InvalidArgs(format!(
            "inbound chat text must be 1..={MAX_INBOUND_CHAT_TEXT_CHARS} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

struct RuntimePluginHost {
    store: Arc<Store>,
    hub: Arc<ProviderHub>,
    knowledge: Arc<KnowledgeService>,
    data_dir: PathBuf,
    outbound_media: RwLock<OutboundMediaConfig>,
    caps_by_plugin: RwLock<BTreeMap<String, BTreeSet<PluginHostCapability>>>,
    kb_namespaces_by_plugin: RwLock<BTreeMap<String, BTreeSet<String>>>,
    manager_weak: OnceLock<Weak<PluginManager>>,
    inbound_chat_handler: RwLock<Option<Arc<dyn InboundChatHandler>>>,
}

impl RuntimePluginHost {
    fn new(
        store: Arc<Store>,
        hub: Arc<ProviderHub>,
        knowledge: Arc<KnowledgeService>,
        data_dir: PathBuf,
        outbound_media: OutboundMediaConfig,
    ) -> Self {
        Self {
            store,
            hub,
            knowledge,
            data_dir,
            outbound_media: RwLock::new(outbound_media),
            caps_by_plugin: RwLock::new(BTreeMap::new()),
            kb_namespaces_by_plugin: RwLock::new(BTreeMap::new()),
            manager_weak: OnceLock::new(),
            inbound_chat_handler: RwLock::new(None),
        }
    }

    fn set_manager(&self, mgr: Weak<PluginManager>) {
        let _ = self.manager_weak.set(mgr);
    }

    fn set_inbound_chat_handler(&self, handler: Option<Arc<dyn InboundChatHandler>>) {
        let mut g = self
            .inbound_chat_handler
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *g = handler;
    }

    fn outbound_media_snapshot(&self) -> OutboundMediaConfig {
        self.outbound_media
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update_outbound_media_hot(&self, hot: &OutboundMediaHotConfig) {
        let mut g = self
            .outbound_media
            .write()
            .unwrap_or_else(|e| e.into_inner());
        g.apply_hot_config(hot);
    }

    fn business_now_ms(&self) -> i64 {
        self.store
            .virtual_clock()
            .ok()
            .flatten()
            .unwrap_or_else(wall_ms)
    }

    fn set_plugin_caps(&self, plugin_id: &str, caps: &[PluginHostCapability]) {
        let mut g = self
            .caps_by_plugin
            .write()
            .unwrap_or_else(|e| e.into_inner());
        g.insert(plugin_id.to_owned(), caps.iter().copied().collect());
    }

    fn set_plugin_kb_namespaces(&self, plugin_id: &str, namespaces: &[String]) {
        let mut set = BTreeSet::new();
        for raw in namespaces {
            if let Ok(ns) = validate_kb_namespace(raw) {
                set.insert(ns);
            }
        }
        let mut g = self
            .kb_namespaces_by_plugin
            .write()
            .unwrap_or_else(|e| e.into_inner());
        g.insert(plugin_id.to_owned(), set);
    }

    fn check_kb_access(
        &self,
        plugin_id: &str,
        cap: PluginHostCapability,
        namespace: &str,
        method: &str,
        now_ms: i64,
    ) -> Result<String, PluginError> {
        self.check_cap(plugin_id, cap, method, now_ms)?;
        let ns = validate_kb_namespace(namespace).map_err(PluginError::InvalidArgs)?;
        let allowed = {
            let g = self
                .kb_namespaces_by_plugin
                .read()
                .unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id).is_some_and(|set| set.contains(&ns))
        };
        if !allowed {
            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                audit_id: next_audit_id("pa-hc", now_ms),
                plugin_id: plugin_id.to_owned(),
                event: "host_callback".into(),
                status: "forbidden".into(),
                detail: format!("method={method} forbidden_namespace={ns}"),
                elapsed_ms: 0,
                created_at: now_ms,
            });
            return Err(PluginError::Forbidden(format!(
                "plugin `{plugin_id}` is not authorized for kb namespace `{ns}`"
            )));
        }
        Ok(ns)
    }

    fn check_cap(
        &self,
        plugin_id: &str,
        cap: PluginHostCapability,
        method: &str,
        now_ms: i64,
    ) -> Result<(), PluginError> {
        let allowed = {
            let g = self
                .caps_by_plugin
                .read()
                .unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id).is_some_and(|set| set.contains(&cap))
        };
        if !allowed {
            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                audit_id: next_audit_id("pa-hc", now_ms),
                plugin_id: plugin_id.to_owned(),
                event: "host_callback".into(),
                status: "forbidden".into(),
                detail: format!("method={method} missing={}", cap.as_str()),
                elapsed_ms: 0,
                created_at: now_ms,
            });
            return Err(PluginError::Forbidden(format!(
                "missing host capability: {}",
                cap.as_str()
            )));
        }
        Ok(())
    }

    fn record_cb_audit(
        &self,
        plugin_id: &str,
        method: &str,
        status: &str,
        elapsed_ms: i64,
        now_ms: i64,
    ) {
        let _ = self.store.record_plugin_audit(&PluginAuditEntry {
            audit_id: next_audit_id("pa-hc", now_ms),
            plugin_id: plugin_id.to_owned(),
            event: "host_callback".into(),
            status: status.to_owned(),
            detail: format!("method={method}"),
            elapsed_ms,
            created_at: now_ms,
        });
    }

    fn dispatch_jsonrpc(
        &self,
        plugin_id: &str,
        method: &str,
        params: &Value,
        now_ms: i64,
    ) -> Result<Value, (i64, String)> {
        let map_err = |e: PluginError| match e {
            PluginError::Forbidden(m) => (JSONRPC_FORBIDDEN, m),
            PluginError::InvalidArgs(m) => (JSONRPC_INVALID_PARAMS, m),
            PluginError::NotSupported(m) => (JSONRPC_METHOD_NOT_FOUND, m),
            other => (JSONRPC_INTERNAL_ERROR, other.to_string()),
        };
        match method {
            "host/presence" => {
                let ts = params
                    .get("now_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(now_ms);
                let snap = self.get_presence(plugin_id, ts).map_err(map_err)?;
                serde_json::to_value(snap).map_err(|e| (JSONRPC_INTERNAL_ERROR, e.to_string()))
            }
            "host/external_lock/acquire" => {
                let mut req: ExternalActivityLockReq = serde_json::from_value(params.clone())
                    .map_err(|e| (JSONRPC_INVALID_PARAMS, format!("invalid lock request: {e}")))?;
                if req.source.trim().is_empty() {
                    req.source = format!("plugin:{plugin_id}");
                }
                self.acquire_external_lock(plugin_id, &req, now_ms)
                    .map_err(map_err)
            }
            "host/external_lock/release" => {
                let lock_id = params
                    .get("lock_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing lock_id".into()))?;
                self.release_external_lock(plugin_id, lock_id, now_ms)
                    .map_err(map_err)
            }
            "host/feature_enabled" => {
                let scope = params
                    .get("scope")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing scope".into()))?;
                let feature = params
                    .get("feature")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing feature".into()))?;
                let enabled = self
                    .is_feature_enabled(plugin_id, scope, feature)
                    .map_err(map_err)?;
                Ok(json!({ "enabled": enabled }))
            }
            "host/outbound/send" => {
                let conversation = params
                    .get("conversation")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing conversation".into()))?;
                let segments: Vec<OutboundSegment> = params
                    .get("segments")
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing segments".into()))
                    .and_then(|v| {
                        serde_json::from_value(v.clone()).map_err(|e| {
                            tracing::warn!(
                                plugin_id,
                                error = %e,
                                "host/outbound/send rejected invalid outbound segments"
                            );
                            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                                audit_id: next_audit_id("pa-hc", now_ms),
                                plugin_id: plugin_id.to_owned(),
                                event: "host_callback".into(),
                                status: "invalid_args".into(),
                                detail: format!("method=host/outbound/send err={e}"),
                                elapsed_ms: 0,
                                created_at: now_ms,
                            });
                            (
                                JSONRPC_INVALID_PARAMS,
                                format!("invalid outbound segments: {e}"),
                            )
                        })
                    })?;
                let (message_id, action_id) = self
                    .enqueue_rich_outbound(plugin_id, conversation, &segments, now_ms)
                    .map_err(map_err)?;
                Ok(json!({ "message_id": message_id, "action_id": action_id }))
            }
            "host/llm/complete" => {
                let req: PluginLlmRequest = serde_json::from_value(params.clone())
                    .map_err(|e| (JSONRPC_INVALID_PARAMS, format!("invalid llm request: {e}")))?;
                let res = self
                    .llm_complete(plugin_id, &req, now_ms)
                    .map_err(map_err)?;
                serde_json::to_value(res).map_err(|e| (JSONRPC_INTERNAL_ERROR, e.to_string()))
            }
            "host/media/complete" => {
                let req: PluginMediaRequest =
                    serde_json::from_value(params.clone()).map_err(|e| {
                        (
                            JSONRPC_INVALID_PARAMS,
                            format!("invalid media request: {e}"),
                        )
                    })?;
                let res = self
                    .media_complete(plugin_id, &req, now_ms)
                    .map_err(map_err)?;
                serde_json::to_value(res).map_err(|e| (JSONRPC_INTERNAL_ERROR, e.to_string()))
            }
            "host/media/recent" => {
                let conversation = params
                    .get("conversation")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing conversation".into()))?;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 20) as usize;
                let items = self
                    .recent_conversation_media(plugin_id, conversation, limit, now_ms)
                    .map_err(map_err)?;
                Ok(json!({ "items": items }))
            }
            "host/proactive/enqueue" => {
                let req: ProactiveCandidateCreateReq = serde_json::from_value(params.clone())
                    .map_err(|e| {
                        (
                            JSONRPC_INVALID_PARAMS,
                            format!("invalid proactive candidate request: {e}"),
                        )
                    })?;
                self.enqueue_proactive_candidate(plugin_id, &req, now_ms)
                    .map_err(map_err)
            }
            HOST_METHOD_EVOLUTION_EVIDENCE => {
                let mut req: PluginEvolutionEvidenceReq = serde_json::from_value(params.clone())
                    .map_err(|e| {
                        (
                            JSONRPC_INVALID_PARAMS,
                            format!("invalid evolution evidence request: {e}"),
                        )
                    })?;
                if req.now_ms.is_none() {
                    req.now_ms = Some(now_ms);
                }
                self.record_evolution_evidence(plugin_id, &req)
                    .map_err(map_err)?;
                Ok(json!({ "ok": true }))
            }
            HOST_METHOD_CHAT_INBOUND => {
                let mut req: PluginInboundChatReq = serde_json::from_value(params.clone())
                    .map_err(|e| {
                        (
                            JSONRPC_INVALID_PARAMS,
                            format!("invalid inbound chat request: {e}"),
                        )
                    })?;
                if req.now_ms <= 0 {
                    req.now_ms = now_ms;
                }
                let resp = self.inbound_chat(plugin_id, &req).map_err(map_err)?;
                serde_json::to_value(resp).map_err(|e| (JSONRPC_INTERNAL_ERROR, e.to_string()))
            }
            HOST_METHOD_KB_SEARCH => {
                let namespace = params
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing namespace".into()))?;
                let query = params
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let tag = params
                    .get("tag")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(6)
                    .clamp(1, 50);
                let hits = self
                    .kb_search(plugin_id, namespace, query, tag, limit)
                    .map_err(map_err)?;
                Ok(json!({ "hits": hits }))
            }
            HOST_METHOD_KB_READ => {
                let namespace = params
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing namespace".into()))?;
                let slug_or_id = params
                    .get("slug_or_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing slug_or_id".into()))?;
                let resp = self
                    .kb_read_full(plugin_id, namespace, slug_or_id)
                    .map_err(map_err)?;
                serde_json::to_value(resp).map_err(|e| (JSONRPC_INTERNAL_ERROR, e.to_string()))
            }
            HOST_METHOD_KB_UPSERT => {
                let req: KbUpsertReq = serde_json::from_value(params.clone()).map_err(|e| {
                    (
                        JSONRPC_INVALID_PARAMS,
                        format!("invalid kb upsert request: {e}"),
                    )
                })?;
                let note = self.kb_upsert(plugin_id, &req, now_ms).map_err(map_err)?;
                Ok(json!({ "note": note }))
            }
            HOST_METHOD_KB_DELETE => {
                let namespace = params
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing namespace".into()))?;
                let slug_or_id = params
                    .get("slug_or_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (JSONRPC_INVALID_PARAMS, "missing slug_or_id".into()))?;
                let deleted = self
                    .kb_delete(plugin_id, namespace, slug_or_id, now_ms)
                    .map_err(map_err)?;
                Ok(json!({ "deleted": deleted }))
            }
            _ => Err((
                JSONRPC_METHOD_NOT_FOUND,
                format!("unknown host callback method: {method}"),
            )),
        }
    }
}

impl PluginHost for RuntimePluginHost {
    fn get_presence(
        &self,
        plugin_id: &str,
        now_ms: i64,
    ) -> Result<PluginPresenceSnapshot, PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::PresenceRead,
            "host/presence",
            now_ms,
        )?;
        let snap = self
            .store
            .presence_snapshot_for_plugin(now_ms)
            .map_err(|e| PluginError::Execution(format!("presence lookup failed: {e:?}")))?;
        self.record_cb_audit(
            plugin_id,
            "host/presence",
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(PluginPresenceSnapshot {
            presence: snap.presence,
            current_activity: snap.current_activity,
            current_location: snap.current_location,
            active_external_lock: snap.active_external_lock,
            now_ms: snap.now_ms,
            tz_offset_ms: snap.tz_offset_ms,
            location_display_name: snap.location_display_name,
            location_indoor: snap.location_indoor,
            weather_label: snap.weather_label,
            lighting_band: snap.lighting_band,
            local_hour: snap.local_hour,
            sleep_phase: snap.sleep_phase,
            activity_summary: snap.activity_summary,
        })
    }

    fn acquire_external_lock(
        &self,
        plugin_id: &str,
        req: &ExternalActivityLockReq,
        now_ms: i64,
    ) -> Result<Value, PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::ExternalLock,
            "host/external_lock/acquire",
            now_ms,
        )?;
        let res = self
            .store
            .admin_acquire_external_activity_lock(req, now_ms)
            .map_err(|e| PluginError::Execution(format!("acquire_external_lock failed: {e:?}")))?;
        self.record_cb_audit(
            plugin_id,
            "host/external_lock/acquire",
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(res)
    }

    fn release_external_lock(
        &self,
        plugin_id: &str,
        lock_id: &str,
        now_ms: i64,
    ) -> Result<Value, PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::ExternalLock,
            "host/external_lock/release",
            now_ms,
        )?;
        let res = self
            .store
            .admin_release_external_activity_lock(lock_id, now_ms)
            .map_err(|e| PluginError::Execution(format!("release_external_lock failed: {e:?}")))?;
        self.record_cb_audit(
            plugin_id,
            "host/external_lock/release",
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(res)
    }

    fn is_feature_enabled(
        &self,
        plugin_id: &str,
        scope: &str,
        feature: &str,
    ) -> Result<bool, PluginError> {
        let now_ms = self.business_now_ms();
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::FeatureGateRead,
            "host/feature_enabled",
            now_ms,
        )?;
        let res = self
            .store
            .is_plugin_feature_enabled(scope, feature)
            .map_err(|e| PluginError::Execution(format!("feature lookup failed: {e:?}")))?;
        self.record_cb_audit(
            plugin_id,
            "host/feature_enabled",
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(res)
    }

    fn enqueue_rich_outbound(
        &self,
        plugin_id: &str,
        conversation: &str,
        segments: &[OutboundSegment],
        now_ms: i64,
    ) -> Result<(String, String), PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::OutboundMedia,
            "host/outbound/send",
            now_ms,
        )?;
        let media_cfg = self.outbound_media_snapshot();
        if let Err(e) = validate_outbound_segments_sandbox(&media_cfg, segments) {
            tracing::warn!(
                plugin_id,
                error = %e,
                "host/outbound/send rejected by outbound media sandbox"
            );
            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                audit_id: next_audit_id("pa-hc", now_ms),
                plugin_id: plugin_id.to_owned(),
                event: "host_callback".into(),
                status: "denied_media".into(),
                detail: format!("method=host/outbound/send err={e}"),
                elapsed_ms: t0.elapsed().as_millis() as i64,
                created_at: now_ms,
            });
            return Err(e);
        }
        let mut exists = self
            .store
            .conversation_exists(conversation)
            .map_err(|e| PluginError::Execution(format!("conversation check failed: {e:?}")))?;
        if !exists {
            let required_feature = self
                .store
                .load_plugin_config(plugin_id)
                .ok()
                .flatten()
                .and_then(|cfg| cfg.requires_feature);
            exists = self
                .store
                .ensure_group_member_private_route_for_plugin(
                    conversation,
                    required_feature.as_deref(),
                    now_ms,
                )
                .map_err(|e| {
                    PluginError::Execution(format!("private route provision failed: {e:?}"))
                })?;
        }
        if !exists {
            let err = PluginError::Forbidden(format!(
                "unknown or unauthorized conversation: {conversation}"
            ));
            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                audit_id: next_audit_id("pa-hc", now_ms),
                plugin_id: plugin_id.to_owned(),
                event: "host_callback".into(),
                status: "forbidden".into(),
                detail: "method=host/outbound/send err=unknown_conversation".into(),
                elapsed_ms: t0.elapsed().as_millis() as i64,
                created_at: now_ms,
            });
            return Err(err);
        }
        let pair = self
            .store
            .enqueue_rich_outbound(conversation, None, segments, now_ms)
            .map_err(|e| PluginError::Execution(format!("enqueue_rich_outbound failed: {e:?}")))?;
        self.record_cb_audit(
            plugin_id,
            "host/outbound/send",
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(pair)
    }

    fn llm_complete(
        &self,
        plugin_id: &str,
        req: &PluginLlmRequest,
        now_ms: i64,
    ) -> Result<PluginLlmResponse, PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::LlmComplete,
            "host/llm/complete",
            now_ms,
        )?;
        let slot_opt = req.slot.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(slot_key) = slot_opt {
            let Some(meta) = slot_meta(slot_key) else {
                return Err(PluginError::InvalidArgs(format!(
                    "unknown host llm slot: {slot_key}"
                )));
            };
            if !meta.accepts_capability(ModelCapability::Chat) {
                return Err(PluginError::InvalidArgs(format!(
                    "slot '{slot_key}' does not accept text completion"
                )));
            }
        }
        let snap = self.hub.snapshot();
        match snap.complete_slot_with_meta(
            slot_opt,
            &req.system_prompt,
            &req.user_prompt,
            req.contains_private_data,
            req.max_tokens,
        ) {
            Ok((text, model, _meta)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/llm/complete",
                    "ok",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Ok(PluginLlmResponse { text, model })
            }
            Err(silian_kernel::ModelError::SlotDisabled(slot_key)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/llm/complete",
                    "disabled",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::NotSupported(format!(
                    "slot_disabled:{slot_key}"
                )))
            }
            Err(silian_kernel::ModelError::Unconfigured) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/llm/complete",
                    "unconfigured",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::NotSupported("providers_unconfigured".into()))
            }
            Err(silian_kernel::ModelError::Unauthorized) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/llm/complete",
                    "denied_privacy",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Forbidden(
                    "host llm endpoint denied request (privacy or auth)".into(),
                ))
            }
            Err(silian_kernel::ModelError::Timeout) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/llm/complete",
                    "timeout",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Timeout("host llm completion timed out".into()))
            }
            Err(other) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/llm/complete",
                    "error",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Execution(format!("host llm error: {other:?}")))
            }
        }
    }

    fn media_complete(
        &self,
        plugin_id: &str,
        req: &PluginMediaRequest,
        now_ms: i64,
    ) -> Result<PluginMediaResponse, PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::LlmComplete,
            "host/media/complete",
            now_ms,
        )?;
        let slot_key = req.slot.trim();
        if !matches!(slot_key, "media.omni" | "media.audio" | "media.video") {
            return Err(PluginError::InvalidArgs(format!(
                "invalid media slot: {slot_key} (expected media.omni, media.audio, or media.video)"
            )));
        }
        if req.media_items.len() > MAX_MEDIA_ITEMS_PER_CALL {
            return Err(PluginError::InvalidArgs(format!(
                "too many media_items (max {MAX_MEDIA_ITEMS_PER_CALL})"
            )));
        }

        let media_cfg = self.outbound_media_snapshot();
        let mut allowed_roots: Vec<PathBuf> = media_cfg
            .allowed_outbound_roots
            .iter()
            .filter_map(|r| std::fs::canonicalize(r).ok())
            .collect();
        if let Ok(canon_data) = std::fs::canonicalize(&self.data_dir) {
            allowed_roots.push(canon_data);
        }

        let mut total_bytes = 0usize;
        let mut payloads = Vec::with_capacity(req.media_items.len());
        for item in &req.media_items {
            let mime = item.mime_type.trim().to_ascii_lowercase();
            if !(mime.starts_with("image/")
                || mime.starts_with("audio/")
                || mime.starts_with("video/"))
            {
                return Err(PluginError::InvalidArgs(format!(
                    "unsupported media mime_type: {mime}"
                )));
            }
            if let Some(raw_b64) = item
                .base64_data
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let decoded = BASE64.decode(raw_b64).map_err(|_| {
                    PluginError::InvalidArgs("invalid base64_data in media_items".into())
                })?;
                total_bytes = total_bytes.saturating_add(decoded.len());
                if total_bytes > MAX_MEDIA_TOTAL_BYTES {
                    return Err(PluginError::InvalidArgs(format!(
                        "total media payload exceeds {} bytes",
                        MAX_MEDIA_TOTAL_BYTES
                    )));
                }
                payloads.push(MediaPayloadItem {
                    mime_type: mime,
                    base64_data: raw_b64.to_owned(),
                });
            } else if let Some(local_path) = item
                .local_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let canon = std::fs::canonicalize(Path::new(local_path)).map_err(|_| {
                    PluginError::Forbidden(
                        "media local_path does not exist or cannot resolve".into(),
                    )
                })?;
                if !allowed_roots.iter().any(|root| canon.starts_with(root)) {
                    return Err(PluginError::Forbidden(
                        "media local_path escapes allowed sandbox roots".into(),
                    ));
                }
                let meta = std::fs::metadata(&canon).map_err(|_| {
                    PluginError::Forbidden("unable to stat media local_path".into())
                })?;
                if !meta.is_file() {
                    return Err(PluginError::Forbidden(
                        "media local_path is not a regular file".into(),
                    ));
                }
                let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
                if total_bytes.saturating_add(file_len) > MAX_MEDIA_TOTAL_BYTES {
                    return Err(PluginError::InvalidArgs(format!(
                        "total media payload exceeds {} bytes",
                        MAX_MEDIA_TOTAL_BYTES
                    )));
                }
                let bytes = std::fs::read(&canon).map_err(|_| {
                    PluginError::Execution("failed to read media local_path".into())
                })?;
                total_bytes = total_bytes.saturating_add(bytes.len());
                if total_bytes > MAX_MEDIA_TOTAL_BYTES {
                    return Err(PluginError::InvalidArgs(format!(
                        "total media payload exceeds {} bytes",
                        MAX_MEDIA_TOTAL_BYTES
                    )));
                }
                payloads.push(MediaPayloadItem {
                    mime_type: mime,
                    base64_data: BASE64.encode(&bytes),
                });
            } else {
                return Err(PluginError::InvalidArgs(
                    "each media item requires base64_data or local_path".into(),
                ));
            }
        }

        let snap = self.hub.snapshot();
        match snap.complete_media(
            slot_key,
            &req.system_prompt,
            &req.user_prompt,
            &payloads,
            req.max_tokens,
            req.temperature,
            req.contains_private_data,
        ) {
            Ok((text, model, used_slot)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/media/complete",
                    "ok",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Ok(PluginMediaResponse {
                    text,
                    model,
                    slot: used_slot,
                })
            }
            Err(silian_kernel::ModelError::SlotDisabled(s)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/media/complete",
                    "disabled",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::NotSupported(format!("slot_disabled:{s}")))
            }
            Err(silian_kernel::ModelError::Unconfigured) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/media/complete",
                    "unconfigured",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::NotSupported("media_slot_unconfigured".into()))
            }
            Err(silian_kernel::ModelError::Unauthorized) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/media/complete",
                    "denied_privacy",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Forbidden(
                    "host media endpoint denied request (privacy or auth)".into(),
                ))
            }
            Err(silian_kernel::ModelError::Timeout) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/media/complete",
                    "timeout",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Timeout(
                    "host media completion timed out".into(),
                ))
            }
            Err(other) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/media/complete",
                    "error",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Execution(format!(
                    "host media error: {other:?}"
                )))
            }
        }
    }

    fn image_generate(
        &self,
        plugin_id: &str,
        req: &PluginImageGenRequest,
        now_ms: i64,
    ) -> Result<PluginImageGenResponse, PluginError> {
        let t0 = Instant::now();
        let snap = self.hub.snapshot();
        match snap.generate_image(
            &req.prompt,
            &req.aspect_ratio,
            &req.area,
            req.highspeed,
            &req.reference_data_uris,
            req.contains_private_data,
        ) {
            Ok(outcome) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/image/generate",
                    "ok",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Ok(PluginImageGenResponse {
                    image_bytes: outcome.image_bytes,
                    model: outcome.model,
                    revised_prompt: outcome.revised_prompt,
                    size: outcome.size,
                })
            }
            Err(ImageGenError::Unconfigured) => Err(PluginError::NotSupported(
                "plugin_image_gen_unconfigured".into(),
            )),
            Err(ImageGenError::Forbidden(m)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/image/generate",
                    "forbidden",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Forbidden(m))
            }
            Err(ImageGenError::Timeout(m)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/image/generate",
                    "timeout",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Timeout(m))
            }
            Err(ImageGenError::Transport(m)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/image/generate",
                    "transport_error",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Transport(m))
            }
            Err(ImageGenError::Execution(m)) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/image/generate",
                    "error",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Execution(m))
            }
        }
    }

    fn recent_conversation_media(
        &self,
        plugin_id: &str,
        conversation: &str,
        limit: usize,
        now_ms: i64,
    ) -> Result<Vec<PluginInboundMediaItem>, PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::MediaRead,
            "host/media/recent",
            now_ms,
        )?;
        let rows = self
            .store
            .recent_conversation_media_for_plugin(conversation, limit)
            .map_err(|e| PluginError::Execution(format!("recent media lookup failed: {e:?}")))?;
        self.record_cb_audit(
            plugin_id,
            "host/media/recent",
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(rows
            .into_iter()
            .map(|r| PluginInboundMediaItem {
                media_id: r.media_id,
                message_id: r.message_id,
                conversation: r.conversation,
                audience_kind: r.audience_kind,
                local_path: r.local_path,
                sha256: r.sha256,
                dhash: r.dhash,
                mime: r.mime,
                is_sticker: r.is_sticker,
                caption: r.caption,
                ocr_text: r.ocr_text,
                tags: r.tags,
                mood: r.mood,
                created_at: r.created_at,
            })
            .collect())
    }

    fn enqueue_proactive_candidate(
        &self,
        plugin_id: &str,
        req: &ProactiveCandidateCreateReq,
        now_ms: i64,
    ) -> Result<Value, PluginError> {
        let t0 = Instant::now();
        self.check_cap(
            plugin_id,
            PluginHostCapability::ProactiveEnqueue,
            "host/proactive/enqueue",
            now_ms,
        )?;
        match self.store.admin_create_proactive_candidate(req, now_ms) {
            Ok(v) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/proactive/enqueue",
                    "ok",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Ok(v)
            }
            Err(Error::Invalid) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/proactive/enqueue",
                    "invalid",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::InvalidArgs(
                    "invalid proactive candidate arguments".into(),
                ))
            }
            Err(other) => {
                self.record_cb_audit(
                    plugin_id,
                    "host/proactive/enqueue",
                    "error",
                    t0.elapsed().as_millis() as i64,
                    now_ms,
                );
                Err(PluginError::Execution(format!(
                    "proactive enqueue failed: {other:?}"
                )))
            }
        }
    }

    fn list_visual_references(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<PluginVisualReference>, PluginError> {
        let t0 = Instant::now();
        let now_ms = self.business_now_ms();
        let rows = self
            .store
            .list_enabled_visual_references()
            .map_err(|e| PluginError::Execution(format!("visual reference list failed: {e:?}")))?;
        self.record_cb_audit(
            plugin_id,
            "host/visual_assets/list",
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(rows
            .into_iter()
            .map(|r| PluginVisualReference {
                asset_id: r.asset_id,
                category: r.category,
                variant: r.variant,
                display_name: r.display_name,
                caption_template: r.caption_template,
                tags: r.tags,
                priority: r.priority,
                mime_type: r.mime_type,
                file_path: r.file_path,
            })
            .collect())
    }

    fn record_evolution_evidence(
        &self,
        plugin_id: &str,
        req: &PluginEvolutionEvidenceReq,
    ) -> Result<(), PluginError> {
        let t0 = Instant::now();
        let now_ms = req.now_ms.unwrap_or_else(|| self.business_now_ms());
        let source_kind = if req.source_kind.trim() == "life_diary" {
            "life_diary"
        } else {
            "media_life"
        };
        let source_ref = if req.source_ref.trim().is_empty() {
            format!("plugin:{plugin_id}")
        } else {
            req.source_ref.trim().to_owned()
        };
        let accepted = self
            .store
            .record_evolution_evidence(
                source_kind,
                &source_ref,
                "",
                "self",
                false,
                &req.content,
                now_ms,
            )
            .map_err(|e| {
                PluginError::Execution(format!("record evolution evidence failed: {e:?}"))
            })?;
        self.record_cb_audit(
            plugin_id,
            HOST_METHOD_EVOLUTION_EVIDENCE,
            if accepted { "ok" } else { "filtered" },
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(())
    }

    fn inbound_chat(
        &self,
        plugin_id: &str,
        req: &PluginInboundChatReq,
    ) -> Result<PluginInboundChatResp, PluginError> {
        let t0 = Instant::now();
        let now_ms = if req.now_ms > 0 {
            req.now_ms
        } else {
            self.business_now_ms()
        };
        self.check_cap(
            plugin_id,
            PluginHostCapability::InboundChat,
            HOST_METHOD_CHAT_INBOUND,
            now_ms,
        )?;
        let surface_id = sanitize_inbound_surface_id(&req.surface_id)?;
        let sender_name = sanitize_inbound_sender_name(&req.sender_name)?;
        let text = sanitize_inbound_chat_text(&req.text)?;
        let clean_req = PluginInboundChatReq {
            surface_id,
            sender_name,
            is_owner: req.is_owner,
            text,
            now_ms,
            tz_offset_ms: req.tz_offset_ms,
        };
        let handler = {
            let g = self
                .inbound_chat_handler
                .read()
                .unwrap_or_else(|e| e.into_inner());
            g.clone()
        }
        .ok_or_else(|| PluginError::NotSupported("inbound_chat handler is not attached".into()))?;
        let res = handler.handle_inbound_chat(plugin_id, &clean_req);
        let elapsed_ms = t0.elapsed().as_millis() as i64;
        // Strict body-free audit metadata: ZERO raw inbound/outbound chat text!
        match &res {
            Ok(resp) => {
                let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                    audit_id: next_audit_id("pa-hc", now_ms),
                    plugin_id: plugin_id.to_owned(),
                    event: "host_callback".into(),
                    status: "ok".into(),
                    detail: format!(
                        "method={HOST_METHOD_CHAT_INBOUND} is_owner={} replied={}",
                        clean_req.is_owner, resp.replied
                    ),
                    elapsed_ms,
                    created_at: now_ms,
                });
            }
            Err(_) => {
                let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                    audit_id: next_audit_id("pa-hc", now_ms),
                    plugin_id: plugin_id.to_owned(),
                    event: "host_callback".into(),
                    status: "error".into(),
                    detail: format!(
                        "method={HOST_METHOD_CHAT_INBOUND} is_owner={}",
                        clean_req.is_owner
                    ),
                    elapsed_ms,
                    created_at: now_ms,
                });
            }
        }
        res
    }

    fn kb_search(
        &self,
        plugin_id: &str,
        namespace: &str,
        query: Option<&str>,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<KbSearchHit>, PluginError> {
        let t0 = Instant::now();
        let now_ms = self.business_now_ms();
        let ns = self.check_kb_access(
            plugin_id,
            PluginHostCapability::KnowledgeRead,
            namespace,
            HOST_METHOD_KB_SEARCH,
            now_ms,
        )?;
        let hits = self
            .knowledge
            .search(&ns, query, tag, limit.min(50))
            .map_err(PluginError::InvalidArgs)?;
        self.record_cb_audit(
            plugin_id,
            HOST_METHOD_KB_SEARCH,
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(hits)
    }

    fn kb_read(
        &self,
        plugin_id: &str,
        namespace: &str,
        slug_or_id: &str,
    ) -> Result<Option<KbNoteDto>, PluginError> {
        Ok(self.kb_read_full(plugin_id, namespace, slug_or_id)?.note)
    }

    fn kb_read_full(
        &self,
        plugin_id: &str,
        namespace: &str,
        slug_or_id: &str,
    ) -> Result<PluginKbReadResp, PluginError> {
        let t0 = Instant::now();
        let now_ms = self.business_now_ms();
        let ns = self.check_kb_access(
            plugin_id,
            PluginHostCapability::KnowledgeRead,
            namespace,
            HOST_METHOD_KB_READ,
            now_ms,
        )?;
        let (note, rules_markdown) = self
            .knowledge
            .read(&ns, slug_or_id)
            .map_err(PluginError::InvalidArgs)?;
        self.record_cb_audit(
            plugin_id,
            HOST_METHOD_KB_READ,
            "ok",
            t0.elapsed().as_millis() as i64,
            now_ms,
        );
        Ok(PluginKbReadResp {
            note,
            rules_markdown,
        })
    }

    fn kb_upsert(
        &self,
        plugin_id: &str,
        req: &KbUpsertReq,
        now_ms: i64,
    ) -> Result<KbNoteDto, PluginError> {
        let t0 = Instant::now();
        let ts = if now_ms > 0 {
            now_ms
        } else {
            self.business_now_ms()
        };
        let _ns = self.check_kb_access(
            plugin_id,
            PluginHostCapability::KnowledgeWrite,
            &req.namespace,
            HOST_METHOD_KB_UPSERT,
            ts,
        )?;
        let actor_label = format!("plugin:{plugin_id}");
        let note = self
            .knowledge
            .upsert(req, &actor_label, &actor_label, ts)
            .map_err(|e| match e {
                KbStoreError::InvalidArgs(m) => PluginError::InvalidArgs(m),
                KbStoreError::QuotaExceeded => {
                    PluginError::InvalidArgs("namespace_quota_exceeded".into())
                }
                KbStoreError::NotFound => {
                    PluginError::InvalidArgs("knowledge note not found".into())
                }
                KbStoreError::Unavailable(m) => {
                    PluginError::Execution(format!("kb_upsert failed: {m}"))
                }
            })?;
        self.record_cb_audit(
            plugin_id,
            HOST_METHOD_KB_UPSERT,
            "ok",
            t0.elapsed().as_millis() as i64,
            ts,
        );
        Ok(note)
    }

    fn kb_delete(
        &self,
        plugin_id: &str,
        namespace: &str,
        slug_or_id: &str,
        now_ms: i64,
    ) -> Result<bool, PluginError> {
        let t0 = Instant::now();
        let ts = if now_ms > 0 {
            now_ms
        } else {
            self.business_now_ms()
        };
        let ns = self.check_kb_access(
            plugin_id,
            PluginHostCapability::KnowledgeWrite,
            namespace,
            HOST_METHOD_KB_DELETE,
            ts,
        )?;
        let actor_label = format!("plugin:{plugin_id}");
        let deleted = self
            .knowledge
            .delete(Some(&ns), slug_or_id, &actor_label, ts)
            .map_err(|e| match e {
                Error::Invalid => PluginError::InvalidArgs("invalid kb_delete arguments".into()),
                other => PluginError::Execution(format!("kb_delete failed: {other:?}")),
            })?;
        self.record_cb_audit(
            plugin_id,
            HOST_METHOD_KB_DELETE,
            "ok",
            t0.elapsed().as_millis() as i64,
            ts,
        );
        Ok(deleted)
    }

    fn notify_tools_changed(&self, plugin_id: &str) -> Result<(), PluginError> {
        let Some(mgr) = self.manager_weak.get().and_then(Weak::upgrade) else {
            return Err(PluginError::Transport(
                "plugin manager is no longer active".into(),
            ));
        };
        mgr.refresh_plugin_tools(plugin_id)
    }
}

// ---------- Full-Duplex Asynchronous Multiplexed Sidecar Transport ----------

enum OutgoingFrame {
    Line(String),
    Stop,
}

fn send_outgoing_json(
    tx: &mpsc::SyncSender<OutgoingFrame>,
    val: &impl serde::Serialize,
) -> Result<(), PluginError> {
    let encoded = serde_json::to_string(val)
        .map_err(|e| PluginError::Transport(format!("serialize jsonrpc failed: {e}")))?;
    tx.send(OutgoingFrame::Line(encoded))
        .map_err(|_| PluginError::Transport("sidecar writer channel closed".into()))
}

struct CallbackGate {
    active: Mutex<usize>,
    max: usize,
}

impl CallbackGate {
    fn new(max: usize) -> Self {
        Self {
            active: Mutex::new(0),
            max,
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Option<CallbackPermit> {
        let mut count = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if *count >= self.max {
            return None;
        }
        *count = count.saturating_add(1);
        Some(CallbackPermit {
            gate: Arc::clone(self),
        })
    }
}

struct CallbackPermit {
    gate: Arc<CallbackGate>,
}

impl Drop for CallbackPermit {
    fn drop(&mut self) {
        let mut count = self.gate.active.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
    }
}

struct DuplexTransport {
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    out_tx: Mutex<Option<mpsc::SyncSender<OutgoingFrame>>>,
    pending_rpc: Arc<Mutex<HashMap<u64, mpsc::Sender<JsonRpcResponse>>>>,
    child: Mutex<Option<Child>>,
    pid: Option<u32>,
    #[cfg(unix)]
    managed_socket_path: Option<PathBuf>,
    #[cfg(unix)]
    uds_stream: Option<UnixStream>,
}

impl DuplexTransport {
    #[allow(clippy::too_many_arguments)]
    fn from_streams<R, W>(
        plugin_id: String,
        reader: R,
        mut writer: W,
        child: Option<Child>,
        #[cfg(unix)] managed_socket_path: Option<PathBuf>,
        #[cfg(unix)] uds_stream: Option<UnixStream>,
        host: Arc<RuntimePluginHost>,
        manager_weak: Weak<PluginManager>,
    ) -> Result<Arc<Self>, PluginError>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let pid = child.as_ref().map(Child::id);
        let alive = Arc::new(AtomicBool::new(true));
        let pending_rpc: Arc<Mutex<HashMap<u64, mpsc::Sender<JsonRpcResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (out_tx, out_rx) = mpsc::sync_channel::<OutgoingFrame>(DUPLEX_WRITER_CHANNEL_CAPACITY);

        let writer_alive = Arc::clone(&alive);
        let writer_pending = Arc::clone(&pending_rpc);
        let writer_name = format!("plugin-writer-{plugin_id}");
        thread::Builder::new()
            .name(writer_name)
            .spawn(move || {
                while let Ok(frame) = out_rx.recv() {
                    match frame {
                        OutgoingFrame::Line(line) => {
                            if writer.write_all(line.as_bytes()).is_err()
                                || writer.write_all(b"\n").is_err()
                                || writer.flush().is_err()
                            {
                                writer_alive.store(false, Ordering::Release);
                                let mut g =
                                    writer_pending.lock().unwrap_or_else(|e| e.into_inner());
                                g.clear();
                                break;
                            }
                        }
                        OutgoingFrame::Stop => {
                            let _ = writer.flush();
                            break;
                        }
                    }
                }
            })
            .map_err(|e| PluginError::Transport(format!("spawn plugin writer failed: {e}")))?;

        let reader_alive = Arc::clone(&alive);
        let reader_pending = Arc::clone(&pending_rpc);
        let reader_out_tx = out_tx.clone();
        let reader_plugin_id = plugin_id.clone();
        let refresh_state = Arc::new(Mutex::new((false, false)));
        let reader_name = format!("plugin-reader-{plugin_id}");
        thread::Builder::new()
            .name(reader_name)
            .spawn(move || {
                let mut buf_reader = BufReader::new(reader);
                let cb_gate = Arc::new(CallbackGate::new(MAX_CONCURRENT_HOST_CALLBACKS));
                loop {
                    let line = match read_bounded_ndjson_line(&mut buf_reader, MAX_MCP_FRAME_BYTES)
                    {
                        Ok(Some(l)) => l,
                        Ok(None) => break,
                        Err(e) => {
                            tracing::debug!(
                                plugin_id = %reader_plugin_id,
                                error = %e,
                                "sidecar duplex reader ended"
                            );
                            break;
                        }
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let frame = match parse_rpc_frame(trimmed) {
                        Ok(f) => f,
                        Err(e) => {
                            tracing::debug!(
                                plugin_id = %reader_plugin_id,
                                error = %e,
                                "ignoring malformed sidecar jsonrpc frame"
                            );
                            continue;
                        }
                    };
                    match frame {
                        IncomingRpcFrame::Response { id, result, error } => {
                            if let Some(req_id) = id
                                .as_u64()
                                .or_else(|| id.as_str().and_then(|s| s.parse::<u64>().ok()))
                            {
                                let sender = {
                                    let mut guard =
                                        reader_pending.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.remove(&req_id)
                                };
                                if let Some(tx) = sender {
                                    let _ = tx.send(JsonRpcResponse {
                                        jsonrpc: "2.0".into(),
                                        id,
                                        result,
                                        error,
                                    });
                                }
                            }
                        }
                        IncomingRpcFrame::Notification { method, .. } => {
                            if method == NOTIFICATION_TOOLS_LIST_CHANGED {
                                let should_spawn = {
                                    let mut st =
                                        refresh_state.lock().unwrap_or_else(|e| e.into_inner());
                                    st.1 = true;
                                    if !st.0 {
                                        st.0 = true;
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if should_spawn {
                                    let mgr_w = manager_weak.clone();
                                    let pid_c = reader_plugin_id.clone();
                                    let st_c = Arc::clone(&refresh_state);
                                    let spawn_res = thread::Builder::new()
                                        .name(format!("plugin-tools-refresh-{pid_c}"))
                                        .spawn(move || {
                                            loop {
                                                {
                                                    let mut st = st_c
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    st.1 = false;
                                                }
                                                if let Some(mgr) = mgr_w.upgrade() {
                                                    if let Err(e) = mgr.refresh_plugin_tools(&pid_c)
                                                    {
                                                        tracing::warn!(
                                                            plugin_id = %pid_c,
                                                            error = %e,
                                                            "background tools/list refresh failed"
                                                        );
                                                    }
                                                } else {
                                                    let mut st = st_c
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    st.0 = false;
                                                    break;
                                                }
                                                let mut st =
                                                    st_c.lock().unwrap_or_else(|e| e.into_inner());
                                                if !st.1 {
                                                    st.0 = false;
                                                    break;
                                                }
                                            }
                                        });
                                    if spawn_res.is_err() {
                                        let mut st =
                                            refresh_state.lock().unwrap_or_else(|e| e.into_inner());
                                        st.0 = false;
                                    }
                                }
                            }
                        }
                        IncomingRpcFrame::Request { id, method, params } => {
                            if !method.starts_with("host/") {
                                let resp = JsonRpcResponse::err(
                                    id,
                                    JSONRPC_METHOD_NOT_FOUND,
                                    format!("unsupported reverse method: {method}"),
                                );
                                let _ = send_outgoing_json(&reader_out_tx, &resp);
                                continue;
                            }
                            let Some(permit) = cb_gate.try_acquire() else {
                                let resp = JsonRpcResponse::err(
                                    id,
                                    JSONRPC_INTERNAL_ERROR,
                                    "host callback concurrency limit reached",
                                );
                                let _ = send_outgoing_json(&reader_out_tx, &resp);
                                continue;
                            };
                            let host_c = Arc::clone(&host);
                            let out_c = reader_out_tx.clone();
                            let pid_c = reader_plugin_id.clone();
                            let req_id = id.clone();
                            let spawn_res = thread::Builder::new()
                                .name(format!("plugin-host-cb-{pid_c}"))
                                .spawn(move || {
                                    let _permit = permit;
                                    let now_ms = host_c.business_now_ms();
                                    let resp = match host_c
                                        .dispatch_jsonrpc(&pid_c, &method, &params, now_ms)
                                    {
                                        Ok(res) => JsonRpcResponse::ok(req_id, res),
                                        Err((code, msg)) => JsonRpcResponse::err(req_id, code, msg),
                                    };
                                    let _ = send_outgoing_json(&out_c, &resp);
                                });
                            if let Err(e) = spawn_res {
                                let resp = JsonRpcResponse::err(
                                    id,
                                    JSONRPC_INTERNAL_ERROR,
                                    format!("failed to spawn host callback worker: {e}"),
                                );
                                let _ = send_outgoing_json(&reader_out_tx, &resp);
                            }
                        }
                    }
                }
                reader_alive.store(false, Ordering::Release);
                let mut guard = reader_pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.clear();
            })
            .map_err(|e| PluginError::Transport(format!("spawn plugin reader failed: {e}")))?;

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(1),
            alive,
            out_tx: Mutex::new(Some(out_tx)),
            pending_rpc,
            child: Mutex::new(child),
            pid,
            #[cfg(unix)]
            managed_socket_path,
            #[cfg(unix)]
            uds_stream,
        }))
    }

    fn pid(&self) -> Option<u32> {
        self.pid
    }

    fn check_exited(&self) -> Option<String> {
        {
            let mut g = self.child.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(child) = g.as_mut() {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        self.alive.store(false, Ordering::Release);
                        return Some(format!("exited({st})"));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.alive.store(false, Ordering::Release);
                        return Some(format!("wait_error({e})"));
                    }
                }
            }
        }
        if !self.alive.load(Ordering::Acquire) {
            return Some("stream_closed".into());
        }
        None
    }

    fn call(&self, method: &str, params: Value, timeout_ms: u64) -> Result<Value, PluginError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(PluginError::Transport("sidecar stream closed".into()));
        }
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = mpsc::channel();
        {
            let mut guard = self.pending_rpc.lock().unwrap_or_else(|e| e.into_inner());
            if !self.alive.load(Ordering::Acquire) {
                return Err(PluginError::Transport("sidecar stream closed".into()));
            }
            guard.insert(req_id, resp_tx);
        }

        let tx_clone = {
            let guard = self.out_tx.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let Some(out_tx) = tx_clone else {
            let mut guard = self.pending_rpc.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&req_id);
            return Err(PluginError::Transport("sidecar writer closed".into()));
        };

        let req = JsonRpcRequest::new(req_id, method, params);
        if let Err(e) = send_outgoing_json(&out_tx, &req) {
            let mut guard = self.pending_rpc.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&req_id);
            return Err(e);
        }

        let wait_dur = Duration::from_millis(timeout_ms.max(100));
        let resp = match resp_rx.recv_timeout(wait_dur) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut guard = self.pending_rpc.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&req_id);
                return Err(PluginError::Timeout(format!(
                    "sidecar rpc `{method}` timed out after {timeout_ms}ms"
                )));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let mut guard = self.pending_rpc.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&req_id);
                return Err(PluginError::Transport(format!(
                    "sidecar stream closed during `{method}`"
                )));
            }
        };

        if let Some(err) = resp.error {
            return Err(match err.code {
                JSONRPC_METHOD_NOT_FOUND => PluginError::NotSupported(err.message),
                JSONRPC_FORBIDDEN => PluginError::Forbidden(err.message),
                JSONRPC_INVALID_PARAMS => PluginError::InvalidArgs(err.message),
                _ => PluginError::Execution(format!("rpc error {}: {}", err.code, err.message)),
            });
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    fn send_notification(&self, method: &str, params: Option<Value>) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let tx_clone = {
            let guard = self.out_tx.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        if let Some(out_tx) = tx_clone {
            let notif = JsonRpcNotification::new(method, params);
            let _ = send_outgoing_json(&out_tx, &notif);
        }
    }

    fn shutdown(&self) {
        let mut exit_wait_ms = LEGACY_EXIT_WAIT_MS;
        if self.alive.load(Ordering::Acquire) {
            match self.call(
                "silian/shutdown",
                json!({}),
                GRACEFUL_SHUTDOWN_RPC_TIMEOUT_MS,
            ) {
                Ok(_) => {
                    exit_wait_ms = GRACEFUL_EXIT_WAIT_MS;
                }
                Err(PluginError::NotSupported(_)) => {
                    exit_wait_ms = LEGACY_EXIT_WAIT_MS;
                }
                Err(_) => {
                    exit_wait_ms = LEGACY_EXIT_WAIT_MS;
                }
            }
        }
        self.alive.store(false, Ordering::Release);
        {
            let mut guard = self.pending_rpc.lock().unwrap_or_else(|e| e.into_inner());
            guard.clear();
        }
        {
            let mut guard = self.out_tx.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tx) = guard.take() {
                let _ = tx.try_send(OutgoingFrame::Stop);
            }
        }
        #[cfg(unix)]
        if let Some(ref stream) = self.uds_stream {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let wait_until = Instant::now() + Duration::from_millis(exit_wait_ms);
            let mut exited = false;
            while Instant::now() < wait_until {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        #[cfg(unix)]
        if let Some(ref sock) = self.managed_socket_path {
            let _ = std::fs::remove_file(sock);
        }
    }
}

struct HttpConnection {
    endpoint: String,
    client: reqwest::blocking::Client,
    next_id: AtomicU64,
}

#[derive(Clone)]
enum ActiveConnection {
    Native(Arc<dyn NativePlugin>),
    Duplex(Arc<DuplexTransport>),
    Http(Arc<HttpConnection>),
}

impl ActiveConnection {
    fn pid(&self) -> Option<u32> {
        match self {
            Self::Duplex(c) => c.pid(),
            Self::Native(_) | Self::Http(_) => None,
        }
    }

    fn check_exited(&self) -> Option<String> {
        match self {
            Self::Duplex(c) => c.check_exited(),
            Self::Native(_) | Self::Http(_) => None,
        }
    }

    fn shutdown(&self) {
        match self {
            Self::Native(p) => {
                let _ = p.shutdown();
            }
            Self::Duplex(c) => {
                c.shutdown();
            }
            Self::Http(_) => {}
        }
    }

    fn rpc_call(&self, method: &str, params: Value, timeout_ms: u64) -> Result<Value, PluginError> {
        match self {
            Self::Duplex(c) => c.call(method, params, timeout_ms),
            Self::Http(c) => {
                let req_id = c.next_id.fetch_add(1, Ordering::Relaxed);
                rpc_roundtrip_http(c, req_id, method, params, timeout_ms)
            }
            Self::Native(_) => Err(PluginError::NotSupported(
                "native plugin does not use jsonrpc".into(),
            )),
        }
    }

    fn send_notification(&self, method: &str, params: Option<Value>) {
        if let Self::Duplex(c) = self {
            c.send_notification(method, params);
        }
    }
}

fn build_sanitized_command(
    entry: &PluginEntryConfig,
    plugin_data_dir: &Path,
    managed_socket_path: Option<&Path>,
    network: &NetworkProxyConfigDto,
) -> Result<Command, PluginError> {
    let cmd_str = entry
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PluginError::InvalidArgs("missing sidecar command".into()))?;
    std::fs::create_dir_all(plugin_data_dir)
        .map_err(|e| PluginError::Transport(format!("create plugin data dir failed: {e}")))?;

    let mut cmd = Command::new(cmd_str);
    cmd.args(&entry.args);
    if let Some(wd) = entry
        .working_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cmd.current_dir(wd);
    }

    // Strict minimal environment allowlist: clear everything first!
    cmd.env_clear();
    for key in SAFE_BASELINE_ENV_VARS {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    if network.sidecar_forward_env {
        match network.default_proxy_mode {
            GlobalProxyMode::Direct => {}
            GlobalProxyMode::Env => {
                for key in [
                    "HTTP_PROXY",
                    "HTTPS_PROXY",
                    "http_proxy",
                    "https_proxy",
                    "NO_PROXY",
                    "no_proxy",
                ] {
                    if let Ok(val) = std::env::var(key) {
                        cmd.env(key, val);
                    }
                }
            }
            GlobalProxyMode::Explicit => {
                let raw = network.default_proxy_url.trim();
                let lower = raw.to_ascii_lowercase();
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    cmd.env("HTTP_PROXY", raw);
                    cmd.env("HTTPS_PROXY", raw);
                    cmd.env("http_proxy", raw);
                    cmd.env("https_proxy", raw);
                    if !network.no_proxy.trim().is_empty() {
                        cmd.env("NO_PROXY", network.no_proxy.trim());
                        cmd.env("no_proxy", network.no_proxy.trim());
                    }
                } else if lower.starts_with("socks5://") || lower.starts_with("socks5h://") {
                    tracing::warn!(
                        plugin_id = %entry.id,
                        proxy = %redact_proxy_url(raw),
                        "skipping sidecar HTTP_PROXY injection: Python stdlib urllib does not natively support socks5 proxy URLs"
                    );
                }
            }
        }
    }
    cmd.env("SILIAN_PLUGIN_ID", &entry.id);
    cmd.env("SILIAN_PLUGIN_DATA_DIR", plugin_data_dir);
    cmd.env("SILIAN_PLUGIN_TRANSPORT", entry.transport.as_str());
    if let Some(sock) = managed_socket_path {
        cmd.env("SILIAN_PLUGIN_SOCKET", sock);
    }
    for (k, v) in &entry.static_env {
        cmd.env(k, v);
    }
    for allowed_key in &entry.env_allowlist {
        if let Ok(val) = std::env::var(allowed_key) {
            cmd.env(allowed_key, val);
        }
    }
    Ok(cmd)
}

fn spawn_stdio_duplex(
    entry: &PluginEntryConfig,
    plugin_data_dir: &Path,
    network: &NetworkProxyConfigDto,
    host: Arc<RuntimePluginHost>,
    manager_weak: Weak<PluginManager>,
) -> Result<Arc<DuplexTransport>, PluginError> {
    let mut cmd = build_sanitized_command(entry, plugin_data_dir, None, network)?;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| PluginError::Transport(format!("spawn managed_stdio failed: {e}")))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| PluginError::Transport("child stdin unavailable".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PluginError::Transport("child stdout unavailable".into()))?;
    DuplexTransport::from_streams(
        entry.id.clone(),
        stdout,
        stdin,
        Some(child),
        #[cfg(unix)]
        None,
        #[cfg(unix)]
        None,
        host,
        manager_weak,
    )
}

#[cfg(unix)]
fn spawn_managed_uds_duplex(
    entry: &PluginEntryConfig,
    base_dir: &Path,
    plugin_data_dir: &Path,
    timeout_ms: u64,
    network: &NetworkProxyConfigDto,
    host: Arc<RuntimePluginHost>,
    manager_weak: Weak<PluginManager>,
) -> Result<Arc<DuplexTransport>, PluginError> {
    let sock_path = match entry
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => PathBuf::from(p),
        None => base_dir
            .join("plugins")
            .join("run")
            .join(format!("{}.sock", entry.id)),
    };
    if let Some(parent) = sock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| PluginError::Transport(format!("create uds run dir failed: {e}")))?;
    }
    let _ = std::fs::remove_file(&sock_path);

    let mut cmd = build_sanitized_command(entry, plugin_data_dir, Some(&sock_path), network)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| PluginError::Transport(format!("spawn managed_uds failed: {e}")))?;

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(1_000, 15_000));
    let mut stream = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            let _ = std::fs::remove_file(&sock_path);
            return Err(PluginError::Transport(format!(
                "managed_uds sidecar exited before binding socket: {st}"
            )));
        }
        match UnixStream::connect(&sock_path) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => thread::sleep(Duration::from_millis(25)),
        }
    }
    let Some(stream) = stream else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&sock_path);
        return Err(PluginError::Timeout(
            "timed out waiting for managed_uds socket".into(),
        ));
    };
    let reader_stream = stream
        .try_clone()
        .map_err(|e| PluginError::Transport(format!("clone uds reader stream failed: {e}")))?;
    let writer_stream = stream
        .try_clone()
        .map_err(|e| PluginError::Transport(format!("clone uds writer stream failed: {e}")))?;
    DuplexTransport::from_streams(
        entry.id.clone(),
        reader_stream,
        writer_stream,
        Some(child),
        Some(sock_path),
        Some(stream),
        host,
        manager_weak,
    )
}

#[cfg(unix)]
fn connect_external_uds_duplex(
    plugin_id: &str,
    endpoint: &str,
    host: Arc<RuntimePluginHost>,
    manager_weak: Weak<PluginManager>,
) -> Result<Arc<DuplexTransport>, PluginError> {
    let stream = UnixStream::connect(endpoint).map_err(|e| {
        PluginError::Transport(format!("connect external_uds {endpoint} failed: {e}"))
    })?;
    let reader_stream = stream
        .try_clone()
        .map_err(|e| PluginError::Transport(format!("clone external_uds reader failed: {e}")))?;
    let writer_stream = stream
        .try_clone()
        .map_err(|e| PluginError::Transport(format!("clone external_uds writer failed: {e}")))?;
    DuplexTransport::from_streams(
        plugin_id.to_owned(),
        reader_stream,
        writer_stream,
        None,
        None,
        Some(stream),
        host,
        manager_weak,
    )
}

fn connect_external_http(
    endpoint: &str,
    timeout_ms: u64,
) -> Result<Arc<HttpConnection>, PluginError> {
    // Loopback external_http MCP sidecar stays fixed Direct (never routed through outbound proxy).
    let client = build_blocking_client(&HttpClientSpec::direct(Duration::from_millis(
        timeout_ms.clamp(500, 60_000),
    )))
    .map_err(|e| PluginError::Transport(format!("build http client failed: {e}")))?;
    Ok(Arc::new(HttpConnection {
        endpoint: endpoint.to_owned(),
        client,
        next_id: AtomicU64::new(1),
    }))
}

fn rpc_roundtrip_http(
    conn: &HttpConnection,
    req_id: u64,
    method: &str,
    params: Value,
    timeout_ms: u64,
) -> Result<Value, PluginError> {
    let req = JsonRpcRequest::new(req_id, method, params);
    let resp = conn
        .client
        .post(&conn.endpoint)
        .timeout(Duration::from_millis(timeout_ms.max(100)))
        .json(&req)
        .send()
        .map_err(|e| {
            if e.is_timeout() {
                PluginError::Timeout(format!("http rpc `{method}` timed out"))
            } else {
                PluginError::Transport(format!("http rpc error: {e}"))
            }
        })?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .map_err(|e| PluginError::Transport(format!("invalid http jsonrpc response: {e}")))?;
    if !status.is_success() {
        return Err(PluginError::Transport(format!("http status {status}")));
    }
    if let Some(err_v) = body.get("error")
        && !err_v.is_null()
    {
        let code = err_v
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(JSONRPC_INTERNAL_ERROR);
        let msg = err_v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("rpc error")
            .to_owned();
        return Err(match code {
            JSONRPC_METHOD_NOT_FOUND => PluginError::NotSupported(msg),
            JSONRPC_FORBIDDEN => PluginError::Forbidden(msg),
            JSONRPC_INVALID_PARAMS => PluginError::InvalidArgs(msg),
            _ => PluginError::Execution(format!("rpc error {code}: {msg}")),
        });
    }
    Ok(body.get("result").cloned().unwrap_or(Value::Null))
}

// ---------- Per-Plugin Supervised Slot ----------

struct ManagedSlot {
    /// Serializes start/stop/restart lifecycle transitions for this plugin without blocking
    /// concurrent RPC/tool/callback/status readers of `state`.
    lifecycle: Mutex<()>,
    state: Mutex<PluginRuntimeSlot>,
}

impl ManagedSlot {
    fn new(slot: PluginRuntimeSlot) -> Self {
        Self {
            lifecycle: Mutex::new(()),
            state: Mutex::new(slot),
        }
    }
}

struct PluginRuntimeSlot {
    /// Startup-locked immutable config (transport/command/args/env_allowlist/allowed_host_caps/allowed_kb_namespaces).
    locked: PluginEntryConfig,
    /// Hot-updatable parameters (from SQLite `plugin_configs`).
    enabled: bool,
    requires_feature: Option<String>,
    timeout_ms: u64,
    context_hook_enabled: bool,
    context_timeout_ms: u64,
    tick_interval_ms: u64,
    settings: Value,
    updated_by: String,

    native_impl: Option<Arc<dyn NativePlugin>>,
    conn: Option<ActiveConnection>,
    generation: u64,
    tools_dirty: bool,
    status: PluginLifecycleStatus,
    restart_count: u32,
    consecutive_crashes: u32,
    crash_timestamps_ms: Vec<i64>,
    next_restart_at_ms: Option<i64>,
    last_started_at_ms: i64,
    last_health_ms: i64,
    last_tick_ms: i64,
    last_error: Option<String>,
    mounted_tools: Vec<ToolSpec>,
    mounted_commands: Vec<PluginCommandSpec>,
}

impl PluginRuntimeSlot {
    fn state_row(&self, now_ms: i64) -> PluginStateRow {
        PluginStateRow {
            plugin_id: self.locked.id.clone(),
            kind: self.locked.kind.as_str().into(),
            transport: self.locked.transport.as_str().into(),
            status: self.status.as_str().into(),
            pid: self.conn.as_ref().and_then(ActiveConnection::pid),
            restart_count: self.restart_count,
            last_health_ms: self.last_health_ms,
            last_error: self.last_error.clone(),
            updated_at: now_ms,
        }
    }

    fn summary_json(&self) -> Value {
        let tool_names: Vec<&str> = self.mounted_tools.iter().map(|t| t.name.as_str()).collect();
        let cmd_names: Vec<&str> = self
            .mounted_commands
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        let caps: Vec<&str> = self
            .locked
            .allowed_host_caps
            .iter()
            .map(PluginHostCapability::as_str)
            .collect();
        json!({
            "id": self.locked.id,
            "kind": self.locked.kind.as_str(),
            "transport": self.locked.transport.as_str(),
            "enabled": self.enabled,
            "status": self.status.as_str(),
            "pid": self.conn.as_ref().and_then(ActiveConnection::pid),
            "restart_count": self.restart_count,
            "circuit_open": self.status == PluginLifecycleStatus::CircuitOpen,
            "tools": tool_names,
            "commands": cmd_names,
            "allowed_host_caps": caps,
            "allowed_kb_namespaces": self.locked.allowed_kb_namespaces,
            "requires_feature": self.requires_feature,
            "timeout_ms": self.timeout_ms,
            "context_hook_enabled": self.context_hook_enabled,
            "context_timeout_ms": self.context_timeout_ms,
            "tick_interval_ms": self.tick_interval_ms,
            "settings": self.settings,
            "last_health_ms": self.last_health_ms,
            "last_error": self.last_error,
            "updated_by": self.updated_by,
        })
    }
}

// ---------- ToolRegistry Bridge for Dynamic Plugins ----------

struct PluginToolBridge {
    plugin_id: String,
    spec: ToolSpec,
    manager: std::sync::Weak<PluginManager>,
}

impl Tool for PluginToolBridge {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn is_available(&self, ctx: &ToolContext<'_>) -> bool {
        let Some(mgr) = self.manager.upgrade() else {
            return false;
        };
        if !mgr.is_plugin_running(&self.plugin_id) {
            return false;
        }
        ctx.check_required_feature(self.spec.requires_feature.as_deref())
    }

    fn execute(&self, ctx: &ToolContext<'_>, arguments: &Value) -> ToolOutput {
        let Some(mgr) = self.manager.upgrade() else {
            return ToolOutput {
                status: ToolOutcomeStatus::Disabled,
                content: "[plugin_tool] 插件管理器已停止。".into(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("plugin:{}", self.plugin_id)),
                    reason: Some("plugin_manager_dropped".into()),
                    ..ToolAuditMeta::default()
                },
            };
        };
        let remaining = ctx.deadline_ms.saturating_sub(ctx.now_ms);
        if remaining <= 0 {
            return ToolOutput {
                status: ToolOutcomeStatus::Deadline,
                content: "[plugin_tool] 调用已超过回合总时限。".into(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("plugin:{}", self.plugin_id)),
                    reason: Some("deadline".into()),
                    ..ToolAuditMeta::default()
                },
            };
        }
        let is_owner = mgr.store.is_owner_actor_public(ctx.actor).unwrap_or(false);
        let req = PluginToolCallRequest {
            tool_name: self.spec.name.clone(),
            arguments: arguments.clone(),
            conversation: ctx.conversation.to_owned(),
            audience_kind: ctx.audience_kind.to_owned(),
            actor: ctx.actor.to_owned(),
            person_id: ctx.person_id.to_owned(),
            is_owner,
            now_ms: ctx.now_ms,
            tz_offset_ms: mgr.store.world_tz_offset_ms(),
            timeout_ms: remaining as u64,
        };
        match mgr.invoke_plugin_tool(&self.plugin_id, &req) {
            Ok(res) if !res.is_error => {
                // If the plugin returned outbound media segments, validate sandbox & enqueue!
                if !res.outbound_segments.is_empty()
                    && let Err(e) = mgr.host.enqueue_rich_outbound(
                        &self.plugin_id,
                        ctx.conversation,
                        &res.outbound_segments,
                        ctx.now_ms,
                    )
                {
                    return ToolOutput {
                        status: ToolOutcomeStatus::Forbidden,
                        content: format!("[plugin_tool] 出站富媒体被安全策略拒绝：{e}"),
                        disclosable_facts: Vec::new(),
                        availability_update: None,
                        audit: ToolAuditMeta {
                            provider: Some(format!("plugin:{}", self.plugin_id)),
                            attempts: 1,
                            reason: Some("outbound_media_denied".into()),
                            ..ToolAuditMeta::default()
                        },
                    };
                }
                let text: String = res.text.chars().take(4_000).collect();
                let mut facts: Vec<ToolFact> = res
                    .disclosable_facts
                    .into_iter()
                    .take(8)
                    .map(|f| ToolFact {
                        id: String::new(),
                        text: f.text,
                        url: f.url,
                        label: f.label.or_else(|| Some(self.plugin_id.clone())),
                    })
                    .collect();
                if facts.is_empty() && !text.is_empty() {
                    facts.push(ToolFact {
                        id: String::new(),
                        text: format!("[tool:{}] {}", self.spec.name, text),
                        url: None,
                        label: Some(self.plugin_id.clone()),
                    });
                }
                ToolOutput {
                    status: ToolOutcomeStatus::Ok,
                    content: text,
                    disclosable_facts: facts,
                    availability_update: None,
                    audit: ToolAuditMeta {
                        provider: Some(format!("plugin:{}", self.plugin_id)),
                        attempts: 1,
                        result_count: 1,
                        result_hosts: res.result_hosts,
                        ..ToolAuditMeta::default()
                    },
                }
            }
            Ok(res) => ToolOutput {
                status: ToolOutcomeStatus::ExecutionError,
                content: format!(
                    "[plugin_tool] 插件返回错误：{}",
                    res.text.chars().take(240).collect::<String>()
                ),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("plugin:{}", self.plugin_id)),
                    attempts: 1,
                    reason: Some("plugin_tool_error".into()),
                    ..ToolAuditMeta::default()
                },
            },
            Err(PluginError::Timeout(_)) => ToolOutput {
                status: ToolOutcomeStatus::Timeout,
                content: "[plugin_tool] 插件工具调用超时，请如实说明未能完成。".into(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("plugin:{}", self.plugin_id)),
                    attempts: 1,
                    reason: Some("plugin_timeout".into()),
                    ..ToolAuditMeta::default()
                },
            },
            Err(PluginError::Forbidden(m)) => ToolOutput {
                status: ToolOutcomeStatus::Forbidden,
                content: format!("[plugin_tool] 权限不足：{m}"),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("plugin:{}", self.plugin_id)),
                    attempts: 1,
                    reason: Some("plugin_forbidden".into()),
                    ..ToolAuditMeta::default()
                },
            },
            Err(PluginError::InvalidArgs(m)) => ToolOutput {
                status: ToolOutcomeStatus::InvalidArgs,
                content: format!("[plugin_tool] 参数无效：{m}"),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("plugin:{}", self.plugin_id)),
                    attempts: 1,
                    reason: Some("plugin_invalid_args".into()),
                    ..ToolAuditMeta::default()
                },
            },
            Err(e) => ToolOutput {
                status: ToolOutcomeStatus::NetworkError,
                content: "[plugin_tool] 插件服务暂不可用，请如实说明未能完成。".into(),
                disclosable_facts: Vec::new(),
                availability_update: None,
                audit: ToolAuditMeta {
                    provider: Some(format!("plugin:{}", self.plugin_id)),
                    attempts: 1,
                    reason: Some(format!("plugin_error: {e}")),
                    ..ToolAuditMeta::default()
                },
            },
        }
    }
}

#[derive(Clone, Debug)]
struct MountedCommandEntry {
    plugin_id: String,
    spec: PluginCommandSpec,
}

// ---------- PluginManager ----------

pub struct PluginManager {
    config: PluginsConfig,
    data_dir: PathBuf,
    store: Arc<Store>,
    knowledge: Arc<KnowledgeService>,
    tool_registry: Arc<ToolRegistry>,
    host: Arc<RuntimePluginHost>,
    self_weak: OnceLock<Weak<PluginManager>>,
    slots: RwLock<BTreeMap<String, Arc<ManagedSlot>>>,
    commands: RwLock<BTreeMap<String, MountedCommandEntry>>,
}

impl PluginManager {
    pub fn new(
        config: PluginsConfig,
        data_dir: PathBuf,
        store: Arc<Store>,
        hub: Arc<ProviderHub>,
        knowledge: Arc<KnowledgeService>,
        tool_registry: Arc<ToolRegistry>,
        outbound_media: OutboundMediaConfig,
    ) -> Result<Arc<Self>, String> {
        config.validate()?;
        let host = Arc::new(RuntimePluginHost::new(
            store.clone(),
            hub,
            knowledge.clone(),
            data_dir.clone(),
            outbound_media,
        ));
        let now_ms = host.business_now_ms();
        let mut slots = BTreeMap::new();
        for entry in &config.entries {
            host.set_plugin_caps(&entry.id, &entry.allowed_host_caps);
            host.set_plugin_kb_namespaces(&entry.id, &entry.allowed_kb_namespaces);
            let persisted = store
                .seed_plugin_config_from_startup(entry, now_ms)
                .map_err(|e| format!("seed plugin_configs for {} failed: {e:?}", entry.id))?;
            let slot = PluginRuntimeSlot {
                locked: entry.clone(),
                enabled: persisted.enabled,
                requires_feature: persisted.requires_feature,
                timeout_ms: persisted.timeout_ms,
                context_hook_enabled: persisted.context_hook_enabled,
                context_timeout_ms: persisted.context_timeout_ms,
                tick_interval_ms: persisted.tick_interval_ms,
                settings: persisted.settings,
                updated_by: persisted.updated_by,
                native_impl: None,
                conn: None,
                generation: 0,
                tools_dirty: false,
                status: PluginLifecycleStatus::Stopped,
                restart_count: 0,
                consecutive_crashes: 0,
                crash_timestamps_ms: Vec::new(),
                next_restart_at_ms: None,
                last_started_at_ms: 0,
                last_health_ms: 0,
                last_tick_ms: 0,
                last_error: None,
                mounted_tools: Vec::new(),
                mounted_commands: Vec::new(),
            };
            let _ = store.upsert_plugin_state(&slot.state_row(now_ms));
            slots.insert(entry.id.clone(), Arc::new(ManagedSlot::new(slot)));
        }
        let mgr = Arc::new(Self {
            config,
            data_dir,
            store,
            knowledge,
            tool_registry,
            host,
            self_weak: OnceLock::new(),
            slots: RwLock::new(slots),
            commands: RwLock::new(BTreeMap::new()),
        });
        let _ = mgr.self_weak.set(Arc::downgrade(&mgr));
        mgr.host.set_manager(Arc::downgrade(&mgr));
        Ok(mgr)
    }

    /// Wire the runtime's `host/chat/inbound` dispatcher (called by `Runtime::start_with_store`).
    pub fn set_inbound_chat_handler(&self, handler: Arc<dyn InboundChatHandler>) {
        self.host.set_inbound_chat_handler(Some(handler));
    }

    /// Detach the `host/chat/inbound` dispatcher during `Runtime::drop` before joining worker threads.
    pub fn clear_inbound_chat_handler(&self) {
        self.host.set_inbound_chat_handler(None);
    }

    /// Hot-apply validated `OutboundMediaHotConfig` policy fields while ALWAYS
    /// preserving the startup-locked `allowed_outbound_roots`.
    pub fn update_outbound_media_hot_config(&self, hot: &OutboundMediaHotConfig) {
        self.host.update_outbound_media_hot(hot);
    }

    /// Snapshot the currently effective `OutboundMediaConfig` (including locked roots).
    pub fn outbound_media_config(&self) -> OutboundMediaConfig {
        self.host.outbound_media_snapshot()
    }

    /// Register a compile-time Rust `NativePlugin`.
    /// If an entry with matching `manifest.id` already exists in `[plugins.entries]`, attaches it;
    /// otherwise adds a default native slot with the supplied `entry_cfg` (or safe defaults).
    pub fn register_native_plugin(
        self: &Arc<Self>,
        plugin: Arc<dyn NativePlugin>,
        entry_cfg: Option<PluginEntryConfig>,
    ) -> Result<(), String> {
        let manifest = plugin.manifest();
        let plugin_id = manifest.id.clone();
        let now_ms = self.host.business_now_ms();

        let existing = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(&plugin_id).cloned()
        };
        if let Some(slot_arc) = existing {
            let should_start = {
                let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                if slot.locked.kind != PluginKind::Native {
                    return Err(format!(
                        "plugin {plugin_id} is configured as sidecar, cannot attach NativePlugin"
                    ));
                }
                slot.native_impl = Some(plugin);
                self.config.enabled && slot.enabled
            };
            if should_start {
                let _ = self.start_slot(slot_arc, now_ms, false);
            }
            return Ok(());
        }

        let cfg = entry_cfg.unwrap_or_else(|| PluginEntryConfig {
            id: plugin_id.clone(),
            enabled: true,
            kind: PluginKind::Native,
            transport: PluginTransport::InProcess,
            requires_feature: manifest.requires_feature.clone(),
            ..PluginEntryConfig::default()
        });
        cfg.validate()?;
        self.host.set_plugin_caps(&cfg.id, &cfg.allowed_host_caps);
        self.host
            .set_plugin_kb_namespaces(&cfg.id, &cfg.allowed_kb_namespaces);
        let persisted = self
            .store
            .seed_plugin_config_from_startup(&cfg, now_ms)
            .map_err(|e| format!("seed native plugin config failed: {e:?}"))?;
        let slot = Arc::new(ManagedSlot::new(PluginRuntimeSlot {
            locked: cfg,
            enabled: persisted.enabled,
            requires_feature: persisted.requires_feature,
            timeout_ms: persisted.timeout_ms,
            context_hook_enabled: persisted.context_hook_enabled,
            context_timeout_ms: persisted.context_timeout_ms,
            tick_interval_ms: persisted.tick_interval_ms,
            settings: persisted.settings,
            updated_by: persisted.updated_by,
            native_impl: Some(plugin),
            conn: None,
            generation: 0,
            tools_dirty: false,
            status: PluginLifecycleStatus::Stopped,
            restart_count: 0,
            consecutive_crashes: 0,
            crash_timestamps_ms: Vec::new(),
            next_restart_at_ms: None,
            last_started_at_ms: 0,
            last_health_ms: 0,
            last_tick_ms: 0,
            last_error: None,
            mounted_tools: Vec::new(),
            mounted_commands: Vec::new(),
        }));
        {
            let mut g = self.slots.write().unwrap_or_else(|e| e.into_inner());
            g.insert(plugin_id, slot.clone());
        }
        if self.config.enabled && persisted.enabled {
            let _ = self.start_slot(slot, now_ms, false);
        }
        Ok(())
    }

    /// Auto-attach compile-time built-in native plugins (`plugin-meme`, `plugin-draw`, `plugin-media-life`)
    /// to matching `kind = "native"` entries declared in `[plugins.entries]`.
    pub fn attach_builtin_native_plugins(self: &Arc<Self>, allowed_local_roots: &[String]) {
        let targets: Vec<String> = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.iter()
                .filter_map(|(id, slot_arc)| {
                    let s = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                    if s.locked.kind == PluginKind::Native && s.native_impl.is_none() {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        for id in targets {
            let plugin_data_dir = self.data_dir.join("plugins").join("data").join(&id);
            let builtin: Option<Arc<dyn NativePlugin>> = match id.as_str() {
                silian_plugin_meme::PLUGIN_ID => {
                    Some(Arc::new(silian_plugin_meme::MemePlugin::new(
                        plugin_data_dir,
                        allowed_local_roots.to_vec(),
                    )))
                }
                silian_plugin_draw::PLUGIN_ID => Some(Arc::new(
                    silian_plugin_draw::DrawPlugin::new(plugin_data_dir),
                )),
                silian_plugin_media_life::PLUGIN_ID => Some(Arc::new(
                    silian_plugin_media_life::MediaLifePlugin::new(plugin_data_dir),
                )),
                _ => None,
            };
            if let Some(p) = builtin {
                let slot_opt = {
                    let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
                    g.get(&id).cloned()
                };
                if let Some(slot_arc) = slot_opt {
                    let mut s = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                    s.native_impl = Some(p);
                }
            }
        }
    }

    /// Start all enabled plugins (called once during `Runtime` initialization).
    pub fn start_all(self: &Arc<Self>) {
        if !self.config.enabled {
            return;
        }
        let slots: Vec<Arc<ManagedSlot>> = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.values().cloned().collect()
        };
        let now_ms = self.host.business_now_ms();
        for slot in slots {
            let should_start = {
                let s = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                s.enabled && (s.locked.kind == PluginKind::Sidecar || s.native_impl.is_some())
            };
            if should_start && let Err(e) = self.start_slot(slot, now_ms, false) {
                tracing::warn!(error = %e, "initial plugin startup failed; supervisor will manage backoff");
            }
        }
    }

    /// Gracefully stop all managed plugins and clean up sockets/child processes.
    pub fn shutdown_all(&self) {
        let slots: Vec<Arc<ManagedSlot>> = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.values().cloned().collect()
        };
        let now_ms = self.host.business_now_ms();
        for slot_arc in slots {
            self.stop_slot(&slot_arc, now_ms, false);
        }
    }

    pub fn is_plugin_running(&self, plugin_id: &str) -> bool {
        let slot_opt = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id).cloned()
        };
        let Some(slot_arc) = slot_opt else {
            return false;
        };
        let s = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
        s.enabled && s.status == PluginLifecycleStatus::Running
    }

    fn unmount_plugin_bindings(&self, plugin_id: &str) {
        self.tool_registry.remove_plugin_tools(plugin_id);
        let mut cmds = self.commands.write().unwrap_or_else(|e| e.into_inner());
        cmds.retain(|_, entry| entry.plugin_id != plugin_id);
    }

    fn mount_plugin_tools_only(
        self: &Arc<Self>,
        plugin_id: &str,
        tools: &[ToolSpec],
    ) -> Vec<ToolSpec> {
        let bridges: Vec<Arc<dyn Tool>> = tools
            .iter()
            .map(|spec| {
                Arc::new(PluginToolBridge {
                    plugin_id: plugin_id.to_owned(),
                    spec: spec.clone(),
                    manager: Arc::downgrade(self),
                }) as Arc<dyn Tool>
            })
            .collect();
        let mounted_names: BTreeSet<String> = self
            .tool_registry
            .replace_plugin_tools(plugin_id, bridges)
            .into_iter()
            .collect();
        tools
            .iter()
            .filter(|t| mounted_names.contains(&t.name))
            .cloned()
            .collect()
    }

    fn mount_plugin_bindings(
        self: &Arc<Self>,
        plugin_id: &str,
        tools: &[ToolSpec],
        commands: &[PluginCommandSpec],
        now_ms: i64,
    ) -> (Vec<ToolSpec>, Vec<PluginCommandSpec>) {
        // 1. Mount tools into ToolRegistry (built-in tools cannot be shadowed).
        let mounted_tools = self.mount_plugin_tools_only(plugin_id, tools);

        // 2. Mount dynamic commands (strictly rejecting reserved core commands & collisions).
        let mut cmd_map = self.commands.write().unwrap_or_else(|e| e.into_inner());
        cmd_map.retain(|_, entry| entry.plugin_id != plugin_id);
        let mut mounted_commands = Vec::new();
        for spec in commands {
            let Some(primary) = PluginCommandSpec::normalize_trigger(&spec.name) else {
                continue;
            };
            if is_reserved_core_command(&primary) {
                tracing::warn!(
                    plugin_id,
                    command = %primary,
                    "refused to mount plugin command colliding with reserved core command"
                );
                let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                    audit_id: next_audit_id("pa-cmd", now_ms),
                    plugin_id: plugin_id.to_owned(),
                    event: "command".into(),
                    status: "rejected_reserved".into(),
                    detail: format!("reserved={primary}"),
                    elapsed_ms: 0,
                    created_at: now_ms,
                });
                continue;
            }
            if cmd_map.contains_key(&primary) {
                tracing::warn!(
                    plugin_id,
                    command = %primary,
                    "skipping duplicate plugin command already claimed by another plugin"
                );
                continue;
            }
            let mut normalized = spec.clone();
            normalized.name = primary.clone();
            let mut clean_aliases = Vec::new();
            for alias in &spec.aliases {
                if let Some(norm_a) = PluginCommandSpec::normalize_trigger(alias)
                    && !is_reserved_core_command(&norm_a)
                    && !cmd_map.contains_key(&norm_a)
                    && norm_a != primary
                {
                    clean_aliases.push(norm_a);
                }
            }
            normalized.aliases = clean_aliases.clone();
            let entry = MountedCommandEntry {
                plugin_id: plugin_id.to_owned(),
                spec: normalized.clone(),
            };
            cmd_map.insert(primary, entry.clone());
            for a in clean_aliases {
                cmd_map.insert(a, entry.clone());
            }
            mounted_commands.push(normalized);
        }
        (mounted_tools, mounted_commands)
    }

    /// Re-query a running plugin's dynamic tool list (`NativePlugin::tools()` or MCP `tools/list`)
    /// and atomically update `ToolRegistry` + `slot.mounted_tools` without holding `slot.state`
    /// across any RPC.
    pub fn refresh_plugin_tools(self: &Arc<Self>, plugin_id: &str) -> Result<(), PluginError> {
        let slot_arc = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id)
                .cloned()
                .ok_or_else(|| PluginError::NotSupported(format!("unknown plugin: {plugin_id}")))?
        };
        let (conn, requires_feature, timeout_ms, captured_gen) = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            if !slot.enabled {
                return Ok(());
            }
            if slot.status == PluginLifecycleStatus::Starting {
                slot.tools_dirty = true;
                return Ok(());
            }
            if slot.status != PluginLifecycleStatus::Running {
                return Ok(());
            }
            let Some(conn) = slot.conn.clone() else {
                return Ok(());
            };
            (
                conn,
                slot.requires_feature.clone(),
                slot.timeout_ms,
                slot.generation,
            )
        };

        let fresh_tools = match conn {
            ActiveConnection::Native(native) => {
                let mut tools = native.tools();
                for t in &mut tools {
                    if t.requires_feature.is_none() {
                        t.requires_feature = requires_feature.clone();
                    }
                    t.mcp_server = Some(plugin_id.to_owned());
                }
                tools
            }
            ActiveConnection::Duplex(_) | ActiveConnection::Http(_) => {
                let val = conn.rpc_call("tools/list", json!({}), timeout_ms)?;
                parse_mcp_tools_list(plugin_id, requires_feature.as_deref(), &val)?
            }
        };

        let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
        if slot.generation != captured_gen
            || !slot.enabled
            || slot.status != PluginLifecycleStatus::Running
        {
            return Ok(());
        }
        let mounted = self.mount_plugin_tools_only(plugin_id, &fresh_tools);
        slot.mounted_tools = mounted;
        Ok(())
    }

    fn stop_slot(&self, slot_arc: &ManagedSlot, now_ms: i64, write_audit: bool) {
        let _life = slot_arc.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let (plugin_id, old_conn) = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            let plugin_id = slot.locked.id.clone();
            self.unmount_plugin_bindings(&plugin_id);
            let old_conn = slot.conn.take();
            slot.generation = slot.generation.saturating_add(1);
            slot.tools_dirty = false;
            slot.mounted_tools.clear();
            slot.mounted_commands.clear();
            slot.next_restart_at_ms = None;
            slot.status = PluginLifecycleStatus::Stopped;
            let _ = self.store.upsert_plugin_state(&slot.state_row(now_ms));
            (plugin_id, old_conn)
        };
        if let Some(conn) = old_conn {
            conn.shutdown();
        }
        if write_audit {
            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                audit_id: next_audit_id("pa-stop", now_ms),
                plugin_id,
                event: "stop".into(),
                status: "ok".into(),
                detail: String::new(),
                elapsed_ms: 0,
                created_at: now_ms,
            });
        }
    }

    fn handle_crash(
        &self,
        slot_arc: &ManagedSlot,
        expected_gen: Option<u64>,
        now_ms: i64,
        reason: String,
    ) {
        let old_conn = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot_gen) = expected_gen
                && slot.generation != slot_gen
            {
                return;
            }
            let plugin_id = slot.locked.id.clone();
            self.unmount_plugin_bindings(&plugin_id);
            let old_conn = slot.conn.take();
            slot.generation = slot.generation.saturating_add(1);
            slot.tools_dirty = false;
            slot.mounted_tools.clear();
            slot.mounted_commands.clear();
            slot.last_error = Some(reason.clone());

            let window_start = now_ms.saturating_sub(slot.locked.crash_window_ms as i64);
            slot.crash_timestamps_ms.retain(|t| *t >= window_start);
            slot.crash_timestamps_ms.push(now_ms);
            slot.consecutive_crashes = slot.consecutive_crashes.saturating_add(1);

            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                audit_id: next_audit_id("pa-crash", now_ms),
                plugin_id: plugin_id.clone(),
                event: "crash".into(),
                status: "crashed".into(),
                detail: reason,
                elapsed_ms: 0,
                created_at: now_ms,
            });

            if slot.crash_timestamps_ms.len() >= slot.locked.max_crashes_in_window as usize {
                slot.status = PluginLifecycleStatus::CircuitOpen;
                slot.next_restart_at_ms = None;
                let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                    audit_id: next_audit_id("pa-cb", now_ms),
                    plugin_id,
                    event: "circuit_open".into(),
                    status: "open".into(),
                    detail: format!(
                        "crashes={} window_ms={}",
                        slot.crash_timestamps_ms.len(),
                        slot.locked.crash_window_ms
                    ),
                    elapsed_ms: 0,
                    created_at: now_ms,
                });
            } else {
                let shift = slot.consecutive_crashes.saturating_sub(1).min(16);
                let delay = slot
                    .locked
                    .restart_backoff_base_ms
                    .saturating_mul(1u64 << shift)
                    .min(slot.locked.restart_backoff_max_ms);
                slot.status = PluginLifecycleStatus::Degraded;
                slot.next_restart_at_ms = Some(now_ms.saturating_add(delay as i64));
            }
            let _ = self.store.upsert_plugin_state(&slot.state_row(now_ms));
            old_conn
        };
        if let Some(conn) = old_conn {
            conn.shutdown();
        }
    }

    fn start_slot(
        self: &Arc<Self>,
        slot_arc: Arc<ManagedSlot>,
        now_ms: i64,
        is_restart: bool,
    ) -> Result<Value, PluginError> {
        let started = Instant::now();
        let _life = slot_arc.lifecycle.lock().unwrap_or_else(|e| e.into_inner());

        let (
            plugin_id,
            locked,
            settings,
            timeout_ms,
            requires_feature,
            native_impl,
            cur_gen,
            old_conn,
        ) = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            let plugin_id = slot.locked.id.clone();
            let old_conn = slot.conn.take();
            if old_conn.is_some() {
                self.unmount_plugin_bindings(&plugin_id);
            }
            slot.generation = slot.generation.saturating_add(1);
            let cur_gen = slot.generation;
            slot.tools_dirty = false;
            slot.status = PluginLifecycleStatus::Starting;
            slot.last_error = None;
            let _ = self.store.upsert_plugin_state(&slot.state_row(now_ms));
            (
                plugin_id,
                slot.locked.clone(),
                slot.settings.clone(),
                slot.timeout_ms,
                slot.requires_feature.clone(),
                slot.native_impl.clone(),
                cur_gen,
                old_conn,
            )
        };

        if let Some(old) = old_conn {
            old.shutdown();
        }

        let plugin_data_dir = self.data_dir.join("plugins").join("data").join(&plugin_id);
        let mgr_weak = self
            .self_weak
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::downgrade(self));

        struct SlotInitOutcome {
            conn: ActiveConnection,
            tools: Vec<ToolSpec>,
            commands: Vec<PluginCommandSpec>,
            native: Option<Arc<dyn NativePlugin>>,
        }

        let init_result: Result<SlotInitOutcome, PluginError> = (|| match locked.transport {
            PluginTransport::InProcess => {
                let Some(native) = native_impl else {
                    return Err(PluginError::NotSupported(format!(
                        "native plugin `{plugin_id}` implementation is not registered"
                    )));
                };
                native.init(&settings)?;
                let mut tools = native.tools();
                for t in &mut tools {
                    if t.requires_feature.is_none() {
                        t.requires_feature = requires_feature.clone();
                    }
                    t.mcp_server = Some(plugin_id.clone());
                }
                let mut cmds = native.commands();
                for c in &mut cmds {
                    if c.requires_feature.is_none() {
                        c.requires_feature = requires_feature.clone();
                    }
                }
                Ok(SlotInitOutcome {
                    conn: ActiveConnection::Native(native.clone()),
                    tools,
                    commands: cmds,
                    native: Some(native),
                })
            }
            PluginTransport::ManagedStdio => {
                let net = self.host.hub.snapshot().network.clone();
                let duplex = spawn_stdio_duplex(
                    &locked,
                    &plugin_data_dir,
                    &net,
                    self.host.clone(),
                    mgr_weak,
                )?;
                let conn = ActiveConnection::Duplex(duplex);
                match self.handshake_sidecar(
                    &conn,
                    &plugin_id,
                    &settings,
                    &plugin_data_dir,
                    timeout_ms,
                    requires_feature.as_deref(),
                    now_ms,
                ) {
                    Ok((tools, commands)) => Ok(SlotInitOutcome {
                        conn,
                        tools,
                        commands,
                        native: None,
                    }),
                    Err(e) => {
                        conn.shutdown();
                        Err(e)
                    }
                }
            }
            PluginTransport::ManagedUds => {
                #[cfg(unix)]
                {
                    let net = self.host.hub.snapshot().network.clone();
                    let duplex = spawn_managed_uds_duplex(
                        &locked,
                        &self.data_dir,
                        &plugin_data_dir,
                        timeout_ms,
                        &net,
                        self.host.clone(),
                        mgr_weak,
                    )?;
                    let conn = ActiveConnection::Duplex(duplex);
                    match self.handshake_sidecar(
                        &conn,
                        &plugin_id,
                        &settings,
                        &plugin_data_dir,
                        timeout_ms,
                        requires_feature.as_deref(),
                        now_ms,
                    ) {
                        Ok((tools, commands)) => Ok(SlotInitOutcome {
                            conn,
                            tools,
                            commands,
                            native: None,
                        }),
                        Err(e) => {
                            conn.shutdown();
                            Err(e)
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    Err(PluginError::NotSupported(
                        "managed_uds is only supported on unix".into(),
                    ))
                }
            }
            PluginTransport::ExternalUds => {
                #[cfg(unix)]
                {
                    let ep = locked.endpoint.clone().ok_or_else(|| {
                        PluginError::InvalidArgs("missing external_uds endpoint".into())
                    })?;
                    let duplex =
                        connect_external_uds_duplex(&plugin_id, &ep, self.host.clone(), mgr_weak)?;
                    let conn = ActiveConnection::Duplex(duplex);
                    match self.handshake_sidecar(
                        &conn,
                        &plugin_id,
                        &settings,
                        &plugin_data_dir,
                        timeout_ms,
                        requires_feature.as_deref(),
                        now_ms,
                    ) {
                        Ok((tools, commands)) => Ok(SlotInitOutcome {
                            conn,
                            tools,
                            commands,
                            native: None,
                        }),
                        Err(e) => {
                            conn.shutdown();
                            Err(e)
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    Err(PluginError::NotSupported(
                        "external_uds is only supported on unix".into(),
                    ))
                }
            }
            PluginTransport::ExternalHttp => {
                let ep = locked.endpoint.clone().ok_or_else(|| {
                    PluginError::InvalidArgs("missing external_http endpoint".into())
                })?;
                let http = connect_external_http(&ep, timeout_ms)?;
                let conn = ActiveConnection::Http(http);
                let (tools, commands) = self.handshake_sidecar(
                    &conn,
                    &plugin_id,
                    &settings,
                    &plugin_data_dir,
                    timeout_ms,
                    requires_feature.as_deref(),
                    now_ms,
                )?;
                Ok(SlotInitOutcome {
                    conn,
                    tools,
                    commands,
                    native: None,
                })
            }
        })();

        match init_result {
            Ok(SlotInitOutcome {
                conn: new_conn,
                tools,
                commands,
                native: native_opt,
            }) => {
                let (mounted_tools, mounted_commands) =
                    self.mount_plugin_bindings(&plugin_id, &tools, &commands, now_ms);
                let (need_post_refresh, summary) = {
                    let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                    slot.conn = Some(new_conn);
                    slot.mounted_tools = mounted_tools;
                    slot.mounted_commands = mounted_commands;
                    slot.status = PluginLifecycleStatus::Running;
                    slot.last_started_at_ms = now_ms;
                    slot.last_health_ms = now_ms;
                    slot.last_error = None;
                    slot.next_restart_at_ms = None;
                    if is_restart {
                        slot.restart_count = slot.restart_count.saturating_add(1);
                    }
                    let dirty = std::mem::take(&mut slot.tools_dirty);
                    let _ = self.store.upsert_plugin_state(&slot.state_row(now_ms));
                    let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                        audit_id: next_audit_id("pa-st", now_ms),
                        plugin_id: plugin_id.clone(),
                        event: if is_restart { "restart" } else { "start" }.into(),
                        status: "ok".into(),
                        detail: format!(
                            "tools={} cmds={}",
                            slot.mounted_tools.len(),
                            slot.mounted_commands.len()
                        ),
                        elapsed_ms: started.elapsed().as_millis() as i64,
                        created_at: now_ms,
                    });
                    (dirty, slot.summary_json())
                };
                if let Some(native) = native_opt
                    && let Err(err) = native.on_host_ready(self.host.clone())
                {
                    self.handle_crash(&slot_arc, Some(cur_gen), now_ms, err.to_string());
                    return Err(err);
                }
                if need_post_refresh {
                    let _ = self.refresh_plugin_tools(&plugin_id);
                    let slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                    return Ok(slot.summary_json());
                }
                Ok(summary)
            }
            Err(err) => {
                self.handle_crash(&slot_arc, Some(cur_gen), now_ms, err.to_string());
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handshake_sidecar(
        &self,
        conn: &ActiveConnection,
        plugin_id: &str,
        settings: &Value,
        plugin_data_dir: &Path,
        timeout_ms: u64,
        requires_feature: Option<&str>,
        now_ms: i64,
    ) -> Result<(Vec<ToolSpec>, Vec<PluginCommandSpec>), PluginError> {
        let tz_offset_ms = self.store.world_tz_offset_ms();
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "silian", "version": env!("CARGO_PKG_VERSION") },
            "silian": {
                "plugin_id": plugin_id,
                "settings": settings,
                "data_dir": plugin_data_dir.to_string_lossy(),
                "tz_offset_ms": tz_offset_ms,
                "now_ms": now_ms,
            }
        });
        let _ = conn.rpc_call("initialize", init_params, timeout_ms)?;
        conn.send_notification("notifications/initialized", Some(json!({})));

        let tools_res = conn.rpc_call("tools/list", json!({}), timeout_ms)?;
        let tools = parse_mcp_tools_list(plugin_id, requires_feature, &tools_res)?;

        let commands = match conn.rpc_call("silian/commands/list", json!({}), timeout_ms) {
            Ok(v) => {
                let mut parsed = parse_commands_list(&v)?;
                for c in &mut parsed {
                    if c.requires_feature.is_none() {
                        c.requires_feature = requires_feature.map(str::to_owned);
                    }
                }
                parsed
            }
            Err(PluginError::NotSupported(_)) => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok((tools, commands))
    }

    /// Periodic supervision pass called by `Runtime`'s background worker (non-blocking).
    /// - Detects exited managed children -> triggers exponential backoff / `circuit_open`
    /// - Restarts `Degraded` plugins whose backoff deadline has elapsed
    /// - Resets consecutive crash counter when a plugin stays healthy across `crash_window_ms`
    /// - Invokes `silian/tick` / `NativePlugin::on_tick` when `tick_interval_ms > 0`
    pub fn supervise_step(self: &Arc<Self>, now_ms: i64) {
        if !self.config.enabled {
            return;
        }
        let slots: Vec<Arc<ManagedSlot>> = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.values().cloned().collect()
        };
        for slot_arc in slots {
            enum StepAction {
                None,
                Restart,
                Crashed(u64, String),
                TickNative(Arc<dyn NativePlugin>),
                TickSidecar {
                    plugin_id: String,
                    conn: ActiveConnection,
                    timeout_ms: u64,
                    slot_gen: u64,
                },
            }
            let action = {
                let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                if !slot.enabled {
                    StepAction::None
                } else if slot.status == PluginLifecycleStatus::Running {
                    if let Some(exit_reason) =
                        slot.conn.as_ref().and_then(ActiveConnection::check_exited)
                    {
                        StepAction::Crashed(slot.generation, exit_reason)
                    } else {
                        // Reset crash streak once healthy for a full crash window.
                        if slot.consecutive_crashes > 0
                            && now_ms.saturating_sub(slot.last_started_at_ms)
                                >= slot.locked.crash_window_ms as i64
                        {
                            slot.consecutive_crashes = 0;
                            slot.crash_timestamps_ms.clear();
                        }
                        if slot.tick_interval_ms > 0
                            && now_ms.saturating_sub(slot.last_tick_ms)
                                >= slot.tick_interval_ms as i64
                        {
                            slot.last_tick_ms = now_ms;
                            match slot.conn.clone() {
                                Some(ActiveConnection::Native(native)) => {
                                    StepAction::TickNative(native)
                                }
                                Some(conn) => StepAction::TickSidecar {
                                    plugin_id: slot.locked.id.clone(),
                                    conn,
                                    timeout_ms: slot.timeout_ms.min(5_000),
                                    slot_gen: slot.generation,
                                },
                                None => StepAction::None,
                            }
                        } else {
                            StepAction::None
                        }
                    }
                } else if slot.status == PluginLifecycleStatus::Degraded
                    && slot.next_restart_at_ms.is_some_and(|due| now_ms >= due)
                {
                    StepAction::Restart
                } else {
                    StepAction::None
                }
            };

            match action {
                StepAction::None => {}
                StepAction::Crashed(slot_gen, reason) => {
                    self.handle_crash(&slot_arc, Some(slot_gen), now_ms, reason);
                }
                StepAction::Restart => {
                    let _ = self.start_slot(slot_arc, now_ms, true);
                }
                StepAction::TickNative(native) => {
                    let _ = native.on_tick(self.host.as_ref(), now_ms);
                }
                StepAction::TickSidecar {
                    plugin_id,
                    conn,
                    timeout_ms,
                    slot_gen,
                } => {
                    let tz_offset_ms = self.store.world_tz_offset_ms();
                    if let Err(PluginError::Transport(e)) = conn.rpc_call(
                        "silian/tick",
                        json!({ "now_ms": now_ms, "tz_offset_ms": tz_offset_ms }),
                        timeout_ms,
                    ) {
                        tracing::warn!(plugin_id = %plugin_id, error = %e, "sidecar tick transport failed");
                        self.handle_crash(&slot_arc, Some(slot_gen), now_ms, e);
                    }
                }
            }
        }
    }

    /// Execute a tool exposed by `plugin_id` (invoked via `PluginToolBridge` from `ToolRegistry`).
    pub fn invoke_plugin_tool(
        &self,
        plugin_id: &str,
        req: &PluginToolCallRequest,
    ) -> Result<PluginToolCallResponse, PluginError> {
        let slot_arc = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id)
                .cloned()
                .ok_or_else(|| PluginError::NotSupported(format!("unknown plugin: {plugin_id}")))?
        };
        let (conn, eff_timeout, slot_gen) = {
            let slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            if !slot.enabled || slot.status != PluginLifecycleStatus::Running {
                return Err(PluginError::Transport(format!(
                    "plugin {plugin_id} is not running (status={})",
                    slot.status.as_str()
                )));
            }
            let Some(conn) = slot.conn.clone() else {
                return Err(PluginError::Transport("plugin not connected".into()));
            };
            (
                conn,
                slot.timeout_ms.min(req.timeout_ms.max(100)),
                slot.generation,
            )
        };

        if let ActiveConnection::Native(native) = conn {
            return native.call_tool(self.host.as_ref(), req);
        }
        let params = json!({
            "name": req.tool_name,
            "arguments": req.arguments,
            "_meta": {
                "conversation": req.conversation,
                "audience_kind": req.audience_kind,
                "actor": req.actor,
                "person_id": req.person_id,
                "is_owner": req.is_owner,
                "now_ms": req.now_ms,
                "tz_offset_ms": req.tz_offset_ms,
                "timeout_ms": eff_timeout,
            }
        });
        match conn.rpc_call("tools/call", params, eff_timeout) {
            Ok(val) => parse_mcp_tool_call_result(&val),
            Err(PluginError::Transport(e)) => {
                self.handle_crash(&slot_arc, Some(slot_gen), req.now_ms, e.clone());
                Err(PluginError::Transport(e))
            }
            Err(e) => Err(e),
        }
    }

    /// Try routing a turn's inbound text to a dynamically registered plugin slash command.
    /// Returns `Some(CheckedDecision)` when a plugin command matched (whether allowed or denied).
    pub fn try_handle_command(&self, view: &TurnView, now_ms: i64) -> Option<CheckedDecision> {
        if !self.config.enabled {
            return None;
        }
        let raw = view.presented.first()?.trim();
        if !raw.starts_with('/') {
            return None;
        }
        let mut parts = raw.splitn(2, char::is_whitespace);
        let head = parts.next()?.trim();
        let args = parts.next().unwrap_or("").trim().to_owned();
        let trigger = PluginCommandSpec::normalize_trigger(head)?;
        if is_reserved_core_command(&trigger) || silian_store_sqlite::is_business_command_text(raw)
        {
            return None;
        }

        let mounted = {
            let g = self.commands.read().unwrap_or_else(|e| e.into_inner());
            g.get(&trigger).cloned()?
        };

        let is_owner = self
            .store
            .is_owner_actor_public(&view.primary_actor)
            .unwrap_or(false);
        if mounted.spec.owner_only && !is_owner {
            let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                audit_id: next_audit_id("pa-cmd", now_ms),
                plugin_id: mounted.plugin_id.clone(),
                event: "command".into(),
                status: "denied_owner".into(),
                detail: format!("cmd={trigger}"),
                elapsed_ms: 0,
                created_at: now_ms,
            });
            return Some(CheckedDecision::silent());
        }
        if mounted.spec.private_only && view.kind != "private" {
            return Some(CheckedDecision::command_reply(
                "该命令仅支持在私聊中使用。".into(),
            ));
        }
        if mounted.spec.group_only && view.kind != "group" {
            return Some(CheckedDecision::command_reply(
                "该命令仅支持在群聊中使用。".into(),
            ));
        }
        if let Some(ref feat) = mounted.spec.requires_feature {
            let enabled = self
                .store
                .is_plugin_feature_enabled(&view.audience, feat)
                .unwrap_or(false);
            if !enabled {
                let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                    audit_id: next_audit_id("pa-cmd", now_ms),
                    plugin_id: mounted.plugin_id.clone(),
                    event: "command".into(),
                    status: "denied_feature".into(),
                    detail: format!("cmd={trigger} feat={feat}"),
                    elapsed_ms: 0,
                    created_at: now_ms,
                });
                return Some(CheckedDecision::command_reply(format!(
                    "当前会话未开启 {feat} 功能（主人可发送 /开启 {feat} 开启）。"
                )));
            }
        }

        let slot_arc = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(&mounted.plugin_id).cloned()?
        };
        let cmd_ctx = self
            .store
            .load_plugin_command_context(
                &view.input,
                &view.audience,
                &view.kind,
                &view.primary_actor,
                view.kind == "group",
                now_ms,
            )
            .unwrap_or_default();
        let req = PluginCommandRequest {
            command: mounted.spec.name.clone(),
            args,
            conversation: view.audience.clone(),
            audience_kind: view.kind.clone(),
            actor: view.primary_actor.clone(),
            person_id: view.primary_person.clone(),
            is_owner,
            now_ms,
            tz_offset_ms: self.store.world_tz_offset_ms(),
            sender_display_name: cmd_ctx.sender_display_name,
            mentions: cmd_ctx
                .mentions
                .into_iter()
                .map(|m| PluginCommandMention {
                    qq: m.qq,
                    person_id: m.person_id,
                    name: m.name,
                    at_all: m.at_all,
                    unresolved: m.unresolved,
                })
                .collect(),
            group_roster: cmd_ctx.group_roster,
        };

        let started = Instant::now();
        let (conn, timeout_ms, slot_gen) = {
            let slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            if !slot.enabled || slot.status != PluginLifecycleStatus::Running {
                return Some(CheckedDecision::command_reply(
                    "该插件服务当前暂未运行，请稍后再试。".into(),
                ));
            }
            let Some(conn) = slot.conn.clone() else {
                return Some(CheckedDecision::command_reply(
                    "该插件服务当前暂未运行，请稍后再试。".into(),
                ));
            };
            (conn, slot.timeout_ms, slot.generation)
        };
        let resp_res: Result<PluginCommandResponse, PluginError> = match conn {
            ActiveConnection::Native(native) => native.handle_command(self.host.as_ref(), &req),
            ActiveConnection::Duplex(_) | ActiveConnection::Http(_) => {
                let params = serde_json::to_value(&req).unwrap_or(Value::Null);
                match conn.rpc_call("silian/commands/execute", params, timeout_ms) {
                    Ok(val) => serde_json::from_value(val).map_err(|e| {
                        PluginError::Transport(format!("invalid command response: {e}"))
                    }),
                    Err(PluginError::Transport(e)) => {
                        self.handle_crash(&slot_arc, Some(slot_gen), now_ms, e.clone());
                        Err(PluginError::Transport(e))
                    }
                    Err(e) => Err(e),
                }
            }
        };
        let elapsed_ms = started.elapsed().as_millis() as i64;

        match resp_res {
            Ok(resp) if !resp.handled => None,
            Ok(resp) => {
                let audit_status = match resp.audit_reason.as_deref() {
                    Some(reason)
                        if reason.starts_with("missing_")
                            || reason.contains("denied")
                            || reason.contains("error")
                            || reason.contains("failed")
                            || reason.contains("unavailable") =>
                    {
                        "denied"
                    }
                    _ => "ok",
                };
                let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                    audit_id: next_audit_id("pa-cmd", now_ms),
                    plugin_id: mounted.plugin_id.clone(),
                    event: "command".into(),
                    status: audit_status.into(),
                    detail: resp
                        .audit_reason
                        .unwrap_or_else(|| format!("cmd={trigger}")),
                    elapsed_ms,
                    created_at: now_ms,
                });
                if !resp.outbound_segments.is_empty() {
                    let media_cfg = self.host.outbound_media_snapshot();
                    if let Err(e) =
                        validate_outbound_segments_sandbox(&media_cfg, &resp.outbound_segments)
                    {
                        let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                            audit_id: next_audit_id("pa-cmd", now_ms),
                            plugin_id: mounted.plugin_id.clone(),
                            event: "command".into(),
                            status: "denied_media".into(),
                            detail: format!("cmd={trigger} err={e}"),
                            elapsed_ms,
                            created_at: now_ms,
                        });
                        return Some(CheckedDecision::command_reply(
                            "插件返回的富媒体未通过安全校验，已拦截。".into(),
                        ));
                    }
                    if self
                        .store
                        .enqueue_rich_outbound(
                            &view.audience,
                            Some(&view.input),
                            &resp.outbound_segments,
                            now_ms,
                        )
                        .is_ok()
                    {
                        return Some(CheckedDecision::silent());
                    }
                    return Some(CheckedDecision::command_reply(
                        "富媒体消息入队失败，请稍后重试。".into(),
                    ));
                }
                if let Some(text) = resp.reply_text.filter(|s| !s.trim().is_empty()) {
                    Some(CheckedDecision::command_reply(text))
                } else {
                    Some(CheckedDecision::silent())
                }
            }
            Err(err) => {
                let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                    audit_id: next_audit_id("pa-cmd", now_ms),
                    plugin_id: mounted.plugin_id.clone(),
                    event: "command".into(),
                    status: "error".into(),
                    detail: format!("cmd={trigger} err={err}"),
                    elapsed_ms,
                    created_at: now_ms,
                });
                Some(CheckedDecision::command_reply(
                    "插件命令执行失败或超时，请稍后再试。".into(),
                ))
            }
        }
    }

    /// Out-of-tx read-only L4 situational context hook collector & domain knowledge recall.
    /// Strict per-plugin timeout & character/count budget; slow or failing plugins NEVER block chat.
    pub fn inject_l4_context(&self, view: &mut TurnView, now_ms: i64) {
        if !self.config.enabled {
            return;
        }
        let Some(persona) = view.persona.as_mut() else {
            return;
        };
        let slots: Vec<Arc<ManagedSlot>> = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.values().cloned().collect()
        };
        if slots.is_empty() {
            return;
        }
        let presented_preview: String = view.presented.join(" ").chars().take(400).collect();
        let is_owner = self
            .store
            .is_owner_actor_public(&view.primary_actor)
            .unwrap_or(false);
        let req = PluginContextHookRequest {
            conversation: view.audience.clone(),
            audience_kind: view.kind.clone(),
            actor: view.primary_actor.clone(),
            person_id: view.primary_person.clone(),
            is_owner,
            presented_preview,
            now_ms,
            tz_offset_ms: self.store.world_tz_offset_ms(),
        };

        let mut total_chars = 0usize;
        let max_total = self.config.l4_max_total_chars;
        let max_per_plugin = self.config.l4_max_snippets_per_plugin;
        let mut active_kb_namespaces: Vec<String> = Vec::new();
        let mut seen_kb_ns: BTreeSet<String> = BTreeSet::new();

        for slot_arc in slots {
            let started = Instant::now();
            let (plugin_id, conn, timeout_ms) = {
                let slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
                if !slot.enabled
                    || !slot.context_hook_enabled
                    || slot.status != PluginLifecycleStatus::Running
                {
                    continue;
                }
                if let Some(ref feat) = slot.requires_feature
                    && !self
                        .store
                        .is_plugin_feature_enabled(&view.audience, feat)
                        .unwrap_or(false)
                {
                    continue;
                }
                let Some(conn) = slot.conn.clone() else {
                    continue;
                };
                (slot.locked.id.clone(), conn, slot.context_timeout_ms)
            };

            let (resp_res, native_extra_ns) = match conn {
                ActiveConnection::Native(native) => {
                    let extra_ns = native.active_kb_namespaces(&req);
                    let res = native.collect_l4_context(self.host.as_ref(), &req);
                    (res, extra_ns)
                }
                ActiveConnection::Duplex(_) | ActiveConnection::Http(_) => {
                    let params = serde_json::to_value(&req).unwrap_or(Value::Null);
                    let res = match conn.rpc_call("silian/context/collect", params, timeout_ms) {
                        Ok(val) => serde_json::from_value::<PluginContextHookResponse>(val)
                            .map_err(|e| {
                                PluginError::Transport(format!("invalid l4 response: {e}"))
                            }),
                        Err(PluginError::NotSupported(_)) => {
                            Ok(PluginContextHookResponse::default())
                        }
                        Err(e) => Err(e),
                    };
                    (res, Vec::new())
                }
            };

            for raw_ns in native_extra_ns {
                let trimmed = raw_ns.trim();
                if !trimmed.is_empty() && seen_kb_ns.insert(trimmed.to_owned()) {
                    active_kb_namespaces.push(trimmed.to_owned());
                }
            }

            let elapsed_ms = started.elapsed().as_millis() as i64;
            match resp_res {
                Ok(resp) => {
                    for raw_ns in resp.active_kb_namespaces {
                        let trimmed = raw_ns.trim();
                        if !trimmed.is_empty() && seen_kb_ns.insert(trimmed.to_owned()) {
                            active_kb_namespaces.push(trimmed.to_owned());
                        }
                    }
                    let mut added = 0usize;
                    for raw_snip in resp.snippets {
                        if added >= max_per_plugin || total_chars >= max_total {
                            break;
                        }
                        let rem = max_total.saturating_sub(total_chars);
                        let cap = MAX_L4_SNIPPET_CHARS.min(rem);
                        if let Some(clean) = sanitize_l4_snippet(&raw_snip, cap) {
                            total_chars += clean.chars().count();
                            persona.plugin_context_snippets.push(clean);
                            added += 1;
                        }
                    }
                    if added > 0 {
                        let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                            audit_id: next_audit_id("pa-l4", now_ms),
                            plugin_id,
                            event: "context_hook".into(),
                            status: "ok".into(),
                            detail: format!("snippets={added}"),
                            elapsed_ms,
                            created_at: now_ms,
                        });
                    }
                }
                Err(PluginError::Timeout(_)) => {
                    tracing::warn!(plugin_id = %plugin_id, elapsed_ms, "plugin L4 context hook timed out; skipping");
                    let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                        audit_id: next_audit_id("pa-l4", now_ms),
                        plugin_id,
                        event: "context_hook".into(),
                        status: "timeout".into(),
                        detail: "context_timeout".into(),
                        elapsed_ms,
                        created_at: now_ms,
                    });
                }
                Err(err) => {
                    tracing::warn!(plugin_id = %plugin_id, error = %err, "plugin L4 context hook failed; skipping");
                    let _ = self.store.record_plugin_audit(&PluginAuditEntry {
                        audit_id: next_audit_id("pa-l4", now_ms),
                        plugin_id,
                        event: "context_hook".into(),
                        status: "error".into(),
                        detail: err.to_string(),
                        elapsed_ms,
                        created_at: now_ms,
                    });
                }
            }
        }

        if !active_kb_namespaces.is_empty() {
            let (rule_digests, recalled_notes) =
                self.knowledge
                    .recall_for_l4(&active_kb_namespaces, &req.presented_preview, now_ms);
            persona.kb_rule_digests = rule_digests;
            persona.kb_recalled_notes = recalled_notes;
        }
    }

    // ---------- Admin API Operations ----------

    pub fn list_plugins_json(&self) -> Value {
        let slots: Vec<Arc<ManagedSlot>> = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.values().cloned().collect()
        };
        let list: Vec<Value> = slots
            .into_iter()
            .map(|s| {
                s.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .summary_json()
            })
            .collect();
        json!({
            "enabled": self.config.enabled,
            "l4_max_total_chars": self.config.l4_max_total_chars,
            "l4_max_snippets_per_plugin": self.config.l4_max_snippets_per_plugin,
            "plugins": list,
        })
    }

    pub fn admin_update_plugin_config(
        self: &Arc<Self>,
        plugin_id: &str,
        req: &PluginHotConfigUpdate,
        now_ms: i64,
    ) -> Result<Value, Error> {
        req.validate().map_err(|_| Error::Invalid)?;
        let slot_arc = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id).cloned().ok_or(Error::Missing)?
        };
        let saved = self
            .store
            .save_plugin_hot_config(plugin_id, req, "admin", now_ms)?;
        let (need_start, need_stop, need_restart) = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            let was_running = slot.status == PluginLifecycleStatus::Running;
            let settings_changed =
                slot.settings != saved.settings || slot.requires_feature != saved.requires_feature;
            slot.enabled = saved.enabled;
            slot.requires_feature = saved.requires_feature.clone();
            slot.timeout_ms = saved.timeout_ms;
            slot.context_hook_enabled = saved.context_hook_enabled;
            slot.context_timeout_ms = saved.context_timeout_ms;
            slot.tick_interval_ms = saved.tick_interval_ms;
            slot.settings = saved.settings.clone();
            slot.updated_by = saved.updated_by.clone();
            if !saved.enabled && was_running {
                (false, true, false)
            } else if saved.enabled && !was_running && self.config.enabled {
                (true, false, false)
            } else if saved.enabled && was_running && settings_changed {
                (false, false, true)
            } else {
                (false, false, false)
            }
        };
        let _ = self.store.record_plugin_audit(&PluginAuditEntry {
            audit_id: next_audit_id("pa-cfg", now_ms),
            plugin_id: plugin_id.to_owned(),
            event: "config_update".into(),
            status: "ok".into(),
            detail: format!(
                "enabled={} hook={}",
                saved.enabled, saved.context_hook_enabled
            ),
            elapsed_ms: 0,
            created_at: now_ms,
        });
        if need_stop {
            self.stop_slot(&slot_arc, now_ms, true);
            let slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(slot.summary_json());
        }
        if need_start || need_restart {
            let _ = self.start_slot(slot_arc.clone(), now_ms, need_restart);
        }
        let slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(slot.summary_json())
    }

    pub fn admin_start_plugin(
        self: &Arc<Self>,
        plugin_id: &str,
        now_ms: i64,
    ) -> Result<Value, Error> {
        let slot_arc = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id).cloned().ok_or(Error::Missing)?
        };
        let patch = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            slot.enabled = true;
            slot.updated_by = "admin".into();
            slot.consecutive_crashes = 0;
            slot.crash_timestamps_ms.clear();
            slot.next_restart_at_ms = None;
            PluginHotConfigUpdate {
                enabled: true,
                requires_feature: slot.requires_feature.clone(),
                timeout_ms: slot.timeout_ms,
                context_hook_enabled: slot.context_hook_enabled,
                context_timeout_ms: slot.context_timeout_ms,
                tick_interval_ms: slot.tick_interval_ms,
                settings: slot.settings.clone(),
            }
        };
        let _ = self
            .store
            .save_plugin_hot_config(plugin_id, &patch, "admin", now_ms);
        self.start_slot(slot_arc, now_ms, false)
            .map_err(|_| Error::Unavailable)
    }

    pub fn admin_stop_plugin(&self, plugin_id: &str, now_ms: i64) -> Result<Value, Error> {
        let slot_arc = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id).cloned().ok_or(Error::Missing)?
        };
        let patch = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            slot.enabled = false;
            slot.updated_by = "admin".into();
            PluginHotConfigUpdate {
                enabled: false,
                requires_feature: slot.requires_feature.clone(),
                timeout_ms: slot.timeout_ms,
                context_hook_enabled: slot.context_hook_enabled,
                context_timeout_ms: slot.context_timeout_ms,
                tick_interval_ms: slot.tick_interval_ms,
                settings: slot.settings.clone(),
            }
        };
        let _ = self
            .store
            .save_plugin_hot_config(plugin_id, &patch, "admin", now_ms);
        self.stop_slot(&slot_arc, now_ms, true);
        let slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(slot.summary_json())
    }

    /// Single-plugin hot restart: stops old process/native plugin, clears circuit breaker,
    /// reloads latest hot config, re-runs handshake, and atomically refreshes ToolRegistry & commands.
    /// Does NOT restart `silian serve` or interrupt OneBot WebSocket sessions.
    pub fn admin_restart_plugin(
        self: &Arc<Self>,
        plugin_id: &str,
        now_ms: i64,
    ) -> Result<Value, Error> {
        let slot_arc = {
            let g = self.slots.read().unwrap_or_else(|e| e.into_inner());
            g.get(plugin_id).cloned().ok_or(Error::Missing)?
        };
        let patch = {
            let mut slot = slot_arc.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok(Some(saved)) = self.store.load_plugin_config(plugin_id) {
                slot.requires_feature = saved.requires_feature;
                slot.timeout_ms = saved.timeout_ms;
                slot.context_hook_enabled = saved.context_hook_enabled;
                slot.context_timeout_ms = saved.context_timeout_ms;
                slot.tick_interval_ms = saved.tick_interval_ms;
                slot.settings = saved.settings;
            }
            slot.enabled = true;
            slot.updated_by = "admin".into();
            slot.consecutive_crashes = 0;
            slot.crash_timestamps_ms.clear();
            slot.next_restart_at_ms = None;
            PluginHotConfigUpdate {
                enabled: true,
                requires_feature: slot.requires_feature.clone(),
                timeout_ms: slot.timeout_ms,
                context_hook_enabled: slot.context_hook_enabled,
                context_timeout_ms: slot.context_timeout_ms,
                tick_interval_ms: slot.tick_interval_ms,
                settings: slot.settings.clone(),
            }
        };
        let _ = self
            .store
            .save_plugin_hot_config(plugin_id, &patch, "admin", now_ms);
        self.start_slot(slot_arc, now_ms, true)
            .map_err(|_| Error::Unavailable)
    }
}

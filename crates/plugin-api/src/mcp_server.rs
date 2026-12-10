//! Generic full-duplex Rust MCP Sidecar server shell (`v24`).
//!
//! Wraps any `Arc<dyn NativePlugin>` behind an extended MCP JSON-RPC 2.0 NDJSON server
//! supporting `managed_stdio`, `managed_uds`, and `external_uds` transports with:
//! - Full-duplex read/write separation (dedicated writer thread + bounded channel)
//! - Bidirectional `McpReverseHost` implementing `PluginHost` (callable both during
//!   in-flight host->plugin RPCs and asynchronously from background threads started in
//!   `NativePlugin::on_host_ready`)
//! - Bounded worker concurrency (`MAX_CONCURRENT_WORKERS = 8`) so reverse callbacks never deadlock
//! - Bounded NDJSON frame reading (`MAX_MCP_FRAME_BYTES = 4 MiB`)
//! - Zero `unsafe` and zero panics in production paths.

use crate::mcp::{
    HOST_METHOD_CHAT_INBOUND, HOST_METHOD_EVOLUTION_EVIDENCE, HOST_METHOD_KB_DELETE,
    HOST_METHOD_KB_READ, HOST_METHOD_KB_SEARCH, HOST_METHOD_KB_UPSERT, HOST_METHOD_LLM_COMPLETE,
    HOST_METHOD_MEDIA_COMPLETE, IncomingRpcFrame, JSONRPC_FORBIDDEN, JSONRPC_INTERNAL_ERROR,
    JSONRPC_INVALID_PARAMS, JSONRPC_METHOD_NOT_FOUND, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, MAX_MCP_FRAME_BYTES, MCP_PROTOCOL_VERSION, NOTIFICATION_TOOLS_LIST_CHANGED,
    parse_rpc_frame, read_bounded_ndjson_line, tool_spec_to_mcp_value,
};
use crate::{
    DEFAULT_TZ_OFFSET_MS, KbNoteDto, KbSearchHit, KbUpsertReq, NativePlugin, PluginCommandRequest,
    PluginContextHookRequest, PluginError, PluginEvolutionEvidenceReq, PluginHost,
    PluginInboundChatReq, PluginInboundChatResp, PluginInboundMediaItem, PluginKbReadResp,
    PluginLlmRequest, PluginLlmResponse, PluginMediaRequest, PluginMediaResponse,
    PluginPresenceSnapshot, PluginToolCallRequest,
};
use serde::Serialize;
use serde_json::{Value, json};
use silian_protocol::{ExternalActivityLockReq, OutboundSegment, ProactiveCandidateCreateReq};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

const WRITER_CHANNEL_CAPACITY: usize = 256;
const MAX_CONCURRENT_WORKERS: usize = 8;
const DEFAULT_HOST_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const EXTENDED_HOST_RPC_TIMEOUT: Duration = Duration::from_secs(60);

enum OutgoingFrame {
    Line(String),
    FlushAndStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServeExitReason {
    Eof,
    Shutdown,
}

struct PendingRpcTable {
    next_id: AtomicU64,
    closed: AtomicBool,
    pending: Mutex<HashMap<u64, mpsc::Sender<JsonRpcResponse>>>,
}

impl PendingRpcTable {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            pending: Mutex::new(HashMap::new()),
        }
    }

    fn register(&self) -> Result<(u64, mpsc::Receiver<JsonRpcResponse>), PluginError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(PluginError::Transport("host connection is closed".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::Acquire) {
                return Err(PluginError::Transport("host connection is closed".into()));
            }
            guard.insert(id, tx);
        }
        Ok((id, rx))
    }

    fn cancel(&self, id: u64) {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&id);
    }

    fn resolve(
        &self,
        id_val: Value,
        result: Option<Value>,
        error: Option<crate::mcp::JsonRpcErrorObj>,
    ) {
        let Some(req_id) = id_val
            .as_u64()
            .or_else(|| id_val.as_str().and_then(|s| s.parse::<u64>().ok()))
        else {
            return;
        };
        let sender = {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&req_id)
        };
        if let Some(tx) = sender {
            let _ = tx.send(JsonRpcResponse {
                jsonrpc: "2.0".into(),
                id: id_val,
                result,
                error,
            });
        }
    }

    fn close_all(&self) {
        self.closed.store(true, Ordering::Release);
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

struct WorkerGate {
    active: Mutex<usize>,
    max: usize,
}

impl WorkerGate {
    fn new(max: usize) -> Self {
        Self {
            active: Mutex::new(0),
            max,
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Option<WorkerPermit> {
        let mut count = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if *count >= self.max {
            return None;
        }
        *count = count.saturating_add(1);
        Some(WorkerPermit {
            gate: Arc::clone(self),
        })
    }
}

struct WorkerPermit {
    gate: Arc<WorkerGate>,
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        let mut count = self.gate.active.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
    }
}

fn send_json_frame<T: Serialize>(
    tx: &mpsc::SyncSender<OutgoingFrame>,
    frame: &T,
) -> Result<(), PluginError> {
    let encoded = serde_json::to_string(frame)
        .map_err(|e| PluginError::Transport(format!("failed to serialize jsonrpc frame: {e}")))?;
    tx.send(OutgoingFrame::Line(encoded))
        .map_err(|_| PluginError::Transport("mcp writer channel closed".into()))
}

fn plugin_error_to_jsonrpc(id: Value, err: PluginError) -> JsonRpcResponse {
    match err {
        PluginError::InvalidArgs(msg) => JsonRpcResponse::err(id, JSONRPC_INVALID_PARAMS, msg),
        PluginError::Forbidden(msg) => JsonRpcResponse::err(id, JSONRPC_FORBIDDEN, msg),
        PluginError::NotSupported(msg) => JsonRpcResponse::err(id, JSONRPC_METHOD_NOT_FOUND, msg),
        other => JsonRpcResponse::err(id, JSONRPC_INTERNAL_ERROR, other.to_string()),
    }
}

fn jsonrpc_error_to_plugin(err: crate::mcp::JsonRpcErrorObj) -> PluginError {
    match err.code {
        JSONRPC_FORBIDDEN => PluginError::Forbidden(err.message),
        JSONRPC_INVALID_PARAMS => PluginError::InvalidArgs(err.message),
        JSONRPC_METHOD_NOT_FOUND => PluginError::NotSupported(err.message),
        _ => PluginError::Execution(format!("host rpc error {}: {}", err.code, err.message)),
    }
}

/// Full-duplex reverse `PluginHost` client used by sidecar plugins to invoke `host/*` RPCs
/// and send MCP notifications back to the Silian host.
struct McpReverseHost {
    out_tx: mpsc::SyncSender<OutgoingFrame>,
    pending: Arc<PendingRpcTable>,
}

impl McpReverseHost {
    fn new(out_tx: mpsc::SyncSender<OutgoingFrame>, pending: Arc<PendingRpcTable>) -> Self {
        Self { out_tx, pending }
    }

    fn call_host(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PluginError> {
        let (req_id, rx) = self.pending.register()?;
        let req = JsonRpcRequest::new(req_id, method, params);
        if let Err(e) = send_json_frame(&self.out_tx, &req) {
            self.pending.cancel(req_id);
            return Err(e);
        }
        let resp = match rx.recv_timeout(timeout) {
            Ok(resp) => resp,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.cancel(req_id);
                return Err(PluginError::Timeout(format!(
                    "host callback `{method}` timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.pending.cancel(req_id);
                return Err(PluginError::Transport(format!(
                    "host connection closed while awaiting `{method}`"
                )));
            }
        };
        if let Some(err) = resp.error {
            return Err(jsonrpc_error_to_plugin(err));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

impl PluginHost for McpReverseHost {
    fn get_presence(
        &self,
        _plugin_id: &str,
        now_ms: i64,
    ) -> Result<PluginPresenceSnapshot, PluginError> {
        let val = self.call_host(
            "host/presence",
            json!({ "now_ms": now_ms }),
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        serde_json::from_value(val)
            .map_err(|e| PluginError::Transport(format!("invalid host/presence response: {e}")))
    }

    fn acquire_external_lock(
        &self,
        _plugin_id: &str,
        req: &ExternalActivityLockReq,
        _now_ms: i64,
    ) -> Result<Value, PluginError> {
        let params = serde_json::to_value(req)
            .map_err(|e| PluginError::InvalidArgs(format!("invalid external lock req: {e}")))?;
        self.call_host(
            "host/external_lock/acquire",
            params,
            DEFAULT_HOST_RPC_TIMEOUT,
        )
    }

    fn release_external_lock(
        &self,
        _plugin_id: &str,
        lock_id: &str,
        _now_ms: i64,
    ) -> Result<Value, PluginError> {
        self.call_host(
            "host/external_lock/release",
            json!({ "lock_id": lock_id }),
            DEFAULT_HOST_RPC_TIMEOUT,
        )
    }

    fn is_feature_enabled(
        &self,
        _plugin_id: &str,
        scope: &str,
        feature: &str,
    ) -> Result<bool, PluginError> {
        let val = self.call_host(
            "host/feature_enabled",
            json!({ "scope": scope, "feature": feature }),
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        val.get("enabled").and_then(Value::as_bool).ok_or_else(|| {
            PluginError::Transport("host/feature_enabled response missing boolean `enabled`".into())
        })
    }

    fn enqueue_rich_outbound(
        &self,
        _plugin_id: &str,
        conversation: &str,
        segments: &[OutboundSegment],
        _now_ms: i64,
    ) -> Result<(String, String), PluginError> {
        let val = self.call_host(
            "host/outbound/send",
            json!({ "conversation": conversation, "segments": segments }),
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        let message_id = val
            .get("message_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let action_id = val
            .get("action_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Ok((message_id, action_id))
    }

    fn llm_complete(
        &self,
        _plugin_id: &str,
        req: &PluginLlmRequest,
        _now_ms: i64,
    ) -> Result<PluginLlmResponse, PluginError> {
        let params = serde_json::to_value(req)
            .map_err(|e| PluginError::InvalidArgs(format!("invalid llm request: {e}")))?;
        let val = self.call_host(HOST_METHOD_LLM_COMPLETE, params, EXTENDED_HOST_RPC_TIMEOUT)?;
        serde_json::from_value(val)
            .map_err(|e| PluginError::Transport(format!("invalid host/llm/complete response: {e}")))
    }

    fn recent_conversation_media(
        &self,
        _plugin_id: &str,
        conversation: &str,
        limit: usize,
        _now_ms: i64,
    ) -> Result<Vec<PluginInboundMediaItem>, PluginError> {
        let val = self.call_host(
            "host/media/recent",
            json!({ "conversation": conversation, "limit": limit }),
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        let items_val = val
            .get("items")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        serde_json::from_value(items_val)
            .map_err(|e| PluginError::Transport(format!("invalid host/media/recent response: {e}")))
    }

    fn enqueue_proactive_candidate(
        &self,
        _plugin_id: &str,
        req: &ProactiveCandidateCreateReq,
        _now_ms: i64,
    ) -> Result<Value, PluginError> {
        let params = serde_json::to_value(req)
            .map_err(|e| PluginError::InvalidArgs(format!("invalid proactive request: {e}")))?;
        self.call_host("host/proactive/enqueue", params, DEFAULT_HOST_RPC_TIMEOUT)
    }

    fn media_complete(
        &self,
        _plugin_id: &str,
        req: &PluginMediaRequest,
        _now_ms: i64,
    ) -> Result<PluginMediaResponse, PluginError> {
        let params = serde_json::to_value(req)
            .map_err(|e| PluginError::InvalidArgs(format!("invalid media request: {e}")))?;
        let val = self.call_host(
            HOST_METHOD_MEDIA_COMPLETE,
            params,
            EXTENDED_HOST_RPC_TIMEOUT,
        )?;
        serde_json::from_value(val).map_err(|e| {
            PluginError::Transport(format!("invalid host/media/complete response: {e}"))
        })
    }

    fn record_evolution_evidence(
        &self,
        _plugin_id: &str,
        req: &PluginEvolutionEvidenceReq,
    ) -> Result<(), PluginError> {
        let params = serde_json::to_value(req).map_err(|e| {
            PluginError::InvalidArgs(format!("invalid evolution evidence request: {e}"))
        })?;
        let _ = self.call_host(
            HOST_METHOD_EVOLUTION_EVIDENCE,
            params,
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        Ok(())
    }

    fn inbound_chat(
        &self,
        _plugin_id: &str,
        req: &PluginInboundChatReq,
    ) -> Result<PluginInboundChatResp, PluginError> {
        let params = serde_json::to_value(req)
            .map_err(|e| PluginError::InvalidArgs(format!("invalid inbound chat request: {e}")))?;
        let val = self.call_host(HOST_METHOD_CHAT_INBOUND, params, EXTENDED_HOST_RPC_TIMEOUT)?;
        serde_json::from_value(val)
            .map_err(|e| PluginError::Transport(format!("invalid host/chat/inbound response: {e}")))
    }

    fn kb_search(
        &self,
        _plugin_id: &str,
        namespace: &str,
        query: Option<&str>,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<KbSearchHit>, PluginError> {
        let mut params = serde_json::Map::new();
        params.insert("namespace".into(), Value::String(namespace.into()));
        if let Some(q) = query {
            params.insert("query".into(), Value::String(q.into()));
        }
        if let Some(t) = tag {
            params.insert("tag".into(), Value::String(t.into()));
        }
        params.insert("limit".into(), json!(limit));
        let val = self.call_host(
            HOST_METHOD_KB_SEARCH,
            Value::Object(params),
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        let hits_val = val.get("hits").cloned().unwrap_or(val);
        serde_json::from_value(hits_val)
            .map_err(|e| PluginError::Transport(format!("invalid host/kb/search response: {e}")))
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
        _plugin_id: &str,
        namespace: &str,
        slug_or_id: &str,
    ) -> Result<PluginKbReadResp, PluginError> {
        let val = self.call_host(
            HOST_METHOD_KB_READ,
            json!({ "namespace": namespace, "slug_or_id": slug_or_id }),
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        serde_json::from_value(val)
            .map_err(|e| PluginError::Transport(format!("invalid host/kb/read response: {e}")))
    }

    fn kb_upsert(
        &self,
        _plugin_id: &str,
        req: &KbUpsertReq,
        _now_ms: i64,
    ) -> Result<KbNoteDto, PluginError> {
        let params = serde_json::to_value(req)
            .map_err(|e| PluginError::InvalidArgs(format!("invalid kb upsert request: {e}")))?;
        let val = self.call_host(HOST_METHOD_KB_UPSERT, params, DEFAULT_HOST_RPC_TIMEOUT)?;
        let note_val = val.get("note").cloned().unwrap_or(val);
        serde_json::from_value(note_val)
            .map_err(|e| PluginError::Transport(format!("invalid host/kb/upsert response: {e}")))
    }

    fn kb_delete(
        &self,
        _plugin_id: &str,
        namespace: &str,
        slug_or_id: &str,
        _now_ms: i64,
    ) -> Result<bool, PluginError> {
        let val = self.call_host(
            HOST_METHOD_KB_DELETE,
            json!({ "namespace": namespace, "slug_or_id": slug_or_id }),
            DEFAULT_HOST_RPC_TIMEOUT,
        )?;
        val.get("deleted").and_then(Value::as_bool).ok_or_else(|| {
            PluginError::Transport("host/kb/delete response missing boolean `deleted`".into())
        })
    }

    fn notify_tools_changed(&self, _plugin_id: &str) -> Result<(), PluginError> {
        if self.pending.closed.load(Ordering::Acquire) {
            return Err(PluginError::Transport("host connection is closed".into()));
        }
        let notif = JsonRpcNotification::new(NOTIFICATION_TOOLS_LIST_CHANGED, Some(json!({})));
        send_json_frame(&self.out_tx, &notif)
    }
}

fn handle_initialize(plugin: &dyn NativePlugin, params: &Value) -> Result<Value, PluginError> {
    let settings = params
        .get("silian")
        .and_then(|s| s.get("settings"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    plugin.init(&settings)?;
    let manifest = plugin.manifest();
    Ok(json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "serverInfo": {
            "name": manifest.id,
            "version": manifest.version,
        },
        "capabilities": {
            "tools": {
                "listChanged": true
            }
        }
    }))
}

fn dispatch_plugin_method(
    plugin: &dyn NativePlugin,
    host: &dyn PluginHost,
    method: &str,
    params: &Value,
) -> Result<Value, PluginError> {
    match method {
        "initialize" => handle_initialize(plugin, params),
        "tools/list" => {
            let tools: Vec<Value> = plugin.tools().iter().map(tool_spec_to_mcp_value).collect();
            Ok(json!({ "tools": tools }))
        }
        "tools/call" => {
            let tool_name = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| PluginError::InvalidArgs("tools/call missing `name`".into()))?
                .to_owned();
            let arguments = params
                .get("arguments")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let meta = params.get("_meta");
            let req = PluginToolCallRequest {
                tool_name,
                arguments,
                conversation: meta
                    .and_then(|m| m.get("conversation"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                audience_kind: meta
                    .and_then(|m| m.get("audience_kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("private")
                    .to_owned(),
                actor: meta
                    .and_then(|m| m.get("actor"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                person_id: meta
                    .and_then(|m| m.get("person_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                is_owner: meta
                    .and_then(|m| m.get("is_owner"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                now_ms: meta
                    .and_then(|m| m.get("now_ms"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                tz_offset_ms: meta
                    .and_then(|m| m.get("tz_offset_ms"))
                    .and_then(Value::as_i64)
                    .unwrap_or(DEFAULT_TZ_OFFSET_MS),
                timeout_ms: meta
                    .and_then(|m| m.get("timeout_ms"))
                    .and_then(Value::as_u64)
                    .unwrap_or(10_000),
            };
            let resp = plugin.call_tool(host, &req)?;
            let content = if resp.text.is_empty() {
                Vec::new()
            } else {
                vec![json!({ "type": "text", "text": resp.text })]
            };
            Ok(json!({
                "isError": resp.is_error,
                "content": content,
                "_silian": {
                    "disclosable_facts": resp.disclosable_facts,
                    "outbound_segments": resp.outbound_segments,
                    "result_hosts": resp.result_hosts,
                }
            }))
        }
        "silian/health" => serde_json::to_value(plugin.health())
            .map_err(|e| PluginError::Execution(format!("serialize health failed: {e}"))),
        "silian/commands/list" => Ok(json!({ "commands": plugin.commands() })),
        "silian/commands/execute" => {
            let req: PluginCommandRequest = serde_json::from_value(params.clone())
                .map_err(|e| PluginError::InvalidArgs(format!("invalid command request: {e}")))?;
            let resp = plugin.handle_command(host, &req)?;
            serde_json::to_value(resp).map_err(|e| {
                PluginError::Execution(format!("serialize command response failed: {e}"))
            })
        }
        "silian/context/collect" => {
            let req: PluginContextHookRequest =
                serde_json::from_value(params.clone()).map_err(|e| {
                    PluginError::InvalidArgs(format!("invalid context hook request: {e}"))
                })?;
            let resp = plugin.collect_l4_context(host, &req)?;
            let extra_namespaces = plugin.active_kb_namespaces(&req);
            let mut merged_namespaces = Vec::new();
            let mut seen = HashSet::new();
            for ns in resp
                .active_kb_namespaces
                .into_iter()
                .chain(extra_namespaces)
            {
                let trimmed = ns.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                    merged_namespaces.push(trimmed.to_owned());
                }
            }
            Ok(json!({
                "snippets": resp.snippets,
                "active_kb_namespaces": merged_namespaces,
            }))
        }
        "silian/tick" => {
            let now_ms = params.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            plugin.on_tick(host, now_ms)?;
            Ok(json!({ "ok": true }))
        }
        _ => Err(PluginError::NotSupported(format!(
            "method not found: {method}"
        ))),
    }
}

fn serve_native_plugin_streams_inner<R, W>(
    plugin: Arc<dyn NativePlugin>,
    reader: R,
    mut writer: W,
) -> Result<ServeExitReason, PluginError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let (out_tx, out_rx) = mpsc::sync_channel::<OutgoingFrame>(WRITER_CHANNEL_CAPACITY);
    let pending = Arc::new(PendingRpcTable::new());
    let host: Arc<dyn PluginHost> =
        Arc::new(McpReverseHost::new(out_tx.clone(), Arc::clone(&pending)));
    let worker_gate = Arc::new(WorkerGate::new(MAX_CONCURRENT_WORKERS));
    let host_ready_triggered = Arc::new(AtomicBool::new(false));

    let writer_handle = thread::Builder::new()
        .name("silian-mcp-writer".into())
        .spawn(move || {
            while let Ok(frame) = out_rx.recv() {
                match frame {
                    OutgoingFrame::Line(line) => {
                        if writer.write_all(line.as_bytes()).is_err()
                            || writer.write_all(b"\n").is_err()
                            || writer.flush().is_err()
                        {
                            break;
                        }
                    }
                    OutgoingFrame::FlushAndStop => {
                        let _ = writer.flush();
                        break;
                    }
                }
            }
        })
        .map_err(|e| PluginError::Transport(format!("failed to spawn mcp writer thread: {e}")))?;

    let mut buf_reader = BufReader::new(reader);
    let mut exit_reason = ServeExitReason::Eof;
    let mut fatal_err: Option<PluginError> = None;

    loop {
        let line = match read_bounded_ndjson_line(&mut buf_reader, MAX_MCP_FRAME_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => {
                exit_reason = ServeExitReason::Eof;
                break;
            }
            Err(e) => {
                fatal_err = Some(e);
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame = match parse_rpc_frame(trimmed) {
            Ok(f) => f,
            Err(_) => continue,
        };
        match frame {
            IncomingRpcFrame::Response { id, result, error } => {
                pending.resolve(id, result, error);
            }
            IncomingRpcFrame::Notification { method, .. } => {
                if method == "notifications/initialized"
                    && !host_ready_triggered.swap(true, Ordering::AcqRel)
                {
                    let plugin_clone = Arc::clone(&plugin);
                    let host_clone = Arc::clone(&host);
                    let _ = thread::Builder::new()
                        .name("silian-mcp-host-ready".into())
                        .spawn(move || {
                            let _ = plugin_clone.on_host_ready(host_clone);
                        });
                }
            }
            IncomingRpcFrame::Request { id, method, params } => {
                if method == "initialize" {
                    let resp = match handle_initialize(plugin.as_ref(), &params) {
                        Ok(val) => JsonRpcResponse::ok(id, val),
                        Err(e) => plugin_error_to_jsonrpc(id, e),
                    };
                    if send_json_frame(&out_tx, &resp).is_err() {
                        break;
                    }
                    continue;
                }
                if method == "silian/shutdown" {
                    let resp = match plugin.shutdown() {
                        Ok(()) => JsonRpcResponse::ok(id, json!({ "ok": true })),
                        Err(e) => plugin_error_to_jsonrpc(id, e),
                    };
                    let _ = send_json_frame(&out_tx, &resp);
                    exit_reason = ServeExitReason::Shutdown;
                    break;
                }

                let Some(permit) = worker_gate.try_acquire() else {
                    let busy = JsonRpcResponse::err(
                        id,
                        JSONRPC_INTERNAL_ERROR,
                        "sidecar worker pool busy",
                    );
                    if send_json_frame(&out_tx, &busy).is_err() {
                        break;
                    }
                    continue;
                };

                let plugin_clone = Arc::clone(&plugin);
                let host_clone = Arc::clone(&host);
                let out_tx_clone = out_tx.clone();
                let worker_id = id.clone();
                let spawn_res = thread::Builder::new()
                    .name("silian-mcp-worker".into())
                    .spawn(move || {
                        let _permit = permit;
                        let resp = match dispatch_plugin_method(
                            plugin_clone.as_ref(),
                            host_clone.as_ref(),
                            &method,
                            &params,
                        ) {
                            Ok(val) => JsonRpcResponse::ok(worker_id, val),
                            Err(e) => plugin_error_to_jsonrpc(worker_id, e),
                        };
                        let _ = send_json_frame(&out_tx_clone, &resp);
                    });
                if let Err(e) = spawn_res {
                    let resp = JsonRpcResponse::err(
                        id,
                        JSONRPC_INTERNAL_ERROR,
                        format!("failed to spawn worker thread: {e}"),
                    );
                    let _ = send_json_frame(&out_tx, &resp);
                }
            }
        }
    }

    pending.close_all();
    let _ = out_tx.send(OutgoingFrame::FlushAndStop);
    let _ = writer_handle.join();

    if let Some(err) = fatal_err {
        return Err(err);
    }
    Ok(exit_reason)
}

/// Serve a `NativePlugin` over a single bidirectional NDJSON stream pair `(reader, writer)`.
pub fn serve_native_plugin_streams<R, W>(
    plugin: Arc<dyn NativePlugin>,
    reader: R,
    writer: W,
) -> Result<(), PluginError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let _ = serve_native_plugin_streams_inner(plugin, reader, writer)?;
    Ok(())
}

#[cfg(unix)]
struct UdsSocketGuard(std::path::PathBuf);

#[cfg(unix)]
impl Drop for UdsSocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn serve_native_plugin_uds(
    plugin: Arc<dyn NativePlugin>,
    socket_path: &str,
    accept_multiple: bool,
) -> Result<(), PluginError> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    let path = PathBuf::from(socket_path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| PluginError::Transport(format!("create uds parent dir failed: {e}")))?;
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)
        .map_err(|e| PluginError::Transport(format!("bind uds socket failed: {e}")))?;
    let _guard = UdsSocketGuard(path.clone());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| PluginError::Transport(format!("chmod uds socket 0600 failed: {e}")))?;

    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(PluginError::Transport(format!("uds accept error: {e}")));
            }
        };
        let reader_stream = stream
            .try_clone()
            .map_err(|e| PluginError::Transport(format!("clone uds stream failed: {e}")))?;
        let reason = serve_native_plugin_streams_inner(Arc::clone(&plugin), reader_stream, stream)?;
        if !accept_multiple || reason == ServeExitReason::Shutdown {
            break;
        }
    }
    Ok(())
}

/// Entrypoint for standalone Rust MCP Sidecar binaries wrapping a `NativePlugin`.
///
/// Transport selection via environment variables set by `silian-runtime`:
/// - `SILIAN_PLUGIN_TRANSPORT`: `managed_stdio` (default), `managed_uds`, or `external_uds`
/// - `SILIAN_PLUGIN_SOCKET`: Unix domain socket path when using `managed_uds` / `external_uds`
pub fn serve_native_plugin_mcp(plugin: Arc<dyn NativePlugin>) -> Result<(), PluginError> {
    let transport = std::env::var("SILIAN_PLUGIN_TRANSPORT")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "managed_stdio".into());

    match transport.as_str() {
        "managed_stdio" => serve_native_plugin_streams(plugin, std::io::stdin(), std::io::stdout()),
        "managed_uds" | "external_uds" => {
            #[cfg(unix)]
            {
                let sock = std::env::var("SILIAN_PLUGIN_SOCKET")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        PluginError::InvalidArgs(format!(
                            "transport `{transport}` requires non-empty SILIAN_PLUGIN_SOCKET"
                        ))
                    })?;
                serve_native_plugin_uds(plugin, &sock, transport == "external_uds")
            }
            #[cfg(not(unix))]
            {
                Err(PluginError::NotSupported(format!(
                    "transport `{transport}` is only supported on unix platforms"
                )))
            }
        }
        other => Err(PluginError::InvalidArgs(format!(
            "unsupported SILIAN_PLUGIN_TRANSPORT: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        KbConfidence, PluginCommandResponse, PluginCommandSpec, PluginContextHookResponse,
        PluginHealth, PluginManifest, PluginToolCallResponse, PluginToolFact,
    };
    use silian_protocol::{SideEffectClass, ToolSpec};
    use std::sync::atomic::AtomicUsize;

    /// In-memory byte pipe implementing `Read` + `Write` for deterministic full-duplex tests.
    struct ChannelReader {
        rx: mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.pos < self.buf.len() {
                let n = out.len().min(self.buf.len() - self.pos);
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                    self.read(out)
                }
                Err(_) => Ok(0),
            }
        }
    }

    struct ChannelWriter {
        tx: mpsc::Sender<Vec<u8>>,
    }

    impl Write for ChannelWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.tx
                .send(data.to_vec())
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed"))?;
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn memory_pipe() -> (ChannelReader, ChannelWriter) {
        let (tx, rx) = mpsc::channel();
        (
            ChannelReader {
                rx,
                buf: Vec::new(),
                pos: 0,
            },
            ChannelWriter { tx },
        )
    }

    struct DemoPlugin {
        ready_count: AtomicUsize,
        shutdown_count: AtomicUsize,
        tick_count: AtomicUsize,
        bg_presence_result: Mutex<Option<String>>,
        bg_trigger_rx: Mutex<Option<mpsc::Receiver<()>>>,
        bg_done_tx: Mutex<Option<mpsc::Sender<()>>>,
        tools_enabled: AtomicBool,
    }

    impl DemoPlugin {
        fn new(bg_trigger_rx: mpsc::Receiver<()>, bg_done_tx: mpsc::Sender<()>) -> Self {
            Self {
                ready_count: AtomicUsize::new(0),
                shutdown_count: AtomicUsize::new(0),
                tick_count: AtomicUsize::new(0),
                bg_presence_result: Mutex::new(None),
                bg_trigger_rx: Mutex::new(Some(bg_trigger_rx)),
                bg_done_tx: Mutex::new(Some(bg_done_tx)),
                tools_enabled: AtomicBool::new(false),
            }
        }
    }

    impl NativePlugin for DemoPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                id: "demo-rust-sidecar".into(),
                version: "1.2.3".into(),
                display_name: "Demo Sidecar".into(),
                description: "Neutral test sidecar".into(),
                requires_feature: None,
            }
        }

        fn init(&self, _settings: &Value) -> Result<(), PluginError> {
            Ok(())
        }

        fn on_host_ready(&self, host: Arc<dyn PluginHost>) -> Result<(), PluginError> {
            self.ready_count.fetch_add(1, Ordering::SeqCst);
            let rx = self.bg_trigger_rx.lock().unwrap().take();
            let done_tx = self.bg_done_tx.lock().unwrap().take();
            if let Some(rx) = rx {
                let snap_out = Arc::new(Mutex::new(None::<String>));
                // Wait for test signal when NO host->plugin RPC is in flight.
                if rx.recv().is_ok() {
                    let snap = host.get_presence("demo-rust-sidecar", 1_764_600_000_000)?;
                    *snap_out.lock().unwrap() = Some(snap.presence.clone());
                    *self.bg_presence_result.lock().unwrap() = Some(snap.presence);
                    self.tools_enabled.store(true, Ordering::SeqCst);
                    host.notify_tools_changed("demo-rust-sidecar")?;
                    if let Some(tx) = done_tx {
                        let _ = tx.send(());
                    }
                }
            }
            Ok(())
        }

        fn shutdown(&self) -> Result<(), PluginError> {
            self.shutdown_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn health(&self) -> PluginHealth {
            PluginHealth::healthy()
        }

        fn tools(&self) -> Vec<ToolSpec> {
            if !self.tools_enabled.load(Ordering::SeqCst) {
                return Vec::new();
            }
            vec![ToolSpec {
                name: "demo_roundtrip".into(),
                description: "Exercises reverse host callbacks".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "q": { "type": "string" } }
                }),
                side_effect: SideEffectClass::ReadOnlyLocal,
                allow_private_input: false,
                requires_feature: None,
                mcp_server: None,
            }]
        }

        fn call_tool(
            &self,
            host: &dyn PluginHost,
            req: &PluginToolCallRequest,
        ) -> Result<PluginToolCallResponse, PluginError> {
            let hits = host.kb_search("demo-rust-sidecar", "minecraft", Some("iron"), None, 3)?;
            let read_full = host.kb_read_full("demo-rust-sidecar", "minecraft", "rules")?;
            let note = host.kb_upsert(
                "demo-rust-sidecar",
                &KbUpsertReq {
                    namespace: "minecraft".into(),
                    slug: Some("iron-tip".into()),
                    title: "Iron tip".into(),
                    summary: "Use stone pickaxe".into(),
                    body: "Smelt raw iron in a furnace.".into(),
                    tags: vec!["mining".into()],
                    confidence: KbConfidence::Verified,
                    change_reason: "test".into(),
                    pinned: Some(false),
                },
                req.now_ms,
            )?;
            let deleted =
                host.kb_delete("demo-rust-sidecar", "minecraft", "old-tip", req.now_ms)?;
            let chat_resp = host.inbound_chat(
                "demo-rust-sidecar",
                &PluginInboundChatReq {
                    surface_id: "world_1".into(),
                    sender_name: "DemoOwner".into(),
                    is_owner: true,
                    text: "hello".into(),
                    now_ms: req.now_ms,
                    tz_offset_ms: req.tz_offset_ms,
                },
            )?;
            Ok(PluginToolCallResponse {
                is_error: false,
                text: format!(
                    "hits={} rules={} note={} del={} reply={}",
                    hits.len(),
                    read_full.rules_markdown.as_deref().unwrap_or(""),
                    note.slug,
                    deleted,
                    chat_resp.reply_text.as_deref().unwrap_or("")
                ),
                disclosable_facts: vec![PluginToolFact {
                    text: "ok".into(),
                    url: None,
                    label: Some("demo".into()),
                }],
                outbound_segments: Vec::new(),
                result_hosts: vec!["local".into()],
            })
        }

        fn commands(&self) -> Vec<PluginCommandSpec> {
            vec![PluginCommandSpec {
                name: "/demo".into(),
                aliases: vec!["/d".into()],
                description: "Demo command".into(),
                owner_only: true,
                private_only: false,
                group_only: false,
                requires_feature: None,
            }]
        }

        fn handle_command(
            &self,
            _host: &dyn PluginHost,
            req: &PluginCommandRequest,
        ) -> Result<PluginCommandResponse, PluginError> {
            Ok(PluginCommandResponse::text(format!("echo:{}", req.args)))
        }

        fn collect_l4_context(
            &self,
            _host: &dyn PluginHost,
            _req: &PluginContextHookRequest,
        ) -> Result<PluginContextHookResponse, PluginError> {
            Ok(PluginContextHookResponse {
                snippets: vec!["demo snippet".into()],
                active_kb_namespaces: vec!["general".into(), "minecraft".into()],
            })
        }

        fn active_kb_namespaces(&self, _req: &PluginContextHookRequest) -> Vec<String> {
            vec!["minecraft".into(), "crafting".into()]
        }

        fn on_tick(&self, _host: &dyn PluginHost, _now_ms: i64) -> Result<(), PluginError> {
            self.tick_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn write_frame(w: &mut impl Write, val: &Value) {
        let s = serde_json::to_string(val).unwrap();
        w.write_all(s.as_bytes()).unwrap();
        w.write_all(b"\n").unwrap();
        w.flush().unwrap();
    }

    fn read_frame(r: &mut impl std::io::BufRead) -> Value {
        let line = read_bounded_ndjson_line(r, MAX_MCP_FRAME_BYTES)
            .unwrap()
            .expect("expected frame");
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn full_duplex_background_callbacks_and_rpc_methods() {
        let (c2s_reader, mut host_writer) = memory_pipe();
        let (s2c_reader, server_writer) = memory_pipe();
        let mut host_reader = BufReader::new(s2c_reader);

        let (bg_trigger_tx, bg_trigger_rx) = mpsc::channel();
        let (bg_done_tx, bg_done_rx) = mpsc::channel();
        let plugin = Arc::new(DemoPlugin::new(bg_trigger_rx, bg_done_tx));
        let plugin_for_server = Arc::clone(&plugin);

        let server_thread = thread::spawn(move || {
            serve_native_plugin_streams(plugin_for_server, c2s_reader, server_writer)
        });

        // 1. Handshake: initialize + duplicate notifications/initialized (idempotent once).
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "silian": { "plugin_id": "demo-rust-sidecar", "settings": {} }
                }
            }),
        );
        let init_resp = read_frame(&mut host_reader);
        assert_eq!(init_resp["id"], json!(1));
        assert_eq!(
            init_resp["result"]["serverInfo"]["name"],
            "demo-rust-sidecar"
        );
        assert_eq!(
            init_resp["result"]["capabilities"]["tools"]["listChanged"],
            json!(true)
        );

        // Send notifications/initialized twice -> on_host_ready must only run once.
        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} }),
        );
        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} }),
        );

        // 2. Initially tools/list is empty.
        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        );
        let tools_before = read_frame(&mut host_reader);
        assert_eq!(tools_before["result"]["tools"].as_array().unwrap().len(), 0);

        // 3. Full-duplex test: trigger background callback from on_host_ready when NO
        // host->plugin RPC is in flight!
        bg_trigger_tx.send(()).unwrap();

        let presence_req = read_frame(&mut host_reader);
        assert_eq!(presence_req["method"], "host/presence");
        let cb_id = presence_req["id"].clone();
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": cb_id,
                "result": {
                    "presence": "available",
                    "now_ms": 1764600000000_i64,
                    "tz_offset_ms": 28800000
                }
            }),
        );

        // Plugin background thread now emits notifications/tools/list_changed!
        let tools_changed = read_frame(&mut host_reader);
        assert_eq!(tools_changed["method"], NOTIFICATION_TOOLS_LIST_CHANGED);
        assert!(tools_changed.get("id").is_none());

        bg_done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(plugin.ready_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            plugin.bg_presence_result.lock().unwrap().as_deref(),
            Some("available")
        );

        // 4. Refresh tools/list now returns 1 tool compatible with parse_mcp_tools_list.
        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
        );
        let tools_after = read_frame(&mut host_reader);
        let parsed_tools =
            crate::mcp::parse_mcp_tools_list("demo-rust-sidecar", None, &tools_after["result"])
                .unwrap();
        assert_eq!(parsed_tools.len(), 1);
        assert_eq!(parsed_tools[0].name, "demo_roundtrip");

        // 5. Call tool that invokes 5 reverse host RPCs (kb_search, kb_read_full, kb_upsert, kb_delete, inbound_chat).
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "demo_roundtrip",
                    "arguments": { "q": "iron" },
                    "_meta": {
                        "conversation": "conv:private:owner_demo",
                        "audience_kind": "private",
                        "actor": "actor:owner_demo",
                        "person_id": "p-1",
                        "is_owner": true,
                        "now_ms": 1764600000000_i64,
                        "tz_offset_ms": 28800000
                    }
                }
            }),
        );

        // Service the 5 reverse callbacks while tools/call is in flight.
        let r1 = read_frame(&mut host_reader);
        assert_eq!(r1["method"], HOST_METHOD_KB_SEARCH);
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": r1["id"],
                "result": {
                    "hits": [{
                        "kind": "note",
                        "namespace": "minecraft",
                        "ref_id": "kb-1",
                        "slug": "iron-tip",
                        "title": "Iron tip",
                        "snippet": "Use stone pickaxe",
                        "tags": ["mining"],
                        "confidence": "verified",
                        "score": 1.0,
                        "updated_at": 1764600000000_i64
                    }]
                }
            }),
        );

        let r2 = read_frame(&mut host_reader);
        assert_eq!(r2["method"], HOST_METHOD_KB_READ);
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": r2["id"],
                "result": {
                    "note": null,
                    "rules_markdown": "Stay safe"
                }
            }),
        );

        let r3 = read_frame(&mut host_reader);
        assert_eq!(r3["method"], HOST_METHOD_KB_UPSERT);
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": r3["id"],
                "result": {
                    "note": {
                        "note_id": "kb-2",
                        "namespace": "minecraft",
                        "slug": "iron-tip",
                        "title": "Iron tip",
                        "summary": "Use stone pickaxe",
                        "body": "Smelt raw iron in a furnace.",
                        "tags": ["mining"],
                        "source": "plugin:demo-rust-sidecar",
                        "confidence": "verified",
                        "version": 1,
                        "pinned": false,
                        "use_count": 0,
                        "last_used_at": 0,
                        "created_at": 1764600000000_i64,
                        "updated_at": 1764600000000_i64
                    }
                }
            }),
        );

        let r4 = read_frame(&mut host_reader);
        assert_eq!(r4["method"], HOST_METHOD_KB_DELETE);
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": r4["id"],
                "result": { "deleted": true }
            }),
        );

        let r5 = read_frame(&mut host_reader);
        assert_eq!(r5["method"], HOST_METHOD_CHAT_INBOUND);
        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": r5["id"],
                "result": { "replied": true, "reply_text": "hi_owner" }
            }),
        );

        let tool_resp = read_frame(&mut host_reader);
        assert_eq!(tool_resp["id"], json!(4));
        let parsed_call = crate::mcp::parse_mcp_tool_call_result(&tool_resp["result"]).unwrap();
        assert!(!parsed_call.is_error);
        assert_eq!(
            parsed_call.text,
            "hits=1 rules=Stay safe note=iron-tip del=true reply=hi_owner"
        );
        assert_eq!(parsed_call.disclosable_facts.len(), 1);
        assert_eq!(parsed_call.result_hosts, vec!["local"]);

        // 6. Test health, commands/list, commands/execute, context/collect (merged namespaces), tick, unknown.
        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "id": 5, "method": "silian/health", "params": {} }),
        );
        assert_eq!(read_frame(&mut host_reader)["result"]["ok"], json!(true));

        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "id": 6, "method": "silian/commands/list", "params": {} }),
        );
        let cmds_resp = read_frame(&mut host_reader);
        let cmds = crate::mcp::parse_commands_list(&cmds_resp["result"]).unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "/demo");

        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "silian/commands/execute",
                "params": {
                    "command": "/demo",
                    "args": "status",
                    "conversation": "conv:private:owner_demo",
                    "audience_kind": "private",
                    "actor": "actor:owner_demo",
                    "person_id": "p-1",
                    "is_owner": true,
                    "now_ms": 1764600000000_i64,
                    "tz_offset_ms": 28800000
                }
            }),
        );
        let cmd_exec = read_frame(&mut host_reader);
        assert_eq!(cmd_exec["result"]["reply_text"], "echo:status");

        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "silian/context/collect",
                "params": {
                    "conversation": "conv:private:owner_demo",
                    "audience_kind": "private",
                    "actor": "actor:owner_demo",
                    "person_id": "p-1",
                    "is_owner": true,
                    "presented_preview": "hello",
                    "now_ms": 1764600000000_i64,
                    "tz_offset_ms": 28800000
                }
            }),
        );
        let ctx_resp = read_frame(&mut host_reader);
        let parsed_ctx: PluginContextHookResponse =
            serde_json::from_value(ctx_resp["result"].clone()).unwrap();
        assert_eq!(parsed_ctx.snippets, vec!["demo snippet"]);
        assert_eq!(
            parsed_ctx.active_kb_namespaces,
            vec!["general", "minecraft", "crafting"]
        );

        write_frame(
            &mut host_writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "silian/tick",
                "params": { "now_ms": 1764600001000_i64 }
            }),
        );
        assert_eq!(read_frame(&mut host_reader)["result"]["ok"], json!(true));
        assert_eq!(plugin.tick_count.load(Ordering::SeqCst), 1);

        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "id": 10, "method": "nonexistent/op", "params": {} }),
        );
        assert_eq!(
            read_frame(&mut host_reader)["error"]["code"],
            json!(JSONRPC_METHOD_NOT_FOUND)
        );

        // 7. Graceful shutdown replies {"ok": true} and exits cleanly.
        write_frame(
            &mut host_writer,
            &json!({ "jsonrpc": "2.0", "id": 11, "method": "silian/shutdown", "params": {} }),
        );
        let shutdown_resp = read_frame(&mut host_reader);
        assert_eq!(shutdown_resp["id"], json!(11));
        assert_eq!(shutdown_resp["result"]["ok"], json!(true));

        server_thread.join().unwrap().unwrap();
        assert_eq!(plugin.shutdown_count.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn managed_uds_binds_with_0600_and_cleans_up_socket() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        let sock_path = std::env::temp_dir().join(format!(
            "silian-mcp-uds-test-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sock_str = sock_path.to_string_lossy().into_owned();
        let (_tx, rx) = mpsc::channel();
        let (done_tx, _done_rx) = mpsc::channel();
        let plugin = Arc::new(DemoPlugin::new(rx, done_tx));

        let sock_for_thread = sock_str.clone();
        let server_thread =
            thread::spawn(move || serve_native_plugin_uds(plugin, &sock_for_thread, false));

        // Wait for listener socket to appear.
        let mut client = None;
        for _ in 0..80 {
            if let Ok(s) = UnixStream::connect(&sock_path) {
                client = Some(s);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let mut client = client.expect("failed to connect to managed uds socket");
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut reader = BufReader::new(client.try_clone().unwrap());
        write_frame(
            &mut client,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "silian": { "settings": {} } }
            }),
        );
        let init_resp = read_frame(&mut reader);
        assert_eq!(init_resp["id"], json!(1));

        write_frame(
            &mut client,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "silian/shutdown", "params": {} }),
        );
        let shutdown_resp = read_frame(&mut reader);
        assert_eq!(shutdown_resp["result"]["ok"], json!(true));

        server_thread.join().unwrap().unwrap();
        assert!(!sock_path.exists());
    }

    #[test]
    fn reverse_host_maps_all_legacy_callbacks_and_errors() {
        let (out_tx, out_rx) = mpsc::sync_channel::<OutgoingFrame>(32);
        let pending = Arc::new(PendingRpcTable::new());
        let host = Arc::new(McpReverseHost::new(out_tx, Arc::clone(&pending)));

        let responder = {
            let pending = Arc::clone(&pending);
            thread::spawn(move || {
                while let Ok(OutgoingFrame::Line(line)) = out_rx.recv() {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let id = v["id"].clone();
                    match v["method"].as_str().unwrap_or("") {
                        "host/external_lock/acquire" => {
                            pending.resolve(id, Some(json!({ "lock_id": "lk-1" })), None);
                        }
                        "host/external_lock/release" => {
                            pending.resolve(id, Some(json!({ "released": true })), None);
                        }
                        "host/feature_enabled" => {
                            pending.resolve(id, Some(json!({ "enabled": true })), None);
                        }
                        "host/outbound/send" => {
                            pending.resolve(
                                id,
                                Some(json!({ "message_id": "m-1", "action_id": "a-1" })),
                                None,
                            );
                        }
                        "host/llm/complete" => {
                            pending.resolve(
                                id,
                                Some(json!({ "text": "ok-llm", "model": "demo-model" })),
                                None,
                            );
                        }
                        "host/media/complete" => {
                            pending.resolve(
                                id,
                                Some(json!({
                                    "text": "ok-media",
                                    "model": "demo-vlm",
                                    "slot": "media.video"
                                })),
                                None,
                            );
                        }
                        "host/media/recent" => {
                            pending.resolve(id, Some(json!({ "items": [] })), None);
                        }
                        "host/proactive/enqueue" => {
                            pending.resolve(id, Some(json!({ "candidate_id": "pc-1" })), None);
                        }
                        "host/evolution/evidence" => {
                            pending.resolve(id, Some(json!({ "ok": true })), None);
                        }
                        "host/kb/search" => {
                            pending.resolve(
                                id,
                                None,
                                Some(crate::mcp::JsonRpcErrorObj {
                                    code: JSONRPC_FORBIDDEN,
                                    message: "namespace denied".into(),
                                    data: None,
                                }),
                            );
                        }
                        _ => break,
                    }
                }
            })
        };

        let lock_res = host
            .acquire_external_lock(
                "demo",
                &ExternalActivityLockReq {
                    lock_id: "lk-1".into(),
                    source: "plugin:demo".into(),
                    title: "Session".into(),
                    location_id: None,
                    interruptibility: "normal".into(),
                    ttl_ms: 60_000,
                    share_summary: "neutral demo session".into(),
                },
                1_764_600_000_000,
            )
            .unwrap();
        assert_eq!(lock_res["lock_id"], "lk-1");

        let rel_res = host
            .release_external_lock("demo", "lk-1", 1_764_600_000_000)
            .unwrap();
        assert_eq!(rel_res["released"], json!(true));
        assert!(host.is_feature_enabled("demo", "conv:1", "demo").unwrap());
        assert_eq!(
            host.enqueue_rich_outbound("demo", "conv:1", &[], 1_764_600_000_000)
                .unwrap(),
            ("m-1".into(), "a-1".into())
        );
        let llm = host
            .llm_complete(
                "demo",
                &PluginLlmRequest {
                    system_prompt: "sys".into(),
                    user_prompt: "hi".into(),
                    max_tokens: Some(32),
                    contains_private_data: false,
                    slot: None,
                },
                1_764_600_000_000,
            )
            .unwrap();
        assert_eq!(llm.text, "ok-llm");
        let media = host
            .media_complete(
                "demo",
                &PluginMediaRequest {
                    slot: "media.video".into(),
                    system_prompt: String::new(),
                    user_prompt: "describe".into(),
                    media_items: Vec::new(),
                    max_tokens: Some(64),
                    temperature: None,
                    contains_private_data: false,
                },
                1_764_600_000_000,
            )
            .unwrap();
        assert_eq!(media.text, "ok-media");
        assert!(
            host.recent_conversation_media("demo", "conv:1", 5, 1_764_600_000_000)
                .unwrap()
                .is_empty()
        );
        let pro = host
            .enqueue_proactive_candidate(
                "demo",
                &ProactiveCandidateCreateReq {
                    peer_id: "owner_demo".into(),
                    trigger_kind: "life_spillover".into(),
                    topic: "milestone".into(),
                    context_fact: "completed demo task".into(),
                    due_at_ms: 1_764_600_000_000,
                    expires_at_ms: 1_764_603_600_000,
                    source_ref: Some("plugin:demo".into()),
                },
                1_764_600_000_000,
            )
            .unwrap();
        assert_eq!(pro["candidate_id"], "pc-1");
        host.record_evolution_evidence(
            "demo",
            &PluginEvolutionEvidenceReq {
                source_kind: "game".into(),
                source_ref: "ep-1".into(),
                content: "neutral episode".into(),
                now_ms: Some(1_764_600_000_000),
            },
        )
        .unwrap();

        let forbidden = host.kb_search("demo", "forbidden_ns", None, None, 5);
        assert!(matches!(forbidden, Err(PluginError::Forbidden(_))));

        drop(host);
        responder.join().unwrap();
    }
}

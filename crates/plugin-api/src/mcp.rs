//! Extended MCP JSON-RPC 2.0 wire messages & parsing helpers for Silian Sidecar plugins.

use crate::{PluginCommandSpec, PluginError, PluginToolCallResponse, PluginToolFact};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use silian_protocol::{OutboundSegment, SideEffectClass, ToolSpec};

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const NOTIFICATION_TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";
pub const HOST_METHOD_LLM_COMPLETE: &str = "host/llm/complete";
pub const HOST_METHOD_MEDIA_COMPLETE: &str = "host/media/complete";
pub const HOST_METHOD_EVOLUTION_EVIDENCE: &str = "host/evolution/evidence";
pub const HOST_METHOD_CHAT_INBOUND: &str = "host/chat/inbound";
pub const HOST_METHOD_KB_SEARCH: &str = "host/kb/search";
pub const HOST_METHOD_KB_READ: &str = "host/kb/read";
pub const HOST_METHOD_KB_UPSERT: &str = "host/kb/upsert";
pub const HOST_METHOD_KB_DELETE: &str = "host/kb/delete";
pub const MAX_MCP_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;
pub const JSONRPC_FORBIDDEN: i64 = -32003;

/// Outgoing JSON-RPC 2.0 request frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl JsonRpcRequest {
    pub fn new(id: u64, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Value::Number(id.into()),
            method: method.into(),
            params,
        }
    }
}

/// Outgoing JSON-RPC 2.0 notification frame (no `id`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcNotification {
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcErrorObj {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 response frame (used for both Host<-Plugin and Plugin<-Host).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcErrorObj>,
}

impl JsonRpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcErrorObj {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Decoded incoming JSON-RPC 2.0 frame on a bidirectional NDJSON stream.
#[derive(Clone, Debug)]
pub enum IncomingRpcFrame {
    Response {
        id: Value,
        result: Option<Value>,
        error: Option<JsonRpcErrorObj>,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

pub fn parse_rpc_frame(line: &str) -> Result<IncomingRpcFrame, PluginError> {
    let val: Value = serde_json::from_str(line)
        .map_err(|e| PluginError::Transport(format!("invalid jsonrpc frame: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Err(PluginError::Transport(
            "jsonrpc frame must be a JSON object".into(),
        ));
    };
    if let Some(method) = obj.get("method").and_then(Value::as_str) {
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        if let Some(id) = obj.get("id").cloned()
            && !id.is_null()
        {
            Ok(IncomingRpcFrame::Request {
                id,
                method: method.to_owned(),
                params,
            })
        } else {
            Ok(IncomingRpcFrame::Notification {
                method: method.to_owned(),
                params,
            })
        }
    } else if let Some(id) = obj.get("id").cloned() {
        let result = obj.get("result").cloned();
        let error = match obj.get("error") {
            Some(err_v) if !err_v.is_null() => Some(
                serde_json::from_value::<JsonRpcErrorObj>(err_v.clone()).map_err(|e| {
                    PluginError::Transport(format!("malformed jsonrpc error object: {e}"))
                })?,
            ),
            _ => None,
        };
        Ok(IncomingRpcFrame::Response { id, result, error })
    } else {
        Err(PluginError::Transport(
            "jsonrpc frame missing both method and id".into(),
        ))
    }
}

/// Read a single NDJSON line from `reader` without allowing unbounded memory growth.
///
/// Returns `Ok(None)` on clean EOF before any bytes of a new line are read,
/// `Ok(Some(line))` with trailing `\n` / `\r\n` stripped, or `Err(PluginError::Transport(..))`
/// when a frame exceeds `max_bytes`, is not valid UTF-8, or hits an I/O error.
pub fn read_bounded_ndjson_line<R: std::io::BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, PluginError> {
    let mut buf = Vec::new();
    loop {
        let avail = match reader.fill_buf() {
            Ok(slice) => slice,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(PluginError::Transport(format!(
                    "failed to read mcp ndjson line: {e}"
                )));
            }
        };
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_idx) = avail.iter().position(|&b| b == b'\n') {
            let chunk = avail.get(..nl_idx).unwrap_or(&[]);
            let effective_len = if chunk.last() == Some(&b'\r') {
                chunk.len().saturating_sub(1)
            } else {
                chunk.len()
            };
            if buf.len().saturating_add(effective_len) > max_bytes {
                reader.consume(nl_idx.saturating_add(1));
                return Err(PluginError::Transport(format!(
                    "mcp frame exceeds max size ({max_bytes} bytes)"
                )));
            }
            buf.extend_from_slice(chunk);
            reader.consume(nl_idx.saturating_add(1));
            break;
        }
        let avail_len = avail.len();
        if buf.len().saturating_add(avail_len) > max_bytes {
            return Err(PluginError::Transport(format!(
                "mcp frame exceeds max size ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(avail);
        reader.consume(avail_len);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if buf.len() > max_bytes {
        return Err(PluginError::Transport(format!(
            "mcp frame exceeds max size ({max_bytes} bytes)"
        )));
    }
    let line = String::from_utf8(buf)
        .map_err(|e| PluginError::Transport(format!("mcp frame is not valid utf-8: {e}")))?;
    Ok(Some(line))
}

/// Convert a Silian `ToolSpec` into an MCP `tools/list` entry compatible with `parse_mcp_tools_list`.
pub fn tool_spec_to_mcp_value(spec: &ToolSpec) -> Value {
    let input_schema = if spec.parameters.is_object() {
        spec.parameters.clone()
    } else {
        json!({ "type": "object", "properties": {} })
    };
    let mut silian_ext = serde_json::Map::new();
    silian_ext.insert(
        "side_effect".into(),
        Value::String(spec.side_effect.as_str().into()),
    );
    silian_ext.insert(
        "allow_private_input".into(),
        Value::Bool(spec.allow_private_input),
    );
    if let Some(feat) = spec.requires_feature.as_deref() {
        silian_ext.insert("requires_feature".into(), Value::String(feat.into()));
    }
    json!({
        "name": spec.name,
        "description": spec.description,
        "inputSchema": input_schema,
        "x-silian": Value::Object(silian_ext),
    })
}

/// Optional Silian governance extension attached to an MCP `tools/list` entry.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct McpSilianToolExt {
    #[serde(default)]
    pub side_effect: Option<SideEffectClass>,
    #[serde(default)]
    pub allow_private_input: Option<bool>,
    #[serde(default)]
    pub requires_feature: Option<String>,
}

/// Parse standard MCP `tools/list` response into governed `ToolSpec` list.
pub fn parse_mcp_tools_list(
    plugin_id: &str,
    default_requires_feature: Option<&str>,
    result: &Value,
) -> Result<Vec<ToolSpec>, PluginError> {
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| PluginError::Transport("tools/list missing `tools` array".into()))?;
    let mut out = Vec::with_capacity(tools.len());
    for item in tools {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let input_schema = item
            .get("inputSchema")
            .or_else(|| item.get("input_schema"))
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        let ext: McpSilianToolExt = item
            .get("x-silian")
            .or_else(|| item.get("silian"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        // Safe default for external sidecar tools: ReadOnlyExternal + allow_private_input=false.
        let side_effect = ext.side_effect.unwrap_or(SideEffectClass::ReadOnlyExternal);
        let allow_private_input = ext.allow_private_input.unwrap_or(false);
        let requires_feature = ext
            .requires_feature
            .or_else(|| default_requires_feature.map(str::to_owned));
        out.push(ToolSpec {
            name: name.to_owned(),
            description,
            parameters: input_schema,
            side_effect,
            allow_private_input,
            requires_feature,
            mcp_server: Some(plugin_id.to_owned()),
        });
    }
    Ok(out)
}

/// Parse MCP `tools/call` response (supporting both standard `content` array and `_silian` extension).
pub fn parse_mcp_tool_call_result(result: &Value) -> Result<PluginToolCallResponse, PluginError> {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut text_parts = Vec::new();
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        for item in arr {
            if item.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = item.get("text").and_then(Value::as_str)
                && !t.is_empty()
            {
                text_parts.push(t.to_owned());
            }
        }
    } else if let Some(t) = result.get("text").and_then(Value::as_str) {
        text_parts.push(t.to_owned());
    }
    let text = text_parts.join("\n");
    let silian_ext = result.get("_silian").or_else(|| result.get("silian"));
    let disclosable_facts: Vec<PluginToolFact> = silian_ext
        .and_then(|s| s.get("disclosable_facts"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let outbound_segments: Vec<OutboundSegment> = silian_ext
        .and_then(|s| s.get("outbound_segments"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let result_hosts: Vec<String> = silian_ext
        .and_then(|s| s.get("result_hosts"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    Ok(PluginToolCallResponse {
        is_error,
        text,
        disclosable_facts,
        outbound_segments,
        result_hosts,
    })
}

/// Parse `silian/commands/list` result into `Vec<PluginCommandSpec>`.
pub fn parse_commands_list(result: &Value) -> Result<Vec<PluginCommandSpec>, PluginError> {
    let Some(arr) = result.get("commands").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let spec: PluginCommandSpec = serde_json::from_value(item.clone())
            .map_err(|e| PluginError::Transport(format!("invalid command spec: {e}")))?;
        out.push(spec);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mcp_tools_and_call_result_with_silian_extensions() {
        let list = json!({
            "tools": [
                {
                    "name": "sample_lookup",
                    "description": "Look up neutral item",
                    "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } },
                    "x-silian": { "side_effect": "read_only_local", "allow_private_input": false }
                }
            ]
        });
        let specs = parse_mcp_tools_list("demo-plugin", Some("demo"), &list).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "sample_lookup");
        assert_eq!(specs[0].side_effect, SideEffectClass::ReadOnlyLocal);
        assert_eq!(specs[0].requires_feature.as_deref(), Some("demo"));
        assert_eq!(specs[0].mcp_server.as_deref(), Some("demo-plugin"));

        let call_res = json!({
            "isError": false,
            "content": [{ "type": "text", "text": "result text" }],
            "_silian": {
                "disclosable_facts": [{ "text": "verified fact", "label": "demo" }],
                "result_hosts": ["example.com"]
            }
        });
        let parsed = parse_mcp_tool_call_result(&call_res).unwrap();
        assert!(!parsed.is_error);
        assert_eq!(parsed.text, "result text");
        assert_eq!(parsed.disclosable_facts.len(), 1);
        assert_eq!(parsed.result_hosts, vec!["example.com"]);
    }

    #[test]
    fn parses_bidirectional_rpc_frames() {
        let req = r#"{"jsonrpc":"2.0","id":"cb-1","method":"host/presence","params":{}}"#;
        match parse_rpc_frame(req).unwrap() {
            IncomingRpcFrame::Request { id, method, .. } => {
                assert_eq!(id, json!("cb-1"));
                assert_eq!(method, "host/presence");
            }
            _ => panic!("expected request"),
        }
        let resp = r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#;
        match parse_rpc_frame(resp).unwrap() {
            IncomingRpcFrame::Response { id, result, error } => {
                assert_eq!(id, json!(7));
                assert!(error.is_none());
                assert_eq!(result.unwrap()["ok"], json!(true));
            }
            _ => panic!("expected response"),
        }
    }

    #[test]
    fn bounded_ndjson_reader_enforces_limit_and_handles_crlf_and_eof() {
        let mut cursor = std::io::Cursor::new(b"{\"a\":1}\r\n{\"b\":2}\n{\"c\":3}".to_vec());
        assert_eq!(
            read_bounded_ndjson_line(&mut cursor, 16).unwrap(),
            Some("{\"a\":1}".into())
        );
        assert_eq!(
            read_bounded_ndjson_line(&mut cursor, 16).unwrap(),
            Some("{\"b\":2}".into())
        );
        assert_eq!(
            read_bounded_ndjson_line(&mut cursor, 16).unwrap(),
            Some("{\"c\":3}".into())
        );
        assert_eq!(read_bounded_ndjson_line(&mut cursor, 16).unwrap(), None);

        // Exact boundary passes, max_bytes + 1 fails.
        let mut exact = std::io::Cursor::new(b"12345678\n".to_vec());
        assert_eq!(
            read_bounded_ndjson_line(&mut exact, 8).unwrap(),
            Some("12345678".into())
        );

        let mut too_big = std::io::Cursor::new(b"123456789\n".to_vec());
        assert!(matches!(
            read_bounded_ndjson_line(&mut too_big, 8),
            Err(PluginError::Transport(_))
        ));

        // Unterminated oversized stream fails without consuming arbitrarily.
        let mut unterminated = std::io::Cursor::new(vec![b'x'; 64]);
        assert!(matches!(
            read_bounded_ndjson_line(&mut unterminated, 16),
            Err(PluginError::Transport(_))
        ));
    }

    #[test]
    fn tool_spec_to_mcp_value_roundtrips_through_parse_mcp_tools_list() {
        let spec = ToolSpec {
            name: "demo_action".into(),
            description: "Run neutral demo action".into(),
            parameters: json!({
                "type": "object",
                "properties": { "target": { "type": "string" } },
                "required": ["target"]
            }),
            side_effect: SideEffectClass::ExternalWrite,
            allow_private_input: false,
            requires_feature: Some("demo_feat".into()),
            mcp_server: None,
        };
        let encoded = json!({ "tools": [tool_spec_to_mcp_value(&spec)] });
        let parsed = parse_mcp_tools_list("demo-sidecar", None, &encoded).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, spec.name);
        assert_eq!(parsed[0].description, spec.description);
        assert_eq!(parsed[0].parameters, spec.parameters);
        assert_eq!(parsed[0].side_effect, SideEffectClass::ExternalWrite);
        assert!(!parsed[0].allow_private_input);
        assert_eq!(parsed[0].requires_feature.as_deref(), Some("demo_feat"));
        assert_eq!(parsed[0].mcp_server.as_deref(), Some("demo-sidecar"));
    }
}

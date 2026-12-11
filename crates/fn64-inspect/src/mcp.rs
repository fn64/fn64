//! MCP (Model Context Protocol) and JSON-RPC 2.0 server bridge for `fn64-inspect`.
//!
//! Supports both standard MCP stdio newline-delimited JSON-RPC 2.0 and
//! `Content-Length`-framed JSON-RPC 2.0 messages, exposing live session
//! stepping, interactive RDRAM diffing, watch snapshots, symbol/function call
//! census, display-list/TMEM/hook inspection, and `TitlePlugin` profile
//! synthesis via `tools/list`, `tools/call`, `resources/list`, `resources/read`,
//! and direct `fn64/<tool>` JSON-RPC methods.

use crate::census::{de_opt_u32_hex_or_int, de_u32_hex_or_int, CallCensusOptions};
use crate::diff::{DiffPredicate, ScanValueType, WatchRole};
use crate::session::{InspectPadInput, InspectSession};
use crate::{parse_u32_hex_or_dec, DlMode, InspectError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

pub const MCP_PROTOCOL_VERSION_2024: &str = "2024-11-05";
pub const MCP_PROTOCOL_VERSION_2025: &str = "2025-03-26";
pub const MAX_RPC_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

pub const MAX_RPC_BATCH_ITEMS: usize = 32;
pub const MAX_RPC_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_RPC_ID_BYTES: usize = 4096;
const MUTATION_ACK_FIXED_BYTES: usize = 2048;

// Standard JSON-RPC 2.0 & MCP error codes.
pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_DOMAIN_ERROR: i64 = -32000;
pub const JSONRPC_REPLY_BUDGET: i64 = -32001;
pub const JSONRPC_RESOURCE_NOT_FOUND: i64 = -32002;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramingMode {
    NewlineDelimited,
    ContentLength,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

enum ToolDispatchError {
    UnknownTool(String),
    InvalidParams(String),
    Domain(InspectError),
    ReplyBudget,
}

// Count encoded bytes, including JSON string escaping, without allocating the encoding.
#[derive(Clone, Copy)]
struct ReplyBudget(usize);

impl Write for ReplyBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("JSON-RPC reply byte budget exceeded"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ReplyBudget {
    fn encoded_len(self, value: &impl Serialize) -> Option<usize> {
        let mut remaining = self;
        if let Err(err) = serde_json::to_writer(&mut remaining, value) {
            assert!(err.is_io(), "cannot serialize inspection report: {err}");
            return None;
        }
        Some(self.0 - remaining.0)
    }

    fn value(self, value: impl Serialize) -> Result<Value, ToolDispatchError> {
        self.encoded_len(&value)
            .ok_or(ToolDispatchError::ReplyBudget)?;
        Ok(serde_json::to_value(value).expect("serialize measured report"))
    }

    fn pretty_text(mut self, value: &Value) -> Result<String, ToolDispatchError> {
        serde_json::to_writer_pretty(&mut self, value)
            .map_err(|_| ToolDispatchError::ReplyBudget)?;
        Ok(serde_json::to_string_pretty(value).expect("serialize measured text"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolReplyFormat {
    Direct,
    Mcp,
    Notification,
}

impl ToolReplyFormat {
    fn reserve_mutation(
        self,
        budget: ReplyBudget,
        echoed_name: Option<&str>,
    ) -> Result<(), ToolDispatchError> {
        if self == Self::Notification {
            return Ok(());
        }
        // Fixed fields cover frame, snapshot hash, counters, and MCP wrapping.
        // One name occurs once in structuredContent and once in JSON-escaped text.
        let echoed_bytes = match echoed_name {
            Some(name) => budget
                .encoded_len(&name.trim())
                .ok_or(ToolDispatchError::ReplyBudget)?,
            None => 0,
        };
        let copies = if self == Self::Mcp { 3 } else { 1 };
        if MUTATION_ACK_FIXED_BYTES + copies * echoed_bytes > budget.0 {
            return Err(ToolDispatchError::ReplyBudget);
        }
        Ok(())
    }

    fn finish(
        self,
        budget: ReplyBudget,
        body: Value,
        is_error: bool,
    ) -> Result<Value, ToolDispatchError> {
        match self {
            Self::Notification => Ok(Value::Null),
            Self::Direct => {
                budget
                    .encoded_len(&body)
                    .ok_or(ToolDispatchError::ReplyBudget)?;
                Ok(body)
            }
            Self::Mcp => {
                let mut result = json!({"content":[{"type":"text","text":""}],"isError":is_error});
                result["structuredContent"] = body;
                let encoded = budget
                    .encoded_len(&result)
                    .ok_or(ToolDispatchError::ReplyBudget)?;
                let text =
                    ReplyBudget(budget.0 - encoded).pretty_text(&result["structuredContent"])?;
                result["content"][0]["text"] = Value::String(text);
                budget
                    .encoded_len(&result)
                    .ok_or(ToolDispatchError::ReplyBudget)?;
                Ok(result)
            }
        }
    }
}

fn budget_error(id: Value) -> JsonRpcResponse {
    JsonRpcResponse::err(
        id,
        JSONRPC_REPLY_BUDGET,
        "JSON-RPC reply byte budget exceeded",
        None,
    )
}

enum RpcBatch {
    Items(Vec<Value>),
    TooMany,
}

impl<'de> Deserialize<'de> for RpcBatch {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct BatchVisitor;
        impl<'de> serde::de::Visitor<'de> for BatchVisitor {
            type Value = RpcBatch;

            fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                fmt.write_str("a JSON-RPC batch")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<RpcBatch, A::Error> {
                let mut items = Vec::new();
                while items.len() < MAX_RPC_BATCH_ITEMS {
                    match seq.next_element()? {
                        Some(item) => items.push(item),
                        None => return Ok(RpcBatch::Items(items)),
                    }
                }
                if seq.next_element::<serde::de::IgnoredAny>()?.is_none() {
                    return Ok(RpcBatch::Items(items));
                }
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(RpcBatch::TooMany)
            }
        }
        de.deserialize_seq(BatchVisitor)
    }
}

struct InvalidRequest {
    id: Value,
    message: &'static str,
}

struct RpcRequest {
    id: Option<Value>,
    method: String,
    params: Value,
}

impl RpcRequest {
    fn parse(value: Value) -> Result<Self, InvalidRequest> {
        let invalid = |id, message| InvalidRequest { id, message };
        let Value::Object(mut obj) = value else {
            return Err(invalid(
                Value::Null,
                "JSON-RPC request must be a JSON object",
            ));
        };
        let id = obj.remove("id");
        if !matches!(
            id,
            None | Some(Value::Null | Value::Number(_) | Value::String(_))
        ) {
            return Err(invalid(
                Value::Null,
                "jsonrpc id must be a string, number, or null",
            ));
        }
        if id
            .as_ref()
            .is_some_and(|id| ReplyBudget(MAX_RPC_ID_BYTES).encoded_len(id).is_none())
        {
            return Err(invalid(
                Value::Null,
                "encoded jsonrpc id exceeds the request ID byte limit",
            ));
        }
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(invalid(
                id.unwrap_or(Value::Null),
                "jsonrpc field must be \"2.0\"",
            ));
        }
        let Some(Value::String(method)) = obj.remove("method") else {
            return Err(invalid(
                id.unwrap_or(Value::Null),
                "method field must be a string",
            ));
        };
        let params = obj
            .remove("params")
            .unwrap_or_else(|| Value::Object(Default::default()));
        Ok(Self { id, method, params })
    }
}

/// Stateful MCP + JSON-RPC 2.0 server wrapping an [`InspectSession`].
pub struct McpServer {
    session: InspectSession,
}

impl McpServer {
    pub fn new(session: InspectSession) -> Self {
        Self { session }
    }

    pub fn session(&self) -> &InspectSession {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut InspectSession {
        &mut self.session
    }

    /// Process one raw JSON-RPC 2.0 payload string (single request or batch
    /// array per JSON-RPC 2.0 §6 / MCP 2025-03-26) and return an optional
    /// serialized JSON-RPC 2.0 response (`None` for notifications or
    /// all-notification batches).
    pub fn handle_raw_message(&mut self, raw: &str) -> Option<String> {
        self.handle_raw_message_with_budget(raw, MAX_RPC_REPLY_BYTES)
    }

    fn handle_raw_message_with_budget(&mut self, raw: &str, max_bytes: usize) -> Option<String> {
        let budget = ReplyBudget(max_bytes);
        if raw.len() > MAX_RPC_MESSAGE_BYTES {
            let error = JsonRpcResponse::err(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                format!("JSON-RPC message exceeds {MAX_RPC_MESSAGE_BYTES} bytes"),
                None,
            );
            return Some(serde_json::to_string(&error).expect("serialize input limit error"));
        }
        let parsed = if raw
            .trim_start_matches([' ', '\t', '\r', '\n'])
            .starts_with('[')
        {
            serde_json::from_str::<RpcBatch>(raw).map(|batch| match batch {
                RpcBatch::Items(items) => self.handle_batch(items, budget),
                RpcBatch::TooMany => {
                    let error = JsonRpcResponse::err(
                        Value::Null,
                        JSONRPC_INVALID_REQUEST,
                        format!("JSON-RPC batch exceeds {MAX_RPC_BATCH_ITEMS} items"),
                        None,
                    );
                    Some(serde_json::to_string(&error).expect("serialize batch error"))
                }
            })
        } else {
            serde_json::from_str(raw).map(|single| {
                let resp = self.handle_request(RpcRequest::parse(single), budget)?;
                Some(serde_json::to_string(&resp).expect("serialize response"))
            })
        };
        parsed.unwrap_or_else(|err| {
            let resp = JsonRpcResponse::err(
                Value::Null,
                JSONRPC_PARSE_ERROR,
                format!("JSON parse error: {err}"),
                None,
            );
            Some(serde_json::to_string(&resp).expect("serialize parse error"))
        })
    }

    fn handle_batch(&mut self, items: Vec<Value>, budget: ReplyBudget) -> Option<String> {
        if items.is_empty() {
            let error = JsonRpcResponse::err(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "JSON-RPC batch must not be empty",
                None,
            );
            return Some(serde_json::to_string(&error).expect("serialize batch error"));
        }

        // Reserve each response's correlated error and delimiter before any side effects.
        let mut reserved = 0;
        let mut requests = Vec::with_capacity(items.len());
        for request in items.into_iter().map(RpcRequest::parse) {
            let minimum_reply = match &request {
                Ok(req) => req.id.clone().map(budget_error),
                Err(err) => Some(JsonRpcResponse::err(
                    err.id.clone(),
                    JSONRPC_INVALID_REQUEST,
                    err.message,
                    None,
                )),
            };
            let reservation = minimum_reply.as_ref().map_or(0, |reply| {
                ReplyBudget(MAX_RPC_REPLY_BYTES)
                    .encoded_len(reply)
                    .expect("error with a validated ID fits the message budget")
                    + 1
            });
            if reserved + reservation >= budget.0 {
                return Some(serde_json::to_string(&budget_error(Value::Null)).unwrap());
            }
            reserved += reservation;
            requests.push((request, reservation));
        }

        let mut reply = vec![b'['];
        for (request, reservation) in requests {
            reserved -= reservation;
            // Notifications consume no delimiter and may follow a full reply buffer.
            let available = budget.0 - reply.len() - reserved;
            let item_budget = ReplyBudget(available.saturating_sub(1));
            if let Some(resp) = self.handle_request(request, item_budget) {
                serde_json::to_writer(&mut reply, &resp).expect("serialize measured reply");
                reply.push(b',');
            }
        }
        if reply.len() == 1 {
            return None;
        }
        *reply.last_mut().unwrap() = b']';
        Some(String::from_utf8(reply).expect("JSON is UTF-8"))
    }

    /// Process one parsed JSON-RPC 2.0 value. Returns `None` for notifications.
    pub fn handle_value(&mut self, value: Value) -> Option<JsonRpcResponse> {
        self.handle_request(RpcRequest::parse(value), ReplyBudget(MAX_RPC_REPLY_BYTES))
    }

    fn handle_request(
        &mut self,
        request: Result<RpcRequest, InvalidRequest>,
        budget: ReplyBudget,
    ) -> Option<JsonRpcResponse> {
        let response = match request {
            Ok(req) => self.dispatch_request(req, budget)?,
            Err(err) => JsonRpcResponse::err(err.id, JSONRPC_INVALID_REQUEST, err.message, None),
        };
        if budget.encoded_len(&response).is_some() {
            return Some(response);
        }
        if response
            .error
            .as_ref()
            .is_some_and(|err| err.code == JSONRPC_DOMAIN_ERROR)
        {
            let compact = JsonRpcResponse::err(
                response.id.clone(),
                JSONRPC_DOMAIN_ERROR,
                self.compact_domain_error(),
                None,
            );
            if budget.encoded_len(&compact).is_some() {
                return Some(compact);
            }
        }
        Some(budget_error(response.id))
    }

    fn compact_domain_error(&self) -> String {
        format!(
            "tool failed at session frame {} (diagnostic exceeds reply byte budget)",
            self.session.frame()
        )
    }

    fn dispatch_request(
        &mut self,
        request: RpcRequest,
        budget: ReplyBudget,
    ) -> Option<JsonRpcResponse> {
        let RpcRequest { id, method, params } = request;
        let is_notification = id.is_none();
        let reply_id = id.unwrap_or(Value::Null);
        if !params.is_object() && !params.is_array() {
            return (!is_notification).then(|| {
                JsonRpcResponse::err(
                    reply_id,
                    JSONRPC_INVALID_PARAMS,
                    "params must be an object or array",
                    None,
                )
            });
        }
        if matches!(
            method.as_str(),
            "initialize" | "tools/call" | "resources/read"
        ) && !params.is_object()
        {
            return (!is_notification).then(|| {
                JsonRpcResponse::err(
                    reply_id,
                    JSONRPC_INVALID_PARAMS,
                    format!("{method} params must be a named object"),
                    None,
                )
            });
        }
        if is_notification && method == "notifications/initialized" {
            return None;
        }

        // Tool text and structured content share the bytes left after the success envelope.
        let envelope = JsonRpcResponse::ok(reply_id.clone(), Value::Null);
        let budget = if is_notification {
            ReplyBudget(MAX_RPC_REPLY_BYTES)
        } else {
            ReplyBudget(
                budget
                    .encoded_len(&envelope)
                    .map_or(0, |used| budget.0 - used + b"null".len()),
            )
        };
        let resp = match method.as_str() {
            "initialize" => self.handle_initialize(&reply_id, &params),
            "ping" => JsonRpcResponse::ok(reply_id, json!({})),
            "tools/list" => JsonRpcResponse::ok(reply_id, json!({ "tools": tool_definitions() })),
            "tools/call" => self.handle_tools_call(
                &reply_id,
                params,
                budget,
                if is_notification {
                    ToolReplyFormat::Notification
                } else {
                    ToolReplyFormat::Mcp
                },
            ),
            "resources/list" => {
                JsonRpcResponse::ok(reply_id, json!({ "resources": resource_definitions() }))
            }
            "resources/read" => self.handle_resources_read(&reply_id, params, budget),
            other if other.starts_with("fn64/") => {
                let tool_name = &other["fn64/".len()..];
                match self.dispatch_tool(
                    tool_name,
                    params,
                    budget,
                    if is_notification {
                        ToolReplyFormat::Notification
                    } else {
                        ToolReplyFormat::Direct
                    },
                ) {
                    Ok(val) => JsonRpcResponse::ok(reply_id, val),
                    Err(ToolDispatchError::ReplyBudget) => budget_error(reply_id),
                    Err(ToolDispatchError::UnknownTool(name)) => JsonRpcResponse::err(
                        reply_id,
                        JSONRPC_METHOD_NOT_FOUND,
                        format!("unknown method `fn64/{name}`"),
                        None,
                    ),
                    Err(ToolDispatchError::InvalidParams(msg)) => {
                        JsonRpcResponse::err(reply_id, JSONRPC_INVALID_PARAMS, msg, None)
                    }
                    Err(ToolDispatchError::Domain(err)) => JsonRpcResponse::err(
                        reply_id,
                        JSONRPC_DOMAIN_ERROR,
                        err.to_string(),
                        Some(json!({ "error": err.to_string() })),
                    ),
                }
            }
            other => JsonRpcResponse::err(
                reply_id,
                JSONRPC_METHOD_NOT_FOUND,
                format!("method not found: `{other}`"),
                None,
            ),
        };
        (!is_notification).then_some(resp)
    }

    fn handle_initialize(&self, id: &Value, params: &Value) -> JsonRpcResponse {
        let Some(requested) = params["protocolVersion"].as_str() else {
            return JsonRpcResponse::err(
                id.clone(),
                JSONRPC_INVALID_PARAMS,
                "initialize requires a protocolVersion string",
                None,
            );
        };
        let client = &params["clientInfo"];
        if !params["capabilities"].is_object()
            || !client["name"].is_string()
            || !client["version"].is_string()
        {
            return JsonRpcResponse::err(id.clone(), JSONRPC_INVALID_PARAMS,
                "initialize requires a capabilities object and clientInfo with name and version strings", None);
        }
        // Per MCP spec, echo a supported requested version or fall back to the
        // latest version supported by this server (`2025-03-26`).
        let negotiated = match requested {
            MCP_PROTOCOL_VERSION_2024 => MCP_PROTOCOL_VERSION_2024,
            _ => MCP_PROTOCOL_VERSION_2025,
        };
        JsonRpcResponse::ok(
            id.clone(),
            json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false }
                },
                "serverInfo": {
                    "name": "fn64-inspect",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
    }

    fn handle_tools_call(
        &mut self,
        id: &Value,
        params: Value,
        budget: ReplyBudget,
        format: ToolReplyFormat,
    ) -> JsonRpcResponse {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ToolCallParams {
            name: String,
            #[serde(default)]
            arguments: serde_json::Map<String, Value>,
            #[serde(default, rename = "_meta")]
            _meta: Option<Value>,
        }
        let parsed: ToolCallParams = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(err) => {
                return JsonRpcResponse::err(
                    id.clone(),
                    JSONRPC_INVALID_PARAMS,
                    format!("invalid tools/call params: {err}"),
                    None,
                );
            }
        };
        match self.dispatch_tool(
            &parsed.name,
            Value::Object(parsed.arguments),
            budget,
            format,
        ) {
            Ok(result) => JsonRpcResponse::ok(id.clone(), result),
            Err(ToolDispatchError::Domain(err)) => {
                let body = json!({"error": err.to_string()});
                match format.finish(budget, body, true).or_else(|_| {
                    format.finish(budget, json!({"error": self.compact_domain_error()}), true)
                }) {
                    Ok(result) => JsonRpcResponse::ok(id.clone(), result),
                    Err(_) => budget_error(id.clone()),
                }
            }
            Err(ToolDispatchError::ReplyBudget) => budget_error(id.clone()),
            Err(ToolDispatchError::UnknownTool(name)) => JsonRpcResponse::err(
                id.clone(),
                JSONRPC_INVALID_PARAMS,
                format!("unknown tool `{name}`"),
                None,
            ),
            Err(ToolDispatchError::InvalidParams(msg)) => {
                JsonRpcResponse::err(id.clone(), JSONRPC_INVALID_PARAMS, msg, None)
            }
        }
    }

    fn handle_resources_read(
        &self,
        id: &Value,
        params: Value,
        budget: ReplyBudget,
    ) -> JsonRpcResponse {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ReadParams {
            uri: String,
            #[serde(default, rename = "_meta")]
            _meta: Option<Value>,
        }
        let parsed: ReadParams = match serde_json::from_value(params) {
            Ok(p) => p,
            Err(err) => {
                return JsonRpcResponse::err(
                    id.clone(),
                    JSONRPC_INVALID_PARAMS,
                    format!("invalid resources/read params: {err}"),
                    None,
                );
            }
        };

        let payload = match parsed.uri.as_str() {
            "fn64://session/status" => budget.value(self.session.status()),
            "fn64://session/snapshots" => budget.value(self.session.list_snapshots()),
            "fn64://session/watches" => budget.value(self.session.list_watches()),
            "fn64://session/profile-draft" => match self.session.draft_title_profile(None, None) {
                Ok(draft) => budget.value(draft),
                Err(err) => {
                    return JsonRpcResponse::err(
                        id.clone(),
                        JSONRPC_DOMAIN_ERROR,
                        err.to_string(),
                        Some(json!({ "error": err.to_string() })),
                    )
                }
            },
            other => {
                return JsonRpcResponse::err(
                    id.clone(),
                    JSONRPC_RESOURCE_NOT_FOUND,
                    format!("unknown resource URI `{other}`"),
                    Some(json!({ "uri": other })),
                );
            }
        };

        match payload {
            Ok(val) => {
                let Ok(text) = budget.pretty_text(&val) else {
                    return budget_error(id.clone());
                };
                JsonRpcResponse::ok(
                    id.clone(),
                    json!({
                        "contents": [{
                            "uri": parsed.uri,
                            "mimeType": "application/json",
                            "text": text
                        }]
                    }),
                )
            }
            Err(_) => budget_error(id.clone()),
        }
    }

    fn dispatch_tool(
        &mut self,
        name: &str,
        args: Value,
        budget: ReplyBudget,
        format: ToolReplyFormat,
    ) -> Result<Value, ToolDispatchError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct EmptyArgs {}

        let body = match name {
            "session_status" => {
                let _: EmptyArgs = parse_args(args)?;
                budget.value(self.session.status())
            }
            "set_pad_input" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(default)]
                    port: u8,
                    #[serde(default)]
                    buttons: u16,
                    #[serde(default)]
                    stick_x: i8,
                    #[serde(default)]
                    stick_y: i8,
                }
                let a: Args = parse_args(args)?;
                format.reserve_mutation(budget, None)?;
                let input = InspectPadInput {
                    buttons: a.buttons,
                    stick_x: a.stick_x,
                    stick_y: a.stick_y,
                };
                self.session
                    .set_pad_input(a.port, input)
                    .map_err(ToolDispatchError::Domain)?;
                Ok(json!({ "port": a.port, "input": input }))
            }
            "step_frames" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    frames: u32,
                    #[serde(default)]
                    capture_snapshot_id: Option<String>,
                    #[serde(default)]
                    overwrite_snapshot: bool,
                }
                let a: Args = parse_args(args)?;
                format.reserve_mutation(budget, a.capture_snapshot_id.as_deref())?;
                let (frame, snapshot) = self
                    .session
                    .step_and_capture(
                        a.frames,
                        a.capture_snapshot_id.as_deref(),
                        a.overwrite_snapshot,
                    )
                    .map_err(ToolDispatchError::Domain)?;
                Ok(json!({ "status": { "frame": frame }, "snapshot": snapshot }))
            }
            "snapshot_capture" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    id: String,
                    #[serde(default)]
                    overwrite: bool,
                }
                let a: Args = parse_args(args)?;
                format.reserve_mutation(budget, Some(&a.id))?;
                let summary = self
                    .session
                    .capture_snapshot(&a.id, a.overwrite)
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(summary)
            }
            "snapshot_list" => {
                let _: EmptyArgs = parse_args(args)?;
                Ok(json!({ "snapshots": budget.value(self.session.list_snapshots())? }))
            }
            "snapshot_drop" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    id: String,
                }
                let a: Args = parse_args(args)?;
                format.reserve_mutation(budget, Some(&a.id))?;
                let dropped = self
                    .session
                    .drop_snapshot(&a.id)
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(dropped)
            }
            "candidate_set_list" => {
                let _: EmptyArgs = parse_args(args)?;
                Ok(json!({ "candidate_sets": budget.value(self.session.list_candidate_sets())? }))
            }
            "candidate_set_drop" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    id: String,
                }
                let a: Args = parse_args(args)?;
                format.reserve_mutation(budget, Some(&a.id))?;
                let dropped = self
                    .session
                    .drop_candidate_set(&a.id)
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(dropped)
            }
            "rdram_read" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(deserialize_with = "de_u32_hex_or_int")]
                    addr: u32,
                    len: usize,
                    #[serde(default)]
                    value_type: Option<ScanValueType>,
                    #[serde(default)]
                    snapshot_id: Option<String>,
                }
                let a: Args = parse_args(args)?;
                let report = self
                    .session
                    .read_rdram(a.addr, a.len, a.value_type, a.snapshot_id.as_deref())
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(report)
            }
            "rdram_diff" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    before_snapshot_id: String,
                    #[serde(default)]
                    after_snapshot_id: Option<String>,
                    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
                    start_addr: Option<u32>,
                    #[serde(default)]
                    len: Option<usize>,
                    #[serde(default)]
                    value_type: ScanValueType,
                    predicate: DiffPredicate,
                    #[serde(default)]
                    refine_candidate_set_id: Option<String>,
                    #[serde(default)]
                    save_candidate_set_id: Option<String>,
                    #[serde(default)]
                    limit: Option<usize>,
                }
                let a: Args = parse_args(args)?;
                if a.save_candidate_set_id.is_some() {
                    format.reserve_mutation(budget, None)?;
                }
                let outcome = self
                    .session
                    .prepare_diff(
                        &a.before_snapshot_id,
                        a.after_snapshot_id.as_deref(),
                        a.start_addr,
                        a.len,
                        a.value_type,
                        a.predicate,
                        a.refine_candidate_set_id.as_deref(),
                        a.save_candidate_set_id.as_deref(),
                        a.limit,
                    )
                    .map_err(ToolDispatchError::Domain)?;
                // Candidate sets become visible only after the entire success result fits.
                let reply = if format == ToolReplyFormat::Notification {
                    Value::Null
                } else {
                    format.finish(budget, budget.value(&outcome.report)?, false)?
                };
                self.session.commit_diff(outcome);
                return Ok(reply);
            }
            "watch_add" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    label: String,
                    #[serde(deserialize_with = "de_u32_hex_or_int")]
                    addr: u32,
                    len: usize,
                    #[serde(default)]
                    value_type: Option<ScanValueType>,
                    #[serde(default)]
                    role: WatchRole,
                    #[serde(default)]
                    overwrite: bool,
                }
                let a: Args = parse_args(args)?;
                format.reserve_mutation(budget, Some(&a.label))?;
                let watch = self
                    .session
                    .add_watch(&a.label, a.addr, a.len, a.value_type, a.role, a.overwrite)
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(watch)
            }
            "watch_remove" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    label: String,
                }
                let a: Args = parse_args(args)?;
                format.reserve_mutation(budget, Some(&a.label))?;
                let removed = self
                    .session
                    .remove_watch(&a.label)
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(removed)
            }
            "watch_list" => {
                let _: EmptyArgs = parse_args(args)?;
                Ok(json!({ "watches": budget.value(self.session.list_watches())? }))
            }
            "watch_snapshot_diff" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    before_snapshot_id: String,
                    #[serde(default)]
                    after_snapshot_id: Option<String>,
                    #[serde(default)]
                    labels: Option<Vec<String>>,
                }
                let a: Args = parse_args(args)?;
                let report = self
                    .session
                    .diff_watches(
                        &a.before_snapshot_id,
                        a.after_snapshot_id.as_deref(),
                        a.labels.as_deref(),
                    )
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(report)
            }
            "dl_dump" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(deserialize_with = "de_u32_hex_or_int")]
                    start_addr: u32,
                    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
                    end_addr: Option<u32>,
                    #[serde(default)]
                    mode: DlMode,
                    #[serde(default)]
                    snapshot_id: Option<String>,
                }
                let a: Args = parse_args(args)?;
                let report = self
                    .session
                    .dump_dl(a.start_addr, a.end_addr, a.mode, a.snapshot_id.as_deref())
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(report)
            }
            "tmem_dump" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(deserialize_with = "de_u32_hex_or_int")]
                    start_addr: u32,
                    #[serde(default, deserialize_with = "de_opt_u32_hex_or_int")]
                    end_addr: Option<u32>,
                    #[serde(default)]
                    mode: DlMode,
                    #[serde(default)]
                    snapshot_id: Option<String>,
                }
                let a: Args = parse_args(args)?;
                let report = self
                    .session
                    .dump_tmem(a.start_addr, a.end_addr, a.mode, a.snapshot_id.as_deref())
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(report)
            }
            "call_census" => {
                fn default_min_calls() -> usize {
                    1
                }
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(default)]
                    from_snapshot_id: Option<String>,
                    #[serde(default)]
                    to_snapshot_id: Option<String>,
                    #[serde(default)]
                    from_frame: Option<u64>,
                    #[serde(default)]
                    to_frame: Option<u64>,
                    #[serde(default = "default_min_calls")]
                    min_calls: usize,
                    #[serde(default)]
                    top: Option<usize>,
                    #[serde(default)]
                    symbol_filter: Option<String>,
                }
                let a: Args = parse_args(args)?;
                let opts = CallCensusOptions {
                    from_frame: a.from_frame,
                    to_frame: a.to_frame,
                    min_calls: a.min_calls,
                    top: a.top,
                    symbol_filter: a.symbol_filter,
                };
                let report = self
                    .session
                    .call_census(
                        a.from_snapshot_id.as_deref(),
                        a.to_snapshot_id.as_deref(),
                        &opts,
                    )
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(report)
            }
            "call_census_diff" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(default)]
                    before_from_snapshot_id: Option<String>,
                    #[serde(default)]
                    before_to_snapshot_id: Option<String>,
                    #[serde(default)]
                    after_from_snapshot_id: Option<String>,
                    #[serde(default)]
                    after_to_snapshot_id: Option<String>,
                    #[serde(default)]
                    before_from_frame: Option<u64>,
                    #[serde(default)]
                    before_to_frame: Option<u64>,
                    #[serde(default)]
                    after_from_frame: Option<u64>,
                    #[serde(default)]
                    after_to_frame: Option<u64>,
                    #[serde(default)]
                    top: Option<usize>,
                }
                let a: Args = parse_args(args)?;
                let before_range = match (a.before_from_frame, a.before_to_frame) {
                    (Some(lo), Some(hi)) => Some((lo, hi)),
                    (Some(lo), None) => Some((lo, u64::MAX)),
                    (None, Some(hi)) => Some((0, hi)),
                    (None, None) => None,
                };
                let after_range = match (a.after_from_frame, a.after_to_frame) {
                    (Some(lo), Some(hi)) => Some((lo, hi)),
                    (Some(lo), None) => Some((lo, u64::MAX)),
                    (None, Some(hi)) => Some((0, hi)),
                    (None, None) => None,
                };
                let report = self
                    .session
                    .call_census_diff(
                        a.before_from_snapshot_id.as_deref(),
                        a.before_to_snapshot_id.as_deref(),
                        a.after_from_snapshot_id.as_deref(),
                        a.after_to_snapshot_id.as_deref(),
                        before_range,
                        after_range,
                        a.top,
                    )
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(report)
            }
            "scan_hooks" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(default)]
                    dl_roots: Option<Vec<Value>>,
                    #[serde(default)]
                    snapshot_id: Option<String>,
                }
                let a: Args = parse_args(args)?;
                let roots = parse_opt_addr_list(a.dl_roots)?;
                let report = self
                    .session
                    .scan_hooks(roots.as_deref(), a.snapshot_id.as_deref())
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(report)
            }
            "draft_title_profile" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(default)]
                    dl_roots: Option<Vec<Value>>,
                    #[serde(default)]
                    snapshot_id: Option<String>,
                }
                let a: Args = parse_args(args)?;
                let roots = parse_opt_addr_list(a.dl_roots)?;
                let draft = self
                    .session
                    .draft_title_profile(roots.as_deref(), a.snapshot_id.as_deref())
                    .map_err(ToolDispatchError::Domain)?;
                budget.value(draft)
            }
            other => Err(ToolDispatchError::UnknownTool(other.to_owned())),
        }?;
        format.finish(budget, body, false)
    }

    /// Run the blocking JSON-RPC 2.0 / MCP message loop over `reader` and
    /// `writer` until EOF. Supports both newline-delimited JSON and
    /// `Content-Length` framed input.
    pub fn serve_io<R: BufRead, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> io::Result<()> {
        while let Some((framing, payload)) = read_next_message(&mut reader)? {
            if let Some(reply) = self.handle_raw_message(&payload) {
                write_framed_message(&mut writer, framing, &reply)?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    pub fn serve_stdio(&mut self) -> io::Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        self.serve_io(stdin.lock(), stdout.lock())
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, ToolDispatchError> {
    serde_json::from_value(args)
        .map_err(|err| ToolDispatchError::InvalidParams(format!("invalid tool arguments: {err}")))
}

fn parse_opt_addr_list(raw: Option<Vec<Value>>) -> Result<Option<Vec<u32>>, ToolDispatchError> {
    let Some(list) = raw else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        match item {
            Value::Number(n) => {
                let v = n
                    .as_u64()
                    .and_then(|u| u32::try_from(u).ok())
                    .ok_or_else(|| {
                        ToolDispatchError::InvalidParams(format!("address `{n}` out of u32 range"))
                    })?;
                out.push(v);
            }
            Value::String(s) => {
                let v = parse_u32_hex_or_dec(&s).map_err(|e| {
                    ToolDispatchError::InvalidParams(format!("invalid address `{s}`: {e}"))
                })?;
                out.push(v);
            }
            other => {
                return Err(ToolDispatchError::InvalidParams(format!(
                    "expected hex string or integer address, got `{other}`"
                )));
            }
        }
    }
    Ok(Some(out))
}

fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = pos + 1;
            total = total.saturating_add(chunk_len);
            if total > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("JSON-RPC line exceeded maximum size of {limit} bytes"),
                ));
            }
            buf.extend_from_slice(&available[..chunk_len]);
            reader.consume(chunk_len);
            break;
        } else {
            let chunk_len = available.len();
            total = total.saturating_add(chunk_len);
            if total > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("JSON-RPC line exceeded maximum size of {limit} bytes"),
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(chunk_len);
        }
    }
    String::from_utf8(buf).map(Some).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("non-UTF-8 JSON-RPC input: {err}"),
        )
    })
}

fn read_next_message<R: BufRead>(reader: &mut R) -> io::Result<Option<(FramingMode, String)>> {
    loop {
        let Some(line) = read_bounded_line(reader, MAX_RPC_MESSAGE_BYTES)? else {
            return Ok(None);
        };
        let trimmed = line.trim_matches([' ', '\t', '\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let is_header = strip_ascii_prefix_ignore_case(trimmed, "content-length:").is_some()
            || strip_ascii_prefix_ignore_case(trimmed, "content-type:").is_some();
        if is_header {
            let mut content_len: Option<usize> = None;
            let mut current = trimmed.to_owned();
            loop {
                if let Some(rest) = strip_ascii_prefix_ignore_case(&current, "content-length:") {
                    let parsed: usize = rest.trim().parse().map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid Content-Length header: `{current}`"),
                        )
                    })?;
                    if content_len.replace(parsed).is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "duplicate Content-Length header",
                        ));
                    }
                }
                let Some(hdr) = read_bounded_line(reader, 8192)? else {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading Content-Length headers",
                    ));
                };
                if hdr.trim().is_empty() {
                    break;
                }
                current = hdr.trim().to_owned();
            }
            let content_len = content_len.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing Content-Length header in framed JSON-RPC message",
                )
            })?;
            if content_len > MAX_RPC_MESSAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Content-Length {content_len} exceeds maximum {MAX_RPC_MESSAGE_BYTES}"),
                ));
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body)?;
            let payload = String::from_utf8(body).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("non-UTF-8 JSON-RPC payload: {err}"),
                )
            })?;
            return Ok(Some((FramingMode::ContentLength, payload)));
        }

        return Ok(Some((FramingMode::NewlineDelimited, trimmed.to_owned())));
    }
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, rest) = s.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}

fn write_framed_message<W: Write>(
    writer: &mut W,
    framing: FramingMode,
    payload: &str,
) -> io::Result<()> {
    match framing {
        FramingMode::NewlineDelimited => {
            writer.write_all(payload.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        FramingMode::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
            writer.write_all(payload.as_bytes())?;
        }
    }
    Ok(())
}

fn resource_definitions() -> Value {
    json!([
        {
            "uri": "fn64://session/status",
            "name": "Session Status",
            "description": "Current guest frame, RDRAM layout, display-list roots, and counts.",
            "mimeType": "application/json"
        },
        {
            "uri": "fn64://session/snapshots",
            "name": "Captured Snapshots",
            "description": "All named RDRAM and call-trace watermark snapshots in this session.",
            "mimeType": "application/json"
        },
        {
            "uri": "fn64://session/watches",
            "name": "Registered RDRAM Watches",
            "description": "Labeled read-only RDRAM watches tracked for diffing and TitlePlugin authoring.",
            "mimeType": "application/json"
        },
        {
            "uri": "fn64://session/profile-draft",
            "name": "TitlePlugin Profile Draft",
            "description": "Synthesized TitleProfileDraft JSON and Rust TitlePlugin scaffold.",
            "mimeType": "application/json"
        }
    ])
}

fn predicate_schema() -> Value {
    let mut branches = Vec::new();
    for (kind, fields) in [
        ("changed", &[][..]),
        ("unchanged", &[][..]),
        ("increased", &[][..]),
        ("decreased", &[][..]),
        ("delta", &["delta", "tolerance"][..]),
        ("equals", &["value", "tolerance"][..]),
        ("in-range", &["min", "max"][..]),
        ("bitmask-changed", &["mask"][..]),
    ] {
        let mut required = vec!["kind"];
        let mut properties = json!({"kind":{"type":"string","const":kind}});
        for &field in fields {
            if field != "tolerance" {
                required.push(field);
            }
            properties[field] = match field {
                "tolerance" => json!({"type":"number","minimum":0}),
                "mask" => json!({"type":"integer","minimum":1,"maximum":u32::MAX}),
                _ => json!({"type":"number"}),
            };
        }
        branches.push(json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}));
    }
    json!({"oneOf":branches})
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "session_status",
            "description": "Return current live session status (title, frame, layout, DL roots, snapshot/watch/event counts).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "set_pad_input",
            "description": "Set N64 controller input (buttons bitmask and analog stick) for one port (0..3) on a live input-driven session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "port": { "type": "integer", "minimum": 0, "maximum": 3, "default": 0 },
                    "buttons": { "type": "integer", "minimum": 0, "maximum": 65535, "default": 0 },
                    "stick_x": { "type": "integer", "minimum": -128, "maximum": 127, "default": 0 },
                    "stick_y": { "type": "integer", "minimum": -128, "maximum": 127, "default": 0 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "step_frames",
            "description": "Advance up to 32 live guest frames or 3600 recorded bundle entries and optionally capture a named RDRAM snapshot. Returns status.frame and the optional snapshot summary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "frames": { "type": "integer", "minimum": 1, "maximum": crate::session::MAX_STEP_FRAMES },
                    "capture_snapshot_id": { "type": "string" },
                    "overwrite_snapshot": { "type": "boolean", "default": false }
                },
                "required": ["frames"],
                "additionalProperties": false
            }
        },
        {
            "name": "snapshot_capture",
            "description": "Capture a named RDRAM and call-event watermark snapshot from the live session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "overwrite": { "type": "boolean", "default": false }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        },
        {
            "name": "snapshot_list",
            "description": "List all captured RDRAM snapshots and their frame/hash/trace watermarks.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "snapshot_drop",
            "description": "Remove a previously captured RDRAM snapshot by ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        },
        {
            "name": "candidate_set_list",
            "description": "List all stored interactive RDRAM diff candidate sets and their value types and counts.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "candidate_set_drop",
            "description": "Remove a stored interactive RDRAM diff candidate set by ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rdram_read",
            "description": "Read logical bytes and an optional typed value from live RDRAM or a named snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "addr": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "len": { "type": "integer", "minimum": 1, "maximum": 65536 },
                    "value_type": { "type": "string", "enum": ["u8", "u16", "u32", "i16", "i32", "f32"] },
                    "snapshot_id": { "type": "string" }
                },
                "required": ["addr", "len"],
                "additionalProperties": false
            }
        },
        {
            "name": "rdram_diff",
            "description": "Interactively diff two RDRAM snapshots (or snapshot vs live) with typed predicates and iterative candidate-set narrowing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "before_snapshot_id": { "type": "string" },
                    "after_snapshot_id": { "type": "string" },
                    "start_addr": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "len": { "type": "integer", "minimum": 1 },
                    "value_type": { "type": "string", "enum": ["u8", "u16", "u32", "i16", "i32", "f32"], "default": "u32" },
                    "predicate": predicate_schema(),
                    "refine_candidate_set_id": { "type": "string" },
                    "save_candidate_set_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 4096 }
                },
                "required": ["before_snapshot_id", "predicate"],
                "additionalProperties": false
            }
        },
        {
            "name": "watch_add",
            "description": "Register a labeled read-only RDRAM watch with an optional TitlePlugin hook role.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "label": { "type": "string" },
                    "addr": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "len": { "type": "integer", "minimum": 1, "maximum": 65536 },
                    "value_type": { "type": "string", "enum": ["u8", "u16", "u32", "i16", "i32", "f32"] },
                    "role": {
                        "type": "string",
                        "enum": ["rich-presence", "achievement", "audio-track", "camera", "hud", "interpolation", "custom"],
                        "default": "custom"
                    },
                    "overwrite": { "type": "boolean", "default": false }
                },
                "required": ["label", "addr", "len"],
                "additionalProperties": false
            }
        },
        {
            "name": "watch_remove",
            "description": "Unregister a named RDRAM watch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "label": { "type": "string" }
                },
                "required": ["label"],
                "additionalProperties": false
            }
        },
        {
            "name": "watch_list",
            "description": "List all registered RDRAM watches.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "watch_snapshot_diff",
            "description": "Diff registered RDRAM watches between two snapshots (or snapshot vs live).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "before_snapshot_id": { "type": "string" },
                    "after_snapshot_id": { "type": "string" },
                    "labels": { "type": "array", "uniqueItems": true, "items": { "type": "string" } }
                },
                "required": ["before_snapshot_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "dl_dump",
            "description": "Walk an F3DEX2 display list or raw-RDP command buffer in live RDRAM or a named snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "start_addr": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "end_addr": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "mode": { "type": "string", "enum": ["f3dex2", "raw-rdp"], "default": "f3dex2" },
                    "snapshot_id": { "type": "string" }
                },
                "required": ["start_addr"],
                "additionalProperties": false
            }
        },
        {
            "name": "tmem_dump",
            "description": "Extract TMEM texture load descriptors and SHA-256 digests from a display list.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "start_addr": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "end_addr": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                    "mode": { "type": "string", "enum": ["f3dex2", "raw-rdp"], "default": "f3dex2" },
                    "snapshot_id": { "type": "string" }
                },
                "required": ["start_addr"],
                "additionalProperties": false
            }
        },
        {
            "name": "call_census",
            "description": "Compute a symbol/function call census over recorded call events, optionally bounded by snapshot IDs or frame range.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from_snapshot_id": { "type": "string" },
                    "to_snapshot_id": { "type": "string" },
                    "from_frame": { "type": "integer", "minimum": 0 },
                    "to_frame": { "type": "integer", "minimum": 0 },
                    "min_calls": { "type": "integer", "minimum": 1 },
                    "top": { "type": "integer", "minimum": 1 },
                    "symbol_filter": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "call_census_diff",
            "description": "Compare two call-census windows (snapshot intervals or frame ranges) to surface newly active, stopped, or frequency-changed functions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "before_from_snapshot_id": { "type": "string" },
                    "before_to_snapshot_id": { "type": "string" },
                    "after_from_snapshot_id": { "type": "string" },
                    "after_to_snapshot_id": { "type": "string" },
                    "before_from_frame": { "type": "integer", "minimum": 0 },
                    "before_to_frame": { "type": "integer", "minimum": 0 },
                    "after_from_frame": { "type": "integer", "minimum": 0 },
                    "after_to_frame": { "type": "integer", "minimum": 0 },
                    "top": { "type": "integer", "minimum": 1 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "scan_hooks",
            "description": "Scan display lists and recorded projection call traces for widescreen camera and HUD anchor hooks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dl_roots": {
                        "type": "array",
                        "items": { "oneOf": [{ "type": "string" }, { "type": "integer" }] }
                    },
                    "snapshot_id": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "draft_title_profile",
            "description": "Synthesize a deterministic TitleProfileDraft JSON and Rust TitlePlugin scaffold from discovered hooks, registered watches, and call census data.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dl_roots": {
                        "type": "array",
                        "items": { "oneOf": [{ "type": "string" }, { "type": "integer" }] }
                    },
                    "snapshot_id": { "type": "string" }
                },
                "additionalProperties": false
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RdramLayout, StaticSnapshotBackend};

    fn server() -> McpServer {
        let backend = StaticSnapshotBackend::new(
            "budget",
            None,
            RdramLayout::BigEndian,
            vec![0; 64],
            vec![],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        McpServer::new(InspectSession::new(Box::new(backend)))
    }

    #[test]
    fn batch_step_reserves_its_success_before_advancing() {
        use crate::{LiveGuestState, LiveSessionBackend};
        let state = LiveGuestState {
            rdram: vec![0; 64],
            dl_roots: vec![],
            symbols: vec![],
            call_events: vec![],
            projection_calls: vec![],
        };
        let backend =
            LiveSessionBackend::new("budget", None, RdramLayout::BigEndian, state, |_, _, _| {
                Ok(())
            })
            .unwrap();
        let mut server = McpServer::new(InspectSession::new(Box::new(backend)));
        let read = json!({"jsonrpc":"2.0","id":0,"method":"fn64/session_status"});
        let prefix = vec![read; MAX_RPC_BATCH_ITEMS - 1];
        let used = server
            .handle_raw_message(&json!(prefix).to_string())
            .unwrap()
            .len();
        for (method, params) in [
            ("fn64/step_frames", json!({"frames":1})),
            (
                "tools/call",
                json!({"name":"step_frames","arguments":{"frames":1}}),
            ),
        ] {
            let step = json!({"jsonrpc":"2.0","id":"step","method":method,"params":params});
            let mut items = prefix.clone();
            items.push(step.clone());
            let frame = server.session().status().frame;
            let response = server
                .handle_raw_message_with_budget(&json!(items).to_string(), used + 128)
                .unwrap();
            let replies: Vec<Value> = serde_json::from_str(&response).unwrap();
            assert!(replies[..prefix.len()]
                .iter()
                .all(|item| item["result"]["frame"].is_number()));
            let refused = replies.last().unwrap();
            assert_eq!(refused["id"], "step");
            assert_eq!(refused["error"]["code"], JSONRPC_REPLY_BUDGET);
            assert_eq!(server.session().status().frame, frame);
            assert!(server.handle_value(step).unwrap().error.is_none());
            assert_eq!(server.session().status().frame, frame + 1);
        }
    }

    #[test]
    fn failed_step_preserves_partial_progress_in_a_bounded_error() {
        use crate::{LiveGuestState, LiveSessionBackend};
        for method in ["fn64/step_frames", "tools/call"] {
            let state = LiveGuestState {
                rdram: vec![0; 4],
                dl_roots: vec![],
                symbols: vec![],
                call_events: vec![],
                projection_calls: vec![],
            };
            let backend = LiveSessionBackend::new(
                "failure",
                None,
                RdramLayout::BigEndian,
                state,
                |frame, _, _| {
                    if frame == 2 {
                        Err(InspectError::InvalidArgument(
                            "long diagnostic".repeat(1000),
                        ))
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap();
            let mut server = McpServer::new(InspectSession::new(Box::new(backend)));
            let params = if method == "tools/call" {
                json!({"name":"step_frames","arguments":{"frames":2}})
            } else {
                json!({"frames":2})
            };
            let req = json!({"jsonrpc":"2.0","id":2,"method":method,"params":params});
            let reply = server
                .handle_raw_message_with_budget(&req.to_string(), 4096)
                .unwrap();
            let reply: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(server.session().status().frame, 1);
            let message = if method == "tools/call" {
                assert_eq!(reply["result"]["isError"], true);
                &reply["result"]["structuredContent"]["error"]
            } else {
                assert_eq!(reply["error"]["code"], JSONRPC_DOMAIN_ERROR);
                &reply["error"]["message"]
            };
            assert!(message.as_str().unwrap().contains("frame 1"));
        }
    }

    #[test]
    fn oversized_request_id_is_rejected_before_snapshot_capture() {
        let mut server = server();
        let request = json!({"jsonrpc":"2.0","id":"x".repeat(MAX_RPC_REPLY_BYTES),
            "method":"fn64/snapshot_capture","params":{"id":"unacknowledged"}});
        let reply = server.handle_value(request).unwrap();
        assert!(reply.id.is_null());
        assert_eq!(reply.error.unwrap().code, JSONRPC_INVALID_REQUEST);
        assert!(server.session().list_snapshots().is_empty());
        let boundary = "\\".repeat((MAX_RPC_ID_BYTES - 2) / 2);
        let batch = json!([
            {"jsonrpc":"2.0","id":format!("{boundary}x"),"method":"fn64/snapshot_capture","params":{"id":"bad"}},
            {"jsonrpc":"2.0","id":boundary,"method":"fn64/snapshot_capture","params":{"id":"good"}}
        ]);
        let raw = server.handle_raw_message(&batch.to_string()).unwrap();
        let replies: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(replies[0]["error"]["code"], JSONRPC_INVALID_REQUEST);
        assert!(replies[0]["id"].is_null());
        assert_eq!(replies[1]["id"], boundary);
        assert_eq!(server.session().list_snapshots().len(), 1);
        assert_eq!(replies[1]["result"]["id"], "good");
    }

    #[test]
    fn saved_diff_requires_room_for_the_encoded_mcp_result() {
        let mut server = server();
        server
            .session_mut()
            .capture_snapshot("before", false)
            .unwrap();
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"rdram_diff","arguments":{"before_snapshot_id":"before","predicate":{"kind":"unchanged"},
            "value_type":"u8","save_candidate_set_id":"saved"}}});
        let full = server.handle_raw_message(&req.to_string()).unwrap();
        server.session_mut().drop_candidate_set("saved").unwrap();
        let limited = server
            .handle_raw_message_with_budget(&req.to_string(), full.len() - 1)
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&limited).unwrap()["error"]["code"],
            JSONRPC_REPLY_BUDGET
        );
        assert!(server.session().list_candidate_sets().is_empty());
        assert_eq!(
            server
                .handle_raw_message_with_budget(&req.to_string(), full.len())
                .unwrap(),
            full
        );
    }

    #[test]
    fn batch_item_cap_is_checked_before_dispatch() {
        let mut server = server();
        let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
        let mut items = vec![ping; MAX_RPC_BATCH_ITEMS];
        let ok = server
            .handle_raw_message(&json!(items).to_string())
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&ok)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            MAX_RPC_BATCH_ITEMS
        );
        items.insert(0,json!({"jsonrpc":"2.0","id":0,"method":"fn64/snapshot_capture","params":{"id":"first"}}));
        let limited = server
            .handle_raw_message(&json!(items).to_string())
            .unwrap();
        assert!(serde_json::from_str::<Value>(&limited).unwrap()["error"].is_object());
        assert!(server.session().list_snapshots().is_empty());
    }

    #[test]
    fn reply_budget_covers_single_and_aggregate_serialized_responses() {
        let mut server = server();
        let req = json!({"jsonrpc":"2.0","id":1,"method":"fn64/session_status"});
        let single = server.handle_raw_message(&req.to_string()).unwrap();
        let limit = single.len();
        let exact = server
            .handle_raw_message_with_budget(&req.to_string(), limit)
            .unwrap();
        assert_eq!(single, exact);
        let limited = server
            .handle_raw_message_with_budget(&req.to_string(), limit - 1)
            .unwrap();
        assert!(limited.len() < limit);
        let err: Value = serde_json::from_str(&limited).unwrap();
        assert_eq!(err["id"], 1);
        assert!(err["error"]["message"].as_str().unwrap().contains("budget"));
        let mut second = req.clone();
        second["id"] = json!(2);
        let batch = json!([req, second, {"jsonrpc":"2.0","method":"fn64/snapshot_capture","params":{"id":"tail"}}]);
        let limit = 2 * limit + 2; // One byte below the two successes including delimiters.
        let limited = server
            .handle_raw_message_with_budget(&batch.to_string(), limit)
            .unwrap();
        assert!(limited.len() <= limit);
        let result: Value = serde_json::from_str(&limited).unwrap();
        assert_eq!(result[0]["id"], 1);
        assert!(result[0]["result"].is_object());
        assert_eq!(result[1]["id"], 2);
        assert!(result[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("budget"));

        assert_eq!(result[1]["error"]["code"], JSONRPC_REPLY_BUDGET);
        assert_eq!(server.session().list_snapshots()[0].id, "tail");
        for req in [
            json!({"jsonrpc":"2.0","id":"é","method":"tools/call","params":{"name":"session_status"}}),
            json!({"jsonrpc":"2.0","id":"é","method":"resources/read","params":{"uri":"fn64://session/status"}}),
        ] {
            let request = req.to_string();
            let full = server.handle_raw_message(&request).unwrap();
            assert_eq!(
                server
                    .handle_raw_message_with_budget(&request, full.len())
                    .unwrap(),
                full
            );
            let limited = server
                .handle_raw_message_with_budget(&request, full.len() - 1)
                .unwrap();
            assert!(limited.len() < full.len());
            let error: Value = serde_json::from_str(&limited).unwrap();
            assert_eq!(error["id"], "é");
            assert_eq!(error["error"]["code"], JSONRPC_REPLY_BUDGET);
        }
    }
}

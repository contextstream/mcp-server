//! HTTP transport for the MCP server.
//!
//! Provides a REST/JSON-RPC gateway with:
//! - JWT authentication
//! - CORS support
//! - SSE for streaming responses

use super::ready_registries::ReadyRegistries;
use crate::agentic_telemetry::{
    AgenticTelemetry, AgenticTelemetryInput, ManagedHarnessRuntimeIdentity,
};
use crate::server::{
    build_contextstream_stateless_discover_result, build_legacy_initialize_result, build_registry,
    contextstream_tools_list, validate_contextstream_meta_tool_arguments, with_slipstream_listing,
};
use axum::body::Body;
use axum::http::{Method, Request};
use axum::middleware::Next;
use axum::{
    body::Bytes,
    extract::{rejection::BytesRejection, DefaultBodyLimit, Json, MatchedPath, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response, Sse},
    routing::{get, post},
    Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use futures::stream::{self, Stream};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use mcp_client::folder_active::CallerActive;
use mcp_client::{
    get_task_config_override, run_with_auth_override, run_with_caller_cache_identity,
    run_with_config_override, run_with_installation_id, run_with_session_key,
    run_with_tool_surface_profile, ContextStreamClient,
};
use mcp_session::SessionManager;
use mcp_tools::domains::hosted_tools;
use mcp_tools::ToolRegistry;
use mcp_types::config::{ConfigOverride, OutputFormat, ToolSurfaceProfile, Toolset};
use mcp_types::{
    decorate_stateless_cacheable_result, decorate_stateless_result,
    has_stateless_protocol_metadata, stateless_protocol_version,
    validate_stateless_jsonrpc_envelope, validate_stateless_method_params,
    validate_stateless_request, AuthOverride, Config, EdgeGeography, HarnessId, McpCacheScope,
    McpProtocolError, NearestRegion, SessionKey, StatelessRequestMetadata, TrafficClass,
    MCP_PROTOCOL_2026_07_28, MCP_TOOLS_LIST_TTL_MS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::{Duration, Instant};
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{debug, info, warn};
use uuid::Uuid;

// ============================================================================
// Types
// ============================================================================

/// HTTP server state.
#[derive(Clone)]
pub struct HttpState {
    pub registry: Arc<ToolRegistry>,
    pub client: ContextStreamClient,
    pub session: Arc<SessionManager>,
    pub jwt_secret: Option<String>,
    pub require_auth: bool,
    pub telemetry: AgenticTelemetry,
    pub tools_list_cache: Arc<RwLock<HashMap<String, Value>>>,
    /// The registries of requests that do not use `registry`: those of the
    /// stateless protocol, and of connections with a tool surface of their own.
    pub ready_registries: Arc<ReadyRegistries>,
    pub concurrency_semaphore: Arc<RequestSlots>,
    /// Prometheus rendering handle. `Clone`-cheap (Arc inside).
    /// Installed once in `run_http_server`'s caller (`main.rs::run_http_server`)
    /// and rendered by the unauthenticated `/metrics` route. None when
    /// the binary is run via test fixtures that don't install a recorder.
    pub metrics_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
}

/// The requests served at once. A quarter of the slots is kept for callers
/// whose credential the API was seen to accept, so that no number of others
/// can hold every slot.
#[derive(Debug)]
pub struct RequestSlots {
    all: tokio::sync::Semaphore,
    unproven: tokio::sync::Semaphore,
}

/// How many requests a server takes at once, by `MCP_MAX_CONCURRENT_REQUESTS`.
/// Most of them wait for the API, as the first `tools/list` of each caller
/// does: a few clients that start together need more than one slot each.
fn slots_by(setting: Option<&str>) -> usize {
    setting.and_then(|slots| slots.parse().ok()).unwrap_or(32)
}

/// One request's place, free again when dropped.
struct RequestSlot<'a> {
    _any: tokio::sync::SemaphorePermit<'a>,
    _unproven: Option<tokio::sync::SemaphorePermit<'a>>,
}

impl RequestSlots {
    pub fn new(slots: usize) -> Self {
        Self {
            all: tokio::sync::Semaphore::new(slots),
            unproven: tokio::sync::Semaphore::new(slots - slots / 4),
        }
    }

    /// A slot when one is free now; no request waits for one.
    fn take(&self, proven: bool) -> Option<RequestSlot<'_>> {
        let unproven = match proven {
            true => None,
            false => Some(self.unproven.try_acquire().ok()?),
        };
        Some(RequestSlot {
            _any: self.all.try_acquire().ok()?,
            _unproven: unproven,
        })
    }
}

/// JSON-RPC request.
#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// JSON-RPC response.
#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// JSON-RPC error.
#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JWT Claims.
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct Claims {
    sub: String,
    exp: usize,
}

/// Tool execution request.
#[derive(Debug, Deserialize)]
pub struct ToolRequest {
    pub tool: String,
    #[serde(default)]
    pub input: Value,
}

/// Query parameters for list endpoints.
#[derive(Debug, Deserialize)]
pub struct ListParams {
    pub category: Option<String>,
    pub format: Option<String>,
}

/// Query parameters for MCP streamable endpoint.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct McpQueryParams {
    pub default_context_mode: Option<String>,
}

const DEFAULT_PUBLIC_MCP_ORIGIN: &str = "https://mcp.contextstream.io";
const DEFAULT_PUBLIC_API_ORIGIN: &str = "https://api.contextstream.io";
const MCP_PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";
const MCP_METHOD_HEADER: &str = "mcp-method";
const MCP_NAME_HEADER: &str = "mcp-name";
const DEFAULT_ALLOWED_MCP_CLIENT_ORIGINS: &[&str] = &[
    "https://contextstream.io",
    "https://www.contextstream.io",
    "https://chatgpt.com",
    "https://chat.openai.com",
    "https://claude.ai",
    "https://vscode.dev",
    "https://insiders.vscode.dev",
    "https://github.dev",
];

impl From<McpProtocolError> for JsonRpcError {
    fn from(error: McpProtocolError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            data: error.data,
        }
    }
}

fn bounded_managed_version(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+'))
    {
        return None;
    }
    Some(value.to_string())
}

fn managed_harness_runtime_identity(headers: &HeaderMap) -> Option<ManagedHarnessRuntimeIdentity> {
    let installation_id = headers
        .get("x-contextstream-installation-id")?
        .to_str()
        .ok()
        .and_then(|value| Uuid::parse_str(value.trim()).ok())
        .filter(|value| !value.is_nil())?;
    let harness_id = headers
        .get("x-contextstream-client")?
        .to_str()
        .ok()
        .and_then(HarnessId::from_alias)?;
    let managed_config_version = headers
        .get("x-contextstream-managed-config-version")?
        .to_str()
        .ok()
        .and_then(bounded_managed_version)?;
    let teaching_version = headers
        .get("x-contextstream-teaching-version")?
        .to_str()
        .ok()
        .and_then(bounded_managed_version)?;

    Some(ManagedHarnessRuntimeIdentity {
        installation_id,
        harness_id,
        managed_config_version,
        teaching_version,
    })
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
}

fn plain_routing_header_is_valid(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && !matches!(bytes.first(), Some(b' ' | b'\t'))
        && !matches!(bytes.last(), Some(b' ' | b'\t'))
        && bytes.iter().all(|byte| matches!(byte, b'\t' | 0x20..=0x7e))
}

fn protocol_header_uses_stateless_contract(headers: &HeaderMap) -> bool {
    header_value(headers, MCP_PROTOCOL_VERSION_HEADER)
        .is_some_and(|version| !mcp_types::MCP_LEGACY_SUPPORTED_VERSIONS.contains(&version))
}

fn uses_stateless_http_contract(headers: &HeaderMap, request: &JsonRpcRequest) -> bool {
    request.method == "server/discover"
        || has_stateless_protocol_metadata(&request.params)
        || headers.contains_key(MCP_METHOD_HEADER)
        || headers.contains_key(MCP_NAME_HEADER)
        || protocol_header_uses_stateless_contract(headers)
}

fn decode_mcp_name_header(value: &str) -> Result<String, McpProtocolError> {
    const PREFIX: &str = "=?base64?";
    const SUFFIX: &str = "?=";

    if !(value.starts_with(PREFIX) && value.ends_with(SUFFIX)) {
        if !plain_routing_header_is_valid(value) {
            return Err(McpProtocolError::header_mismatch(
                "Mcp-Name contains an invalid plain header value",
            ));
        }
        return Ok(value.to_string());
    }
    let encoded = value
        .strip_prefix(PREFIX)
        .and_then(|value| value.strip_suffix(SUFFIX))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            McpProtocolError::header_mismatch("Mcp-Name has an invalid base64 sentinel")
        })?;
    let decoded = BASE64_STANDARD
        .decode(encoded)
        .map_err(|_| McpProtocolError::header_mismatch("Mcp-Name has invalid base64 content"))?;
    String::from_utf8(decoded)
        .map_err(|_| McpProtocolError::header_mismatch("Mcp-Name is not valid UTF-8"))
}

fn request_routing_name(request: &JsonRpcRequest) -> Option<&str> {
    match request.method.as_str() {
        "tools/call" | "prompts/get" => request.params.get("name").and_then(Value::as_str),
        "resources/read" => request
            .params
            .get("name")
            .or_else(|| request.params.get("uri"))
            .and_then(Value::as_str),
        _ => None,
    }
}

fn method_requires_mcp_name(method: &str) -> bool {
    matches!(method, "tools/call" | "resources/read" | "prompts/get")
}

fn validate_stateless_http_request(
    headers: &HeaderMap,
    request: &JsonRpcRequest,
) -> Result<StatelessRequestMetadata, McpProtocolError> {
    let header_version = header_value(headers, MCP_PROTOCOL_VERSION_HEADER).ok_or_else(|| {
        McpProtocolError::header_mismatch("Missing required MCP-Protocol-Version header")
    })?;
    if !plain_routing_header_is_valid(header_version) {
        return Err(McpProtocolError::header_mismatch(
            "MCP-Protocol-Version has an invalid header value",
        ));
    }

    if let Some(body_version) = stateless_protocol_version(&request.params) {
        if body_version != header_version {
            return Err(McpProtocolError::header_mismatch(format!(
                "MCP-Protocol-Version header '{header_version}' does not match request metadata '{body_version}'"
            )));
        }
    }
    if header_version != MCP_PROTOCOL_2026_07_28 {
        return Err(McpProtocolError::unsupported_version(header_version));
    }

    let metadata = validate_stateless_request(&request.params)?;
    if metadata.protocol_version != header_version {
        return Err(McpProtocolError::header_mismatch(format!(
            "MCP-Protocol-Version header '{header_version}' does not match request metadata '{}'",
            metadata.protocol_version
        )));
    }

    let header_method = header_value(headers, MCP_METHOD_HEADER)
        .ok_or_else(|| McpProtocolError::header_mismatch("Missing required Mcp-Method header"))?;
    if !plain_routing_header_is_valid(header_method) {
        return Err(McpProtocolError::header_mismatch(
            "Mcp-Method has an invalid header value",
        ));
    }
    if header_method != request.method {
        return Err(McpProtocolError::header_mismatch(format!(
            "Mcp-Method header '{header_method}' does not match JSON-RPC method '{}'",
            request.method
        )));
    }

    if method_requires_mcp_name(&request.method) {
        let encoded_name = header_value(headers, MCP_NAME_HEADER).ok_or_else(|| {
            McpProtocolError::header_mismatch(format!(
                "Missing required Mcp-Name header for {}",
                request.method
            ))
        })?;
        let header_name = decode_mcp_name_header(encoded_name)?;
        let body_name = request_routing_name(request).ok_or_else(|| {
            McpProtocolError::header_mismatch(format!(
                "{} params do not contain the name routed by Mcp-Name",
                request.method
            ))
        })?;
        if header_name != body_name {
            return Err(McpProtocolError::header_mismatch(format!(
                "Mcp-Name header '{header_name}' does not match request name '{body_name}'"
            )));
        }
    }

    validate_stateless_method_params(&request.method, &request.params)?;

    Ok(metadata)
}

fn canonical_http_origin(value: &str) -> Option<(String, String)> {
    let parsed = reqwest::Url::parse(value.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some((parsed.origin().ascii_serialization(), host))
}

/// The origin a browser page of this server's own has: the configured public
/// one, else the one the `Host` header names. `X-Forwarded-Host` is not read:
/// a page can set it on its own requests, and `Host` it cannot. Behind a proxy
/// that rewrites `Host`, `CONTEXTSTREAM_PUBLIC_MCP_ORIGIN` says it.
fn own_browser_origin(headers: &HeaderMap) -> String {
    configured_public_origin().unwrap_or_else(|| match header_value(headers, "host") {
        Some(host) if host_is_local_or_private(host) => format!("http://{host}"),
        Some(host) => format!("https://{host}"),
        None => DEFAULT_PUBLIC_MCP_ORIGIN.to_string(),
    })
}

fn mcp_origin_is_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Some((origin, origin_host)) = canonical_http_origin(origin) else {
        return false;
    };

    if canonical_http_origin(&own_browser_origin(headers))
        .is_some_and(|(own_origin, _)| own_origin == origin)
    {
        return true;
    }

    if DEFAULT_ALLOWED_MCP_CLIENT_ORIGINS
        .iter()
        .filter_map(|value| canonical_http_origin(value))
        .any(|(allowed, _)| allowed == origin)
    {
        return true;
    }

    if std::env::var("CONTEXTSTREAM_MCP_ALLOWED_ORIGINS")
        .ok()
        .into_iter()
        .flat_map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter_map(|value| canonical_http_origin(&value))
        .any(|(allowed, _)| allowed == origin)
    {
        return true;
    }

    let request_host = header_value(headers, "host").map(host_without_port);
    request_host.is_some_and(host_is_local_or_private) && host_is_local_or_private(&origin_host)
}

fn stateless_protocol_error_response(
    status: StatusCode,
    id: Option<Value>,
    error: impl Into<JsonRpcError>,
) -> Response {
    (
        status,
        Json(JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(error.into()),
        }),
    )
        .into_response()
}

/// The largest request body the HTTP transport reads (axum's default, set
/// here so the 413 answer can name it).
const MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;

const JSONRPC_PARSE_ERROR: i32 = -32700;
const JSONRPC_INVALID_REQUEST: i32 = -32600;

/// One JSON-RPC message POSTed to a Streamable HTTP path.
#[derive(Debug)]
enum IncomingMcpMessage {
    /// A request or notification for the server to handle.
    Request(JsonRpcRequest),
    /// The client's answer to a server request. Nothing waits for one, so it
    /// is accepted with no body.
    Response,
    /// A JSON-RPC batch from a client of MCP 2025-03-26 or older; its members
    /// are read one by one (`serve_mcp_batch`).
    Batch(Vec<Value>),
}

/// Why a POST body is not one usable JSON-RPC message, answered as a
/// JSON-RPC error.
#[derive(Debug)]
struct MalformedMessage {
    status: StatusCode,
    id: Value,
    code: i32,
    message: String,
}

impl MalformedMessage {
    fn new(status: StatusCode, id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            status,
            id,
            code,
            message: message.into(),
        }
    }

    fn into_response(self) -> Response {
        stateless_protocol_error_response(
            self.status,
            Some(self.id),
            JsonRpcError {
                code: self.code,
                message: self.message,
                data: None,
            },
        )
    }
}

/// `application/json` or an `application/*+json` type, as axum's `Json` accepts.
fn has_json_content_type(headers: &HeaderMap) -> bool {
    let Some(mime) = header_value(headers, header::CONTENT_TYPE.as_str())
        .and_then(|value| value.split(';').next())
        .map(|mime| mime.trim().to_ascii_lowercase())
    else {
        return false;
    };
    mime.split_once('/').is_some_and(|(kind, subtype)| {
        kind == "application" && (subtype == "json" || subtype.ends_with("+json"))
    })
}

/// Reads the body of a Streamable HTTP POST as one JSON-RPC message. Every
/// failure is a JSON-RPC error with a short reason, never framework text.
fn incoming_mcp_message(
    headers: &HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<IncomingMcpMessage, MalformedMessage> {
    if !has_json_content_type(headers) {
        return Err(MalformedMessage::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "Unsupported Media Type: send the JSON-RPC message with Content-Type: application/json",
        ));
    }
    let body = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            MalformedMessage::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                format!(
                    "Request body too large: the limit is {} MB ({MAX_REQUEST_BODY_BYTES} bytes)",
                    MAX_REQUEST_BODY_BYTES / (1024 * 1024)
                ),
            )
        } else {
            MalformedMessage::new(
                StatusCode::BAD_REQUEST,
                Value::Null,
                JSONRPC_PARSE_ERROR,
                "Parse error: the request body could not be read",
            )
        }
    })?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(MalformedMessage::new(
            StatusCode::BAD_REQUEST,
            Value::Null,
            JSONRPC_PARSE_ERROR,
            "Parse error: the request body is empty; send one JSON-RPC message",
        ));
    }
    let value: Value = serde_json::from_slice(&body).map_err(|err| {
        MalformedMessage::new(
            StatusCode::BAD_REQUEST,
            Value::Null,
            JSONRPC_PARSE_ERROR,
            format!("Parse error: {err}"),
        )
    })?;
    if let Value::Array(batch) = value {
        if let Some(refusal) = mcp_types::batch_size_refusal(batch.len()) {
            return Err(MalformedMessage::new(
                StatusCode::BAD_REQUEST,
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                refusal,
            ));
        }
        // 2025-03-26 requires receiving batches; 2025-06-18 removed them.
        let version = header_value(headers, MCP_PROTOCOL_VERSION_HEADER);
        if !mcp_types::legacy_protocol_takes_batches(version) {
            return Err(MalformedMessage::new(
                StatusCode::BAD_REQUEST,
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                format!(
                    "Invalid Request: MCP {} has no batches; send one JSON-RPC message per request",
                    version.unwrap_or_default()
                ),
            ));
        }
        return Ok(IncomingMcpMessage::Batch(batch));
    }
    jsonrpc_message_from_value(value).map_err(|(id, reason)| {
        MalformedMessage::new(
            StatusCode::BAD_REQUEST,
            id,
            JSONRPC_INVALID_REQUEST,
            format!("Invalid Request: {reason}"),
        )
    })
}

/// One parsed JSON value as a JSON-RPC message, or why it is not one (with the
/// message's `id` when it carries a usable one).
fn jsonrpc_message_from_value(value: Value) -> Result<IncomingMcpMessage, (Value, &'static str)> {
    let mut message = match value {
        Value::Object(message) => message,
        Value::Array(_) => return Err((Value::Null, "a batch holds JSON-RPC message objects")),
        _ => return Err((Value::Null, "the body must be one JSON-RPC message object")),
    };
    let null_id = matches!(message.get("id"), Some(Value::Null));
    let id = match message.remove("id") {
        None | Some(Value::Null) => None,
        Some(id @ (Value::String(_) | Value::Number(_))) => Some(id),
        Some(_) => return Err((Value::Null, "\"id\" must be a string or a number")),
    };
    let error_id = id.clone().unwrap_or(Value::Null);
    // "1.0" was taken as 2.0 while a missing version was refused (#368).
    let jsonrpc = match message.remove("jsonrpc") {
        Some(Value::String(jsonrpc)) if jsonrpc == "2.0" => jsonrpc,
        _ => return Err((error_id, "\"jsonrpc\" must be \"2.0\"")),
    };
    let method = match message.remove("method") {
        Some(Value::String(method)) => method,
        Some(_) => return Err((error_id, "\"method\" must be a string")),
        None if message.contains_key("result") || message.contains_key("error") => {
            return Ok(IncomingMcpMessage::Response)
        }
        None => return Err((error_id, "missing \"method\"")),
    };
    // MCP: a request's id "MUST NOT be null". One was taken for a notification
    // and never answered while the client waited (#368); a notification sent
    // with `"id": null` is still read as one.
    if null_id && !method.starts_with("notifications/") {
        return Err((
            Value::Null,
            "\"id\" must not be null; a request needs a string or number id, and a notification has no \"id\"",
        ));
    }
    Ok(IncomingMcpMessage::Request(JsonRpcRequest {
        jsonrpc,
        id,
        method,
        params: message.remove("params").unwrap_or(Value::Null),
    }))
}

fn is_streamable_mcp_path(path: &str) -> bool {
    matches!(
        path,
        "/mcp" | "/chatgpt" | "/claude" | "/client" | COACH_PATH | STUDIO_PATH
    )
}

/// The MCP endpoint's own protected-resource metadata (RFC 9728 §3.1: the
/// well-known path followed by the resource's path). Directory checks (the
/// Claude connector directory) read it there; the root one stays for clients
/// that follow WWW-Authenticate (#329).
const MCP_PATH: &str = "/mcp";
const MCP_RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource/mcp";

/// The Agent Coach Kit endpoint: only the three coach tools.
const COACH_PATH: &str = "/coach";
/// Its protected-resource metadata.
const COACH_RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource/coach";

/// The ContextStudio connector: only the `studio` tool.
const STUDIO_PATH: &str = "/studio";
/// Its protected-resource metadata.
const STUDIO_RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource/studio";
/// The scopes a token bound to the ContextStudio connector carries.
const STUDIO_READ_SCOPE: &str = "read:studio";
const STUDIO_WRITE_SCOPE: &str = "write:studio";

/// The tool surface a path fixes, whatever the request asks for.
fn path_surface_profile(path: &str) -> Option<ToolSurfaceProfile> {
    match path {
        // Integration paths have complete parity with the local MCP tool.
        "/chatgpt" | "/claude" | "/client" => Some(ToolSurfaceProfile::Default),
        COACH_PATH => Some(ToolSurfaceProfile::Coach),
        STUDIO_PATH => Some(ToolSurfaceProfile::Studio),
        _ => None,
    }
}

/// Read current process RSS in kilobytes from /proc/self/status (Linux only).
#[cfg(target_os = "linux")]
fn read_rss_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| {
                l.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
            })
        })
}

#[cfg(not(target_os = "linux"))]
fn read_rss_kb() -> Option<u64> {
    None
}

// ============================================================================
// Server
// ============================================================================

/// The CORS layer of the HTTP router. It answers EVERY OPTIONS request itself (tower-http's CorsLayer returns at once
/// for any OPTIONS), the same for any origin and path, so the ContextStream MCP gateway Worker answers OPTIONS at the
/// edge with exactly this answer. The contract is `transport/cors/mcp-preflight.json`, a copy of the contextstream
/// repository's copy beside the gateway Worker; `cors_preflight_contract` pins it to this layer.
pub(crate) fn cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
}

/// Create the HTTP router.
pub fn create_router(state: HttpState) -> Router {
    mcp_tools::domains::progress::watch_api_answers();
    let cors = cors_layer();

    let api_routes = Router::new()
        // JSON-RPC endpoint
        .route("/rpc", post(handle_jsonrpc))
        // MCP protocol endpoints
        .route("/initialize", post(handle_initialize))
        .route("/tools/list", get(handle_list_tools))
        .route("/tools/call", post(handle_call_tool))
        .route("/tools/{name}", post(handle_call_tool_by_name))
        // Health check
        .route("/health", get(handle_health))
        // SSE endpoint for streaming
        .route("/stream", get(handle_sse));

    Router::new()
        .nest("/api/v1", api_routes)
        .route("/health", get(handle_health))
        // Prometheus scrape endpoint — exposes every metrics::counter! /
        // histogram! emission from the dep tree. See `handle_metrics`
        // and `auth_middleware` for the unauthenticated-path allowlist.
        .route("/metrics", get(handle_metrics))
        .route(
            "/.well-known/oauth-protected-resource",
            get(handle_oauth_protected_resource),
        )
        .route(
            MCP_RESOURCE_METADATA_PATH,
            get(handle_mcp_endpoint_protected_resource),
        )
        .route(
            COACH_RESOURCE_METADATA_PATH,
            get(handle_coach_protected_resource),
        )
        .route(
            STUDIO_RESOURCE_METADATA_PATH,
            get(handle_studio_protected_resource),
        )
        // RFC 8414 + OIDC discovery. Some OAuth clients (notably
        // claude.ai's MCP custom-connector flow) probe the *resource*
        // host directly for the authorization-server metadata as a
        // pre-flight validation, before they follow the
        // resource→authorization_servers hop. Without these routes
        // they get a 401 from the auth middleware and bail with
        // `mcp_client_invalid`.
        //
        // The body we return mirrors what the actual authorization
        // server (api.contextstream.io) publishes, so clients that
        // skip the hop still get a usable answer.
        .route(
            "/.well-known/oauth-authorization-server",
            get(handle_oauth_authorization_server),
        )
        .route(
            "/.well-known/openid-configuration",
            get(handle_oauth_authorization_server),
        )
        // MCP Streamable HTTP endpoint (compatible with TS gateway /mcp path)
        .route("/mcp", post(handle_mcp_streamable))
        // Per-client MCP endpoints — same handler, distinct paths so each
        // integration (ChatGPT Apps SDK, Claude.ai Custom Connectors, generic
        // clients) can be registered/scoped/branded independently.
        .route("/chatgpt", post(handle_mcp_streamable))
        .route("/claude", post(handle_mcp_streamable))
        .route("/client", post(handle_mcp_streamable))
        // Agent Coach Kit: its own product surface (three tools, its own
        // protected-resource metadata and scopes).
        .route(COACH_PATH, post(handle_mcp_streamable))
        // ContextStudio: its own connector (one tool, its own protected-resource
        // metadata and scopes).
        .route(STUDIO_PATH, post(handle_mcp_streamable))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .layer(CompressionLayer::new())
        .with_state(state)
}

/// Whether a server bound to `host` is reached from this machine only.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Whether every caller must bring a credential of its own. A call without one
/// uses the gateway's, so unless `setting` (`MCP_HTTP_REQUIRE_AUTH`) says
/// otherwise, only a gateway that other machines cannot reach allows that.
pub fn caller_credential_required(setting: Option<&str>, host: &str) -> bool {
    match setting.map(|value| value.trim().to_ascii_lowercase()) {
        Some(value) if value == "true" || value == "1" => true,
        Some(value) if value == "false" || value == "0" => false,
        _ => !is_loopback_host(host),
    }
}

/// Run the HTTP server.
pub async fn run_http_server(
    registry: Arc<ToolRegistry>,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    host: &str,
    port: u16,
    jwt_secret: Option<String>,
    require_auth: bool,
    metrics_handle: metrics_exporter_prometheus::PrometheusHandle,
) -> anyhow::Result<()> {
    // Warm before router construction/listener binding so no request can pay
    // vocabulary initialization latency. Proxy mode (the default) never
    // consults the vocabulary, so it skips the load entirely.
    if mcp_tools::wire_tokens::exact_tokenizer_required() {
        mcp_tools::wire_tokens::warm_o200k();
    }
    let state = HttpState {
        registry,
        client: client.clone(),
        session: session.clone(),
        jwt_secret,
        require_auth,
        telemetry: AgenticTelemetry::new(client, session),
        tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
        ready_registries: Arc::default(),
        concurrency_semaphore: Arc::new(RequestSlots::new(slots_by(
            std::env::var("MCP_MAX_CONCURRENT_REQUESTS").ok().as_deref(),
        ))),
        metrics_handle: Some(metrics_handle),
    };

    let app = create_router(state);
    let addr = format!("{}:{}", host, port);

    info!("Starting HTTP server on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

// ============================================================================
// Handlers
// ============================================================================

/// Health check handler.
async fn handle_health() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "server": "contextstream-mcp",
        "version": env!("CARGO_PKG_VERSION")
    }))
}

/// Prometheus metrics scrape endpoint. Returns the text-format
/// exposition of every counter/histogram emitted by `metrics::` macros
/// across the binary's dep tree. Unauthenticated by design — Prometheus
/// scrapers don't carry our JWT, and the surface only exposes operator-
/// level counters (no per-tenant data).
///
/// 503 when the recorder wasn't installed (test harness only — main.rs
/// always installs it).
async fn handle_metrics(State(state): State<HttpState>) -> impl IntoResponse {
    match &state.metrics_handle {
        Some(handle) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            handle.render(),
        )
            .into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics recorder not installed",
        )
            .into_response(),
    }
}

/// OAuth 2.0 protected resource metadata for hosted MCP clients.
async fn handle_oauth_protected_resource(headers: HeaderMap) -> impl IntoResponse {
    Json(oauth_protected_resource_metadata(&headers))
}

/// Protected resource metadata (RFC 9728) for the `/mcp` endpoint itself.
async fn handle_mcp_endpoint_protected_resource(headers: HeaderMap) -> impl IntoResponse {
    Json(mcp_endpoint_protected_resource_metadata(&headers))
}

/// Protected resource metadata (RFC 9728) for the Agent Coach Kit endpoint.
async fn handle_coach_protected_resource(headers: HeaderMap) -> impl IntoResponse {
    Json(coach_protected_resource_metadata(&headers))
}

/// Protected resource metadata (RFC 9728) for the ContextStudio connector.
async fn handle_studio_protected_resource(headers: HeaderMap) -> impl IntoResponse {
    Json(studio_protected_resource_metadata(&headers))
}

/// RFC 8414 / OIDC discovery served on the MCP host. Lets clients that
/// probe the resource host directly find the right endpoints without
/// the auth-middleware 401 that broke claude.ai's custom connector
/// flow. It must say what the authorization server itself publishes, field
/// for field: contextstream `oauth_provider::oauth_authorization_server_metadata`
/// (its `ADVERTISED_SCOPES` and `SIGNING_ALGORITHMS`).
async fn handle_oauth_authorization_server() -> impl IntoResponse {
    let auth_server = authorization_server_origin();
    let public_url = std::env::var("CONTEXTSTREAM_PUBLIC_WEB_ORIGIN")
        .unwrap_or_else(|_| "https://contextstream.io".to_string());
    let public_url = public_url.trim_end_matches('/').to_string();
    Json(json!({
        "issuer": auth_server,
        // The authorize endpoint is on the web UI (contextstream.io)
        // by design — the auth-server origin (api.contextstream.io)
        // doesn't render the consent UI itself.
        "authorization_endpoint": format!("{}/oauth/authorize", public_url),
        "token_endpoint": format!("{}/api/v1/oauth/token", auth_server),
        "registration_endpoint": format!("{}/api/v1/oauth/register", auth_server),
        "revocation_endpoint": format!("{}/api/v1/oauth/revoke", auth_server),
        "token_endpoint_auth_methods_supported": [
            "client_secret_basic",
            "client_secret_post",
            "none",
            "private_key_jwt"
        ],
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        // OAuth 2.1 and the MCP authorization spec allow S256 only.
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": [
            "read:workspaces",
            "read:projects",
            "read:search",
            "read:memory",
            "write:memory",
            mcp_client::coach::READ_SCOPE,
            mcp_client::coach::WRITE_SCOPE,
            "read:agents",
            "write:agents",
            STUDIO_READ_SCOPE,
            STUDIO_WRITE_SCOPE
        ],
        "authorization_response_iss_parameter_supported": true,
        "token_endpoint_auth_signing_alg_values_supported": ["RS256", "ES256"],
        "client_id_metadata_document_supported": true
    }))
}

/// Handle JSON-RPC requests.
async fn handle_jsonrpc(
    State(state): State<HttpState>,
    Json(request): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    debug!("JSON-RPC request: method={}", request.method);
    let wire_observation = mcp_tools::wire_tokens::WireTokenObservation::default();

    let result = match request.method.as_str() {
        "initialize" => {
            // The detected profile shapes this initialize result only. /rpc
            // issues no session to carry it, and the shared registry serves
            // every caller, so the registry is never changed.
            let surface_profile = resolve_request_tool_surface_profile(
                None,
                get_task_config_override().and_then(|config| config.tool_surface_profile),
                surface_profile_from_initialize_params(&request.params),
                state.registry.default_tool_surface_profile(),
            );
            if surface_profile != ToolSurfaceProfile::ReviewCredential {
                state
                    .telemetry
                    .update_initialize_hints(&request.params)
                    .await;
            }
            run_with_tool_surface_profile(surface_profile, || {
                handle_initialize_method(&state, &request.params)
            })
            .await
            .map(|result| without_off_folder_guidance("initialize", result))
        }
        method if answered_as_off_folder(method) => Ok(off_folder_result(method)),
        "tools/list" => handle_list_tools_method(&state, None).await,
        "tools/call" => {
            handle_call_tool_method(
                &state,
                request.params,
                request.id.clone(),
                wire_observation.clone(),
                false,
                None,
            )
            .await
        }
        method if method.starts_with("notifications/") => {
            // Handle notifications (no response needed)
            return Json(JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: request.id,
                result: Some(serde_json::json!({})),
                error: None,
            });
        }
        _ => Err(JsonRpcError {
            code: -32601,
            message: format!("Method not found: {}", request.method),
            data: None,
        }),
    };

    let response = match result {
        Ok(value) => JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: request.id,
            result: Some(value),
            error: None,
        },
        Err(err) => JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: request.id,
            result: None,
            error: Some(err),
        },
    };

    if let Ok(bytes) = serde_json::to_vec(&response) {
        mcp_tools::wire_tokens::observe_final_wire_bytes(
            &bytes,
            &wire_observation,
            "mcp_http_jsonrpc_final_response",
        );
    }

    Json(response)
}

/// Handle MCP Streamable HTTP requests at /mcp.
///
/// Implements the Streamable HTTP transport per the MCP spec:
/// - POST with JSON-RPC body
/// - Requires `Accept: application/json, text/event-stream`
/// - Supports both initialize-era clients and the stateless 2026-07-28 contract
/// - Returns `Mcp-Session-Id` only for legacy initialize
/// - Notifications (no `id`) and client responses get 202 Accepted
/// - A JSON-RPC batch from a 2025-03-26 or older client is answered member by
///   member (`serve_mcp_batch`)
/// - A body that is not a JSON-RPC message gets a JSON-RPC error
async fn handle_mcp_streamable(
    State(state): State<HttpState>,
    Query(query): Query<McpQueryParams>,
    matched_path: Option<MatchedPath>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    match incoming_mcp_message(&headers, body) {
        Ok(IncomingMcpMessage::Request(request)) => {
            serve_mcp_message(state, query, matched_path, headers, request).await
        }
        Ok(IncomingMcpMessage::Response) => StatusCode::ACCEPTED.into_response(),
        Ok(IncomingMcpMessage::Batch(batch)) => {
            serve_mcp_batch(state, query, matched_path, headers, batch).await
        }
        Err(malformed) => malformed.into_response(),
    }
}

/// A JSON-RPC batch (MCP 2025-03-26). Each member takes the path a message
/// sent alone takes, and the answers go back as one JSON array, or 202 when no
/// member needed one. initialize and stateless requests are refused inside a
/// batch. A member refused at the HTTP level (a disallowed Origin, a missing
/// Accept) refuses the whole batch the same way.
async fn serve_mcp_batch(
    state: HttpState,
    query: McpQueryParams,
    matched_path: Option<MatchedPath>,
    headers: HeaderMap,
    batch: Vec<Value>,
) -> Response {
    let refused = |id: Value, message: String| {
        json!({"jsonrpc": "2.0", "id": id,
               "error": {"code": JSONRPC_INVALID_REQUEST, "message": message}})
    };
    let mut answers = Vec::new();
    for member in batch {
        if let Some(reason) = crate::server::batch_member_refusal(&member) {
            let id = member.get("id").cloned().unwrap_or(Value::Null);
            answers.push(refused(id, reason.to_string()));
            continue;
        }
        let request = match jsonrpc_message_from_value(member) {
            Ok(IncomingMcpMessage::Request(request)) => request,
            Ok(_) => continue,
            Err((id, reason)) => {
                answers.push(refused(id, format!("Invalid Request: {reason}")));
                continue;
            }
        };
        let response = serve_mcp_message(
            state.clone(),
            query.clone(),
            matched_path.clone(),
            headers.clone(),
            request,
        )
        .await;
        match response.status() {
            StatusCode::ACCEPTED => {}
            StatusCode::OK => {
                let answer = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                match answer {
                    Some(answer) => answers.push(answer),
                    None => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                }
            }
            _ => return response,
        }
    }
    if answers.is_empty() {
        StatusCode::ACCEPTED.into_response()
    } else {
        Json(Value::Array(answers)).into_response()
    }
}

/// One JSON-RPC request or notification at a Streamable HTTP path.
async fn serve_mcp_message(
    state: HttpState,
    query: McpQueryParams,
    matched_path: Option<MatchedPath>,
    headers: HeaderMap,
    request: JsonRpcRequest,
) -> Response {
    // Integration-specific endpoints (/chatgpt, /claude, /client) must expose
    // the full ContextStream tool surface regardless of client auto-detection,
    // so the app/plugin has complete parity with the local MCP tool; /coach
    // exposes only the Agent Coach Kit tools.
    let path_profile = matched_path
        .as_ref()
        .and_then(|path| path_surface_profile(path.as_str()));
    // One shared registry serves every caller, so the surface rides this
    // request as a task-local and the registry itself is never changed.
    let session_profile = if request.method == "initialize" {
        surface_profile_from_initialize_params(&request.params)
    } else if uses_stateless_http_contract(&headers, &request) {
        // The stateless contract has no protocol session to remember one.
        None
    } else {
        header_str(&headers, "mcp-session-id").and_then(surface_profile_from_session_id)
    };
    let surface_profile = resolve_request_tool_surface_profile(
        path_profile,
        header_str(&headers, "x-contextstream-tool-surface-profile")
            .and_then(|value| value.parse::<ToolSurfaceProfile>().ok()),
        session_profile,
        state.registry.default_tool_surface_profile(),
    );
    let force_full_surface = path_profile == Some(ToolSurfaceProfile::Default)
        && surface_profile != ToolSurfaceProfile::ReviewCredential;
    // A refused credential fails initialize the way a missing one does:
    // HTTP 401 with WWW-Authenticate, which an editor reports as a failed
    // connection, where a JSON-RPC error in a 200 still read "Connected"
    // (#252, #303). The stateless protocol has no initialize: every request
    // stands alone, and Claude Code's health check is its server/discover
    // and tools/list, so each one is checked (a cached verdict, mostly).
    // A listing or a call from an off folder is answered without the API,
    // this check included. Any other request in a session is not checked, and
    // the API is asked nothing for it: only what it said before counts.
    let proven = if !answered_as_off_folder(&request.method)
        && (request.method == "initialize" || uses_stateless_http_contract(&headers, &request))
    {
        match credential_standing(&state, &headers).await {
            CredentialStanding::Refused(refusal) => {
                let path = matched_path.as_ref().map_or("/mcp", |path| path.as_str());
                return oauth_unauthorized_response(&headers, path, refusal, refusal);
            }
            standing => standing == CredentialStanding::Accepted,
        }
    } else {
        credential_seen_accepted(&state, &headers)
    };
    run_with_tool_surface_profile(surface_profile, || {
        serve_mcp_streamable(
            state,
            query,
            force_full_surface,
            surface_profile,
            proven,
            headers,
            request,
        )
    })
    .await
}

async fn serve_mcp_streamable(
    state: HttpState,
    query: McpQueryParams,
    force_full_surface: bool,
    surface_profile: ToolSurfaceProfile,
    proven: bool,
    headers: HeaderMap,
    mut request: JsonRpcRequest,
) -> Response {
    // MCP requires Origin validation to prevent DNS-rebinding attacks. Native
    // clients generally omit Origin; browser clients must be same-origin,
    // explicitly configured, or one of the hosted client origins we support.
    if !mcp_origin_is_allowed(&headers) {
        return stateless_protocol_error_response(
            StatusCode::FORBIDDEN,
            request.id.clone(),
            JsonRpcError {
                code: -32000,
                message: "Forbidden: Origin is not allowed".to_string(),
                data: None,
            },
        );
    }

    // Validate Accept header per MCP spec
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        let err = JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: None,
            result: None,
            error: Some(JsonRpcError {
                code: -32000,
                message:
                    "Not Acceptable: Client must accept both application/json and text/event-stream"
                        .to_string(),
                data: None,
            }),
        };
        return (StatusCode::NOT_ACCEPTABLE, Json(err)).into_response();
    }

    apply_default_context_mode(&mut request, query.default_context_mode.as_deref());
    apply_cloud_client_init_defaults(&mut request, &headers);
    let stateless_request = uses_stateless_http_contract(&headers, &request);
    if stateless_request {
        if let Err(error) = validate_stateless_jsonrpc_envelope(
            &request.jsonrpc,
            request.id.as_ref(),
            &request.method,
        ) {
            return stateless_protocol_error_response(
                StatusCode::BAD_REQUEST,
                request.id.clone(),
                error,
            );
        }
        if let Err(error) = validate_stateless_http_request(&headers, &request) {
            return stateless_protocol_error_response(
                StatusCode::BAD_REQUEST,
                request.id.clone(),
                error,
            );
        }
    }

    // Handle notifications (requests without an id) — return 202
    if request.id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }

    // The caller's machine said ContextStream is off in this folder: no
    // tools, and one line for a call, on both protocol generations.
    if answered_as_off_folder(&request.method) {
        return off_folder_response(stateless_request, request);
    }

    // Acquire concurrency permit; reject with 503 if all slots are busy
    let _permit = match state.concurrency_semaphore.take(proven) {
        Some(permit) => permit,
        None => {
            warn!(
                "Concurrency limit reached ({} permits left), rejecting request",
                state.concurrency_semaphore.all.available_permits()
            );
            let err = JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: request.id,
                result: None,
                error: Some(JsonRpcError {
                    code: -32000,
                    message: "Server busy: too many concurrent requests".to_string(),
                    data: None,
                }),
            };
            return (StatusCode::SERVICE_UNAVAILABLE, Json(err)).into_response();
        }
    };

    let rss_before = read_rss_kb();

    let is_initialize = request.method == "initialize";
    let response_session_id =
        (is_initialize && !stateless_request).then(|| mint_mcp_session_id(surface_profile));

    let tool_name = if request.method == "tools/call" {
        request
            .params
            .get("name")
            .and_then(|n| n.as_str())
            .map(|s| s.to_string())
    } else {
        None
    };
    // Bounded action label (fixed allowlists; never raw input) for the
    // per-call timing line and telemetry.
    let call_arguments = request
        .params
        .get("arguments")
        .cloned()
        .unwrap_or(Value::Null);
    // The hot-read or write label, else the action the tool's schema lists for
    // the call (never what the caller typed): every other call read "other".
    let tool_action: Option<String> = tool_name.as_deref().map(|name| {
        match mcp_tools::registry::tool_call_action_label(name, &call_arguments) {
            "other" => state
                .registry
                .get(name)
                .and_then(|tool| {
                    mcp_tools::registry::declared_action_label(&tool.input_schema, &call_arguments)
                })
                .unwrap_or_else(|| "other".to_string()),
            label => label.to_string(),
        }
    });

    // Atlas Stream Processing wiring — capture the call's start so a
    // post-dispatch tool_call event can carry duration_ms. The actual
    // emit fires fire-and-forget after dispatch returns (see below).
    let review_cred_only = surface_profile == ToolSurfaceProfile::ReviewCredential
        || mcp_client::get_task_auth_override().is_some_and(|a| a.is_review_credential_only());
    let tool_call_started = std::time::Instant::now();
    let workspace_id_for_stream = if review_cred_only {
        None
    } else {
        headers
            .get("x-contextstream-workspace-id")
            .or_else(|| headers.get("x-workspace-id"))
            .and_then(|h| h.to_str().ok())
            .and_then(|s| Uuid::parse_str(s).ok())
    };
    let project_id_for_stream = if review_cred_only {
        None
    } else {
        headers
            .get("x-contextstream-project-id")
            .or_else(|| headers.get("x-project-id"))
            .and_then(|h| h.to_str().ok())
            .and_then(|s| Uuid::parse_str(s).ok())
    };
    let managed_runtime_identity = if review_cred_only {
        None
    } else {
        managed_harness_runtime_identity(&headers)
    };
    // The stateless contract has no initialize: server/discover and
    // tools/list are its handshake, and the managed identity rides on every
    // request, so readiness is recorded from them (#328).
    let stateless_handshake =
        stateless_request && matches!(request.method.as_str(), "server/discover" | "tools/list");
    if stateless_request && !review_cred_only {
        state
            .telemetry
            .ensure_managed_stateless_hints(&request.params, managed_runtime_identity.clone())
            .await;
    }

    // Dispatch through the same JSON-RPC handler logic. The observation slot
    // is shared with the tool's task-local wire context and consumed exactly
    // once after the final response is serialized below.
    let wire_observation = mcp_tools::wire_tokens::WireTokenObservation::default();
    let request_registry =
        if stateless_request && matches!(request.method.as_str(), "tools/list" | "tools/call") {
            Some(stateless_request_registry(&state, force_full_surface).await)
        } else {
            None
        };
    let registered_call = tool_name.as_deref().is_some_and(|name| {
        request_registry
            .as_ref()
            .unwrap_or(&state.registry)
            .is_known_name(name)
    });
    let call_client_name = (request.method == "tools/call")
        .then(|| tool_call_client_name(&headers, &request.params))
        .flatten();
    // The class of the error a tool call was answered with, set where the error
    // becomes the answer (`tool_call_error_response`), for telemetry (#490);
    // for an `isError` result that says what it is, also the argument it is
    // about (`note_error_result_class`). Stages a tool recorded
    // (`mcp_client::stage_timings`) go into the call's telemetry event,
    // beside its total.
    let (((result, api_calls), call_stages), call_error) = TOOL_CALL_ERROR_CLASS
        .scope(std::cell::RefCell::new(None), async {
            let answered =
            // Boxed: the request's future is large, and one more wrapper
            // around it overflowed a debug-build test thread's stack.
            mcp_client::stage_timings::run_collecting_stages(Box::pin(mcp_client::run_counting_api_calls(async {
                    match request.method.as_str() {
                        "server/discover" if review_cred_only => {
                            Ok(crate::server::build_review_credential_stateless_discover_result())
                        }
                        "server/discover" if surface_profile == ToolSurfaceProfile::Coach => {
                            Ok(crate::server::build_coach_stateless_discover_result())
                        }
                        "server/discover" => Ok(build_contextstream_stateless_discover_result()),
                        // The coach surface serves its ChatGPT component as a resource.
                        "resources/list" if surface_profile == ToolSurfaceProfile::Coach => {
                            Ok(crate::server::coach_resources_list())
                        }
                        "resources/templates/list" if surface_profile == ToolSurfaceProfile::Coach => {
                            Ok(crate::server::coach_resource_templates_list())
                        }
                        "resources/read" if surface_profile == ToolSurfaceProfile::Coach => {
                            crate::server::coach_resource_read(&request.params).map_err(|(code, message)| {
                                JsonRpcError {
                                    code,
                                    message,
                                    data: None,
                                }
                            })
                        }
                        "initialize" if stateless_request => Err(JsonRpcError {
                            code: -32601,
                            message: format!(
                                "Method not found: initialize is not part of MCP {MCP_PROTOCOL_2026_07_28}"
                            ),
                            data: None,
                        }),
                        "initialize" => {
                            if !review_cred_only {
                                state
                                    .telemetry
                                    .update_managed_initialize_hints_for_session(
                                        &request.params,
                                        response_session_id.as_deref(),
                                        managed_runtime_identity,
                                    )
                                    .await;
                            }
                            let result = handle_initialize_method(&state, &request.params).await;
                            if let (Ok(_), Some(session_id)) = (result.as_ref(), response_session_id.as_deref())
                            {
                                remember_session_client(session_id, &request.params);
                                state.session.note_opened(session_id, proven);
                            }
                            if result.is_ok() && !review_cred_only {
                                state
                                    .telemetry
                                    .emit_managed_connected_readiness(
                                        response_session_id.as_deref(),
                                        workspace_id_for_stream,
                                        project_id_for_stream,
                                    )
                                    .await;
                            }
                            result
                        }
                        "tools/list" => handle_list_tools_method(&state, request_registry.clone()).await,
                        "tools/call" => {
                            mcp_tools::client_identity::run_with_client_name(
                                call_client_name,
                                async {
                                    // A tool call is a sign of life for its
                                    // session's open runs, where the gateway
                                    // is told to keep them alive. Started,
                                    // never waited on.
                                    if !review_cred_only && registered_call {
                                        let _ = mcp_tools::domains::progress::sign_of_life(
                                            &state.client,
                                            &state.session,
                                            &request.params,
                                        )
                                        .await;
                                    }
                                    handle_call_tool_method(
                                        &state,
                                        request.params,
                                        request.id.clone(),
                                        wire_observation.clone(),
                                        stateless_request,
                                        request_registry,
                                    )
                                    .await
                                },
                            )
                            .await
                        }
                        "ping" if !stateless_request => Ok(serde_json::json!({})),
                        _ => Err(JsonRpcError {
                            code: -32601,
                            message: format!("Method not found: {}", request.method),
                            data: None,
                        }),
                    }
                })))
                .await;
            let class = TOOL_CALL_ERROR_CLASS.with(|slot| slot.borrow_mut().take());
            (answered, class)
        })
        .await;
    let (call_error_class, call_error_argument) = match call_error {
        Some(NotedError { class, argument }) => (Some(class), argument),
        None => (None, None),
    };

    if stateless_handshake && !review_cred_only && result.is_ok() {
        state
            .telemetry
            .emit_managed_connected_readiness(None, workspace_id_for_stream, project_id_for_stream)
            .await;
    }
    // A tool call failed when it was answered with a JSON-RPC error or with an
    // `isError` result; an `isError` answer counted as ok before (#490).
    let call_failure = tool_name
        .as_ref()
        .and_then(|_| tool_call_failure(&result, call_error_class.as_deref()));
    // The declared argument a refused call was about, from its message, which
    // itself is never sent: which argument customers' calls get wrong.
    let call_failure_argument = tool_name.as_deref().and_then(|name| {
        let failure = call_failure.as_ref()?;
        if !failure.class.starts_with("validation:") {
            return None;
        }
        let tool = state.registry.get(name)?;
        let declared = |argument: &String| {
            tool.input_schema
                .pointer("/properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| properties.contains_key(argument))
        };
        call_error_argument.filter(declared).or_else(|| {
            mcp_tools::registry::refused_argument(
                &tool.input_schema,
                &tool_call_failure_text(&result)?,
            )
        })
    });
    if let (Some(name), Some(failure)) = (tool_name.as_deref(), call_failure.as_ref()) {
        log_failed_tool_call(
            &headers,
            name,
            state.registry.is_known_name(name),
            tool_action.as_deref().unwrap_or("other"),
            call_failure_argument.as_deref(),
            failure,
        );
    }
    if let Some(name) = tool_name.as_deref() {
        log_tool_call_timing(
            &headers,
            name,
            tool_action.as_deref().unwrap_or("other"),
            tool_call_started.elapsed(),
            call_failure.is_none(),
            api_calls,
        );
    }

    // Acceleration signal emit — fire-and-forget so the tool's response
    // latency stays untouched. These events are non-canonical telemetry
    // and prewarm hints only; no tool correctness depends on delivery.
    // Atlas stream remains a temporary compatibility fallback when no
    // acceleration signal provider is configured.
    // An unknown name only looked up a definition. No tool ran.
    let called = tool_name
        .as_deref()
        .filter(|_| result.is_ok() || registered_call);
    if let (Some(name), Some(ws)) = (called, workspace_id_for_stream) {
        let elapsed_ms = tool_call_started.elapsed().as_millis() as u64;
        let action = tool_action.as_deref().unwrap_or("other");
        let payload = tool_call_signal_payload(
            name,
            action,
            elapsed_ms,
            api_calls,
            call_stages,
            call_failure.as_ref(),
            call_failure_argument.as_deref(),
        );
        if let Some(signals) = state.registry.acceleration_layer().signals() {
            let mut event = mcp_types::acceleration_layer::AccelerationSignalEvent::with_scope(
                mcp_types::acceleration_layer::AccelerationSignalKind::ToolCall,
                ws,
                project_id_for_stream,
                payload,
            );
            event.tool = Some(name.to_string());
            event.action = Some(action.to_string());
            event.provider = Some("mcp_http".to_string());
            event.latency_ms = Some(elapsed_ms);
            event.degraded = Some(call_failure.is_some());
            // API tools report labels only. No further API requests for the event.
            let client = registered_call.then(|| state.client.clone());
            mcp_client::spawn_with_task_context(async move {
                if let Some(client) = client {
                    event.actor_user_id =
                        mcp_tools::domains::caller_access::caller_user_id(&client).await;
                }
                if let Err(e) = signals.emit(event).await {
                    debug!(
                        error = %e,
                        "acceleration-signal: tool_call emit failed (best-effort; ignored)"
                    );
                }
            });
        } else if state.registry.acceleration_layer().is_enabled() {
            metrics::counter!(
                "acceleration_signal_disabled_total",
                "source" => "http_transport",
                "signal_type" => "tool_call",
            )
            .increment(1);
        } else if let Some(stream) = state.registry.atlas_layer().stream() {
            let project = project_id_for_stream;
            let kind = mcp_types::atlas_layer::AtlasStreamEventKind::ToolCall;
            metrics::counter!(
                "acceleration_signal_atlas_fallback_total",
                "source" => "http_transport",
                "signal_type" => "tool_call",
            )
            .increment(1);
            tokio::spawn(async move {
                if let Err(e) = stream.emit_payload(kind, ws, project, payload).await {
                    debug!(
                        kind = kind.as_str(),
                        error = %e,
                        "atlas-stream: tool_call emit failed (best-effort; ignored)"
                    );
                }
            });
        }
    }

    if let Some(before) = rss_before {
        if let Some(after) = read_rss_kb() {
            let delta_mb = (after as i64 - before as i64) as f64 / 1024.0;
            if delta_mb > 10.0 {
                warn!(
                    "Memory spike: RSS grew {:.1} MiB during {} (tool={}) [before={}KB after={}KB]",
                    delta_mb,
                    if is_initialize {
                        "initialize"
                    } else {
                        "tools/call"
                    },
                    tool_name.as_deref().unwrap_or("-"),
                    before,
                    after,
                );
            }
        }
    }

    let http_status =
        if stateless_request && result.as_ref().is_err_and(|error| error.code == -32601) {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::OK
        };
    let response = match result {
        Ok(value) => {
            let value = without_off_folder_guidance(&request.method, value);
            let value = if stateless_request {
                match request.method.as_str() {
                    "tools/list" => decorate_stateless_cacheable_result(
                        value,
                        MCP_TOOLS_LIST_TTL_MS,
                        McpCacheScope::Private,
                    ),
                    _ => decorate_stateless_result(value),
                }
            } else {
                value
            };
            JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: request.id,
                result: Some(value),
                error: None,
            }
        }
        Err(err) => JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id: request.id,
            result: None,
            error: Some(err),
        },
    };

    if let Ok(bytes) = serde_json::to_vec(&response) {
        mcp_tools::wire_tokens::observe_final_wire_bytes(
            &bytes,
            &wire_observation,
            "mcp_http_final_response",
        );
    }
    let mut http_response = (http_status, Json(response)).into_response();

    // Add Mcp-Session-Id on initialize (clients use this for subsequent requests)
    if let Some(session_id) = response_session_id {
        if let Ok(val) = session_id.parse() {
            http_response.headers_mut().insert("mcp-session-id", val);
        }
    }

    http_response
}

/// What the caller's machine said about ContextStream in the folder of its
/// session: the `x-contextstream-active` header its connect-time command
/// prints (`contextstream-mcp hook mcp-headers`), `on` or `off`. Only that
/// word is sent, never a path. None for a request without the header or with
/// any other value: clients already in the field, and a connect-time command
/// that failed. Such a request is served as before the header existed.
fn caller_active(headers: &HeaderMap) -> Option<CallerActive> {
    header_str(headers, mcp_client::folder_active::ACTIVE_HEADER)
        .and_then(CallerActive::from_header)
}

/// Whether this request comes from a folder where the caller's machine said
/// ContextStream is off, and is one the gateway answers itself: a tool
/// listing (no tools) or a tool call (one line). Nothing is read or written
/// for either and no request is sent to the API.
fn answered_as_off_folder(method: &str) -> bool {
    matches!(method, "tools/list" | "tools/call")
        && mcp_client::folder_active::get_task_caller_active().is_some_and(CallerActive::is_off)
}

/// The result of a request [`answered_as_off_folder`].
fn off_folder_result(method: &str) -> Value {
    if method == "tools/list" {
        crate::active_gate::empty_tools_list()
    } else {
        crate::active_gate::refused_call_result()
    }
}

/// The handshake of a session in an off folder carries no guidance for tools
/// that are not listed: `instructions` is taken out of an `initialize` or
/// `server/discover` result when the caller's machine said off. Everything
/// else in the result is as before.
fn without_off_folder_guidance(method: &str, mut result: Value) -> Value {
    if matches!(method, "initialize" | "server/discover")
        && mcp_client::folder_active::get_task_caller_active().is_some_and(CallerActive::is_off)
    {
        if let Some(result) = result.as_object_mut() {
            result.remove("instructions");
        }
    }
    result
}

/// The Streamable HTTP answer to a request [`answered_as_off_folder`], in
/// the shape of its protocol generation. An off folder's empty list is
/// cached as an on folder's list is: by its own caller only.
fn off_folder_response(stateless_request: bool, request: JsonRpcRequest) -> Response {
    let result = off_folder_result(&request.method);
    let result = match (stateless_request, request.method.as_str()) {
        (true, "tools/list") => decorate_stateless_cacheable_result(
            result,
            MCP_TOOLS_LIST_TTL_MS,
            McpCacheScope::Private,
        ),
        (true, _) => decorate_stateless_result(result),
        (false, _) => result,
    };
    Json(JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id: request.id,
        result: Some(result),
        error: None,
    })
    .into_response()
}

/// The tool surface for one request, first match wins:
///
/// 0. A server configured with the coach surface serves only that.
/// 1. The path: the integration paths (/chatgpt, /claude, /client) get the
///    full surface, /coach the Agent Coach Kit surface.
/// 2. The `X-ContextStream-Tool-Surface-Profile` header.
/// 3. The session's own choice: an initialize request's params, or the code in
///    the `Mcp-Session-Id` that initialize issued.
/// 4. The server's configured default.
fn resolve_request_tool_surface_profile(
    path_profile: Option<ToolSurfaceProfile>,
    header_profile: Option<ToolSurfaceProfile>,
    session_profile: Option<ToolSurfaceProfile>,
    default_profile: ToolSurfaceProfile,
) -> ToolSurfaceProfile {
    if default_profile == ToolSurfaceProfile::ReviewCredential
        || mcp_client::get_task_auth_override().is_some_and(|a| a.is_review_credential_only())
    {
        return ToolSurfaceProfile::ReviewCredential;
    }
    if default_profile == ToolSurfaceProfile::Coach {
        return ToolSurfaceProfile::Coach;
    }
    path_profile
        .or(header_profile)
        .or(session_profile)
        .unwrap_or(default_profile)
}

/// Marks an `Mcp-Session-Id` that carries a tool surface code.
const SESSION_SURFACE_MARKER: u8 = 0xc5;

fn surface_profile_code(profile: ToolSurfaceProfile) -> u8 {
    match profile {
        ToolSurfaceProfile::Default => 0,
        ToolSurfaceProfile::OpenaiAgentic => 1,
        ToolSurfaceProfile::Coach => 2,
        ToolSurfaceProfile::Studio => 3,
        ToolSurfaceProfile::ReviewCredential => 4,
    }
}

/// Mint an initialize-era `Mcp-Session-Id` that carries the session's tool
/// surface, so whichever replica serves a later request of the session needs
/// no shared state to find it. The id stays a canonical UUID (version 8, the
/// RFC 9562 custom layout): random bytes, then the marker and the code.
fn mint_mcp_session_id(profile: ToolSurfaceProfile) -> String {
    let mut bytes = *Uuid::new_v4().as_bytes();
    bytes[14] = SESSION_SURFACE_MARKER;
    bytes[15] = surface_profile_code(profile);
    uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// The tool surface an `Mcp-Session-Id` from [`mint_mcp_session_id`] carries.
/// Ids minted before the code existed (version 4) carry none.
fn surface_profile_from_session_id(session_id: &str) -> Option<ToolSurfaceProfile> {
    let id = Uuid::parse_str(session_id.trim()).ok()?;
    let bytes = id.as_bytes();
    if id.get_version_num() != 8
        || id.get_variant() != uuid::Variant::RFC4122
        || bytes[14] != SESSION_SURFACE_MARKER
    {
        return None;
    }
    [
        ToolSurfaceProfile::Default,
        ToolSurfaceProfile::OpenaiAgentic,
        ToolSurfaceProfile::Coach,
        ToolSurfaceProfile::Studio,
        ToolSurfaceProfile::ReviewCredential,
    ]
    .into_iter()
    .find(|profile| surface_profile_code(*profile) == bytes[15])
}

fn surface_profile_from_initialize_params(params: &Value) -> Option<ToolSurfaceProfile> {
    // Explicit opt-in always wins. Clients/integrations that genuinely want
    // the compact adaptive OpenAI surface either pass `tool_surface_profile`
    // in the initialize params (the agentic evals) or send the
    // `X-ContextStream-Tool-Surface-Profile` header (Copilot), which is
    // honored per-request via the config-override path in `effective_registry`.
    let explicit = params
        .get("tool_surface_profile")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<ToolSurfaceProfile>().ok());
    if explicit.is_some() {
        return explicit;
    }

    // Otherwise infer the surface ONLY from the client/provider *identity* —
    // never from the model name. A client's model (e.g. `gpt-5`, `gpt-5.5`,
    // `gpt-5-codex`) says nothing about whether its MCP transport can drive
    // the full tool surface: Codex/Fugu run gpt-5* models but are ordinary
    // full-surface clients. Previously matching the `model` field against
    // `"gpt-5"` silently narrowed Codex to the 13-tool adaptive surface,
    // hiding `search`, `memory`, `project`, etc. behind discovery meta-tools
    // so direct calls failed with "unsupported call: <tool>".
    let combined = [
        params.get("client_name").and_then(|v| v.as_str()),
        params.get("provider").and_then(|v| v.as_str()),
        params
            .get("clientInfo")
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();

    if combined.contains("chatgpt") || combined.contains("openai") || combined.contains("responses")
    {
        Some(ToolSurfaceProfile::OpenaiAgentic)
    } else {
        None
    }
}

fn apply_default_context_mode(request: &mut JsonRpcRequest, default_context_mode: Option<&str>) {
    let Some(mode) = default_context_mode
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return;
    };

    if request.method != "tools/call" {
        return;
    }

    let Some(params) = request.params.as_object_mut() else {
        return;
    };

    if params.get("name").and_then(|value| value.as_str()) != Some("context") {
        return;
    }

    if !params
        .get("arguments")
        .map(Value::is_object)
        .unwrap_or(false)
    {
        params.insert("arguments".to_string(), json!({}));
    }

    let Some(arguments) = params.get_mut("arguments").and_then(Value::as_object_mut) else {
        return;
    };

    arguments
        .entry("mode".to_string())
        .or_insert_with(|| json!(mode));
}

/// Whether the request comes from a client that runs in its vendor's cloud
/// and has no checkout of the user's folders: Google's Gemini app, whose
/// requests all carry `User-Agent: Google` and whose tool calls come from
/// sessions initialized as clientInfo `Gemini`.
fn client_without_local_checkout(headers: &HeaderMap) -> bool {
    header_str(headers, "user-agent").is_some_and(|agent| agent.trim() == "Google")
        || session_client_identity(headers).0 == mcp_types::harness::GEMINI_APP_CLIENT_NAME
}

/// A `folder_path` such a client passes to `init` names a folder on the
/// user's computer that nothing will ever index, so `init` may match it to an
/// existing project but must not create one (with "the index builds in the
/// background"). An explicit `skip_project_creation` still wins.
fn apply_cloud_client_init_defaults(request: &mut JsonRpcRequest, headers: &HeaderMap) {
    if request.method != "tools/call" || !client_without_local_checkout(headers) {
        return;
    }
    let Some(params) = request.params.as_object_mut() else {
        return;
    };
    if params.get("name").and_then(Value::as_str) != Some("init") {
        return;
    }
    if !params.get("arguments").is_some_and(Value::is_object) {
        params.insert("arguments".to_string(), json!({}));
    }
    if let Some(arguments) = params.get_mut("arguments").and_then(Value::as_object_mut) {
        arguments
            .entry("skip_project_creation".to_string())
            .or_insert(json!(true));
    }
}

/// Handle initialize request.
async fn handle_initialize(State(state): State<HttpState>) -> impl IntoResponse {
    match handle_initialize_method(&state, &serde_json::json!({})).await {
        Ok(value) => (
            StatusCode::OK,
            Json(without_off_folder_guidance("initialize", value)),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.message })),
        ),
    }
}

/// The registry is shared. Only the response to this request gets the
/// additional definitions, read alongside the other listings.
async fn with_http_listing(
    state: &HttpState,
    registry: &ToolRegistry,
    category: Option<&str>,
    tools: &mut Vec<Value>,
) {
    if registry.is_review_credential_only() {
        return;
    }
    let ((), definitions) = tokio::join!(
        with_slipstream_listing(registry, &state.client, &state.session, category, tools),
        async {
            // API definitions have no category.
            if category.is_none() && crate::server::lists_hosted_tools(registry) {
                hosted_tools::http::tools(&state.client).await
            } else {
                Arc::default()
            }
        }
    );
    for tool in definitions.iter() {
        if !registry.is_known_name(&tool.name) {
            crate::server::insert_sorted(tools, tool.list_entry());
        }
    }
}

/// Handle list tools request.
async fn handle_list_tools(
    State(state): State<HttpState>,
    Query(params): Query<ListParams>,
) -> impl IntoResponse {
    if answered_as_off_folder("tools/list") {
        return Json(off_folder_result("tools/list"));
    }
    let registry = effective_registry(&state).await;
    let mut tools = contextstream_tools_list(&registry, params.category.as_deref());
    with_http_listing(&state, &registry, params.category.as_deref(), &mut tools).await;

    Json(serde_json::json!({ "tools": tools }))
}

/// Handle tool call request.
async fn handle_call_tool(
    State(state): State<HttpState>,
    Json(request): Json<ToolRequest>,
) -> impl IntoResponse {
    let named = names_workspace(&request.input);
    let call = execute_tool(&state, &request.tool, request.input);
    in_its_scope(&state, &request.tool, named, call).await
}

/// Handle tool call by name.
async fn handle_call_tool_by_name(
    State(state): State<HttpState>,
    Path(name): Path<String>,
    Json(input): Json<Value>,
) -> impl IntoResponse {
    let named = names_workspace(&input);
    in_its_scope(&state, &name, named, execute_tool(&state, &name, input)).await
}

fn observed_rest_tool_response(
    status: StatusCode,
    payload: Value,
    observation: &mcp_tools::wire_tokens::WireTokenObservation,
) -> Response {
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        mcp_tools::wire_tokens::observe_final_wire_bytes(
            &bytes,
            observation,
            "mcp_http_rest_final_response",
        );
    }
    (status, Json(payload)).into_response()
}

/// A definition only selects the route. The API decides each call with
/// this request's credential and the arguments exactly as sent.
async fn call_api_tool(
    state: &HttpState,
    registry: &ToolRegistry,
    name: &str,
    arguments: &Value,
) -> Option<Value> {
    if registry.is_known_name(name) || !crate::server::lists_hosted_tools(registry) {
        return None;
    }
    let tools = hosted_tools::http::tools(&state.client).await;
    let tool = tools.iter().find(|tool| tool.name == name)?;
    // Only a resolved call needs the session. A miss ends with the list.
    restore_scope(&state.session).await;
    let mut params = json!({"name": name, "arguments": arguments});
    let _ =
        mcp_tools::domains::progress::sign_of_life(&state.client, &state.session, &params).await;
    let result = Box::pin(hosted_tools::run(
        &state.client,
        &state.session,
        tool,
        params["arguments"].take(),
    ))
    .await;
    // Both routes carry the API's structuredContent and the definition's title.
    Some(tool_result_response_with_title(
        result,
        tool.title.as_deref(),
        Some(crate::server::contextstream_call_icon(name)),
    ))
}

/// Execute a tool and return the response.
async fn execute_tool(state: &HttpState, name: &str, input: Value) -> Response {
    if answered_as_off_folder("tools/call") {
        return (StatusCode::FORBIDDEN, Json(off_folder_result("tools/call"))).into_response();
    }
    let registry = effective_registry(state).await;
    let wire_observation = mcp_tools::wire_tokens::WireTokenObservation::default();
    let review_cred_only = registry.is_review_credential_only();

    if registry.is_router_mode() && !registry.is_coach_surface() && !review_cred_only {
        match name {
            "operations" => {
                return (
                    StatusCode::OK,
                    Json(router_operations_response(registry.as_ref(), &input)),
                )
                    .into_response();
            }
            "execute_operation" => {
                let context = mcp_tools::wire_tokens::WireResponseContext::http_rest(None, None)
                    .with_observation(wire_observation.clone());
                let payload = mcp_tools::wire_tokens::run_with_wire_response_context(
                    context,
                    router_execute_response(
                        registry.as_ref(),
                        &input,
                        &state.telemetry,
                        registry.tool_surface_profile(),
                    ),
                )
                .await;
                return observed_rest_tool_response(StatusCode::OK, payload, &wire_observation);
            }
            "batch_operations" => {
                return (
                    StatusCode::OK,
                    Json(
                        batch_operations_response(
                            registry.as_ref(),
                            &input,
                            &state.telemetry,
                            registry.tool_surface_profile(),
                        )
                        .await,
                    ),
                )
                    .into_response();
            }
            _ => {}
        }
    }

    if registry.is_openai_agentic_surface() && !review_cred_only {
        match name {
            "tool_search" => {
                return (
                    StatusCode::OK,
                    Json(
                        tool_search_response(
                            registry.as_ref(),
                            &input,
                            &state.telemetry,
                            registry.tool_surface_profile(),
                        )
                        .await,
                    ),
                )
                    .into_response();
            }
            "execute_operation" => {
                let context = mcp_tools::wire_tokens::WireResponseContext::http_rest(None, None)
                    .with_observation(wire_observation.clone());
                let payload = mcp_tools::wire_tokens::run_with_wire_response_context(
                    context,
                    router_execute_response(
                        registry.as_ref(),
                        &input,
                        &state.telemetry,
                        registry.tool_surface_profile(),
                    ),
                )
                .await;
                return observed_rest_tool_response(StatusCode::OK, payload, &wire_observation);
            }
            "batch_operations" => {
                return (
                    StatusCode::OK,
                    Json(
                        batch_operations_response(
                            registry.as_ref(),
                            &input,
                            &state.telemetry,
                            registry.tool_surface_profile(),
                        )
                        .await,
                    ),
                )
                    .into_response();
            }
            _ => {}
        }

        if registry.get(name).is_none() && registry.get_operation(name).is_some() {
            state
                .telemetry
                .emit_hidden_direct_call_blocked(
                    registry.tool_surface_profile(),
                    name,
                    AgenticTelemetryInput::from_arguments(&input),
                )
                .await;
            return (
                StatusCode::BAD_REQUEST,
                Json(tool_error_response(format!(
                    "[ERROR] '{}' is hidden on the adaptive surface. Call tool_search(query=\"...\") first, then execute_operation(name=\"{}\", arguments={{...}}).",
                    name, name
                ))),
            )
                .into_response();
        }
    }

    if let Some(payload) = call_api_tool(state, &registry, name, &input).await {
        return observed_rest_tool_response(StatusCode::OK, payload, &wire_observation);
    }

    let call_title = registry.get(name).map(|tool| {
        crate::server::contextstream_call_title(
            &tool.metadata.name,
            &tool.metadata.title,
            tool.metadata.annotations.read_only,
            &input,
        )
    });
    let call_icon = crate::server::contextstream_call_icon(name);

    let wire_context = mcp_tools::wire_tokens::WireResponseContext::http_rest(
        call_title.clone(),
        Some(call_icon.to_string()),
    )
    .with_observation(wire_observation.clone());
    let outcome = mcp_tools::wire_tokens::run_with_wire_response_context(
        wire_context,
        registry.execute(name, input),
    )
    .await;

    match outcome {
        Ok(result) => {
            let payload = rest_tool_result_response_with_title(
                result,
                call_title.as_deref(),
                Some(call_icon),
            );
            observed_rest_tool_response(StatusCode::OK, payload, &wire_observation)
        }
        Err(err) => {
            if err.is_non_blocking_parser_error() {
                debug!(
                    error = %err,
                    "suppressed non-blocking ParserError in HTTP tool response"
                );
            }
            let payload = tool_error_response_with_title(
                format!("Error: {}", err.user_facing_message()),
                call_title.as_deref(),
                Some(call_icon),
            );
            observed_rest_tool_response(StatusCode::BAD_REQUEST, payload, &wire_observation)
        }
    }
}

/// SSE handler for streaming responses.
async fn handle_sse(
    State(_state): State<HttpState>,
) -> Sse<impl Stream<Item = Result<axum::response::sse::Event, Infallible>>> {
    let stream = stream::unfold(0, |count| async move {
        if count >= 10 {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let event = axum::response::sse::Event::default()
            .data(format!("heartbeat {}", count))
            .event("ping");
        Some((Ok(event), count + 1))
    });

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

// ============================================================================
// Internal Methods
// ============================================================================

async fn effective_config(state: &HttpState) -> Config {
    state.client.config().await
}

fn toolset_cache_label(toolset: Toolset) -> &'static str {
    match toolset {
        Toolset::Light => "light",
        Toolset::Standard => "standard",
        Toolset::Complete => "complete",
        Toolset::Lean => "lean",
    }
}

async fn tools_list_cache_key(state: &HttpState, registry: &ToolRegistry) -> String {
    let mut config = effective_config(state).await;
    config.tool_surface_profile = registry.tool_surface_profile();

    // The registry's own tool names are part of the key: a per-request registry
    // (a config override, the stateless transport) must never be served another
    // registry's cached list, nor fill the shared registry's entry.
    let mut names = registry.names();
    names.sort_unstable();
    format!(
        "toolset={}|progressive={}|router={}|consolidated={}|tools={}|surface={}",
        toolset_cache_label(config.toolset),
        config.progressive_mode,
        config.router_mode,
        config.consolidated_mode,
        names.join(","),
        config.tool_surface_profile.as_str()
    )
}

fn apply_review_credential_config_isolation(config: &mut Config) {
    config.tool_surface_profile = ToolSurfaceProfile::ReviewCredential;
    config.capsule_enabled = true;
    config.router_mode = false;
    config.progressive_mode = false;
    config.consolidated_mode = true;
    config.transcripts_enabled = false;
    config.hook_transcripts_enabled = false;
    config.context_pack_enabled = false;
}

/// The registry for these settings, ready since the first request that asked
/// for its kind.
fn ready_registry(state: &HttpState, config: &Config) -> Arc<ToolRegistry> {
    state.ready_registries.get(config, || {
        build_registry(config, state.client.clone(), state.session.clone())
    })
}

async fn effective_registry(state: &HttpState) -> Arc<ToolRegistry> {
    let review_cred_only = mcp_client::get_task_auth_override()
        .is_some_and(|a| a.is_review_credential_only())
        || mcp_client::get_task_tool_surface_profile()
            == Some(ToolSurfaceProfile::ReviewCredential);
    if review_cred_only {
        let mut config = effective_config(state).await;
        apply_review_credential_config_isolation(&mut config);
        return ready_registry(state, &config);
    }

    let Some(override_config) = get_task_config_override() else {
        return state.registry.clone();
    };

    if !override_config.affects_tool_registry() {
        return state.registry.clone();
    }

    let config = effective_config(state).await;
    ready_registry(state, &config)
}

/// The tool surface of a request of the stateless protocol, from the request's
/// own configuration. It never is `state.registry`, so a surface set on that
/// one does not reach these requests.
async fn stateless_request_registry(
    state: &HttpState,
    force_full_surface: bool,
) -> Arc<ToolRegistry> {
    let mut config = effective_config(state).await;
    let review_cred_only = mcp_client::get_task_auth_override()
        .is_some_and(|a| a.is_review_credential_only())
        || mcp_client::get_task_tool_surface_profile()
            == Some(ToolSurfaceProfile::ReviewCredential)
        || config.is_review_credential_only();
    if review_cred_only {
        apply_review_credential_config_isolation(&mut config);
    } else if force_full_surface {
        config.tool_surface_profile = ToolSurfaceProfile::Default;
    }
    ready_registry(state, &config)
}

fn tool_result_response(result: mcp_types::tool::ToolResult) -> Value {
    let context = mcp_tools::wire_tokens::current_wire_response_context();
    mcp_tools::wire_tokens::tool_result_payload(&result, &context)
}

fn tool_result_response_with_title(
    result: mcp_types::tool::ToolResult,
    call_title: Option<&str>,
    icon: Option<&str>,
) -> Value {
    let context = mcp_tools::wire_tokens::WireResponseContext::http_jsonrpc(
        None,
        call_title.map(str::to_string),
        icon.map(str::to_string),
    );
    mcp_tools::wire_tokens::tool_result_payload(&result, &context)
}

fn rest_tool_result_response_with_title(
    result: mcp_types::tool::ToolResult,
    call_title: Option<&str>,
    icon: Option<&str>,
) -> Value {
    let context = mcp_tools::wire_tokens::WireResponseContext::http_rest(
        call_title.map(str::to_string),
        icon.map(str::to_string),
    );
    mcp_tools::wire_tokens::tool_result_payload(&result, &context)
}

fn tool_error_response(message: String) -> Value {
    tool_error_response_with_title(message, None, None)
}

fn tool_error_response_with_title(
    message: String,
    call_title: Option<&str>,
    icon: Option<&str>,
) -> Value {
    let mut response = serde_json::json!({
        "content": [{
            "type": "text",
            "text": message
        }],
        "isError": true
    });
    inject_call_title(&mut response, call_title, icon);
    response
}

fn inject_call_title(response: &mut Value, call_title: Option<&str>, icon: Option<&str>) {
    let Some(title) = call_title else { return };
    if let Some(obj) = response.as_object_mut() {
        obj.insert("title".to_string(), Value::String(title.to_string()));
        let mut meta = serde_json::Map::new();
        meta.insert("title".to_string(), Value::String(title.to_string()));
        if let Some(icon) = icon {
            meta.insert("icon".to_string(), Value::String(icon.to_string()));
        }
        obj.insert(
            "_meta".to_string(),
            serde_json::json!({ "contextstream": Value::Object(meta) }),
        );
    }
}

fn router_operations_response(registry: &ToolRegistry, arguments: &Value) -> Value {
    let category = arguments.get("category").and_then(|c| c.as_str());
    let format = arguments
        .get("format")
        .and_then(|f| f.as_str())
        .unwrap_or("grouped");

    let operations = registry.list_operations();
    let filtered: Vec<_> = operations
        .iter()
        .filter(|op| {
            if let Some(cat) = category {
                op.metadata.category.as_str().to_lowercase() == cat.to_lowercase()
            } else {
                true
            }
        })
        .collect();

    let payload = match format {
        "minimal" => {
            let names: Vec<&str> = filtered
                .iter()
                .map(|op| op.metadata.name.as_str())
                .collect();
            serde_json::json!({
                "operations": names,
                "count": names.len()
            })
        }
        "full" => {
            let ops: Vec<Value> = filtered
                .iter()
                .map(|op| {
                    serde_json::json!({
                        "name": op.metadata.name,
                        "description": op.metadata.description,
                        "category": op.metadata.category.as_str(),
                        "inputSchema": op.input_schema
                    })
                })
                .collect();
            serde_json::json!({
                "operations": ops,
                "count": ops.len()
            })
        }
        _ => {
            let mut groups: std::collections::HashMap<String, Vec<Value>> =
                std::collections::HashMap::new();

            for op in &filtered {
                let cat = op.metadata.category.as_str().to_string();
                groups.entry(cat).or_default().push(serde_json::json!({
                    "name": op.metadata.name,
                    "description": op.metadata.description
                }));
            }

            serde_json::json!({
                "operations": groups,
                "count": filtered.len()
            })
        }
    };

    let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
    let mut response = serde_json::json!({
        "content": [{
            "type": "text",
            "text": text
        }],
        "isError": false
    });

    if mcp_types::tool::structured_content_enabled() {
        if let Some(obj) = response.as_object_mut() {
            obj.insert("structured".to_string(), payload);
        }
    }

    response
}

async fn tool_search_response(
    registry: &ToolRegistry,
    arguments: &Value,
    telemetry: &AgenticTelemetry,
    surface_profile: ToolSurfaceProfile,
) -> Value {
    let started = Instant::now();
    let telemetry_input = AgenticTelemetryInput::from_arguments(arguments);
    let query = match arguments.get("query").and_then(|q| q.as_str()) {
        Some(query) if !query.trim().is_empty() => query.trim(),
        _ => {
            return tool_error_response("[ERROR] Missing 'query' parameter".to_string());
        }
    };

    let category = arguments.get("category").and_then(|c| c.as_str());
    let limit = arguments
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(8);

    let matches = registry.search_catalog(query, category, limit);
    telemetry
        .emit_tool_search(
            surface_profile,
            query,
            matches.len(),
            started.elapsed(),
            telemetry_input,
        )
        .await;
    tool_result_response(mcp_types::tool::ToolResult::with_structured(
        format!(
            "Found {} matching tools/operations for '{}'.",
            matches.len(),
            query
        ),
        serde_json::json!({
            "query": query,
            "count": matches.len(),
            "matches": matches
        }),
    ))
}

async fn batch_operations_response(
    registry: &ToolRegistry,
    arguments: &Value,
    telemetry: &AgenticTelemetry,
    surface_profile: ToolSurfaceProfile,
) -> Value {
    let started = Instant::now();
    let telemetry_input = AgenticTelemetryInput::from_arguments(arguments);
    let operations = match arguments.get("operations").and_then(|ops| ops.as_array()) {
        Some(ops) if !ops.is_empty() => ops,
        _ => return tool_error_response("[ERROR] Missing or empty 'operations' array".to_string()),
    };

    if let Some(name) = crate::server::batch_operation_requiring_direct_wire_accounting(arguments) {
        let metric_operation = match name {
            "context" => "context",
            _ => "search",
        };
        metrics::counter!(
            "mcp_wire_tokenizer_batch_rejected_total",
            "transport" => "http",
            "operation" => metric_operation,
        )
        .increment(1);
        return tool_error_response(crate::server::batch_wire_accounting_rejection_message(name));
    }

    let mut results = Vec::with_capacity(operations.len());
    let mut operation_names = Vec::with_capacity(operations.len());
    for op in operations {
        let Some(name) = op.get("name").and_then(|v| v.as_str()) else {
            return tool_error_response("[ERROR] Each operation requires a 'name'".to_string());
        };
        operation_names.push(name.to_string());
        let args = op
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        if let Some(tool) = registry.get(name) {
            if !tool.metadata.annotations.read_only || tool.metadata.annotations.destructive {
                return tool_error_response(format!(
                    "[ERROR] '{}' is not eligible for batch_operations because it is not read-only.",
                    name
                ));
            }
            match tool.handler.execute(args).await {
                Ok(result) => results.push(serde_json::json!({
                    "name": name,
                    "call_mode": "direct",
                    "result": result
                })),
                Err(err) => {
                    telemetry
                        .emit_batch_operations(
                            surface_profile,
                            &operation_names,
                            started.elapsed(),
                            results.len(),
                            telemetry_input.clone(),
                        )
                        .await;
                    if err.is_non_blocking_parser_error() {
                        debug!(
                            error = %err,
                            "suppressed non-blocking ParserError in HTTP batch response"
                        );
                    }
                    return tool_error_response(format!(
                        "[ERROR] {} failed: {}",
                        name,
                        err.user_facing_message()
                    ));
                }
            }
        } else if let Some(operation) = registry.get_operation(name) {
            if !operation.metadata.annotations.read_only
                || operation.metadata.annotations.destructive
            {
                return tool_error_response(format!(
                    "[ERROR] '{}' is not eligible for batch_operations because it is not read-only.",
                    name
                ));
            }
            match registry.execute_operation(name, args).await {
                Ok(result) => results.push(serde_json::json!({
                    "name": name,
                    "call_mode": "execute_operation",
                    "result": result
                })),
                Err(err) => {
                    telemetry
                        .emit_batch_operations(
                            surface_profile,
                            &operation_names,
                            started.elapsed(),
                            results.len(),
                            telemetry_input.clone(),
                        )
                        .await;
                    if err.is_non_blocking_parser_error() {
                        debug!(
                            error = %err,
                            "suppressed non-blocking ParserError in HTTP batch response"
                        );
                    }
                    return tool_error_response(format!(
                        "[ERROR] {} failed: {}",
                        name,
                        err.user_facing_message()
                    ));
                }
            }
        } else {
            return tool_error_response(format!("[ERROR] Unknown tool or operation: {}", name));
        }
    }

    telemetry
        .emit_batch_operations(
            surface_profile,
            &operation_names,
            started.elapsed(),
            results.len(),
            telemetry_input,
        )
        .await;
    tool_result_response(mcp_types::tool::ToolResult::with_structured(
        format!("Executed {} batched read-only operations.", results.len()),
        serde_json::json!({
            "count": results.len(),
            "results": results
        }),
    ))
}

async fn router_execute_response(
    registry: &ToolRegistry,
    arguments: &Value,
    telemetry: &AgenticTelemetry,
    surface_profile: ToolSurfaceProfile,
) -> Value {
    let started = Instant::now();
    let telemetry_input = AgenticTelemetryInput::from_arguments(arguments);
    let op_name = match arguments.get("name").and_then(|n| n.as_str()) {
        Some(name) => name,
        None => {
            return tool_error_response("[ERROR] Missing 'name' parameter".to_string());
        }
    };

    let op_args = arguments
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    let query = op_args
        .get("query")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    match registry.execute_operation(op_name, op_args).await {
        Ok(result) => {
            telemetry
                .emit_managed_tool_readiness(op_name, &result)
                .await;
            telemetry
                .emit_execute_operation(
                    surface_profile,
                    op_name,
                    query.as_deref(),
                    started.elapsed(),
                    Some(&result),
                    telemetry_input,
                )
                .await;
            tool_result_response(result)
        }
        Err(err) => {
            telemetry
                .emit_execute_operation(
                    surface_profile,
                    op_name,
                    query.as_deref(),
                    started.elapsed(),
                    None,
                    telemetry_input,
                )
                .await;
            if err.is_non_blocking_parser_error() {
                debug!(
                    error = %err,
                    "suppressed non-blocking ParserError in HTTP execute_operation response"
                );
            }
            tool_error_response(format!("[ERROR] {}", err.user_facing_message()))
        }
    }
}

/// Log a client's self-reported `clientInfo.name` when no harness alias
/// matches it, so aliases for new clients come from real hosted traffic (see
/// `HarnessId::from_client_hint`). Only a short, printable form of the name and
/// version is logged, and neither is used for authorization.
fn log_unrecognized_client(params: &Value) {
    if let Some((name, version)) = unrecognized_client_identity(params) {
        info!(
            target: "contextstream::client_identity",
            client_info_name = %name,
            client_info_version = %version,
            "unrecognized MCP client"
        );
    }
}

/// The loggable `(name, version)` of a client no harness alias recognizes.
fn unrecognized_client_identity(params: &Value) -> Option<(String, String)> {
    let client = params
        .get("clientInfo")
        .or_else(|| params.get("client_info"))?;
    let name = client.get("name").and_then(Value::as_str)?;
    if HarnessId::from_client_hint(name).is_some() {
        return None;
    }
    let name = loggable_client_token(name)?;
    let version = client
        .get("version")
        .and_then(Value::as_str)
        .and_then(loggable_client_token)
        .unwrap_or_default();
    Some((name, version))
}

/// At most 64 characters from a small printable set, or `None` when nothing
/// usable remains.
fn loggable_client_token(raw: &str) -> Option<String> {
    let token: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '/' | '+'))
        .take(64)
        .collect();
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// `clientInfo` (name, version) of recent MCP sessions, kept only so a failed
/// tool call can be logged with the client that sent it. Never used for
/// authorization. Bounded: cleared when it reaches [`SESSION_CLIENTS_MAX`].
static SESSION_CLIENTS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, (String, String)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
const SESSION_CLIENTS_MAX: usize = 10_000;

/// The loggable `(name, version)` of any client, `("unknown", "")` when absent.
fn loggable_client_identity(params: &Value) -> (String, String) {
    let client = params
        .get("clientInfo")
        .or_else(|| params.get("client_info"));
    let field = |key: &str| {
        client
            .and_then(|c| c.get(key))
            .and_then(Value::as_str)
            .and_then(loggable_client_token)
    };
    (
        field("name").unwrap_or_else(|| "unknown".to_string()),
        field("version").unwrap_or_default(),
    )
}

fn remember_session_client(session_id: &str, params: &Value) {
    let identity = loggable_client_identity(params);
    if let Ok(mut clients) = SESSION_CLIENTS.lock() {
        if clients.len() >= SESSION_CLIENTS_MAX {
            clients.clear();
        }
        clients.insert(session_id.to_string(), identity);
    }
}

fn session_client_identity(headers: &HeaderMap) -> (String, String) {
    header_str(headers, "mcp-session-id")
        .and_then(|id| SESSION_CLIENTS.lock().ok()?.get(id).cloned())
        .unwrap_or_else(|| ("unknown".to_string(), String::new()))
}

/// The client's own name for one tool call, for the tools that say which
/// client an agent runs in (`progress`): what a stateless request carries in
/// its `_meta`, else what this session's `initialize` said on this replica.
/// Display data only; never used for authorization.
fn tool_call_client_name(headers: &HeaderMap, params: &Value) -> Option<String> {
    mcp_tools::client_identity::client_name_from_params(params).or_else(|| {
        let (name, _) = session_client_identity(headers);
        (name != "unknown").then_some(name)
    })
}

tokio::task_local! {
    /// The class of the error a tool call was answered with, set where the
    /// error becomes the answer: a JSON-RPC error or an `isError` result
    /// (#490).
    static TOOL_CALL_ERROR_CLASS: std::cell::RefCell<Option<NotedError>>;
}

/// What [`TOOL_CALL_ERROR_CLASS`] holds: the class, and for an `isError`
/// result that says what it is, the argument it is about
/// (`mcp_tools::registry::error_result_class`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct NotedError {
    class: String,
    argument: Option<String>,
}

/// The class, and the argument, of a failure a tool answered with an
/// `isError` result, where that result says what it is: without them it was
/// counted as a bare `tool_result`.
fn note_error_result_class(result: &mcp_types::tool::ToolResult) {
    let Some((class, argument)) = mcp_tools::registry::error_result_class(result) else {
        return;
    };
    let _ = TOOL_CALL_ERROR_CLASS.try_with(|slot| {
        *slot.borrow_mut() = Some(NotedError {
            class: class.to_string(),
            argument,
        });
    });
}

/// The class of a tool's error: its reason when the tool gave one, else from
/// its text (#490).
fn typed_tool_error_class(err: &mcp_types::Error) -> String {
    // Billing and credential refusals carry free text that matched no prefix
    // and read as "other" (a past-due subscriber's refusals, 2026-11-01).
    match err {
        mcp_types::Error::PaymentRequired { .. } => return "payment_required".to_string(),
        mcp_types::Error::InsufficientCredits { .. } => return "credits_exhausted".to_string(),
        mcp_types::Error::MissingCredentials => return "missing_credentials".to_string(),
        _ => {}
    }
    match err.validation_reason() {
        Some(reason) => format!("validation:{}", reason.as_str()),
        None => tool_error_class(&err.to_string()),
    }
}

/// A fixed name for why the API refused a request, from the wording of its
/// handlers' common 4xx answers (contextstream-api: project_sources,
/// handoffs, capsules, text_field). Only the name is reported, never the text,
/// which can quote values. Every API 400 was a bare `http:400` on the
/// dashboard, so why was nowhere (ctxadmin, 2026-12-04, ticket 24212726).
fn api_refusal_reason(said: &str) -> Option<&'static str> {
    let said = said.trim();
    const REPOSITORY_LINK: [&str; 5] = [
        "Repository access could not be verified",
        "has no git repository",
        "github_full_name",
        "Cannot parse GitHub URL",
        "selected project source uses a different provider",
    ];
    if REPOSITORY_LINK
        .iter()
        .any(|fragment| said.contains(fragment))
    {
        Some("repository_link")
    } else if said.contains(" must be a member of the workspace") {
        Some("not_a_member")
    } else if said.contains(" cannot be combined with ") {
        Some("conflicting_arguments")
    } else if said.starts_with("Invalid `") && said.contains("Allowed:") {
        Some("invalid_value")
    } else if said.contains(" must not be empty") {
        Some("missing_argument")
    } else if said.starts_with("Could not parse ") && said.contains(" request") {
        Some("schema_mismatch")
    } else {
        None
    }
}

/// A short class for a failed tool call's error, from its message prefix
/// (`mcp_types::Error`'s display forms). Classes carry no argument values.
fn tool_error_class(message: &str) -> String {
    let m = message.trim_start();
    if let Some(rest) = m.strip_prefix("Validation error: ") {
        let sub = if rest.contains("do not match the tool's input schema") {
            "schema_mismatch"
        } else if rest.starts_with("invalid type") {
            "invalid_type"
        } else if rest.starts_with("missing field") {
            "missing_field"
        } else if rest.starts_with("unknown variant") || rest.starts_with("invalid value") {
            "invalid_value"
        } else if rest.starts_with("repository_url") {
            "repository_url"
        } else if rest.starts_with(mcp_tools::domains::search::EXHAUSTIVE_NEEDS_PROJECT) {
            "scope_required"
        } else if rest.contains("Project not found for current context") {
            "scope_unresolved"
        } else if rest.contains("needs an action") {
            "missing_action"
        } else if rest.contains("only reads (actions:")
            || rest.contains(" has no action ")
            || rest.contains(" has no `")
            || rest.starts_with("Unknown action")
        {
            "unknown_action"
        } else if rest.starts_with("Unknown entity kind") || rest.starts_with("Unknown kind") {
            "unknown_kind"
        } else if rest.starts_with("No ") && rest.contains(" found matching ") {
            "reference_not_found"
        } else if rest.contains("can't be negative") {
            "out_of_range"
        } else if rest.contains("target_project") {
            "scope_unresolved"
        } else if rest.contains(" is invalid; use one of") {
            "invalid_value"
        } else if rest.contains(" is required") {
            "missing_argument"
        } else {
            "other"
        };
        return format!("validation:{sub}");
    }
    if let Some(rest) = m.strip_prefix("HTTP error (") {
        let status: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !status.is_empty() {
            let said = rest[status.len()..].trim_start_matches("): ");
            return match api_refusal_reason(said) {
                Some(reason) if status.starts_with('4') => format!("http:{status}:{reason}"),
                _ => format!("http:{status}"),
            };
        }
    }
    for (prefix, class) in [
        ("Network error", "network"),
        ("Configuration error", "configuration"),
        ("Tool error", "tool"),
        ("Serialization error", "serialization"),
        ("Invalid UUID", "invalid_uuid"),
        ("IO error", "io"),
        ("Rate limited", "rate_limited"),
        ("Payment required", "payment_required"),
        ("Missing credentials", "missing_credentials"),
        ("Feature not available", "feature_unavailable"),
        ("Integration not connected", "integration_not_connected"),
        ("Request cancelled", "cancelled"),
        ("Request timeout", "timeout"),
        ("Missing 'name'", "missing_tool_name"),
        ("Unknown tool", "unknown_tool"),
    ] {
        if m.starts_with(prefix) {
            return class.to_string();
        }
    }
    "other".to_string()
}

/// Log a failed tools/call: tool, JSON-RPC code, error class and client.
/// Argument values and the error text (which can quote them) are never logged.
/// One info line per tools/call with its timing. Labels only: tool name,
/// bounded action, outcome, API attempt count and summed API time, client.
fn log_tool_call_timing(
    headers: &HeaderMap,
    tool: &str,
    action: &str,
    elapsed: std::time::Duration,
    ok: bool,
    api_calls: mcp_client::ApiCallStats,
) {
    let (client_name, _) = session_client_identity(headers);
    let tool = loggable_client_token(tool).unwrap_or_else(|| "unknown".to_string());
    info!(
        target: "contextstream::tool_timing",
        tool = %tool,
        action = action,
        duration_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
        outcome = if ok { "ok" } else { "error" },
        api_calls = api_calls.calls,
        api_ms_sum = api_calls.elapsed_ms_sum,
        client_name = %client_name,
        "tool call timing"
    );
}

/// The `tool_call` telemetry event's metadata: tool, action, outcome and
/// total, the API traffic the call made, where its time went when the tool
/// recorded stages (`mcp_client::stage_timings`: labels and numbers only), and
/// why it failed, as a short class and the JSON-RPC code, never the message,
/// which can quote the caller's arguments. A customer's failed search carried
/// only {"outcome":"error"} (2026-10-30).
fn tool_call_signal_payload(
    name: &str,
    action: &str,
    elapsed_ms: u64,
    api_calls: mcp_client::ApiCallStats,
    stages: serde_json::Map<String, Value>,
    failure: Option<&ToolCallFailure>,
    failure_argument: Option<&str>,
) -> Value {
    let mut payload = serde_json::json!({
        "tool_name": name,
        "action": action,
        "outcome": if failure.is_none() { "ok" } else { "error" },
        "duration_ms": elapsed_ms,
        "api_calls": api_calls.calls,
        "api_ms_sum": api_calls.elapsed_ms_sum,
    });
    if !stages.is_empty() {
        payload["stages"] = Value::Object(stages);
    }
    if let Some(failure) = failure {
        payload["error_class"] = Value::String(failure.class.clone());
        if let Some(code) = failure.code {
            payload["error_code"] = Value::from(code);
        }
        if let Some(argument) = failure_argument {
            payload["error_argument"] = Value::String(argument.to_string());
        }
    }
    payload
}

/// Why a tools/call failed: its class, and the JSON-RPC code when it was
/// answered with an error rather than an `isError` result (#490).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolCallFailure {
    class: String,
    code: Option<i32>,
}

/// The failure a tools/call was answered with, if any. `typed_class` is the
/// class set where the tool's error became the answer; without it a JSON-RPC
/// error is classed by its text and an `isError` result is `tool_result`.
fn tool_call_failure(
    result: &Result<Value, JsonRpcError>,
    typed_class: Option<&str>,
) -> Option<ToolCallFailure> {
    match result {
        Err(error) => Some(ToolCallFailure {
            class: typed_class
                .map(str::to_string)
                .unwrap_or_else(|| tool_error_class(&error.message)),
            code: Some(error.code),
        }),
        Ok(answer) if answer.get("isError").and_then(Value::as_bool) == Some(true) => {
            Some(ToolCallFailure {
                class: typed_class
                    .map(str::to_string)
                    .unwrap_or_else(|| "tool_result".to_string()),
                code: None,
            })
        }
        Ok(_) => None,
    }
}

/// The text a failed call was answered with: the JSON-RPC error's message, or
/// an `isError` result's first text. Read in-process for the argument it names;
/// never logged or sent.
fn tool_call_failure_text(result: &Result<Value, JsonRpcError>) -> Option<String> {
    match result {
        Err(error) => Some(error.message.clone()),
        Ok(answer) => answer
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// A name that is no tool's (`known`) is the caller's own text: it is logged
/// in its short form and never becomes a metric label, which is kept for the
/// life of the process and shown to whoever may read `/metrics`.
fn log_failed_tool_call(
    headers: &HeaderMap,
    tool: &str,
    known: bool,
    action: &str,
    argument: Option<&str>,
    failure: &ToolCallFailure,
) {
    let class = failure.class.clone();
    let (client_name, client_version) = session_client_identity(headers);
    let tool = loggable_client_token(tool).unwrap_or_else(|| "unknown".to_string());
    metrics::counter!(
        "mcp_tool_call_errors_total",
        "tool" => if known { tool.clone() } else { "unknown".to_string() },
        "class" => class.clone(),
    )
    .increment(1);
    warn!(
        target: "contextstream::tool_errors",
        tool = %tool,
        action = action,
        argument = argument.unwrap_or(""),
        error_code = ?failure.code,
        error_class = %class,
        client_name = %client_name,
        client_version = %client_version,
        "tool call failed"
    );
}

/// How long the hosted gateway keeps the API's answer about one API key at
/// `initialize`, so reconnects do not each cost an API call.
const INITIALIZE_KEY_ACCEPTED_TTL: Duration = Duration::from_secs(600);
const INITIALIZE_KEY_REFUSED_TTL: Duration = Duration::from_secs(60);
const INITIALIZE_KEY_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
const INITIALIZE_KEY_CACHE_LIMIT: usize = 10_000;
const INITIALIZE_KEY_REFUSED_MESSAGE: &str =
    "ContextStream did not accept the API key sent with this \
    connection (invalid, expired or revoked). Save a valid key with `contextstream-mcp setup` and \
    restart the editor, or update the X-ContextStream-API-Key header in the editor's MCP config.";
const INITIALIZE_TOKEN_REFUSED_MESSAGE: &str =
    "ContextStream did not accept the access token sent with this \
    connection (invalid or expired). Reconnect to sign in again, or use an API key from \
    `contextstream-mcp setup`.";

/// How long the API is not asked again whose a session's token is, after it
/// could not say.
const ACCOUNT_CHECK_RETRY: Duration = Duration::from_secs(5);

/// What the API said of a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Accepted, as this account's when the API named one.
    Accepted(Option<Uuid>),
    Refused,
    /// It could not say.
    Unsure,
}

type Verdicts = HashMap<String, (Verdict, Instant)>;

/// Hashed caller identity -> (what the API said, when it answered).
fn initialize_key_verdicts() -> std::sync::MutexGuard<'static, Verdicts> {
    static VERDICTS: std::sync::OnceLock<std::sync::Mutex<Verdicts>> = std::sync::OnceLock::new();
    VERDICTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

fn remembered_verdict(identity: &str) -> Option<(Verdict, Instant)> {
    initialize_key_verdicts().get(identity).copied()
}

fn remember_verdict(identity: String, verdict: Verdict, at: Instant) {
    let mut verdicts = initialize_key_verdicts();
    let accepted = |verdict: &Verdict| matches!(verdict, Verdict::Accepted(_));
    // Not being told is no news about a credential the API did accept.
    if verdict == Verdict::Unsure
        && verdicts
            .get(&identity)
            .is_some_and(|(known, _)| accepted(known))
    {
        return;
    }
    if verdicts.len() >= INITIALIZE_KEY_CACHE_LIMIT {
        // The others go first: anyone can make those.
        verdicts.retain(|_, (verdict, _)| accepted(verdict));
        if verdicts.len() >= INITIALIZE_KEY_CACHE_LIMIT {
            verdicts.clear();
        }
    }
    verdicts.insert(identity, (verdict, at));
}

/// What the hosted gateway knows of the credential a request came with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialStanding {
    Accepted,
    /// Refused with a definite 401, and what to tell the client.
    Refused(&'static str),
    /// The API could not say, or was not asked (a review credential).
    Unknown,
}

/// On the hosted gateway (`require_auth`), an `initialize` or a stateless
/// request whose credential the API refuses with a definite 401 fails, so an
/// editor does not report a connection whose every tool call would fail
/// (#252, #303). A bearer token is checked the same way unless the gateway
/// verified it itself (it has the JWT secret). An unreachable, slow or failing
/// API lets the request through. The API is asked with this request's own
/// credentials (`credential_verdict`), and its verdict is remembered per
/// credential.
async fn credential_standing(state: &HttpState, headers: &HeaderMap) -> CredentialStanding {
    if !state.require_auth {
        return CredentialStanding::Accepted;
    }
    let Some(auth) = extract_auth_override(headers) else {
        return CredentialStanding::Unknown;
    };
    if auth.is_review_credential_only() {
        return CredentialStanding::Unknown;
    }
    let refusal = match (auth.jwt.as_deref(), auth.api_key.as_deref()) {
        (Some(_), _) if state.jwt_secret.is_some() => return CredentialStanding::Accepted,
        (Some(_), _) => INITIALIZE_TOKEN_REFUSED_MESSAGE,
        (None, Some(_)) => INITIALIZE_KEY_REFUSED_MESSAGE,
        (None, None) => return CredentialStanding::Unknown,
    };
    match credential_verdict(state, auth).await {
        Some(true) => CredentialStanding::Accepted,
        Some(false) => CredentialStanding::Refused(refusal),
        None => CredentialStanding::Unknown,
    }
}

/// Whether this process already saw the credential accepted, however long
/// ago: it says who gets a slot first, never what a request may do. Nothing is
/// asked.
fn credential_seen_accepted(state: &HttpState, headers: &HeaderMap) -> bool {
    if !state.require_auth {
        return true;
    }
    let Some(auth) = extract_auth_override(headers) else {
        return false;
    };
    // The middleware verified a token it has the secret for.
    if auth.jwt.is_some() && state.jwt_secret.is_some() {
        return true;
    }
    verdict_identity(&auth)
        .and_then(|identity| remembered_verdict(&identity))
        .is_some_and(|(verdict, _)| matches!(verdict, Verdict::Accepted(_)))
}

/// The account the API named for the bearer token `auth` holds, as this
/// process remembers it. A token never becomes another account's.
fn remembered_account(auth: &AuthOverride) -> Option<Uuid> {
    match remembered_verdict(&verdict_identity(auth)?) {
        Some((Verdict::Accepted(account), _)) => account,
        _ => None,
    }
}

/// [`remembered_account`], else the API is asked. It is not asked again at
/// once after it could not say.
async fn account_of_bearer(state: &HttpState, auth: &AuthOverride) -> Option<Uuid> {
    let identity = verdict_identity(auth)?;
    if remembered_verdict(&identity).is_some_and(|(verdict, at)| {
        verdict == Verdict::Unsure && at.elapsed() < ACCOUNT_CHECK_RETRY
    }) {
        return None;
    }
    if credential_verdict(state, auth.clone()).await.is_none() {
        remember_verdict(identity, Verdict::Unsure, Instant::now());
    }
    // Read back: a call beside this one may have had the answer.
    remembered_account(auth)
}

/// The session of a caller whose bearer token only the API can verify.
///
/// A client replaces an OAuth access token every hour and keeps its session id,
/// so the session belongs to the account, as the API names it. Until the API
/// has said whose the token is, the caller has a session of the token's own
/// (`own`). What the token claims to be decides nothing: it only says whether
/// this process has a session the caller may mean, and then the API is asked
/// before it is opened. Refused, or not told: the token's own session.
async fn bearer_session_key(
    state: &HttpState,
    auth: &AuthOverride,
    token: &str,
    session_id: &str,
    own: SessionKey,
) -> SessionKey {
    let account = match remembered_account(auth) {
        Some(account) => account,
        None => {
            let claimed = mcp_client::run_progress::bearer_subject(token)
                .and_then(|subject| Uuid::parse_str(&subject).ok())
                .map(|account| SessionKey::for_http_api_account(account, session_id));
            if !claimed.is_some_and(|key| state.session.has_session(&key)) {
                return own;
            }
            match account_of_bearer(state, auth).await {
                Some(account) => account,
                None => return own,
            }
        }
    };
    let key = SessionKey::for_http_api_account(account, session_id);
    // What the token did before its account was known is the account's too.
    state.session.share_session(&own, &key).await;
    key
}

/// After a call in the token's own session (`own`): once that session has a
/// scope to lose, the API is asked whose the token is, while the token is still
/// good, and the session becomes the account's.
async fn give_session_to_account(
    state: &HttpState,
    auth: &AuthOverride,
    session_id: &str,
    own: &SessionKey,
) {
    if !state.session.has_scoped_session(own).await {
        return;
    }
    if let Some(account) = account_of_bearer(state, auth).await {
        let key = SessionKey::for_http_api_account(account, session_id);
        state.session.share_session(own, &key).await;
    }
}

/// What stands for a credential among the verdicts: a JWT's before a key's.
fn verdict_identity(auth: &AuthOverride) -> Option<String> {
    let credential = match (auth.jwt.as_deref(), auth.api_key.as_deref()) {
        (Some(token), _) => SessionKey::Jwt(token.to_string()),
        (None, Some(api_key)) => SessionKey::ApiKey(api_key.to_string()),
        (None, None) => return None,
    };
    credential.atlas_user_scope_token()
}

/// What the API says of the credential in `auth`, asked with that override
/// (`GET /auth/me`): accepted, refused (a definite 401), or `None` when it
/// could not say (unreachable, slow or failing). The answer is remembered per
/// credential, a JWT's before a key's.
async fn credential_verdict(state: &HttpState, auth: AuthOverride) -> Option<bool> {
    if auth.jwt.is_none() && auth.api_key.is_none() {
        return None;
    }
    let identity = verdict_identity(&auth);
    let now = Instant::now();
    if let Some(identity) = identity.as_deref() {
        let fresh = |at: Instant, ttl: Duration| now.duration_since(at) < ttl;
        match remembered_verdict(identity) {
            Some((Verdict::Accepted(_), at)) if fresh(at, INITIALIZE_KEY_ACCEPTED_TTL) => {
                return Some(true);
            }
            Some((Verdict::Refused, at)) if fresh(at, INITIALIZE_KEY_REFUSED_TTL) => {
                return Some(false);
            }
            _ => {}
        }
    }
    let answer = tokio::time::timeout(
        INITIALIZE_KEY_CHECK_TIMEOUT,
        run_with_auth_override(auth, || state.client.me()),
    )
    .await;
    let verdict = match answer {
        Ok(Ok(user)) => Verdict::Accepted(Some(user.id).filter(|id| !id.is_nil())),
        Ok(Err(mcp_types::Error::Http { status: 401, .. })) => Verdict::Refused,
        _ => return None,
    };
    if let Some(identity) = identity {
        remember_verdict(identity, verdict, now);
    }
    Some(verdict != Verdict::Refused)
}

/// The credential headers an editor's MCP config sets (`contextstream-mcp
/// setup` writes `X-ContextStream-API-Key`), as against the `Authorization:
/// Bearer` token of an OAuth sign-in.
const STATIC_CREDENTIAL_HEADERS: [&str; 3] = [
    "x-api-key",
    "x-contextstream-api-key",
    "x-contextstream-jwt",
];

/// The workspace and project pinned beside a static key (setup writes them
/// with it). They name the key's account's workspace, so they go with the key.
const STATIC_SCOPE_HEADERS: [&str; 4] = [
    "x-contextstream-workspace-id",
    "x-workspace-id",
    "x-contextstream-project-id",
    "x-project-id",
];

const BOTH_CREDENTIALS_REFUSED_MESSAGE: &str =
    "ContextStream did not accept the access token (invalid or \
    expired) or the API key (invalid, expired or revoked) sent with this connection. Reconnect to \
    sign in again, and remove or update the X-ContextStream-API-Key header in the editor's MCP \
    config.";

/// Which of a request's two credentials the gateway authenticates it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChosenCredential {
    /// The OAuth sign-in's Bearer token.
    Bearer,
    /// The static key header of the editor's MCP config.
    Key,
}

impl ChosenCredential {
    /// Takes the other credential off the request, with the workspace and
    /// project pinned beside the key when the Bearer token is used, so that
    /// everything the request is attributed to (account, workspace, session,
    /// caches kept per credential) follows the credential used.
    fn keep_only(self, headers: &mut HeaderMap) {
        match self {
            Self::Bearer => {
                for name in STATIC_CREDENTIAL_HEADERS
                    .iter()
                    .chain(&STATIC_SCOPE_HEADERS)
                {
                    headers.remove(*name);
                }
            }
            Self::Key => {
                headers.remove(header::AUTHORIZATION);
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::Key => "key",
        }
    }
}

/// A request may carry a static key header from the editor's MCP config and
/// the `Authorization: Bearer` token of an OAuth sign-in done later for the
/// same server: Claude Code sends both. The sign-in is the newer credential
/// and replaces the old one, so the Bearer token is used unless it is refused
/// for sure, and the key only then (a stored, expired token beside a working
/// key). Reading the key first left a revoked key in charge however often the
/// person signed in again. Both refused: the request is refused with the
/// OAuth challenge. Only the hosted gateway (`require_auth`), which checks
/// credentials, chooses; a request with one credential is left as it is.
async fn choose_between_key_and_bearer(
    state: &HttpState,
    headers: &HeaderMap,
) -> Result<Option<ChosenCredential>, &'static str> {
    if !state.require_auth {
        return Ok(None);
    }
    let (Some(bearer), Some(key)) = (bearer_credential(headers), static_credential(headers)) else {
        return Ok(None);
    };
    // The API is asked with the key alone where the static headers carry a key
    // and a JWT, as the client would send it.
    let key = AuthOverride {
        jwt: key.jwt.filter(|_| key.api_key.is_none()),
        ..key
    };
    let chosen = if !refused_for_sure(state, bearer).await {
        Some(ChosenCredential::Bearer)
    } else if !refused_for_sure(state, key).await {
        Some(ChosenCredential::Key)
    } else {
        None
    };
    let used = chosen.map_or("neither", ChosenCredential::label);
    metrics::counter!("mcp_http_key_and_bearer_total", "used" => used).increment(1);
    debug!(
        used,
        "request carried a static key header and a Bearer token"
    );
    chosen.map(Some).ok_or(BOTH_CREDENTIALS_REFUSED_MESSAGE)
}

/// Whether one credential is refused for sure: a JWT past its expiry, one
/// the gateway verified itself and found invalid, or a definite 401 from the
/// API. One the API could not say about is not.
async fn refused_for_sure(state: &HttpState, credential: AuthOverride) -> bool {
    if let Some(token) = credential.jwt.as_deref() {
        if jwt_expired(token) {
            return true;
        }
        if let Some(secret) = state.jwt_secret.as_deref() {
            return verified_jwt_subject(secret, token).is_err();
        }
    }
    credential_verdict(state, credential).await == Some(false)
}

/// Whether a JWT's `exp` has passed, read without verifying the token: used
/// only to set a token aside, never to accept one.
fn jwt_expired(token: &str) -> bool {
    let Some(payload) = token.split('.').nth(1) else {
        return false;
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) else {
        return false;
    };
    let Some(exp) = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|claims| claims.get("exp").and_then(Value::as_f64))
    else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    exp <= now
}

/// The subject of a JWT the gateway verifies with its own secret.
fn verified_jwt_subject(secret: &str, token: &str) -> jsonwebtoken::errors::Result<String> {
    let validation = Validation::new(Algorithm::HS256);
    // jsonwebtoken 12 refuses an empty HMAC key. An empty
    // CONTEXTSTREAM_JWT_SECRET verifies nothing, so every token fails
    // closed (11 accepted tokens signed with the empty key).
    DecodingKey::from_secret(secret.as_bytes())
        .and_then(|key| decode::<Claims>(token, &key, &validation))
        .map(|data| data.claims.sub)
}

async fn handle_initialize_method(
    state: &HttpState,
    params: &Value,
) -> Result<Value, JsonRpcError> {
    log_unrecognized_client(params);
    let registry = effective_registry(state).await;
    let protocol_version = mcp_types::negotiate_legacy_protocol_version(
        params.get("protocolVersion").and_then(Value::as_str),
    );
    Ok(build_legacy_initialize_result(
        &registry,
        protocol_version,
        params,
    ))
}

async fn handle_list_tools_method(
    state: &HttpState,
    registry_override: Option<Arc<ToolRegistry>>,
) -> Result<Value, JsonRpcError> {
    let registry = match registry_override {
        Some(registry) => registry,
        None => effective_registry(state).await,
    };
    let cache_key = tools_list_cache_key(state, registry.as_ref()).await;
    let cached = state
        .tools_list_cache
        .read()
        .unwrap_or_else(|err| err.into_inner())
        .get(&cache_key)
        .cloned();
    let mut response = match cached {
        Some(cached) => cached,
        None => {
            let tools = contextstream_tools_list(&registry, None);
            let response = serde_json::json!({ "tools": tools });
            state
                .tools_list_cache
                .write()
                .unwrap_or_else(|err| err.into_inner())
                .insert(cache_key, response.clone());
            response
        }
    };

    if let Some(tools) = response.get_mut("tools").and_then(Value::as_array_mut) {
        with_http_listing(state, &registry, None, tools).await;
    }

    Ok(response)
}

fn names_workspace(arguments: &Value) -> bool {
    let named = arguments.get("workspace_id").and_then(Value::as_str);
    named.is_some_and(|id| Uuid::parse_str(id.trim()).is_ok())
}

async fn restore_scope(session: &SessionManager) {
    if let Some(outcome) = session.restore_scope().await {
        metrics::counter!("mcp_session_scope_restore_total", "outcome" => outcome).increment(1);
    }
}

/// Runs a tool call with the scope of its session: restored first when the
/// session is new to this process, and given to the API afterwards when the
/// call changed it (`SessionManager::restore_scope`, `keep_scope`).
///
/// The first call that may read the scope restores it: any but `help`, which
/// reads nothing, and one that names its own workspace.
async fn in_its_scope<T>(
    state: &HttpState,
    tool: &str,
    names_workspace: bool,
    call: impl std::future::Future<Output = T>,
) -> T {
    // Looking up a name outside the registry neither restores nor saves scope.
    if tool == "help" || !state.registry.is_known_name(tool) {
        return call.await;
    }
    if !names_workspace {
        restore_scope(&state.session).await;
    }
    let answer = call.await;
    let refused = mcp_client::session_scope::current().map_or(0, |s| s.take_refused_saves());
    if refused > 0 {
        metrics::counter!("mcp_session_save_refused_total").increment(refused.into());
    }
    // Not cut when the caller goes away: the session has moved all the same.
    let session = state.session.clone();
    let _ = mcp_client::spawn_with_task_context(async move { session.keep_scope().await }).await;
    answer
}

async fn handle_call_tool_method(
    state: &HttpState,
    params: Value,
    jsonrpc_id: Option<Value>,
    wire_observation: mcp_tools::wire_tokens::WireTokenObservation,
    strict_protocol_errors: bool,
    registry_override: Option<Arc<ToolRegistry>>,
) -> Result<Value, JsonRpcError> {
    let tool = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let named = params.get("arguments").is_some_and(names_workspace);
    let host = mcp_client::host_session::HostSession::of_call(&params);
    // Boxed: a tool call's future is large, and this wraps it once more.
    let call = Box::pin(call_tool_method(
        state,
        params,
        jsonrpc_id,
        wire_observation,
        strict_protocol_errors,
        registry_override,
    ));
    let call = in_its_scope(state, &tool, named, call);
    mcp_client::host_session::run_with(host, call).await
}

async fn call_tool_method(
    state: &HttpState,
    params: Value,
    jsonrpc_id: Option<Value>,
    wire_observation: mcp_tools::wire_tokens::WireTokenObservation,
    strict_protocol_errors: bool,
    registry_override: Option<Arc<ToolRegistry>>,
) -> Result<Value, JsonRpcError> {
    let registry = match registry_override {
        Some(registry) => registry,
        None => effective_registry(state).await,
    };
    let name = params
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or_else(|| JsonRpcError {
            code: -32602,
            message: "Invalid params: tools/call requires \"name\", the tool to run".to_string(),
            data: None,
        })?;

    if let Some(message) =
        mcp_tools::input_shape::tools_call_arguments_error(name, params.get("arguments"))
    {
        return Err(JsonRpcError {
            code: -32602,
            message,
            data: None,
        });
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    if strict_protocol_errors {
        validate_contextstream_meta_tool_arguments(name, &arguments).map_err(JsonRpcError::from)?;
    }

    let review_cred_only = registry.is_review_credential_only();
    // The coach and review-credential surfaces have no router meta-tools.
    if registry.is_router_mode() && !registry.is_coach_surface() && !review_cred_only {
        match name {
            "operations" => {
                return Ok(router_operations_response(registry.as_ref(), &arguments));
            }
            "execute_operation" => {
                let context = mcp_tools::wire_tokens::WireResponseContext::http_jsonrpc(
                    jsonrpc_id.clone(),
                    None,
                    None,
                )
                .with_observation(wire_observation.clone());
                return Ok(mcp_tools::wire_tokens::run_with_wire_response_context(
                    context,
                    router_execute_response(
                        registry.as_ref(),
                        &arguments,
                        &state.telemetry,
                        registry.tool_surface_profile(),
                    ),
                )
                .await);
            }
            "batch_operations" => {
                return Ok(batch_operations_response(
                    registry.as_ref(),
                    &arguments,
                    &state.telemetry,
                    registry.tool_surface_profile(),
                )
                .await);
            }
            _ => {}
        }
    }

    if registry.is_openai_agentic_surface() && !review_cred_only {
        match name {
            "tool_search" => {
                return Ok(tool_search_response(
                    registry.as_ref(),
                    &arguments,
                    &state.telemetry,
                    registry.tool_surface_profile(),
                )
                .await);
            }
            "execute_operation" => {
                let context = mcp_tools::wire_tokens::WireResponseContext::http_jsonrpc(
                    jsonrpc_id.clone(),
                    None,
                    None,
                )
                .with_observation(wire_observation.clone());
                return Ok(mcp_tools::wire_tokens::run_with_wire_response_context(
                    context,
                    router_execute_response(
                        registry.as_ref(),
                        &arguments,
                        &state.telemetry,
                        registry.tool_surface_profile(),
                    ),
                )
                .await);
            }
            "batch_operations" => {
                return Ok(batch_operations_response(
                    registry.as_ref(),
                    &arguments,
                    &state.telemetry,
                    registry.tool_surface_profile(),
                )
                .await);
            }
            _ => {}
        }

        if registry.get(name).is_none() && registry.get_operation(name).is_some() {
            state
                .telemetry
                .emit_hidden_direct_call_blocked(
                    registry.tool_surface_profile(),
                    name,
                    AgenticTelemetryInput::from_arguments(&arguments),
                )
                .await;
            return Ok(tool_error_response(format!(
                "[ERROR] '{}' is hidden on the adaptive surface. Call tool_search(query=\"...\") first, then execute_operation(name=\"{}\", arguments={{...}}).",
                name, name
            )));
        }
    }

    // MCP lists an unknown tool as a protocol error (-32602), on every
    // transport; it answered a failed tool result outside strict mode (#368).
    if registry.get(name).is_none() {
        if let Some(payload) = call_api_tool(state, &registry, name, &arguments).await {
            return Ok(payload);
        }
        return Err(JsonRpcError {
            code: -32602,
            message: crate::server::unknown_tool_message(&registry, name),
            data: None,
        });
    }

    let call_title = registry.get(name).map(|tool| {
        crate::server::contextstream_call_title(
            &tool.metadata.name,
            &tool.metadata.title,
            tool.metadata.annotations.read_only,
            &arguments,
        )
    });
    let call_icon = crate::server::contextstream_call_icon(name);

    let wire_context = mcp_tools::wire_tokens::WireResponseContext::http_jsonrpc(
        jsonrpc_id,
        call_title.clone(),
        Some(call_icon.to_string()),
    )
    .with_observation(wire_observation);
    // A stateless call whose client can ask its person carries the person's answers in,
    // and a question out as its own result (`input_required`; see `mcp_tools::peer`).
    let call_peer = (strict_protocol_errors
        && mcp_tools::peer::CallPeer::stateless_client_can_elicit(&params))
    .then(|| {
        mcp_tools::peer::CallPeer::new(Arc::new(mcp_tools::peer::NoLiveChannel), None, false)
            .with_inline_input(&params)
    });
    let execution = mcp_tools::wire_tokens::run_with_wire_response_context(
        wire_context,
        registry.execute(name, arguments),
    );
    let outcome = match call_peer.clone() {
        Some(peer) => mcp_tools::peer::run_with_call_peer(peer, execution).await,
        None => execution.await,
    };

    match outcome {
        Ok(result) => {
            if result.is_error {
                note_error_result_class(&result);
            }
            if !review_cred_only {
                state
                    .telemetry
                    .emit_managed_tool_readiness(name, &result)
                    .await;
            }
            let mut response =
                tool_result_response_with_title(result, call_title.as_deref(), Some(call_icon));
            if let (Some(Value::Object(fields)), Some(target)) = (
                call_peer.and_then(|peer| peer.take_input_required()),
                response.as_object_mut(),
            ) {
                target.extend(fields);
            }
            if !review_cred_only {
                attach_http_mid_run_notices(&mut response, name, &state.client, &state.session)
                    .await;
            }
            Ok(response)
        }
        Err(err) => {
            if err.is_non_blocking_parser_error() {
                debug!(
                    error = %err,
                    "suppressed non-blocking ParserError in JSON-RPC tool response"
                );
            }
            Ok(tool_call_error_response(
                err,
                call_title.as_deref(),
                call_icon,
            ))
        }
    }
}

/// A failed tool call, answered as the stdio server answers it (#280): a tool
/// result with `isError: true`, so the model can read it and correct course.
/// That holds for a wrong argument too, as MCP asks (2026-07-28, "Error
/// Handling"); only an unknown tool or a malformed request is a protocol error.
/// The result keeps the call's title and, for exhausted
/// credits, the guidance `ToolResult::credits_exhausted` carries.
fn tool_call_error_response(
    err: mcp_types::Error,
    call_title: Option<&str>,
    call_icon: &str,
) -> Value {
    // The class telemetry reports, from the error itself rather than from
    // its text afterwards, and for an `isError` answer as well (#490).
    let _ = TOOL_CALL_ERROR_CLASS.try_with(|slot| {
        *slot.borrow_mut() = Some(NotedError {
            class: typed_tool_error_class(&err),
            argument: None,
        });
    });
    if let mcp_types::Error::InsufficientCredits {
        required,
        available,
        ..
    } = &err
    {
        let mut result = mcp_types::tool::ToolResult::credits_exhausted(*required, *available);
        result.is_error = true;
        return tool_result_response_with_title(result, call_title, Some(call_icon));
    }
    tool_error_response_with_title(
        format!("[ERROR] {}", err.user_facing_message()),
        call_title,
        Some(call_icon),
    )
}

// ============================================================================
// Auth Middleware
// ============================================================================

/// Extract an [`AuthOverride`] from HTTP request headers.
///
/// Supports:
/// - `Authorization: Bearer <api_key_or_jwt>`
/// - `X-API-Key` / `X-ContextStream-API-Key`
/// - `X-ContextStream-JWT`
/// - `X-ContextStream-Workspace-Id` / `X-Workspace-Id`
/// - `X-ContextStream-Project-Id` / `X-Project-Id`
/// - exact `X-ContextStream-Traffic-Class: synthetic-probe` on an
///   authenticated request (all other values are discarded)
fn has_mixed_review_and_member_credentials(headers: &HeaderMap) -> bool {
    let has_review = headers
        .get("x-capsule-credential")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .is_some_and(|v| !v.is_empty());
    if !has_review {
        return false;
    }
    let has_member_header = [
        "x-api-key",
        "x-contextstream-api-key",
        "x-contextstream-jwt",
    ]
    .into_iter()
    .any(|name| {
        headers
            .get(name)
            .and_then(|h| h.to_str().ok())
            .map(str::trim)
            .is_some_and(|v| !v.is_empty())
    });
    let has_bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .is_some_and(|v| {
            v.len() > 7 && v[..7].eq_ignore_ascii_case("bearer ") && !v[7..].trim().is_empty()
        });
    has_member_header || has_bearer
}

/// A credential header's value. An empty or blank one (what an editor config
/// sends when the variable it names is unset) is no credential (#303).
fn header_credential(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The credentials of the explicit key and JWT headers, if any.
fn static_credential(headers: &HeaderMap) -> Option<AuthOverride> {
    let api_key = header_credential(headers, "x-api-key")
        .or_else(|| header_credential(headers, "x-contextstream-api-key"));
    let jwt = header_credential(headers, "x-contextstream-jwt");
    (api_key.is_some() || jwt.is_some()).then(|| AuthOverride {
        api_key,
        jwt,
        ..AuthOverride::default()
    })
}

/// The credential of `Authorization: Bearer`, an API key or a JWT.
fn bearer_credential(headers: &HeaderMap) -> Option<AuthOverride> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())?
        .to_string();
    // Heuristic: JWTs have three dot-separated base64 segments
    let parts: Vec<&str> = token.split('.').collect();
    let credential = if parts.len() == 3 && parts.iter().all(|p| !p.is_empty()) {
        AuthOverride {
            jwt: Some(token),
            ..AuthOverride::default()
        }
    } else {
        AuthOverride {
            api_key: Some(token),
            ..AuthOverride::default()
        }
    };
    Some(credential)
}

fn extract_auth_override(headers: &HeaderMap) -> Option<AuthOverride> {
    let capsule_credential = header_credential(headers, "x-capsule-credential");

    // The explicit API-key and JWT headers, else `Authorization: Bearer`. When
    // a request carries both kinds, the hosted gateway has already chosen one
    // and taken the other off it (`choose_between_key_and_bearer`).
    let (api_key, jwt) = static_credential(headers)
        .or_else(|| bearer_credential(headers))
        .map_or((None, None), |credential| {
            (credential.api_key, credential.jwt)
        });

    let review_cred_only = capsule_credential.is_some() && api_key.is_none() && jwt.is_none();

    let workspace_id = if review_cred_only {
        None
    } else {
        headers
            .get("x-contextstream-workspace-id")
            .or_else(|| headers.get("x-workspace-id"))
            .and_then(|h| h.to_str().ok())
            .and_then(|s| Uuid::parse_str(s).ok())
    };

    let project_id = if review_cred_only {
        None
    } else {
        headers
            .get("x-contextstream-project-id")
            .or_else(|| headers.get("x-project-id"))
            .and_then(|h| h.to_str().ok())
            .and_then(|s| Uuid::parse_str(s).ok())
    };

    // Never carry arbitrary caller-controlled traffic classes into backend
    // telemetry. Authentication is also required here; the API performs the
    // final probe-principal binding before accepting the classification.
    let has_credential = !review_cred_only
        && (api_key
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            || jwt.as_deref().is_some_and(|value| !value.trim().is_empty()));
    let traffic_class = if has_credential {
        headers
            .get(TrafficClass::HEADER_NAME)
            .and_then(|h| h.to_str().ok())
            .and_then(TrafficClass::from_header_value)
    } else {
        None
    };

    // Like the traffic class, the client id travels only with credentials
    // and only as a known harness id, never as the caller's raw string.
    let client = has_credential
        .then(|| header_str(headers, "x-contextstream-client"))
        .flatten()
        .and_then(HarnessId::from_alias);

    let auth = AuthOverride {
        api_key,
        jwt,
        capsule_credential,
        workspace_id,
        project_id,
        traffic_class,
        client,
    };

    if auth.is_empty() {
        None
    } else {
        Some(auth)
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn parse_header_bool(headers: &HeaderMap, name: &str) -> Option<bool> {
    header_str(headers, name).and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    })
}

fn parse_header_usize(headers: &HeaderMap, name: &str) -> Option<usize> {
    header_str(headers, name)
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
}

fn extract_config_override(headers: &HeaderMap) -> Option<ConfigOverride> {
    let acceleration_enabled = parse_header_bool(headers, "x-contextstream-acceleration-enabled");
    let atlas_enabled = parse_header_bool(headers, "x-contextstream-atlas-enabled");
    let override_config = ConfigOverride {
        context_pack_enabled: parse_header_bool(headers, "x-contextstream-context-pack-enabled"),
        toolset: header_str(headers, "x-contextstream-toolset")
            .and_then(|value| value.parse::<Toolset>().ok()),
        output_format: header_str(headers, "x-contextstream-output-format")
            .and_then(|value| value.parse::<OutputFormat>().ok()),
        progressive_mode: parse_header_bool(headers, "x-contextstream-progressive-mode"),
        router_mode: parse_header_bool(headers, "x-contextstream-router-mode"),
        consolidated_mode: parse_header_bool(headers, "x-contextstream-consolidated"),
        auto_hide_integrations: parse_header_bool(
            headers,
            "x-contextstream-auto-hide-integrations",
        ),
        search_limit: parse_header_usize(headers, "x-contextstream-search-limit"),
        search_max_chars: parse_header_usize(headers, "x-contextstream-search-max-chars"),
        // How many first rows of a compact search answer carry all of their
        // code (0: every row); off unless the connection sends it.
        search_full_code_rows: parse_header_usize(headers, "x-contextstream-search-full-code-rows"),
        transcripts_enabled: parse_header_bool(headers, "x-contextstream-transcripts-enabled"),
        hook_transcripts_enabled: parse_header_bool(
            headers,
            "x-contextstream-hook-transcripts-enabled",
        ),
        tool_surface_profile: header_str(headers, "x-contextstream-tool-surface-profile")
            .and_then(|value| value.parse::<ToolSurfaceProfile>().ok()),
        // Per-request override for the acceleration layer. The new
        // header takes precedence; the old Atlas header is accepted as
        // a deprecated alias during migration.
        acceleration_enabled,
        atlas_enabled,
        // The person's own cap; the gateway's environment never sets one for callers. The
        // header's first name is read when the current one is not sent.
        slipstream_auto_accept_max_credits: header_str(
            headers,
            mcp_tools::domains::slipstream::AUTO_ACCEPT_HEADER,
        )
        .or_else(|| {
            header_str(
                headers,
                mcp_tools::domains::slipstream::LEGACY_AUTO_ACCEPT_HEADER,
            )
        })
        .and_then(|value| value.trim().parse::<u32>().ok()),
        studio_rehearsal: parse_header_bool(headers, mcp_tools::domains::studio::REHEARSAL_HEADER),
        // A ceiling the connection sets for itself: anything but a whole number of credits is 0.
        max_spend_credits: mcp_tools::spend::ceiling_from(header_str(
            headers,
            mcp_tools::spend::MAX_SPEND_HEADER,
        )),
        // Sent at all, it is on unless it says off; a value that cannot be read is on.
        go_ahead_asked_only: headers
            .get(mcp_tools::go_ahead::GO_AHEAD_HEADER)
            .map(|value| mcp_tools::go_ahead::on(value.to_str().ok())),
    };

    if override_config.is_empty() {
        None
    } else {
        Some(override_config)
    }
}

fn host_without_port(host: &str) -> &str {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Some((value, _port)) = trimmed.rsplit_once(':') {
        if !value.contains(':') {
            return value;
        }
    }
    trimmed
}

fn host_is_local_or_private(host: &str) -> bool {
    let host = host_without_port(host);

    if host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("::1")
    {
        return true;
    }

    if let Ok(addr) = host.parse::<std::net::Ipv4Addr>() {
        let octets = addr.octets();
        return octets[0] == 10
            || (octets[0] == 172 && (16..=31).contains(&octets[1]))
            || (octets[0] == 192 && octets[1] == 168)
            || octets[0] == 127;
    }

    false
}

fn normalized_public_origin(url: &str, fallback: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return fallback.to_string();
    }

    if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            if host_is_local_or_private(host) {
                return fallback.to_string();
            }
        }
        return format!(
            "{}://{}",
            parsed.scheme(),
            parsed
                .host_str()
                .map(|host| {
                    if let Some(port) = parsed.port() {
                        format!("{host}:{port}")
                    } else {
                        host.to_string()
                    }
                })
                .unwrap_or_else(|| fallback.trim_end_matches('/').to_string())
        );
    }

    fallback.to_string()
}

fn authorization_server_origin() -> String {
    if let Ok(public_api_url) = std::env::var("CONTEXTSTREAM_PUBLIC_API_URL") {
        let origin = normalized_public_origin(&public_api_url, DEFAULT_PUBLIC_API_ORIGIN);
        if !origin.is_empty() {
            return origin;
        }
    }

    let api_url = std::env::var("CONTEXTSTREAM_API_URL")
        .unwrap_or_else(|_| DEFAULT_PUBLIC_API_ORIGIN.to_string());
    normalized_public_origin(&api_url, DEFAULT_PUBLIC_API_ORIGIN)
}

fn configured_public_origin() -> Option<String> {
    let public_mcp_origin = std::env::var("CONTEXTSTREAM_PUBLIC_MCP_ORIGIN").ok()?;
    let origin = normalized_public_origin(&public_mcp_origin, DEFAULT_PUBLIC_MCP_ORIGIN);
    (!origin.is_empty()).then_some(origin)
}

fn request_origin(headers: &HeaderMap) -> String {
    if let Some(origin) = configured_public_origin() {
        return origin;
    }

    let host = header_str(headers, "x-forwarded-host")
        .or_else(|| header_str(headers, "host"))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut scheme = header_str(headers, "x-forwarded-proto")
        .map(str::trim)
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| match host {
            Some(value) if host_is_local_or_private(value) => "http",
            _ => "https",
        });

    if let Some(value) = host {
        if !host_is_local_or_private(value) {
            scheme = "https";
        }
    }

    match host {
        Some(value) => format!("{scheme}://{}", value.trim_end_matches('/')),
        None => DEFAULT_PUBLIC_MCP_ORIGIN.to_string(),
    }
}

fn oauth_resource_metadata_url(headers: &HeaderMap, path: &str) -> String {
    let metadata = if path == MCP_PATH {
        MCP_RESOURCE_METADATA_PATH
    } else if path == COACH_PATH {
        COACH_RESOURCE_METADATA_PATH
    } else if path == STUDIO_PATH {
        STUDIO_RESOURCE_METADATA_PATH
    } else {
        "/.well-known/oauth-protected-resource"
    };
    format!(
        "{}{metadata}",
        request_origin(headers).trim_end_matches('/')
    )
}

fn oauth_protected_resource_metadata(headers: &HeaderMap) -> Value {
    json!({
        "resource": request_origin(headers),
        "authorization_servers": [authorization_server_origin()]
    })
}

/// The `/mcp` endpoint's resource: `<origin>/mcp`. The API binds a token to it
/// with the reach of an unbound one (contextstream `oauth_resource`).
fn mcp_endpoint_protected_resource_metadata(headers: &HeaderMap) -> Value {
    json!({
        "resource": format!("{}{MCP_PATH}", request_origin(headers).trim_end_matches('/')),
        "authorization_servers": [authorization_server_origin()]
    })
}

/// The Agent Coach Kit resource: `<origin>/coach`, with only the coach
/// scopes, so a ChatGPT connector asks for nothing else.
fn coach_protected_resource_metadata(headers: &HeaderMap) -> Value {
    json!({
        "resource": format!("{}{COACH_PATH}", request_origin(headers).trim_end_matches('/')),
        "authorization_servers": [authorization_server_origin()],
        "scopes_supported": [
            mcp_client::coach::READ_SCOPE,
            mcp_client::coach::WRITE_SCOPE
        ],
        "bearer_methods_supported": ["header"],
        "resource_name": "Agent Coach Kit"
    })
}

/// The ContextStudio connector's resource: `<origin>/studio`, with only the studio
/// scopes. The API holds a token bound to it to Create's making routes and the reads the
/// tool needs (contextstream `middleware::oauth_resource::studio_route`).
fn studio_protected_resource_metadata(headers: &HeaderMap) -> Value {
    json!({
        "resource": format!("{}{STUDIO_PATH}", request_origin(headers).trim_end_matches('/')),
        "authorization_servers": [authorization_server_origin()],
        "scopes_supported": [STUDIO_READ_SCOPE, STUDIO_WRITE_SCOPE],
        "bearer_methods_supported": ["header"],
        "resource_name": "ContextStudio"
    })
}

fn oauth_unauthorized_response(
    headers: &HeaderMap,
    path: &str,
    error_description: &str,
    body_description: &str,
) -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "unauthorized",
            "error_description": body_description,
            "_meta": {
                "mcp/www_authenticate": {
                    "error": "invalid_token",
                    "error_description": error_description,
                },
            },
        })),
    )
        .into_response();

    let mut www_authenticate = format!(
        r#"Bearer resource_metadata="{}""#,
        oauth_resource_metadata_url(headers, path)
    );
    if path == COACH_PATH {
        www_authenticate.push_str(&format!(
            r#", scope="{} {}""#,
            mcp_client::coach::READ_SCOPE,
            mcp_client::coach::WRITE_SCOPE
        ));
    } else if path == STUDIO_PATH {
        www_authenticate.push_str(&format!(
            r#", scope="{STUDIO_READ_SCOPE} {STUDIO_WRITE_SCOPE}""#
        ));
    }
    if let Ok(value) = header::HeaderValue::from_str(&www_authenticate) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }

    response
}

/// Authentication middleware that supports API keys, JWTs, and header-based auth.
pub async fn auth_middleware(
    State(state): State<HttpState>,
    mut headers: HeaderMap,
    mut request: Request<Body>,
    next: Next,
) -> Result<Response, Response> {
    let path = request.uri().path().to_owned();
    let path = path.as_str();
    if is_streamable_mcp_path(path) && !mcp_origin_is_allowed(&headers) {
        return Err(stateless_protocol_error_response(
            StatusCode::FORBIDDEN,
            None,
            JsonRpcError {
                code: -32000,
                message: "Forbidden: Origin is not allowed".to_string(),
                data: None,
            },
        ));
    }
    if is_streamable_mcp_path(path) && matches!(request.method(), &Method::GET | &Method::DELETE) {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }

    // Skip auth for health + Prometheus scrape endpoints + every
    // OAuth discovery endpoint. Discovery is by definition
    // unauthenticated — challenging it for a Bearer token (which is
    // what an OAuth client is trying to *obtain*) is the bug that
    // surfaced as `mcp_client_invalid` in claude.ai's custom
    // connector flow. That holds for every `/.well-known/` path: one the
    // gateway does not publish, such as the RFC 9728 URL a client builds
    // from `/mcp`, is a 404, so the client falls back to the root document.
    if path == "/health"
        || path == "/api/v1/health"
        || path == "/metrics"
        || path.starts_with("/.well-known/")
    {
        return Ok(next.run(request).await);
    }

    if has_mixed_review_and_member_credentials(&headers) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "X-Capsule-Credential cannot be combined with member API keys or Bearer tokens."
            })),
        )
            .into_response());
    }

    // A static key header beside the Bearer token of a later sign-in: one is
    // chosen and the other taken off the request, here and for the handlers,
    // so everything after this reads the credential used.
    match choose_between_key_and_bearer(&state, &headers).await {
        Ok(Some(chosen)) => {
            chosen.keep_only(&mut headers);
            chosen.keep_only(request.headers_mut());
        }
        Ok(None) => {}
        Err(refusal) => {
            return Err(oauth_unauthorized_response(
                &headers, path, refusal, refusal,
            ));
        }
    }

    let auth = extract_auth_override(&headers);
    let review_cred_only = auth.as_ref().is_some_and(|a| a.is_review_credential_only());
    let config_override = if review_cred_only {
        None
    } else {
        extract_config_override(&headers)
    };
    let edge_geography = if review_cred_only {
        None
    } else {
        extract_edge_geography(&headers)
    };
    // What the caller's machine said about its folder (`caller_active`).
    // Like the other per-connection headers, not read for a review
    // credential.
    let active = if review_cred_only {
        None
    } else {
        caller_active(&headers)
    };
    let caller_deadline = edge_caller_deadline(&headers, request.method().as_str(), path);
    let request_installation_id = if review_cred_only {
        None
    } else {
        headers
            .get("x-contextstream-installation-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value.trim()).ok())
            .filter(|value| !value.is_nil())
    };

    // Decode the JWT (if one was presented and we have a secret to verify it
    // with) so we can both (a) reject invalid tokens and (b) extract the
    // authenticated subject for per-caller session isolation further down.
    let mut jwt_subject: Option<String> = None;
    if let (Some(secret), Some(ref a)) = (&state.jwt_secret, &auth) {
        if let Some(ref token) = a.jwt {
            match verified_jwt_subject(secret, token) {
                Ok(subject) => {
                    jwt_subject = Some(subject);
                }
                Err(_) => {
                    warn!("JWT validation failed");
                    return Err(oauth_unauthorized_response(
                        &headers,
                        path,
                        "Invalid or expired access token",
                        "Bearer token invalid or expired",
                    ));
                }
            }
        }
    }

    let brings_no_credential = auth
        .as_ref()
        .is_none_or(|a| a.api_key.is_none() && a.jwt.is_none() && a.capsule_credential.is_none());

    // A call without a credential uses the gateway's own, which a web page of
    // another site must not get to do. The MCP endpoints checked the origin
    // above; a caller with its own credential may call the rest from anywhere.
    if brings_no_credential && !mcp_origin_is_allowed(&headers) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "Origin is not allowed" })),
        )
            .into_response());
    }

    // If auth is required, reject requests without credentials
    if state.require_auth && brings_no_credential {
        return Err(oauth_unauthorized_response(
            &headers,
            path,
            "No access token provided",
            "Bearer token required",
        ));
    }

    // Derive a SessionKey that partitions in-memory SessionState across
    // callers. Precedence:
    //   1. JWT sub (verified above)               — hosted multi-tenant
    //   2. Domain-separated SHA-256 of API key    — api-key auth
    //   3. The account the API named for a bearer token and the MCP session
    //      id, where only the API verifies the token (no JWT secret here), or
    //      SHA-256 of the token itself until it has (`bearer_session_key`)
    //   4. AnonymousHttp(MCP session/request id)  — unauthenticated HTTP
    // Without this, SessionManager's state would be a process-wide
    // singleton and one caller's folder_path / workspace_id / project_id
    // would bleed into another caller's session.
    // For initialize-era requests, fold the MCP session id (assigned at
    // initialize and echoed by compliant clients) into the bucket key so
    // CONCURRENT MCP sessions of the same account get isolated state. The
    // stateless 2026 contract ignores this obsolete header and uses a
    // request-unique bucket that is discarded after the response. Without
    // legacy partitioning, two sessions of one user (an editor session and a
    // background agent) share one bucket and silently rescope each other's
    // folder/workspace/project. The auth identity stays in
    // the key, so one tenant can never reach another tenant's bucket even on
    // session-id collision.
    let stateless_transport = protocol_header_uses_stateless_contract(&headers);
    let mcp_session_id: Option<String> = (!stateless_transport)
        .then(|| {
            headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .map(str::to_string)
        })
        .flatten();
    let request_nonce = Uuid::new_v4().simple().to_string();
    let (session_key, effective_mcp_session_id) = if review_cred_only {
        let cred = auth
            .as_ref()
            .and_then(|a| a.capsule_credential.as_deref())
            .unwrap_or_default();
        (
            SessionKey::for_http_review_credential(cred, Some(request_nonce.as_str())),
            None,
        )
    } else if stateless_transport {
        (
            derive_stateless_http_request_key(
                jwt_subject.as_deref(),
                auth.as_ref().and_then(|a| a.api_key.as_deref()),
                &request_nonce,
            ),
            None,
        )
    } else {
        derive_http_session_context(
            jwt_subject.as_deref(),
            auth.as_ref().and_then(|a| a.api_key.as_deref()),
            auth.as_ref().and_then(|a| a.jwt.as_deref()),
            mcp_session_id.as_deref(),
            &request_nonce,
        )
    };
    // The bearer token only the API can verify, with the session it names.
    let bearer = auth
        .as_ref()
        .filter(|a| !stateless_transport && jwt_subject.is_none() && a.api_key.is_none())
        .and_then(|a| Some((a.clone(), a.jwt.clone()?, mcp_session_id.clone()?)));
    let own_session_key = session_key.clone();
    let session_key = match &bearer {
        Some((auth, token, session_id)) => {
            bearer_session_key(&state, auth, token, session_id, session_key).await
        }
        None => session_key,
    };
    let in_own_session = bearer.filter(|_| session_key == own_session_key);
    // A session this process neither opened nor has a scope for: it was opened
    // before a restart, or on another process. A save that names no workspace
    // is refused in it (`mcp_client::session_scope`). The stateless contract
    // and a request that names no session have none to lose.
    let named_session = mcp_session_id
        .clone()
        .filter(|_| !stateless_transport && !review_cred_only);
    let unknown_session = match named_session.as_deref() {
        Some(id) => !state.session.knows_scope_of(id, &session_key).await,
        None => false,
    };
    let session =
        named_session.map(|id| mcp_client::session_scope::NamedSession::new(id, unknown_session));
    let known_session = session
        .clone()
        .map(|session| (session, session_key.clone()));
    // A key made from this request's own nonce is never seen again.
    let request_unique = stateless_transport
        || review_cred_only
        || (mcp_session_id.is_none() && matches!(session_key, SessionKey::AnonymousHttp(_)));
    let transient_session_key = request_unique.then(|| session_key.clone());
    let caller_cache_identity = if review_cred_only {
        None
    } else {
        derive_http_caller_cache_identity(
            jwt_subject.as_deref(),
            auth.as_ref().and_then(|a| a.api_key.as_deref()),
        )
    };
    // A client on the stateless contract can name its connection (see
    // `mcp_client::client_session`). Untrusted input: a value of any other
    // shape is ignored, and no tool uses it without the caller's identity.
    let client_session = if review_cred_only {
        None
    } else {
        client_session_from_headers(&headers)
    };
    // A client can name its agent (`mcp_client::agent_handle::HEADER`),
    // human title (`HEADER_TITLE`), and device identity (`HEADER_DEVICE_*`).
    // Untrusted input: labels for the caller's own presence/coordination,
    // scoped strictly to the caller's authenticated request.
    let agent_handle = if review_cred_only {
        None
    } else {
        agent_handle_from_headers(&headers)
    };
    let agent_title = if review_cred_only {
        None
    } else {
        agent_title_from_headers(&headers)
    };
    let device_headers = if review_cred_only {
        None
    } else {
        device_headers_from_headers(&headers)
    };

    // Wrap handler execution with per-request auth, config, and session-
    // identity context. SessionManager reads the session key via
    // get_task_session_key() to pick the right in-memory bucket for this
    // caller; ContextStreamClient reads the auth override.
    // Boxed: each scope below holds the whole request's future once more, and
    // together they overflowed a debug build's thread stack.
    let run_inner = || {
        Box::pin(async move {
            let answer = async move {
                if review_cred_only {
                    run_with_tool_surface_profile(ToolSurfaceProfile::ReviewCredential, || {
                        next.run(request)
                    })
                    .await
                } else {
                    next.run(request).await
                }
            };
            match session {
                Some(session) => {
                    mcp_client::session_scope::run_in_session(session, || answer).await
                }
                None => answer.await,
            }
        })
    };
    let exec = || async move {
        match (auth, config_override) {
            (Some(a), Some(config)) => {
                run_with_session_key(session_key, || async {
                    run_with_auth_override(a, || async {
                        run_with_config_override(config, run_inner).await
                    })
                    .await
                })
                .await
            }
            (Some(a), None) => {
                run_with_session_key(session_key, || async {
                    run_with_auth_override(a, run_inner).await
                })
                .await
            }
            (None, Some(config)) => {
                run_with_session_key(session_key, || async {
                    run_with_config_override(config, run_inner).await
                })
                .await
            }
            (None, None) => run_with_session_key(session_key, run_inner).await,
        }
    };
    let exec_with_caller_active = || async move {
        match active {
            Some(active) => mcp_client::folder_active::run_with_caller_active(active, exec).await,
            None => exec().await,
        }
    };
    let exec_with_installation = || async move {
        match request_installation_id {
            Some(installation_id) => {
                run_with_installation_id(installation_id, exec_with_caller_active).await
            }
            None => exec_with_caller_active().await,
        }
    };
    let exec_with_caller_cache = || async move {
        match caller_cache_identity {
            Some(identity) => {
                run_with_caller_cache_identity(identity, exec_with_installation).await
            }
            None => exec_with_installation().await,
        }
    };
    // Expose the transport-level MCP session id to tools so backend calls can
    // carry a durable session identity (scope persistence + rehydration).
    let exec_with_session = || async move {
        match effective_mcp_session_id {
            Some(sid) => mcp_client::run_with_mcp_session_id(sid, exec_with_caller_cache).await,
            None => exec_with_caller_cache().await,
        }
    };
    let exec_with_client_session = || async move {
        match client_session {
            Some(token) => mcp_client::client_session::run_with(token, exec_with_session).await,
            None => exec_with_session().await,
        }
    };
    let exec_with_agent_handle = || async move {
        match agent_handle {
            Some(handle) => {
                mcp_client::agent_handle::run_with_header_handle(handle, exec_with_client_session)
                    .await
            }
            None => exec_with_client_session().await,
        }
    };
    let exec_with_agent_title = || async move {
        match agent_title {
            Some(title) => {
                mcp_client::agent_handle::run_with_header_title(title, exec_with_agent_handle).await
            }
            None => exec_with_agent_handle().await,
        }
    };
    let exec_with_device_headers = || async move {
        match device_headers {
            Some(device) => {
                mcp_client::agent_handle::run_with_device_headers(device, exec_with_agent_title)
                    .await
            }
            None => exec_with_agent_title().await,
        }
    };
    // The edge's view of the caller's location rides every API call made for
    // this request, and the tenant home the API names on those calls comes
    // back on this response so the MCP gateway at the edge can remember it.
    let exec_with_edge_geography = || async move {
        match edge_geography {
            Some(geography) => {
                mcp_client::run_with_edge_geography(geography, exec_with_device_headers).await
            }
            None => exec_with_device_headers().await,
        }
    };
    let (mut response, tenant_home) = mcp_client::run_capturing_tenant_home(|| async move {
        // When the edge router gives up on this request, every API call made
        // for it is cut with it: each states that deadline to the API if it
        // comes before the call's own timeout.
        match caller_deadline {
            Some(deadline) => {
                mcp_client::edge_deadline::run_with_caller_deadline(
                    deadline,
                    exec_with_edge_geography,
                )
                .await
            }
            None => exec_with_edge_geography().await,
        }
    })
    .await;
    publish_tenant_home(response.headers_mut(), tenant_home);
    if let Some((session, key)) = known_session {
        // Notes the scope this call may have given the session.
        state.session.knows_scope_of(session.id(), &key).await;
    }
    if let Some((auth, _, session_id)) = in_own_session {
        give_session_to_account(&state, &auth, &session_id, &own_session_key).await;
    }
    if let Some(key) = transient_session_key {
        state.session.discard_transient_state(&key);
    }
    Ok(response)
}

/// The agent name a client sent (`mcp_client::agent_handle::HEADER`), in its
/// canonical form. A value that is not a plausible handle is ignored, as if
/// no header had been sent.
fn agent_handle_from_headers(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(mcp_client::agent_handle::HEADER_LOWERCASE)?
        .to_str()
        .ok()?;
    mcp_client::agent_handle::normalize_agent_handle(raw)
}

/// The human-readable agent title a client sent (`mcp_client::agent_handle::HEADER_TITLE`),
/// spaces allowed (e.g. `"Lead Architect"`). A client that sent only a name
/// (`mcp_client::agent_handle::HEADER`) is shown by it as it wrote it: `Flo`,
/// not the canonical `flo` that messages are addressed to.
fn agent_title_from_headers(headers: &HeaderMap) -> Option<String> {
    let title_in = |header: &str| {
        let raw = headers.get(header)?.to_str().ok()?;
        mcp_client::agent_handle::normalize_agent_title(raw)
    };
    title_in(mcp_client::agent_handle::HEADER_TITLE_LOWERCASE).or_else(|| {
        agent_handle_from_headers(headers)?;
        title_in(mcp_client::agent_handle::HEADER_LOWERCASE)
    })
}

/// Cross-device identity headers sent by a remote client.
fn device_headers_from_headers(
    headers: &HeaderMap,
) -> Option<mcp_client::agent_handle::DeviceHeaders> {
    let device_id = headers
        .get(mcp_client::agent_handle::HEADER_DEVICE_ID_LOWERCASE)
        .and_then(|v| v.to_str().ok())
        .and_then(mcp_client::agent_handle::normalize_device_id);
    let device_name = headers
        .get(mcp_client::agent_handle::HEADER_DEVICE_NAME_LOWERCASE)
        .and_then(|v| v.to_str().ok())
        .and_then(mcp_client::agent_handle::normalize_device_name);
    let device_os = headers
        .get(mcp_client::agent_handle::HEADER_DEVICE_OS_LOWERCASE)
        .and_then(|v| v.to_str().ok())
        .and_then(mcp_client::agent_handle::normalize_device_os);
    let parsed = mcp_client::agent_handle::DeviceHeaders {
        device_id,
        device_name,
        device_os,
    };
    (!parsed.is_empty()).then_some(parsed)
}

/// Per-caller, per-session mid-run coordination notice bucket on the hosted
/// HTTP gateway. Strictly keyed by `(caller_cache_identity, session_id)` so
/// tenants never share state.
#[derive(Default)]
struct HttpNoticeBucket {
    last_poll_ms: u64,
    last_touch_ms: u64,
    polling: bool,
    last_cursor: Option<String>,
    delivered_notice_ids: Vec<String>,
    pending: Vec<String>,
}

const HTTP_NOTICE_MAX_BUCKETS: usize = 2048;
const HTTP_NOTICE_BUCKET_TTL_MS: u64 = 15 * 60 * 1000;
const HTTP_NOTICE_MAX_PENDING: usize = 16;
const HTTP_NOTICE_MAX_DELIVERED: usize = 256;

fn http_notice_buckets() -> &'static std::sync::Mutex<HashMap<String, HttpNoticeBucket>> {
    static BUCKETS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, HttpNoticeBucket>>> =
        std::sync::OnceLock::new();
    BUCKETS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Keeps at most [`HTTP_NOTICE_MAX_BUCKETS`]: once full, a new bucket takes
/// the place of the expired ones, else of the one touched longest ago.
fn make_room_for_notice_bucket(
    map: &mut HashMap<String, HttpNoticeBucket>,
    key: &str,
    now_ms: u64,
) {
    if map.len() < HTTP_NOTICE_MAX_BUCKETS || map.contains_key(key) {
        return;
    }
    map.retain(|_, b| now_ms.saturating_sub(b.last_touch_ms) <= HTTP_NOTICE_BUCKET_TTL_MS);
    if map.len() >= HTTP_NOTICE_MAX_BUCKETS {
        let oldest = map
            .iter()
            .min_by_key(|(_, bucket)| bucket.last_touch_ms)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            map.remove(&oldest);
        }
    }
}

fn http_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn http_payload_text(payload: &Value) -> String {
    payload
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Attach pending mid-run coordination notices for hookless/remote clients on
/// the hosted HTTP gateway, using two-phase non-destructive polling
/// (`consume_notices=false`, marking `delivered` only after attaching to the
/// response). Keyed strictly by `(caller_cache_identity, session_id)`.
async fn attach_http_mid_run_notices(
    response: &mut Value,
    tool_name: &str,
    client: &ContextStreamClient,
    session: &SessionManager,
) {
    if !crate::hook_handlers::mid_run_notices::mid_run_notices_enabled() {
        return;
    }
    let Some(caller_id) = mcp_client::get_task_caller_cache_identity() else {
        return;
    };
    let session_state = session.state().await;
    let session_id = mcp_tools::domains::current_session_id(Some(session)).await;
    let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
        return;
    };
    let bucket_key = format!("{caller_id}:{session_id}");
    let buckets = http_notice_buckets();
    let now_ms = http_now_ms();

    if matches!(tool_name, "context" | "init" | "coordination") {
        let shown = http_payload_text(response);
        let ids = mcp_tools::domains::coordination::extract_notice_ids_from_text(&shown);
        if !ids.is_empty() {
            let mut map = buckets.lock().unwrap_or_else(|e| e.into_inner());
            make_room_for_notice_bucket(&mut map, &bucket_key, now_ms);
            let bucket = map.entry(bucket_key).or_default();
            bucket.last_touch_ms = now_ms;
            for id in ids {
                if !bucket.delivered_notice_ids.contains(&id) {
                    if bucket.delivered_notice_ids.len() >= HTTP_NOTICE_MAX_DELIVERED {
                        bucket.delivered_notice_ids.remove(0);
                    }
                    bucket.delivered_notice_ids.push(id);
                }
            }
        }
        return;
    }

    let workspace_id = session_state
        .workspace_id
        .or_else(|| mcp_client::get_task_auth_override().and_then(|a| a.workspace_id))
        .or(client.config().await.default_workspace_id);
    let Some(workspace_id) = workspace_id else {
        return;
    };

    let poll_interval = crate::hook_handlers::mid_run_notices::poll_interval_ms();
    let (notices, start_poll, prior_cursor) = {
        let mut map = buckets.lock().unwrap_or_else(|e| e.into_inner());
        make_room_for_notice_bucket(&mut map, &bucket_key, now_ms);
        let bucket = map.entry(bucket_key.clone()).or_default();
        bucket.last_touch_ms = now_ms;
        let due = !bucket.polling && now_ms.saturating_sub(bucket.last_poll_ms) >= poll_interval;
        if due {
            bucket.polling = true;
            bucket.last_poll_ms = now_ms;
        }
        (
            std::mem::take(&mut bucket.pending),
            due,
            bucket.last_cursor.clone(),
        )
    };

    if start_poll {
        let identity = mcp_client::agent_handle::resolve_caller_identity(
            true,
            session_state.folder_path.as_deref(),
            None,
        );
        let mut body = serde_json::json!({
            "workspace_id": workspace_id,
            "session_id": session_id,
            "coordination_session_id": session_id,
            "hook_type": "mid_run_poll",
            "editor": "mcp_http",
            "harness": "mcp_http",
            "transport": "http",
            "consume_notices": false,
        });
        // `editor` above is this gateway. Who the agent runs in is what the
        // client called itself.
        if let Some(name) = mcp_tools::client_identity::current_client_name() {
            body["client_name"] = serde_json::json!(name);
        }
        mcp_client::host_session::name_in(&mut body);
        if let Some(pid) = session_state.project_id {
            body["project_id"] = serde_json::json!(pid);
        }
        if let Some(ref handle) = identity.handle {
            body["agent_name"] = serde_json::json!(handle);
        }
        if let Some(ref title) = session_state.agent_title.clone().or(identity.title) {
            body["agent_title"] = serde_json::json!(title);
            body["title"] = serde_json::json!(title);
        }
        if let Some(ref role) = session_state
            .agent_role
            .clone()
            .or_else(|| identity.role.map(str::to_string))
        {
            body["agent_role"] = serde_json::json!(role);
            body["role"] = serde_json::json!(role);
        }
        if let Some(ref dev_id) = identity.device_id {
            body["device_id"] = serde_json::json!(dev_id);
        }
        if let Some(ref dev_name) = identity.device_name {
            body["device_name"] = serde_json::json!(dev_name);
        }
        if let Some(ref dev_os) = identity.device_os {
            body["device_os"] = serde_json::json!(dev_os);
        }
        if let Some(after) = prior_cursor {
            body["after"] = serde_json::json!(after);
        }
        let client_bg = client.clone();
        let key_bg = bucket_key.clone();
        mcp_client::spawn_with_task_context(async move {
            let fetched = client_bg.post::<Value, _>("/context/hook", body).await.ok();
            let mut map = http_notice_buckets()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(bucket) = map.get_mut(&key_bg) {
                bucket.polling = false;
                if let Some(payload) = fetched {
                    let data = payload.get("data").unwrap_or(&payload);
                    if let Some(cursor) = data
                        .get("next_after")
                        .or_else(|| data.get("coordination_cursor"))
                        .or_else(|| data.get("cursor"))
                        .and_then(|v| match v {
                            Value::String(s) => {
                                let t = s.trim();
                                (!t.is_empty()).then(|| t.to_string())
                            }
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                    {
                        bucket.last_cursor = Some(cursor);
                    }
                    if let Some(ctx) = data.get("context").and_then(Value::as_str) {
                        let mut new_lines = Vec::new();
                        for line in ctx.lines().map(str::trim) {
                            if !line.starts_with("[COORDINATION]") {
                                continue;
                            }
                            let token =
                                crate::hook_handlers::mid_run_notices::extract_notice_id_from_line(
                                    line,
                                )
                                .unwrap_or_else(|| line.to_string());
                            if bucket.delivered_notice_ids.contains(&token) {
                                continue;
                            }
                            if bucket.delivered_notice_ids.len() >= HTTP_NOTICE_MAX_DELIVERED {
                                bucket.delivered_notice_ids.remove(0);
                            }
                            bucket.delivered_notice_ids.push(token);
                            new_lines.push(line.to_string());
                        }
                        if !new_lines.is_empty() {
                            let rendered = format!(
                                "[CONTEXTSTREAM LIVE NOTICE] New while you were working (delivered — ack via coordination(action=\"ack\", notice_id=\"...\") or reply):\n{}\nRead it now and act on anything above that applies to your current work.",
                                new_lines.join("\n")
                            );
                            bucket.pending.push(rendered);
                            let excess =
                                bucket.pending.len().saturating_sub(HTTP_NOTICE_MAX_PENDING);
                            bucket.pending.drain(0..excess);
                        }
                    }
                }
            }
        });
    }

    if notices.is_empty() {
        return;
    }
    let joined = notices.join("\n\n");
    match response.get_mut("content").and_then(Value::as_array_mut) {
        Some(content) => {
            content.push(serde_json::json!({
                "type": "text",
                "text": joined,
            }));
            let notice_ids =
                mcp_tools::domains::coordination::extract_notice_ids_from_text(&joined);
            if !notice_ids.is_empty() {
                let client_bg = client.clone();
                let dev_id = mcp_client::agent_handle::header_device_id();
                let sid_bg = session_id;
                mcp_client::spawn_with_task_context(async move {
                    let _ = client_bg
                        .mark_coordination_deliveries(
                            &notice_ids,
                            "delivered",
                            Some(workspace_id),
                            dev_id.as_deref(),
                            Some(&sid_bg),
                        )
                        .await;
                });
            }
        }
        None => {
            let mut map = buckets.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bucket) = map.get_mut(&bucket_key) {
                bucket.pending.extend(notices);
            }
        }
    }
}

/// The token a client sent to name its connection, when it has the one shape
/// the gateway accepts (`mcp_client::client_session::accepted`).
fn client_session_from_headers(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(mcp_client::client_session::HEADER_LOWERCASE)?
        .to_str()
        .ok()?;
    mcp_client::client_session::accepted(raw).map(str::to_string)
}

#[cfg(test)]
mod client_session_header_tests {
    use super::{client_session_from_headers, HeaderMap};
    use mcp_client::client_session::{HEADER, HEADER_LOWERCASE};

    fn sent(value: &[u8]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            HEADER_LOWERCASE,
            axum::http::HeaderValue::from_bytes(value).expect("a header value"),
        );
        headers
    }

    #[test]
    fn a_well_formed_token_is_read_whatever_the_case_of_the_header_name() {
        let token = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            client_session_from_headers(&sent(token.as_bytes())).as_deref(),
            Some(token)
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::HeaderName::from_bytes(HEADER.as_bytes()).expect("a header name"),
            token.parse().expect("a header value"),
        );
        assert_eq!(
            client_session_from_headers(&headers).as_deref(),
            Some(token)
        );
    }

    #[test]
    fn anything_else_is_ignored_as_if_no_header_had_been_sent() {
        assert_eq!(client_session_from_headers(&HeaderMap::new()), None);
        for refused in [
            &b""[..],
            b"0123456789abcdef0123456789abcde",
            b"0123456789abcdef0123456789abcdef0",
            b"0123456789ABCDEF0123456789ABCDEF",
            b"0123456789abcdef0123456789abcdeg",
            b"0123456789abcdef 123456789abcdef",
            b"0123456789abcdef0123456789abcd\xff\xfe",
            b"c-0123456789abcdef0123456789abcd",
        ] {
            assert_eq!(
                client_session_from_headers(&sent(refused)),
                None,
                "{refused:?}"
            );
        }
    }

    #[test]
    fn agent_title_and_device_headers_parse_cleanly_from_http_request() {
        let mut headers = HeaderMap::new();
        headers.insert(
            mcp_client::agent_handle::HEADER_TITLE_LOWERCASE,
            "  Lead   Architect  ".parse().unwrap(),
        );
        headers.insert(
            mcp_client::agent_handle::HEADER_DEVICE_ID_LOWERCASE,
            "dev-abc-123".parse().unwrap(),
        );
        headers.insert(
            mcp_client::agent_handle::HEADER_DEVICE_NAME_LOWERCASE,
            "MacBook Pro".parse().unwrap(),
        );
        headers.insert(
            mcp_client::agent_handle::HEADER_DEVICE_OS_LOWERCASE,
            "macOS".parse().unwrap(),
        );
        assert_eq!(
            super::agent_title_from_headers(&headers).as_deref(),
            Some("Lead Architect")
        );
        let dev = super::device_headers_from_headers(&headers).expect("device headers");
        assert_eq!(dev.device_id.as_deref(), Some("dev-abc-123"));
        assert_eq!(dev.device_name.as_deref(), Some("MacBook Pro"));
        assert_eq!(dev.device_os.as_deref(), Some("macos"));
    }

    #[test]
    fn a_client_that_sends_only_a_name_is_shown_by_it_as_written() {
        let named = |name: &str, title: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert(
                mcp_client::agent_handle::HEADER_LOWERCASE,
                name.parse().unwrap(),
            );
            if let Some(title) = title {
                headers.insert(
                    mcp_client::agent_handle::HEADER_TITLE_LOWERCASE,
                    title.parse().unwrap(),
                );
            }
            (
                super::agent_handle_from_headers(&headers),
                super::agent_title_from_headers(&headers),
            )
        };
        let both = |handle: &str, title: &str| (Some(handle.into()), Some(title.into()));
        assert_eq!(named("Flo", None), both("flo", "Flo"));
        assert_eq!(named("Agent-CC-QA", None), both("cc-qa", "cc-qa"));
        assert_eq!(
            named("lead", Some("Lead Architect")),
            both("lead", "Lead Architect")
        );
        // Not a plausible name: ignored for both, as if it had not been sent.
        assert_eq!(named("two words", None), (None, None));
        assert_eq!(super::agent_title_from_headers(&HeaderMap::new()), None);
    }

    /// The poll for notices is often the first the API hears of a hosted
    /// session, and the Agent Hub shows what it says: the client by the name it
    /// gave itself, never only this gateway's own, and the agent's name with
    /// its letters.
    #[tokio::test]
    async fn the_poll_for_notices_says_which_client_and_which_agent_it_is_for() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = vec![0u8; 8192];
                while !String::from_utf8_lossy(&request).contains("\"harness\"") {
                    match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&request).to_string());
                let body = r#"{"data":{}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let ws = uuid::Uuid::new_v4();
        let config = mcp_types::Config {
            api_url: format!("http://{addr}"),
            api_key: Some("server-key".into()),
            default_workspace_id: Some(ws),
            ..Default::default()
        };
        let client = mcp_client::ContextStreamClient::new(config.clone());
        let session = mcp_session::SessionManager::new(client.clone(), config);
        for (caller, client_name) in [
            ("a-caller-that-names-its-client", Some("coflow-web")),
            ("a-caller-that-does-not", None),
        ] {
            let mut answer = serde_json::json!({"content": [{"type": "text", "text": "ok"}]});
            mcp_client::run_with_caller_cache_identity(caller.to_string(), || {
                mcp_client::client_session::run_with(
                    "22222222222222222222222222222222".to_string(),
                    || {
                        mcp_client::agent_handle::run_with_header_handle("flo".to_string(), || {
                            mcp_client::agent_handle::run_with_header_title(
                                "Flo".to_string(),
                                || {
                                    mcp_tools::client_identity::run_with_client_name(
                                        client_name.map(str::to_string),
                                        super::attach_http_mid_run_notices(
                                            &mut answer,
                                            "search",
                                            &client,
                                            &session,
                                        ),
                                    )
                                },
                            )
                        })
                    },
                )
            })
            .await;
            let request = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("the poll was sent")
                .expect("its request");
            assert!(
                request.starts_with("POST /api/v1/context/hook"),
                "{request}"
            );
            let body: serde_json::Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).expect("a body"))
                    .expect("JSON");
            assert_eq!(body["client_name"], serde_json::json!(client_name));
            assert_eq!(body["agent_title"], "Flo");
            assert_eq!(body["agent_name"], "flo");
        }
        server.abort();
    }

    #[tokio::test]
    async fn http_notice_buckets_strictly_isolate_callers_and_confirm_delivered_on_attach() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(req);
                let body = r#"{"data":{"updated":1}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let ws = uuid::Uuid::new_v4();
        let config = mcp_types::Config {
            api_url: format!("http://{addr}"),
            api_key: Some("server-key".into()),
            default_workspace_id: Some(ws),
            ..Default::default()
        };
        let client = mcp_client::ContextStreamClient::new(config.clone());
        let session = mcp_session::SessionManager::new(client.clone(), config);

        let auth_a = mcp_types::AuthOverride {
            api_key: Some("tenant-a-key".into()),
            jwt: None,
            capsule_credential: None,
            workspace_id: Some(ws),
            project_id: None,
            traffic_class: None,
            client: None,
        };
        let auth_b = mcp_types::AuthOverride {
            api_key: Some("tenant-b-key".into()),
            jwt: None,
            capsule_credential: None,
            workspace_id: Some(ws),
            project_id: None,
            traffic_class: None,
            client: None,
        };
        let session_tok = "11111111111111111111111111111111";
        let notice_id = uuid::Uuid::new_v4().to_string();

        let caller_a_id = "tenant-a-identity".to_string();
        let caller_b_id = "tenant-b-identity".to_string();

        // Pre-seed pending notice ONLY for Caller A, and mark both buckets recently polled.
        {
            let mut map = super::http_notice_buckets()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = super::http_now_ms();
            let entry_a = map
                .entry(format!("{caller_a_id}:{session_tok}"))
                .or_default();
            entry_a.last_poll_ms = now;
            entry_a.last_touch_ms = now;
            entry_a.pending.push(format!(
                "[COORDINATION] Private to A — ack via coordination(action=\"ack\", notice_id=\"{notice_id}\")"
            ));
            let entry_b = map
                .entry(format!("{caller_b_id}:{session_tok}"))
                .or_default();
            entry_b.last_poll_ms = now;
            entry_b.last_touch_ms = now;
        }

        // Without caller cache identity, attach_http_mid_run_notices must fail closed.
        let mut resp_anon = serde_json::json!({"content": [{"type": "text", "text": "ok"}]});
        mcp_client::client_session::run_with(session_tok.to_string(), || async {
            super::attach_http_mid_run_notices(&mut resp_anon, "search", &client, &session).await;
        })
        .await;
        assert_eq!(resp_anon["content"].as_array().unwrap().len(), 1);

        // Caller B must NOT receive Caller A's notice.
        let mut resp_b = serde_json::json!({"content": [{"type": "text", "text": "ok"}]});
        mcp_client::run_with_auth_override(auth_b, || {
            mcp_client::run_with_caller_cache_identity(caller_b_id, || {
                mcp_client::client_session::run_with(session_tok.to_string(), || async {
                    super::attach_http_mid_run_notices(&mut resp_b, "search", &client, &session)
                        .await;
                })
            })
        })
        .await;
        assert_eq!(resp_b["content"].as_array().unwrap().len(), 1);

        // Caller A DOES receive its notice and fires delivered confirmation.
        let mut resp_a = serde_json::json!({"content": [{"type": "text", "text": "ok"}]});
        mcp_client::run_with_auth_override(auth_a, || {
            mcp_client::run_with_caller_cache_identity(caller_a_id, || {
                mcp_client::client_session::run_with(session_tok.to_string(), || async {
                    super::attach_http_mid_run_notices(&mut resp_a, "search", &client, &session)
                        .await;
                })
            })
        })
        .await;
        let items_a = resp_a["content"].as_array().unwrap();
        assert_eq!(items_a.len(), 2);
        assert!(items_a[1]["text"].as_str().unwrap().contains(&notice_id));

        let delivered_req = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("delivered mark received")
            .expect("request string");
        assert!(
            delivered_req.contains("POST /api/v1/coordination/deliveries/mark"),
            "{delivered_req}"
        );
        assert!(delivered_req.contains(&notice_id), "{delivered_req}");
        assert!(delivered_req.contains("\"delivered\""), "{delivered_req}");
        server.abort();
    }
}

/// Name of the response header the API sets once a request identified its
/// tenant; mirrored onto the gateway's response. Must match
/// TENANT_HOME_REGION_HEADER in the API's region module.
const TENANT_HOME_REGION_HEADER: &str = "x-contextstream-tenant-home-region";

/// Publish the tenant home captured from the API, with the scopes named on
/// the API response that carried it. Any other copy is removed first: the
/// gateway must learn only what an API response said, and a scope only
/// beside the home it describes.
fn publish_tenant_home(headers: &mut HeaderMap, captured: Option<mcp_client::CapturedTenantHome>) {
    headers.remove(TENANT_HOME_REGION_HEADER);
    headers.remove(mcp_client::TENANT_HOME_SCOPE_HEADER);
    let Some(captured) = captured else {
        return;
    };
    let Ok(home) = header::HeaderValue::from_str(&captured.home) else {
        return;
    };
    headers.insert(TENANT_HOME_REGION_HEADER, home);
    if let Some(scopes) = captured
        .scopes
        .and_then(|scopes| header::HeaderValue::from_str(&scopes).ok())
    {
        headers.insert(mcp_client::TENANT_HOME_SCOPE_HEADER, scopes);
    }
}

/// What a request carried of the edge router's deadline, for the fixed-class
/// counter `mcp_edge_caller_deadline_total` (the API counts its own the same
/// way). No value and no path: the class only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallerDeadlineClass {
    Verified,
    Absent,
    Invalid,
}

impl CallerDeadlineClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Absent => "absent",
            Self::Invalid => "invalid",
        }
    }
}

/// When the edge router in front of this gateway gives up on the request, as
/// it states in its deadline header, verified with the forwarder secret (a
/// gateway without that secret verifies none). One value only: a request that
/// carries two is not the router's. A header that is there and does not
/// verify is `Invalid`: the secrets differ, or something between the router
/// and this gateway changes the header or the path.
fn read_edge_caller_deadline(
    headers: &HeaderMap,
    method: &str,
    path: &str,
) -> (Option<std::time::SystemTime>, CallerDeadlineClass) {
    let mut values = headers
        .get_all(mcp_client::edge_deadline::EDGE_DEADLINE_HEADER)
        .iter();
    let Some(first) = values.next() else {
        return (None, CallerDeadlineClass::Absent);
    };
    let deadline = values
        .next()
        .is_none()
        .then(|| first.to_str().ok())
        .flatten()
        .and_then(|stated| mcp_client::client::verified_caller_deadline(stated, method, path));
    match deadline {
        Some(deadline) => (Some(deadline), CallerDeadlineClass::Verified),
        None => (None, CallerDeadlineClass::Invalid),
    }
}

/// [`read_edge_caller_deadline`], counted by class, so that a release can see
/// the edge router's deadlines arrive and verify on this gateway.
fn edge_caller_deadline(
    headers: &HeaderMap,
    method: &str,
    path: &str,
) -> Option<std::time::SystemTime> {
    let (deadline, class) = read_edge_caller_deadline(headers, method, path);
    metrics::counter!("mcp_edge_caller_deadline_total", "class" => class.as_str()).increment(1);
    deadline
}

/// What the edge router said about the caller's location. Both values
/// are validated to their canonical shapes; anything else is dropped so no
/// caller text reaches API telemetry through this path.
fn extract_edge_geography(headers: &HeaderMap) -> Option<EdgeGeography> {
    let geography = EdgeGeography {
        nearest_region: header_str(headers, NearestRegion::HEADER_NAME)
            .and_then(NearestRegion::from_header_value),
        client_country: header_str(headers, EdgeGeography::COUNTRY_HEADER_NAME)
            .and_then(EdgeGeography::parse_country),
    };
    if geography.is_empty() {
        None
    } else {
        Some(geography)
    }
}

/// Build a stable, secret-free cache identity for an authenticated principal.
///
/// Initialize-era session state is partitioned by
/// `derive_http_session_context`, while modern request state is transient.
/// Read caches use this separate identity so the same authenticated caller can
/// reuse safe entries while distinct JWT subjects and API keys remain
/// cryptographically isolated.
///
/// It names the credential the API is asked with, since the API answers for
/// that one: the client sends the API key when a request carries one, and the
/// JWT only otherwise. So a request with both is kept for the key, never for the
/// token's subject, whose requests with the token alone must not be given the
/// key's answers (or pass the access checks remembered for the key).
fn derive_http_caller_cache_identity(
    jwt_subject: Option<&str>,
    api_key: Option<&str>,
) -> Option<String> {
    if let Some(key) = api_key {
        return SessionKey::ApiKey(key.to_string()).atlas_user_scope_token();
    }
    jwt_subject.and_then(|subject| SessionKey::Jwt(subject.to_string()).atlas_user_scope_token())
}

/// Build a request-unique state bucket for the stateless transport contract.
/// The authenticated caller still has a stable, separate cache identity, but
/// mutable SessionManager fields can never become a hidden cross-request
/// protocol session.
fn derive_stateless_http_request_key(
    jwt_subject: Option<&str>,
    api_key: Option<&str>,
    request_nonce: &str,
) -> SessionKey {
    let partition = format!("stateless-request:{request_nonce}");
    if let Some(subject) = jwt_subject {
        return SessionKey::for_http_jwt(subject, Some(&partition));
    }
    if let Some(api_key) = api_key {
        return SessionKey::for_http_api_key(api_key, Some(&partition));
    }
    SessionKey::for_anonymous_http(&partition)
}

/// Resolve the HTTP task-local session context without ever representing an
/// anonymous request as `SessionKey::Local`. Anonymous requests with a valid
/// MCP session header are stable only within that session; when the header is
/// absent the transport-provided nonce creates a one-request partition. A
/// request with a bearer token this gateway does not verify is partitioned the
/// same way, by its token as well.
fn derive_http_session_context(
    jwt_subject: Option<&str>,
    api_key: Option<&str>,
    unverified_bearer: Option<&str>,
    mcp_session_id: Option<&str>,
    anonymous_request_nonce: &str,
) -> (SessionKey, Option<String>) {
    if let Some(subject) = jwt_subject {
        return (
            SessionKey::for_http_jwt(subject, mcp_session_id),
            mcp_session_id.map(str::to_string),
        );
    }
    if let Some(api_key) = api_key {
        return (
            SessionKey::for_http_api_key(api_key, mcp_session_id),
            mcp_session_id.map(str::to_string),
        );
    }

    let effective_session_id = mcp_session_id
        .map(str::to_string)
        .unwrap_or_else(|| format!("anonymous-request:{anonymous_request_nonce}"));
    let session_key = match unverified_bearer {
        Some(token) => SessionKey::for_http_unverified_bearer(token, &effective_session_id),
        None => SessionKey::for_anonymous_http(&effective_session_id),
    };
    (session_key, Some(effective_session_id))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;

    /// A search's stages ride in its `tool_call` event beside its total and
    /// its API traffic; a call that recorded none carries no `stages`.
    #[test]
    fn the_tool_call_event_carries_the_stages_the_tool_recorded() {
        let mut stages = serde_json::Map::new();
        stages.insert("primary_ms".into(), json!(412));
        stages.insert("related_ms".into(), json!(2503));
        stages.insert("cache".into(), json!("miss"));
        let api_calls = mcp_client::ApiCallStats {
            calls: 5,
            elapsed_ms_sum: 1730,
        };
        let payload =
            tool_call_signal_payload("search", "auto", 2950, api_calls, stages, None, None);
        assert_eq!(
            payload,
            json!({
                "tool_name": "search",
                "action": "auto",
                "outcome": "ok",
                "duration_ms": 2950,
                "api_calls": 5,
                "api_ms_sum": 1730,
                "stages": {"primary_ms": 412, "related_ms": 2503, "cache": "miss"},
            })
        );

        let failure = ToolCallFailure {
            class: "validation:argument".to_string(),
            code: Some(-32602),
        };
        let payload = tool_call_signal_payload(
            "memory",
            "other",
            3,
            mcp_client::ApiCallStats::default(),
            serde_json::Map::new(),
            Some(&failure),
            Some("doc_id"),
        );
        assert!(payload.get("stages").is_none());
        assert_eq!(payload["outcome"], "error");
        assert_eq!(payload["error_code"], -32602);
        assert_eq!(payload["error_argument"], "doc_id");
    }
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    const SCOPE_WORKSPACE: &str = "workspace=5dfde09db0822996";
    const SCOPE_PROJECT: &str = "project=0123456789abcdef";

    #[test]
    fn publish_tenant_home_owns_both_headers() {
        let scope = mcp_client::TENANT_HOME_SCOPE_HEADER;
        let stale = || {
            let mut headers = HeaderMap::new();
            headers.insert(TENANT_HOME_REGION_HEADER, "eu-ams".parse().unwrap());
            headers.insert(scope, SCOPE_PROJECT.parse().unwrap());
            headers
        };

        let mut headers = stale();
        publish_tenant_home(
            &mut headers,
            Some(mcp_client::CapturedTenantHome {
                home: "ovh-west".to_string(),
                scopes: Some(SCOPE_WORKSPACE.to_string()),
            }),
        );
        assert_eq!(headers[TENANT_HOME_REGION_HEADER], "ovh-west");
        assert_eq!(headers[scope], SCOPE_WORKSPACE);

        let mut headers = stale();
        publish_tenant_home(
            &mut headers,
            Some(mcp_client::CapturedTenantHome {
                home: "ovh-east".to_string(),
                scopes: None,
            }),
        );
        assert_eq!(headers[TENANT_HOME_REGION_HEADER], "ovh-east");
        assert!(
            headers.get(scope).is_none(),
            "a stale scope must not ride a new home"
        );

        let mut headers = stale();
        publish_tenant_home(&mut headers, None);
        assert!(headers.get(TENANT_HOME_REGION_HEADER).is_none());
        assert!(headers.get(scope).is_none());
    }

    /// An API that answers every request with an empty success, naming the
    /// given tenant home and scopes.
    async fn tenant_home_api(home: Option<&'static str>, scopes: Option<&'static str>) -> String {
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(move || async move {
            let mut response = axum::Json(json!({"success": true, "data": []})).into_response();
            if let Some(home) = home {
                response
                    .headers_mut()
                    .insert(TENANT_HOME_REGION_HEADER, home.parse().unwrap());
            }
            if let Some(scopes) = scopes {
                response.headers_mut().insert(
                    mcp_client::TENANT_HOME_SCOPE_HEADER,
                    scopes.parse().unwrap(),
                );
            }
            response
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind tenant-home API");
        let address = listener.local_addr().expect("tenant-home API address");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve tenant-home API")
        });
        format!("http://{address}")
    }

    /// A stateless workspace-list tool call against `api_url`, carrying
    /// client-supplied copies of both tenant-home headers, which must never
    /// reach the response.
    async fn tool_call_tenant_home_headers(api_url: String) -> HeaderMap {
        let config = Config {
            api_url,
            api_key: Some("test-api-key".to_string()),
            is_http_transport: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        let state = HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: false,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        };
        let call = json!({
            "jsonrpc": "2.0",
            "id": "tenant-home",
            "method": "tools/call",
            "params": {
                "name": "workspace",
                "arguments": {"action": "list"},
                "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
            }
        });
        let mut request = stateless_streamable_request(
            call,
            MCP_PROTOCOL_2026_07_28,
            "tools/call",
            Some("workspace"),
            None,
        );
        let headers = request.headers_mut();
        headers.insert(
            "x-contextstream-api-key",
            "caller-request-key".parse().unwrap(),
        );
        headers.insert(TENANT_HOME_REGION_HEADER, "eu-ams".parse().unwrap());
        headers.insert(
            mcp_client::TENANT_HOME_SCOPE_HEADER,
            SCOPE_PROJECT.parse().unwrap(),
        );
        let response = create_router(state)
            .oneshot(request)
            .await
            .expect("tool call");
        assert_eq!(response.status(), StatusCode::OK);
        response.headers().clone()
    }

    const EDGE_SECRET: &str = "a-forwarder-secret-of-32-chars-ok";

    /// An API that records the method, path and headers of every request.
    type SeenByApi = Arc<std::sync::Mutex<Vec<(String, String, HeaderMap)>>>;

    async fn recording_api() -> (String, SeenByApi) {
        let seen: SeenByApi = Arc::default();
        let record = seen.clone();
        let app = axum::Router::new().fallback(move |request: Request<Body>| {
            let record = record.clone();
            async move {
                record.lock().unwrap().push((
                    request.method().to_string(),
                    request.uri().path().to_owned(),
                    request.headers().clone(),
                ));
                Json(json!({"success": true, "data": {"items": [], "total": 0}}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind recording API");
        let address = listener.local_addr().expect("recording API address");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        (format!("http://{address}"), seen)
    }

    /// A workspace-list tool call sent through the router as the edge router
    /// sends it, carrying `edge_deadline` in its deadline header, by a gateway
    /// that holds the forwarder secret. Returns the deadline each API call
    /// made for it stated, verified as the API verifies it.
    async fn deadlines_stated_to_the_api(
        edge_deadline: impl FnOnce(&str, &str) -> Vec<String>,
    ) -> Vec<std::time::SystemTime> {
        let (api_url, seen) = recording_api().await;
        let config = Config {
            api_url,
            api_key: Some("test-api-key".to_string()),
            is_http_transport: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        let state = HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: false,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        };
        let call = json!({
            "jsonrpc": "2.0",
            "id": "edge-deadline",
            "method": "tools/call",
            "params": {
                "name": "workspace",
                "arguments": {"action": "list"},
                "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
            }
        });
        let mut request = stateless_streamable_request(
            call,
            MCP_PROTOCOL_2026_07_28,
            "tools/call",
            Some("workspace"),
            None,
        );
        let (method, path) = (
            request.method().to_string(),
            request.uri().path().to_owned(),
        );
        request.headers_mut().insert(
            "x-contextstream-api-key",
            "caller-request-key".parse().unwrap(),
        );
        for value in edge_deadline(&method, &path) {
            request.headers_mut().append(
                mcp_client::edge_deadline::EDGE_DEADLINE_HEADER,
                value.parse().unwrap(),
            );
        }
        let before = std::time::SystemTime::now();
        let response =
            mcp_client::client::run_with_api_forwarder_secret_for_test(EDGE_SECRET, || async {
                create_router(state).oneshot(request).await
            })
            .await
            .expect("tool call");
        assert_eq!(response.status(), StatusCode::OK);

        let seen = seen.lock().unwrap();
        // Work the transport detaches is outside the test's secret, as it is
        // outside the request: only calls that present the secret count.
        let stated: Vec<_> = seen
            .iter()
            .filter(|(_, _, headers)| {
                headers.contains_key(mcp_client::client::API_FORWARDER_SECRET_HEADER)
            })
            .map(|(method, path, headers)| {
                let values: Vec<_> = headers
                    .get_all(mcp_client::edge_deadline::EDGE_DEADLINE_HEADER)
                    .iter()
                    .collect();
                assert_eq!(values.len(), 1, "{method} {path} states one deadline");
                mcp_client::edge_deadline::verified_edge_deadline(
                    values[0].to_str().unwrap(),
                    EDGE_SECRET.as_bytes(),
                    method,
                    path,
                    before,
                )
                .unwrap_or_else(|| panic!("{method} {path}: the API can verify it"))
            })
            .collect();
        assert!(!stated.is_empty(), "the tool call reached the API");
        stated
    }

    #[tokio::test]
    async fn the_edge_routers_deadline_is_classed_verified_absent_or_invalid() {
        let (method, path) = ("POST", "/mcp");
        // Ten minutes ahead, inside the 16 minutes a deadline may be ahead:
        // a busy host cannot let it pass before it is read.
        let edge = std::time::SystemTime::now() + Duration::from_secs(600);
        let signed = |key: &str, path: &str| -> axum::http::HeaderValue {
            mcp_client::edge_deadline::edge_deadline_header(
                key.as_bytes(),
                unix_ms(edge),
                false,
                method,
                path,
            )
            .parse()
            .unwrap()
        };
        let carrying = |values: Vec<axum::http::HeaderValue>| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(mcp_client::edge_deadline::EDGE_DEADLINE_HEADER, value);
            }
            headers
        };
        let class = |headers: HeaderMap| async move {
            mcp_client::client::run_with_api_forwarder_secret_for_test(EDGE_SECRET, || async {
                read_edge_caller_deadline(&headers, method, path)
            })
            .await
        };
        let (deadline, verified) = class(carrying(vec![signed(EDGE_SECRET, path)])).await;
        assert_eq!(verified, CallerDeadlineClass::Verified);
        assert_eq!(deadline.map(unix_ms), Some(unix_ms(edge)));
        assert_eq!(
            class(carrying(vec![])).await,
            (None, CallerDeadlineClass::Absent)
        );
        for (name, headers) in [
            (
                "another key",
                carrying(vec![signed("another-forwarder-secret-32-chars", path)]),
            ),
            (
                "another path",
                carrying(vec![signed(EDGE_SECRET, "/client")]),
            ),
            (
                "two copies",
                carrying(vec![signed(EDGE_SECRET, path), signed(EDGE_SECRET, path)]),
            ),
            (
                "not a deadline",
                carrying(vec![axum::http::HeaderValue::from_static("soon")]),
            ),
        ] {
            assert_eq!(
                class(headers).await,
                (None, CallerDeadlineClass::Invalid),
                "{name}"
            );
        }
        // A gateway without the forwarder secret can verify nothing.
        assert_eq!(
            read_edge_caller_deadline(&carrying(vec![signed(EDGE_SECRET, path)]), method, path),
            (None, CallerDeadlineClass::Invalid)
        );
    }

    fn unix_ms(at: std::time::SystemTime) -> u64 {
        at.duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// The whole hop: the edge router's signed deadline on a request reaches
    /// the API on the calls made for that request. If the middleware, the
    /// scope or the tool call moved apart, every cut by the edge router would
    /// be read by the API as a client's cancel, and nothing else would show it.
    #[tokio::test]
    async fn the_edge_routers_deadline_on_a_request_is_stated_on_its_api_calls() {
        // An API call states the edge's deadline when it comes before the
        // call's own timeout (10 s for a write, 30 s for a read) and is still
        // more than a second ahead. So the deadline is made as the request is
        // built, not before the gateway is set up, and 9 s ahead: it always
        // comes first, and a busy host has 8 s to send the request's calls
        // while it is still more than a second ahead.
        let edge = std::cell::Cell::new(None);
        let stated = deadlines_stated_to_the_api(|method, path| {
            let deadline = std::time::SystemTime::now() + Duration::from_secs(9);
            edge.set(Some(deadline));
            vec![mcp_client::edge_deadline::edge_deadline_header(
                EDGE_SECRET.as_bytes(),
                unix_ms(deadline),
                false,
                method,
                path,
            )]
        })
        .await;
        let edge = edge.get().expect("the request carried the edge's deadline");
        for deadline in stated {
            assert_eq!(
                unix_ms(deadline),
                unix_ms(edge),
                "the edge router's deadline"
            );
        }
    }

    /// A deadline the edge router did not sign for this request, two of them,
    /// or none: each API call states its own timeout, well after 5 s.
    #[tokio::test]
    async fn a_deadline_that_does_not_verify_leaves_each_api_call_its_own_timeout() {
        let edge = std::time::SystemTime::now() + Duration::from_secs(5);
        let signed = move |key: &str, method: &str, path: &str| {
            mcp_client::edge_deadline::edge_deadline_header(
                key.as_bytes(),
                unix_ms(edge),
                false,
                method,
                path,
            )
        };
        type Case = Box<dyn FnOnce(&str, &str) -> Vec<String>>;
        let cases: Vec<(&str, Case)> = vec![
            ("none", Box::new(|_, _| vec![])),
            (
                "another key",
                Box::new(move |method, path| {
                    vec![signed("another-forwarder-secret-32-chars", method, path)]
                }),
            ),
            (
                "another path",
                Box::new(move |method, _| vec![signed(EDGE_SECRET, method, "/client")]),
            ),
            (
                "two copies",
                Box::new(move |method, path| {
                    vec![
                        signed(EDGE_SECRET, method, path),
                        signed(EDGE_SECRET, method, path),
                    ]
                }),
            ),
        ];
        for (name, case) in cases {
            for deadline in deadlines_stated_to_the_api(case).await {
                assert!(
                    deadline > edge + Duration::from_secs(2),
                    "{name}: the call's own timeout"
                );
            }
        }
    }

    #[tokio::test]
    async fn tool_call_relays_the_home_and_scopes_from_the_api_response() {
        let headers = tool_call_tenant_home_headers(
            tenant_home_api(Some("ovh-west"), Some(SCOPE_WORKSPACE)).await,
        )
        .await;
        assert_eq!(headers[TENANT_HOME_REGION_HEADER], "ovh-west");
        assert_eq!(
            headers[mcp_client::TENANT_HOME_SCOPE_HEADER],
            SCOPE_WORKSPACE
        );
    }

    #[tokio::test]
    async fn tool_call_relays_no_scope_beside_a_home_whose_response_named_none() {
        let headers =
            tool_call_tenant_home_headers(tenant_home_api(Some("ovh-east"), None).await).await;
        assert_eq!(headers[TENANT_HOME_REGION_HEADER], "ovh-east");
        assert!(headers.get(mcp_client::TENANT_HOME_SCOPE_HEADER).is_none());
    }

    #[tokio::test]
    async fn tool_call_relays_an_oregon_home_and_its_scope() {
        // An Oregon-homed tenant's scoped tools/call: the edge routes the
        // caller's next calls to us-oregon only if this header reaches it.
        let headers = tool_call_tenant_home_headers(
            tenant_home_api(Some("us-oregon"), Some(SCOPE_WORKSPACE)).await,
        )
        .await;
        assert_eq!(headers[TENANT_HOME_REGION_HEADER], "us-oregon");
        assert_eq!(
            headers[mcp_client::TENANT_HOME_SCOPE_HEADER],
            SCOPE_WORKSPACE
        );

        let headers =
            tool_call_tenant_home_headers(tenant_home_api(Some("us-virginia"), None).await).await;
        assert_eq!(headers[TENANT_HOME_REGION_HEADER], "us-virginia");
    }

    #[tokio::test]
    async fn tool_call_relays_neither_header_when_the_api_named_no_home() {
        let headers =
            tool_call_tenant_home_headers(tenant_home_api(None, Some(SCOPE_WORKSPACE)).await).await;
        assert!(headers.get(TENANT_HOME_REGION_HEADER).is_none());
        assert!(headers.get(mcp_client::TENANT_HOME_SCOPE_HEADER).is_none());
    }

    fn create_protocol_test_state() -> HttpState {
        let config = Config {
            api_key: Some("test-api-key".to_string()),
            is_http_transport: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: false,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        }
    }

    fn stateless_params(version: &str) -> Value {
        json!({
            "_meta": {
                mcp_types::MCP_META_PROTOCOL_VERSION: version,
                mcp_types::MCP_META_CLIENT_INFO: {
                    "name": "codex-cli",
                    "version": "1.2.3"
                },
                mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
            }
        })
    }

    fn stateless_streamable_request(
        body: Value,
        header_version: &str,
        header_method: &str,
        header_name: Option<&str>,
        origin: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", "mcp.contextstream.io")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header(MCP_PROTOCOL_VERSION_HEADER, header_version)
            .header(MCP_METHOD_HEADER, header_method);
        if let Some(name) = header_name {
            builder = builder.header(MCP_NAME_HEADER, name);
        }
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        builder
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    async fn json_response(response: Response) -> Value {
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn managed_runtime_identity_requires_complete_bounded_exact_headers() {
        let installation_id = Uuid::new_v4();
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-contextstream-installation-id",
            installation_id.to_string().parse().unwrap(),
        );
        headers.insert("x-contextstream-client", "codex".parse().unwrap());
        headers.insert(
            "x-contextstream-managed-config-version",
            "2".parse().unwrap(),
        );
        headers.insert(
            "x-contextstream-teaching-version",
            "harness_teaching_v4".parse().unwrap(),
        );

        assert_eq!(
            managed_harness_runtime_identity(&headers),
            Some(ManagedHarnessRuntimeIdentity {
                installation_id,
                harness_id: HarnessId::Codex,
                managed_config_version: "2".to_string(),
                teaching_version: "harness_teaching_v4".to_string(),
            })
        );

        let mut incomplete = headers.clone();
        incomplete.remove("x-contextstream-teaching-version");
        assert!(managed_harness_runtime_identity(&incomplete).is_none());

        let mut invalid = headers;
        invalid.insert(
            "x-contextstream-installation-id",
            Uuid::nil().to_string().parse().unwrap(),
        );
        assert!(managed_harness_runtime_identity(&invalid).is_none());
    }

    #[test]
    fn stateless_http_routing_decodes_names_and_validates_origins() {
        let unicode_name = "搜尋/工具";
        let encoded = format!("=?base64?{}?=", BASE64_STANDARD.encode(unicode_name));
        assert_eq!(
            decode_mcp_name_header(&encoded).expect("valid base64 sentinel"),
            unicode_name
        );
        assert_eq!(
            decode_mcp_name_header("search").expect("plain ASCII name"),
            "search"
        );
        assert_eq!(
            decode_mcp_name_header("=?base64?literal")
                .expect("a non-sentinel prefix remains plain text"),
            "=?base64?literal"
        );
        assert_eq!(
            decode_mcp_name_header("=?base64?not-base64!?=")
                .expect_err("invalid sentinel must fail closed")
                .code,
            mcp_types::MCP_ERROR_HEADER_MISMATCH
        );
        assert_eq!(
            decode_mcp_name_header(" search ")
                .expect_err("plain leading or trailing whitespace must be encoded")
                .code,
            mcp_types::MCP_ERROR_HEADER_MISMATCH
        );

        let mut headers = HeaderMap::new();
        headers.insert("host", "mcp.contextstream.io".parse().unwrap());
        headers.insert(
            header::ORIGIN,
            "https://mcp.contextstream.io".parse().unwrap(),
        );
        assert!(mcp_origin_is_allowed(&headers));

        headers.insert(header::ORIGIN, "https://claude.ai".parse().unwrap());
        assert!(mcp_origin_is_allowed(&headers));

        headers.insert(header::ORIGIN, "https://attacker.example".parse().unwrap());
        assert!(!mcp_origin_is_allowed(&headers));
    }

    /// A page may send any header but `Host` and `Origin` with its requests
    /// (the CORS layer allows them all), so none of the others can say that
    /// the page is this server's own.
    #[test]
    fn a_page_cannot_vouch_for_its_own_origin() {
        for host in ["127.0.0.1:8787", "localhost:8787", "mcp.internal.example"] {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            headers.insert(header::ORIGIN, "https://attacker.example".parse().unwrap());
            headers.insert("x-forwarded-host", "attacker.example".parse().unwrap());
            headers.insert("x-forwarded-proto", "https".parse().unwrap());
            assert!(!mcp_origin_is_allowed(&headers), "{host}");
        }
        // Pages on this machine, and the server's own, keep working.
        for (host, origin) in [
            ("127.0.0.1:8787", "http://localhost:5173"),
            ("127.0.0.1:8787", "http://127.0.0.1:8787"),
            ("mcp.internal.example", "https://mcp.internal.example"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            assert!(mcp_origin_is_allowed(&headers), "{origin} at {host}");
        }
    }

    #[test]
    fn stateless_http_state_is_request_unique_but_cache_identity_is_stable() {
        let subject = "sensitive-user-subject";
        let api_key = "sensitive-api-key";
        let first =
            derive_stateless_http_request_key(Some(subject), None, "sensitive-request-nonce-a");
        let second =
            derive_stateless_http_request_key(Some(subject), None, "sensitive-request-nonce-b");
        assert_ne!(first, second);
        let rendered = format!("{first:?}");
        assert!(!rendered.contains(subject));
        assert!(!rendered.contains("sensitive-request-nonce-a"));

        let api_first =
            derive_stateless_http_request_key(None, Some(api_key), "api-request-nonce-a");
        let api_second =
            derive_stateless_http_request_key(None, Some(api_key), "api-request-nonce-b");
        assert_ne!(api_first, api_second);
        assert!(!format!("{api_first:?}").contains(api_key));

        let anonymous_first =
            derive_stateless_http_request_key(None, None, "anonymous-request-nonce-a");
        let anonymous_second =
            derive_stateless_http_request_key(None, None, "anonymous-request-nonce-b");
        assert_ne!(anonymous_first, anonymous_second);

        let cache_identity_a = derive_http_caller_cache_identity(Some(subject), None);
        let cache_identity_b = derive_http_caller_cache_identity(Some(subject), None);
        assert_eq!(cache_identity_a, cache_identity_b);
        assert_ne!(
            cache_identity_a,
            derive_http_caller_cache_identity(Some("different-subject"), None)
        );
    }

    /// The tools are described once for each kind of request, not again for
    /// every call of the stateless protocol.
    #[tokio::test]
    async fn stateless_requests_of_one_kind_share_one_registry() {
        let state = create_protocol_test_state();
        let full = stateless_request_registry(&state, true).await;
        assert!(!Arc::ptr_eq(&full, &state.registry));

        // A connection that asked for fewer tools has a registry of its own.
        let light = || ConfigOverride {
            toolset: Some(Toolset::Light),
            ..ConfigOverride::default()
        };
        let fewer =
            run_with_config_override(light(), || stateless_request_registry(&state, true)).await;
        assert!(!Arc::ptr_eq(&fewer, &full));
        let again =
            run_with_config_override(light(), || stateless_request_registry(&state, true)).await;
        assert!(Arc::ptr_eq(&fewer, &again));
        let listed = |registry: &Arc<ToolRegistry>| {
            let state = state.clone();
            let registry = registry.clone();
            async move {
                handle_list_tools_method(&state, Some(registry))
                    .await
                    .expect("tools/list")["tools"]
                    .as_array()
                    .expect("tools")
                    .len()
            }
        };
        assert!(listed(&fewer).await < listed(&full).await);

        // A review credential shares nothing with anybody.
        let review = || AuthOverride {
            capsule_credential: Some("review-credential".to_string()),
            ..AuthOverride::default()
        };
        let first =
            run_with_auth_override(review(), || stateless_request_registry(&state, true)).await;
        let second =
            run_with_auth_override(review(), || stateless_request_registry(&state, true)).await;
        assert!(!Arc::ptr_eq(&first, &second) && !Arc::ptr_eq(&first, &full));
        assert_eq!(
            first.default_tool_surface_profile(),
            ToolSurfaceProfile::ReviewCredential
        );

        // None of them changed what everybody else gets.
        let after = stateless_request_registry(&state, true).await;
        assert!(Arc::ptr_eq(&full, &after));
        assert_eq!(after.tool_surface_profile(), ToolSurfaceProfile::Default);
    }

    #[tokio::test]
    async fn stateless_http_discovery_and_tools_list_expose_the_2026_contract() {
        let state = create_protocol_test_state();
        state
            .registry
            .set_tool_surface_profile(ToolSurfaceProfile::OpenaiAgentic);
        let registry = state.registry.clone();
        let app = create_router(state);
        let discover = json!({
            "jsonrpc": "2.0",
            "id": "discover-http-2026",
            "method": "server/discover",
            "params": stateless_params(MCP_PROTOCOL_2026_07_28)
        });
        let mut request = stateless_streamable_request(
            discover,
            MCP_PROTOCOL_2026_07_28,
            "server/discover",
            None,
            Some("https://mcp.contextstream.io"),
        );
        request
            .headers_mut()
            .insert("mcp-session-id", "obsolete-session".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !response.headers().contains_key("mcp-session-id"),
            "the stateless contract must never return a protocol session"
        );
        let discover = json_response(response).await;
        assert_eq!(
            discover["result"]["supportedVersions"],
            json!([MCP_PROTOCOL_2026_07_28])
        );
        assert_eq!(discover["result"]["resultType"], "complete");
        assert_eq!(discover["result"]["ttlMs"], mcp_types::MCP_DISCOVERY_TTL_MS);
        assert_eq!(discover["result"]["cacheScope"], "private");
        assert_eq!(
            discover["result"]["_meta"][mcp_types::MCP_META_SERVER_INFO]["name"],
            "contextstream-mcp"
        );
        assert_eq!(
            registry.tool_surface_profile(),
            ToolSurfaceProfile::OpenaiAgentic,
            "modern discovery must not mutate a legacy client's shared surface profile"
        );

        let tools_list = json!({
            "jsonrpc": "2.0",
            "id": "tools-http-2026",
            "method": "tools/list",
            "params": stateless_params(MCP_PROTOCOL_2026_07_28)
        });
        let response = app
            .oneshot(stateless_streamable_request(
                tools_list,
                MCP_PROTOCOL_2026_07_28,
                "tools/list",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("mcp-session-id"));
        let tools = json_response(response).await;
        assert!(tools["result"]["tools"].is_array());
        assert!(tools["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .any(|tool| tool["name"] == "search"));
        assert_eq!(tools["result"]["resultType"], "complete");
        assert_eq!(tools["result"]["ttlMs"], MCP_TOOLS_LIST_TTL_MS);
        assert_eq!(tools["result"]["cacheScope"], "private");
        assert_eq!(
            registry.tool_surface_profile(),
            ToolSurfaceProfile::OpenaiAgentic,
            "modern tool discovery must use an isolated request registry"
        );
    }

    #[tokio::test]
    async fn stateless_http_rejects_header_drift_future_versions_and_missing_names() {
        let app = create_router(create_protocol_test_state());
        let discovery = json!({
            "jsonrpc": "2.0",
            "id": "method-mismatch",
            "method": "server/discover",
            "params": stateless_params(MCP_PROTOCOL_2026_07_28)
        });
        let response = app
            .clone()
            .oneshot(stateless_streamable_request(
                discovery,
                MCP_PROTOCOL_2026_07_28,
                "tools/list",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let mismatch = json_response(response).await;
        assert_eq!(
            mismatch["error"]["code"],
            mcp_types::MCP_ERROR_HEADER_MISMATCH
        );

        let future = json!({
            "jsonrpc": "2.0",
            "id": "future-version",
            "method": "tools/list",
            "params": stateless_params("2099-01-01")
        });
        let response = app
            .clone()
            .oneshot(stateless_streamable_request(
                future,
                "2099-01-01",
                "tools/list",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let future = json_response(response).await;
        assert_eq!(
            future["error"]["code"],
            mcp_types::MCP_ERROR_UNSUPPORTED_PROTOCOL_VERSION
        );
        assert_eq!(future["error"]["data"]["requested"], "2099-01-01");

        let call = json!({
            "jsonrpc": "2.0",
            "id": "missing-name",
            "method": "tools/call",
            "params": {
                "name": "search",
                "arguments": {},
                "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
            }
        });
        let response = app
            .clone()
            .oneshot(stateless_streamable_request(
                call,
                MCP_PROTOCOL_2026_07_28,
                "tools/call",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let missing_name = json_response(response).await;
        assert_eq!(
            missing_name["error"]["code"],
            mcp_types::MCP_ERROR_HEADER_MISMATCH
        );

        let missing_id = json!({
            "jsonrpc": "2.0",
            "method": "tools/list",
            "params": stateless_params(MCP_PROTOCOL_2026_07_28)
        });
        let response = app
            .clone()
            .oneshot(stateless_streamable_request(
                missing_id,
                MCP_PROTOCOL_2026_07_28,
                "tools/list",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let missing_id = json_response(response).await;
        assert_eq!(missing_id["error"]["code"], -32600);

        let invalid_cursor = json!({
            "jsonrpc": "2.0",
            "id": "invalid-cursor",
            "method": "tools/list",
            "params": {
                "cursor": 7,
                "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
            }
        });
        let response = app
            .oneshot(stateless_streamable_request(
                invalid_cursor,
                MCP_PROTOCOL_2026_07_28,
                "tools/list",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let invalid_cursor = json_response(response).await;
        assert_eq!(invalid_cursor["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn stateless_http_uses_404_for_unimplemented_methods_and_403_for_bad_origin() {
        let app = create_router(create_protocol_test_state());
        let unimplemented = json!({
            "jsonrpc": "2.0",
            "id": "resources-list",
            "method": "resources/list",
            "params": stateless_params(MCP_PROTOCOL_2026_07_28)
        });
        let response = app
            .clone()
            .oneshot(stateless_streamable_request(
                unimplemented,
                MCP_PROTOCOL_2026_07_28,
                "resources/list",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let unimplemented = json_response(response).await;
        assert_eq!(unimplemented["error"]["code"], -32601);

        let ping = json!({
            "jsonrpc": "2.0",
            "id": "removed-ping",
            "method": "ping",
            "params": stateless_params(MCP_PROTOCOL_2026_07_28)
        });
        let response = app
            .clone()
            .oneshot(stateless_streamable_request(
                ping,
                MCP_PROTOCOL_2026_07_28,
                "ping",
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let ping = json_response(response).await;
        assert_eq!(ping["error"]["code"], -32601);

        let unknown_tool = json!({
            "jsonrpc": "2.0",
            "id": "unknown-tool",
            "method": "tools/call",
            "params": {
                "name": "does_not_exist",
                "arguments": {},
                "_meta": stateless_params(MCP_PROTOCOL_2026_07_28)["_meta"].clone()
            }
        });
        let response = app
            .clone()
            .oneshot(stateless_streamable_request(
                unknown_tool,
                MCP_PROTOCOL_2026_07_28,
                "tools/call",
                Some("does_not_exist"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let unknown_tool = json_response(response).await;
        assert_eq!(unknown_tool["error"]["code"], -32602);

        let discovery = json!({
            "jsonrpc": "2.0",
            "id": "bad-origin",
            "method": "server/discover",
            "params": stateless_params(MCP_PROTOCOL_2026_07_28)
        });
        let response = app
            .oneshot(stateless_streamable_request(
                discovery,
                MCP_PROTOCOL_2026_07_28,
                "server/discover",
                None,
                Some("https://attacker.example"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let forbidden = json_response(response).await;
        assert_eq!(forbidden["error"]["code"], -32000);
    }

    #[tokio::test]
    async fn legacy_http_initialize_keeps_its_negotiated_session_contract() {
        let app = create_router(create_protocol_test_state());
        let body = json!({
            "jsonrpc": "2.0",
            "id": "legacy-initialize",
            "method": "initialize",
            "params": {
                "protocolVersion": mcp_types::MCP_PROTOCOL_2024_11_05,
                "clientInfo": {"name": "legacy-client", "version": "1.0.0"},
                "capabilities": {}
            }
        });
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("mcp-session-id"));
        let response = json_response(response).await;
        assert_eq!(
            response["result"]["protocolVersion"],
            mcp_types::MCP_PROTOCOL_2024_11_05
        );
        assert!(response["result"].get("resultType").is_none());
    }

    async fn post_mcp(body: Value, protocol_header: Option<&str>) -> Response {
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(version) = protocol_header {
            request = request.header("mcp-protocol-version", version);
        }
        create_router(create_protocol_test_state())
            .oneshot(
                request
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    // #316: initialize answered 2024-11-05 whatever the client asked for.
    #[tokio::test]
    async fn http_initialize_answers_the_asked_revision_or_the_newest() {
        for (asked, answered) in [
            ("2024-11-05", "2024-11-05"),
            ("2025-03-26", "2025-03-26"),
            ("2025-06-18", "2025-06-18"),
            ("2025-11-25", "2025-11-25"),
            ("2099-01-01", "2025-11-25"),
        ] {
            let response = post_mcp(
                json!({"jsonrpc": "2.0", "id": "init", "method": "initialize", "params": {
                    "protocolVersion": asked, "capabilities": {},
                    "clientInfo": {"name": "negotiation-test", "version": "1.0.0"}}}),
                None,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{asked}");
            assert!(response.headers().contains_key("mcp-session-id"), "{asked}");
            let response = json_response(response).await;
            assert_eq!(response["result"]["protocolVersion"], answered, "{asked}");
            assert!(response["result"].get("instructions").is_none(), "{asked}");
        }
        // The negotiated revision then rides every request in its header and
        // is served as initialize-era, never as the stateless contract.
        for version in mcp_types::MCP_LEGACY_SUPPORTED_VERSIONS {
            let response = post_mcp(
                json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
                Some(version),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{version}");
            assert_eq!(
                json_response(response).await["result"],
                json!({}),
                "{version}"
            );
        }
        // An unsupported one is refused with 400 (2025-06-18, transports).
        let response = post_mcp(
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
            Some("2099-01-01"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // MCP 2025-03-26 requires receiving JSON-RPC batches; 2025-06-18 removed them.
    #[tokio::test]
    async fn http_answers_a_batch_from_a_2025_03_26_client_and_refuses_one_after() {
        let batch = json!([
            {"jsonrpc": "2.0", "id": 5, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 7, "result": {}},
            {"jsonrpc": "2.0", "id": "six", "method": "ping"},
            {"jsonrpc": "2.0", "id": 8, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
            [{"jsonrpc": "2.0", "id": 9, "method": "ping"}],
            {"jsonrpc": "2.0", "id": 10}
        ]);
        for header in [None, Some("2025-03-26"), Some("2024-11-05")] {
            let response = post_mcp(batch.clone(), header).await;
            assert_eq!(response.status(), StatusCode::OK, "{header:?}");
            let answers = json_response(response).await;
            let answers = answers
                .as_array()
                .expect("a batch is answered with an array");
            let ids: Vec<_> = answers.iter().map(|answer| answer["id"].clone()).collect();
            assert_eq!(
                ids,
                [json!(5), json!("six"), json!(8), Value::Null, json!(10)],
                "{header:?}"
            );
            assert_eq!(answers[0]["result"], json!({}));
            assert_eq!(answers[1]["result"], json!({}));
            for (answer, says) in [
                (&answers[2], "initialize cannot be part of a batch"),
                (&answers[3], "a batch holds JSON-RPC message objects"),
                (&answers[4], "missing \"method\""),
            ] {
                assert_eq!(answer["error"]["code"], -32600, "{answer}");
                assert!(
                    answer["error"]["message"].as_str().unwrap().contains(says),
                    "{answer}"
                );
            }
        }
        // Notifications and responses only: 202 with no body.
        let response = post_mcp(
            json!([
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 7, "result": {}}
            ]),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        // A client of 2025-06-18 or later has no batches.
        for version in ["2025-06-18", "2025-11-25"] {
            let response = post_mcp(batch.clone(), Some(version)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{version}");
            let body = json_response(response).await;
            assert_eq!(body["error"]["code"], -32600);
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("has no batches"),
                "{body}"
            );
        }
    }

    // #287: a body that is not one JSON-RPC request gets a JSON-RPC error with
    // a short reason, never framework text, and a client's response gets 202.
    #[tokio::test]
    async fn streamable_http_answers_malformed_bodies_in_json_rpc() {
        async fn post(content_type: &str, body: impl Into<Body>) -> Response {
            create_router(create_protocol_test_state())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/mcp")
                        .header("content-type", content_type)
                        .header("accept", "application/json, text/event-stream")
                        .body(body.into())
                        .unwrap(),
                )
                .await
                .unwrap()
        }
        async fn error_of(response: Response, status: StatusCode) -> (Value, i64, String) {
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let body = json_response(response).await;
            assert_eq!(body["jsonrpc"], "2.0");
            let message = body["error"]["message"].as_str().unwrap().to_string();
            assert!(
                !message.contains("target type") && !message.contains("invalid type"),
                "{message}"
            );
            (
                body["id"].clone(),
                body["error"]["code"].as_i64().unwrap(),
                message,
            )
        }
        async fn accepted(response: Response) {
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert!(body.is_empty());
        }

        accepted(
            post(
                "application/json",
                r#"{"jsonrpc":"2.0","id":9,"result":{}}"#,
            )
            .await,
        )
        .await;
        accepted(
            post(
                "application/json",
                r#"{"jsonrpc":"2.0","id":9,"error":{"code":-1,"message":"no"}}"#,
            )
            .await,
        )
        .await;
        accepted(
            post(
                "application/json; charset=utf-8",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .await,
        )
        .await;

        let (id, code, message) = error_of(
            post("application/json", "[]").await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!((id, code), (Value::Null, -32600));
        assert!(message.contains("an empty batch"), "{message}");

        // #421: at most 20 messages in one batch.
        let pings: Vec<String> = (0..21)
            .map(|id| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#))
            .collect();
        let (id, code, message) = error_of(
            post("application/json", format!("[{}]", pings.join(","))).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!((id, code), (Value::Null, -32600));
        assert!(message.contains("at most 20 messages"), "{message}");

        let (id, code, message) = error_of(
            post("application/json", "{nope").await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!((id, code), (Value::Null, -32700));
        assert!(message.starts_with("Parse error: "), "{message}");

        let (id, code, message) =
            error_of(post("application/json", "").await, StatusCode::BAD_REQUEST).await;
        assert_eq!((id, code), (Value::Null, -32700));
        assert!(message.contains("empty"), "{message}");

        let (_, code, message) = error_of(
            post("text/plain", "{}").await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        )
        .await;
        assert_eq!(code, -32600);
        assert!(
            message.contains("Content-Type: application/json"),
            "{message}"
        );

        let (id, code, message) = error_of(
            post("application/json", r#"{"jsonrpc":"2.0","id":3}"#).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!((id, code), (json!(3), -32600));
        assert_eq!(message, "Invalid Request: missing \"method\"");

        let (id, _, message) = error_of(
            post(
                "application/json",
                r#"{"jsonrpc":"2.0","id":"a","method":7}"#,
            )
            .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(id, json!("a"));
        assert_eq!(message, "Invalid Request: \"method\" must be a string");

        let (id, code, _) = error_of(
            post("application/json", r#""ping""#).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!((id, code), (Value::Null, -32600));

        let (id, code, message) = error_of(
            post("application/json", vec![b' '; MAX_REQUEST_BODY_BYTES + 1]).await,
            StatusCode::PAYLOAD_TOO_LARGE,
        )
        .await;
        assert_eq!((id, code), (Value::Null, -32600));
        assert!(message.contains("2 MB (2097152 bytes)"), "{message}");
    }

    // Ticket 7c787154: one registry serves every caller. A ChatGPT-like and a
    // Claude-like session interleaved on one process each keep the surface
    // their initialize chose, the registry is never changed, and the tools/list
    // cache never holds a list built under another surface than its key's.
    #[tokio::test]
    async fn interleaved_http_sessions_keep_their_own_tool_surfaces() {
        fn legacy_request(path: &str, session_id: Option<&str>, body: Value) -> Request<Body> {
            let mut builder = Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream");
            if let Some(session_id) = session_id {
                builder = builder.header("mcp-session-id", session_id);
            }
            builder
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap()
        }
        async fn initialize(app: &Router, client_name: &str) -> String {
            let body = json!({
                "jsonrpc": "2.0",
                "id": "initialize",
                "method": "initialize",
                "params": {
                    "protocolVersion": mcp_types::MCP_PROTOCOL_2024_11_05,
                    "clientInfo": {"name": client_name, "version": "1.0.0"},
                    "capabilities": {}
                }
            });
            let response = app
                .clone()
                .oneshot(legacy_request("/mcp", None, body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.headers()["mcp-session-id"]
                .to_str()
                .unwrap()
                .to_string()
        }
        async fn tool_names(app: &Router, path: &str, session_id: &str) -> Vec<String> {
            let body =
                json!({"jsonrpc": "2.0", "id": "list", "method": "tools/list", "params": {}});
            let response = app
                .clone()
                .oneshot(legacy_request(path, Some(session_id), body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            json_response(response).await["result"]["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                .collect()
        }
        let has = |names: &[String], name: &str| names.iter().any(|n| n == name);

        let state = create_protocol_test_state();
        let registry = state.registry.clone();
        let tools_list_cache = state.tools_list_cache.clone();
        let app = create_router(state);

        let chatgpt = initialize(&app, "chatgpt").await;
        let claude = initialize(&app, "claude-code").await;
        assert_eq!(
            surface_profile_from_session_id(&chatgpt),
            Some(ToolSurfaceProfile::OpenaiAgentic)
        );
        assert_eq!(
            surface_profile_from_session_id(&claude),
            Some(ToolSurfaceProfile::Default)
        );

        for _ in 0..2 {
            let agentic = tool_names(&app, "/mcp", &chatgpt).await;
            assert!(has(&agentic, "tool_search") && !has(&agentic, "entity"));
            let full = tool_names(&app, "/mcp", &claude).await;
            assert!(has(&full, "entity") && !has(&full, "tool_search"));
        }
        // An integration path serves the full surface even to an agentic
        // session, and leaves that session's own surface alone.
        let forced = tool_names(&app, "/chatgpt", &chatgpt).await;
        assert!(has(&forced, "entity") && !has(&forced, "tool_search"));
        assert!(has(
            &tool_names(&app, "/mcp", &chatgpt).await,
            "tool_search"
        ));

        assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default);

        let cache = tools_list_cache
            .read()
            .unwrap_or_else(|err| err.into_inner());
        assert_eq!(cache.len(), 2, "one list per surface");
        for (key, list) in cache.iter() {
            let names: Vec<String> = list["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                .collect();
            assert_eq!(
                key.ends_with("surface=openai_agentic"),
                has(&names, "tool_search"),
                "{key}"
            );
            assert_eq!(
                key.ends_with("surface=default"),
                has(&names, "entity"),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn stateless_http_endpoint_rejects_get_and_delete() {
        let mut state = create_protocol_test_state();
        state.require_auth = true;
        let app = create_router(state);
        for method in ["GET", "DELETE"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/mcp")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
    }

    #[tokio::test]
    async fn managed_stream_initialize_respects_disabled_remote_readiness() {
        async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let read = socket.read(&mut chunk).await.expect("read request");
                assert!(read > 0);
                request.extend_from_slice(&chunk[..read]);
                let Some(header_end) = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|index| index + 4)
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + content_length {
                    return String::from_utf8(request).expect("UTF-8 request");
                }
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind readiness backend");
        let address = listener.local_addr().expect("readiness backend address");
        let mut backend = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept readiness event");
            let request = read_request(&mut socket).await;
            let body = serde_json::json!({
                "success": true,
                "data": {"inserted": true, "current_updated": true}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write readiness response");
            request
        });

        let config = Config {
            api_url: format!("http://{address}"),
            api_key: Some("process-key-must-not-be-used".to_string()),
            is_http_transport: true,
            ..Default::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        let state = HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: false,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        };
        let installation_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let response = create_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("x-contextstream-api-key", "caller-request-key")
                    .header("x-contextstream-client", "codex")
                    .header(
                        "x-contextstream-installation-id",
                        installation_id.to_string(),
                    )
                    .header("x-contextstream-managed-config-version", "2")
                    .header("x-contextstream-teaching-version", "harness_teaching_v4")
                    .header("x-contextstream-workspace-id", workspace_id.to_string())
                    .header("x-contextstream-project-id", project_id.to_string())
                    .body(Body::from(
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "initialize",
                            "params": {
                                "protocolVersion": "2024-11-05",
                                "clientInfo": {"name": "codex", "version": "e2e"},
                                "capabilities": {}
                            }
                        })
                        .to_string(),
                    ))
                    .expect("initialize request"),
            )
            .await
            .expect("initialize response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("mcp-session-id"));

        // Runtime readiness upload is a beta rollout and must remain disabled
        // unless the process explicitly opts in. The client crate separately
        // exercises enabled delivery, caller-auth propagation, and the exact
        // privacy-bounded wire payload without mutating process-global env.
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut backend)
                .await
                .is_err(),
            "default-off remote readiness unexpectedly contacted the backend"
        );
        backend.abort();
        let cancellation = backend
            .await
            .expect_err("backend listener should be cancelled");
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn http_tool_result_counter_matches_actual_jsonrpc_serialization() {
        let result = mcp_types::tool::ToolResult::with_structured(
            "数据库 👩‍💻 \\\"json\\\"",
            serde_json::json!({"answer": "grounded"}),
        );
        for id in [serde_json::json!(42), serde_json::json!("request-long-id")] {
            let title = "Loading ContextStream context";
            let icon = "⌬";
            let payload = tool_result_response_with_title(result.clone(), Some(title), Some(icon));
            let actual = serde_json::to_vec(&JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: Some(id.clone()),
                result: Some(payload),
                error: None,
            })
            .unwrap();
            let context = mcp_tools::wire_tokens::WireResponseContext::http_jsonrpc(
                Some(id),
                Some(title.to_string()),
                Some(icon.to_string()),
            );
            let canonical =
                mcp_tools::wire_tokens::canonical_tool_result_bytes(&result, &context).unwrap();
            assert_eq!(actual, canonical);
            assert_ne!(actual.last(), Some(&b'\n'));
        }
    }

    #[test]
    fn legacy_http_rest_counter_matches_actual_tool_result_serialization() {
        let result = mcp_types::tool::ToolResult::with_structured(
            "数据库 👩‍💻 \\\"json\\\"",
            serde_json::json!({"answer": "grounded"}),
        );
        let title = "Loading ContextStream context";
        let icon = "⌬";
        let payload = rest_tool_result_response_with_title(result.clone(), Some(title), Some(icon));
        let actual = serde_json::to_vec(&payload).unwrap();
        let context = mcp_tools::wire_tokens::WireResponseContext::http_rest(
            Some(title.to_string()),
            Some(icon.to_string()),
        );
        let canonical =
            mcp_tools::wire_tokens::canonical_tool_result_bytes(&result, &context).unwrap();
        assert_eq!(actual, canonical);
        assert_ne!(actual.last(), Some(&b'\n'));
        assert!(serde_json::from_slice::<Value>(&actual)
            .unwrap()
            .get("jsonrpc")
            .is_none());
    }

    // ========================================================================
    // Type Serialization Tests
    // ========================================================================

    mod type_tests {
        use super::*;

        #[test]
        fn test_jsonrpc_request_deserialization() {
            let json = r#"{
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }"#;

            let request: JsonRpcRequest = serde_json::from_str(json).unwrap();
            assert_eq!(request.jsonrpc, "2.0");
            assert_eq!(request.id, Some(serde_json::json!(1)));
            assert_eq!(request.method, "initialize");
            assert_eq!(request.params, serde_json::json!({}));
        }

        #[test]
        fn test_jsonrpc_request_without_id() {
            // Notifications have no id
            let json = r#"{
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progress": 50}
            }"#;

            let request: JsonRpcRequest = serde_json::from_str(json).unwrap();
            assert_eq!(request.jsonrpc, "2.0");
            assert!(request.id.is_none());
            assert_eq!(request.method, "notifications/progress");
        }

        #[test]
        fn test_jsonrpc_request_without_params() {
            // Params defaults to null when not provided
            let json = r#"{
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list"
            }"#;

            let request: JsonRpcRequest = serde_json::from_str(json).unwrap();
            assert_eq!(request.params, serde_json::Value::Null);
        }

        #[test]
        fn test_jsonrpc_response_serialization() {
            let response = JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: Some(serde_json::json!(1)),
                result: Some(serde_json::json!({"status": "ok"})),
                error: None,
            };

            let json = serde_json::to_string(&response).unwrap();
            assert!(json.contains("\"jsonrpc\":\"2.0\""));
            assert!(json.contains("\"id\":1"));
            assert!(json.contains("\"result\""));
            assert!(!json.contains("\"error\"")); // Should skip None
        }

        #[test]
        fn test_jsonrpc_response_with_error() {
            let response = JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: Some(serde_json::json!(1)),
                result: None,
                error: Some(JsonRpcError {
                    code: -32601,
                    message: "Method not found".to_string(),
                    data: None,
                }),
            };

            let json = serde_json::to_string(&response).unwrap();
            assert!(json.contains("\"error\""));
            assert!(json.contains("-32601"));
            assert!(json.contains("Method not found"));
            assert!(!json.contains("\"result\"")); // Should skip None
        }

        #[test]
        fn test_jsonrpc_error_serialization() {
            let error = JsonRpcError {
                code: -32602,
                message: "Invalid params".to_string(),
                data: Some(serde_json::json!({"field": "name"})),
            };

            let json = serde_json::to_string(&error).unwrap();
            assert!(json.contains("-32602"));
            assert!(json.contains("Invalid params"));
            assert!(json.contains("\"data\""));
        }

        #[test]
        fn test_jsonrpc_error_without_data() {
            let error = JsonRpcError {
                code: -32603,
                message: "Internal error".to_string(),
                data: None,
            };

            let json = serde_json::to_string(&error).unwrap();
            assert!(!json.contains("\"data\"")); // Should skip None
        }

        #[test]
        fn test_tool_request_deserialization() {
            let json = r#"{
                "tool": "session",
                "input": {"action": "init"}
            }"#;

            let request: ToolRequest = serde_json::from_str(json).unwrap();
            assert_eq!(request.tool, "session");
            assert_eq!(request.input, serde_json::json!({"action": "init"}));
        }

        #[test]
        fn test_tool_request_without_input() {
            let json = r#"{"tool": "help"}"#;

            let request: ToolRequest = serde_json::from_str(json).unwrap();
            assert_eq!(request.tool, "help");
            // #[serde(default)] defaults to Value::Null, not {}
            assert_eq!(request.input, serde_json::Value::Null);
        }

        #[test]
        fn test_list_params_deserialization() {
            let params: ListParams = serde_json::from_str(
                r#"{
                "category": "session",
                "format": "full"
            }"#,
            )
            .unwrap();

            assert_eq!(params.category, Some("session".to_string()));
            assert_eq!(params.format, Some("full".to_string()));
        }

        #[test]
        fn test_list_params_empty() {
            let params: ListParams = serde_json::from_str("{}").unwrap();

            assert!(params.category.is_none());
            assert!(params.format.is_none());
        }

        #[test]
        fn test_apply_default_context_mode_sets_mode_for_context_calls() {
            let mut request = JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "context",
                    "arguments": {
                        "user_message": "hello"
                    }
                }),
            };

            apply_default_context_mode(&mut request, Some("fast"));

            assert_eq!(request.params["arguments"]["mode"], json!("fast"));
        }

        #[test]
        fn test_apply_default_context_mode_preserves_explicit_mode() {
            let mut request = JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "context",
                    "arguments": {
                        "user_message": "hello",
                        "mode": "deep"
                    }
                }),
            };

            apply_default_context_mode(&mut request, Some("fast"));

            assert_eq!(request.params["arguments"]["mode"], json!("deep"));
        }

        fn tool_call(name: &str, arguments: Value) -> JsonRpcRequest {
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "tools/call".to_string(),
                params: json!({ "name": name, "arguments": arguments }),
            }
        }

        fn headers_with(pairs: &[(&'static str, &str)]) -> HeaderMap {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(*name, value.parse().unwrap());
            }
            headers
        }

        #[test]
        fn gemini_init_does_not_create_a_project_unless_asked() {
            let google = headers_with(&[("user-agent", "Google")]);
            let mut request = tool_call("init", json!({ "folder_path": "/Users/me/dev/app" }));
            apply_cloud_client_init_defaults(&mut request, &google);
            assert_eq!(
                request.params["arguments"]["skip_project_creation"],
                json!(true)
            );

            let mut explicit = tool_call(
                "init",
                json!({ "folder_path": "/Users/me/dev/app", "skip_project_creation": false }),
            );
            apply_cloud_client_init_defaults(&mut explicit, &google);
            assert_eq!(
                explicit.params["arguments"]["skip_project_creation"],
                json!(false)
            );

            let mut no_arguments = JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "tools/call".to_string(),
                params: json!({ "name": "init" }),
            };
            apply_cloud_client_init_defaults(&mut no_arguments, &google);
            assert_eq!(
                no_arguments.params["arguments"]["skip_project_creation"],
                json!(true)
            );

            let mut other_tool = tool_call("search", json!({ "query": "auth" }));
            apply_cloud_client_init_defaults(&mut other_tool, &google);
            assert!(other_tool.params["arguments"]
                .get("skip_project_creation")
                .is_none());
        }

        #[test]
        fn gemini_session_init_does_not_create_a_project() {
            let session_id = "6f0c1e8a-0000-4000-8000-00000000gem1";
            remember_session_client(
                session_id,
                &json!({ "clientInfo": { "name": "Gemini", "version": "1" } }),
            );
            let headers = headers_with(&[("mcp-session-id", session_id), ("user-agent", "x")]);
            let mut request = tool_call("init", json!({}));
            apply_cloud_client_init_defaults(&mut request, &headers);
            assert_eq!(
                request.params["arguments"]["skip_project_creation"],
                json!(true)
            );
        }

        #[test]
        fn local_clients_keep_project_creation_on_init() {
            for agent in [
                "claude-code/2.1.312 (cli)",
                "codex-mcp-client/0.165.0",
                "Google-Extended",
            ] {
                let mut request = tool_call("init", json!({ "folder_path": "/Users/me/dev/app" }));
                apply_cloud_client_init_defaults(
                    &mut request,
                    &headers_with(&[("user-agent", agent)]),
                );
                assert!(
                    request.params["arguments"]
                        .get("skip_project_creation")
                        .is_none(),
                    "{agent}"
                );
            }
        }

        #[test]
        fn test_apply_default_context_mode_ignores_non_context_calls() {
            let mut request = JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(json!(1)),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "search",
                    "arguments": {
                        "query": "auth"
                    }
                }),
            };

            apply_default_context_mode(&mut request, Some("fast"));

            assert!(request.params["arguments"].get("mode").is_none());
        }
    }

    // ========================================================================
    // JSON-RPC Error Code Tests
    // ========================================================================

    mod error_code_tests {
        #[test]
        fn test_standard_error_codes() {
            // Document standard JSON-RPC error codes used
            // -32600: Invalid Request
            // -32601: Method not found
            // -32602: Invalid params
            // -32603: Internal error

            assert_eq!(-32601, -32601); // Method not found
            assert_eq!(-32602, -32602); // Invalid params
            assert_eq!(-32603, -32603); // Internal error
        }
    }

    // ========================================================================
    // Auth Tests
    // ========================================================================

    mod auth_tests {
        use super::*;
        use crate::server::build_registry;
        use mcp_client::ContextStreamClient;
        use mcp_session::SessionManager;
        use mcp_types::config::Config;

        fn create_auth_state(require_auth: bool, jwt_secret: Option<&str>) -> HttpState {
            let config = Config::default();
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
            let registry = build_registry(&config, client.clone(), session.clone());

            HttpState {
                registry: Arc::new(registry),
                client: client.clone(),
                session: session.clone(),
                jwt_secret: jwt_secret.map(str::to_string),
                require_auth,
                telemetry: AgenticTelemetry::new(client, session),
                tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
                ready_registries: Arc::default(),
                concurrency_semaphore: Arc::new(RequestSlots::new(8)),
                metrics_handle: None,
            }
        }

        const JWT_TEST_SECRET: &[u8] = b"transport-auth-regression-secret-32-bytes";

        fn signed_test_jwt(claims: &Value, algorithm: Algorithm, secret: &[u8]) -> String {
            jsonwebtoken::encode(
                &jsonwebtoken::Header::new(algorithm),
                claims,
                &jsonwebtoken::EncodingKey::from_secret(secret).unwrap(),
            )
            .unwrap()
        }

        async fn jwt_auth_response(token: &str) -> Response {
            jwt_auth_response_with(std::str::from_utf8(JWT_TEST_SECRET).unwrap(), token).await
        }

        async fn jwt_auth_response_with(secret: &str, token: &str) -> Response {
            // Exercise the real middleware without sending any upstream request.
            let state = create_auth_state(true, Some(secret));
            let app = Router::new()
                .route("/auth-probe", get(|| async { StatusCode::NO_CONTENT }))
                .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
            app.oneshot(
                Request::builder()
                    .uri("/auth-probe")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }

        #[tokio::test]
        async fn empty_jwt_secret_rejects_every_token() {
            let future = chrono::Utc::now().timestamp() + 3600;
            let token = signed_test_jwt(
                &json!({"sub": "caller", "exp": future}),
                Algorithm::HS256,
                JWT_TEST_SECRET,
            );
            assert_eq!(
                jwt_auth_response_with("", &token).await.status(),
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        async fn signed_jwt_transport_preserves_required_claims_and_expiration() {
            let future = chrono::Utc::now().timestamp() + 3600;
            let valid = json!({"sub": "caller", "exp": future});
            let token = signed_test_jwt(&valid, Algorithm::HS256, JWT_TEST_SECRET);
            assert_eq!(
                jwt_auth_response(&token).await.status(),
                StatusCode::NO_CONTENT
            );

            let mut invalid = vec![
                json!({"sub": "caller"}),
                json!({"exp": future}),
                json!({"sub": 123, "exp": future}),
                json!({"sub": "caller", "exp": 1}),
            ];
            for exp in [
                json!("never"),
                json!(true),
                json!([]),
                json!({}),
                Value::Null,
            ] {
                invalid.push(json!({"sub": "caller", "exp": exp}));
            }
            for claims in invalid {
                let token = signed_test_jwt(&claims, Algorithm::HS256, JWT_TEST_SECRET);
                let response = jwt_auth_response(&token).await;
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{claims}");
                assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
            }
        }

        #[tokio::test]
        async fn signed_jwt_transport_rejects_wrong_algorithm_and_signature() {
            let claims = json!({"sub": "caller", "exp": chrono::Utc::now().timestamp() + 3600});
            for token in [
                signed_test_jwt(&claims, Algorithm::HS512, JWT_TEST_SECRET),
                signed_test_jwt(&claims, Algorithm::HS256, b"different-signing-secret"),
            ] {
                assert_eq!(
                    jwt_auth_response(&token).await.status(),
                    StatusCode::UNAUTHORIZED
                );
            }
        }

        #[test]
        fn enabled_optional_jwt_claim_validation_rejects_malformed_types() {
            // GHSA-h395-gr6q-cpjc: enabled validation must not treat a malformed
            // optional claim as absent. The transport currently requires exp
            // and does not enable nbf; pin the patched library contract too.
            let key = DecodingKey::from_secret(JWT_TEST_SECRET).unwrap();
            for claim in ["exp", "nbf"] {
                let mut validation = Validation::new(Algorithm::HS256);
                validation.required_spec_claims.clear();
                validation.validate_nbf = true;
                let absent =
                    signed_test_jwt(&json!({"sub": "caller"}), Algorithm::HS256, JWT_TEST_SECRET);
                assert!(decode::<Value>(&absent, &key, &validation).is_ok());
                for malformed in [json!("invalid"), json!(true), json!([]), json!({})] {
                    let mut claims = json!({"sub": "caller"});
                    claims[claim] = malformed;
                    let token = signed_test_jwt(&claims, Algorithm::HS256, JWT_TEST_SECRET);
                    assert!(
                        decode::<Value>(&token, &key, &validation).is_err(),
                        "{claims}"
                    );
                }
            }
        }

        #[test]
        fn traffic_class_extraction_is_authenticated_and_fail_closed() {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, "Bearer probe-key".parse().unwrap());
            headers.insert(
                TrafficClass::HEADER_NAME,
                TrafficClass::SYNTHETIC_PROBE_VALUE.parse().unwrap(),
            );
            let auth = extract_auth_override(&headers).expect("authenticated override");
            assert_eq!(auth.traffic_class, Some(TrafficClass::SyntheticProbe));
            // The edge's geography is carried whatever the credential says, in
            // canonical form only.
            let mut geo_headers = HeaderMap::new();
            geo_headers.insert(
                "x-contextstream-suggested-home-region",
                axum::http::HeaderValue::from_static(" EU-AMS "),
            );
            geo_headers.insert("cf-ipcountry", axum::http::HeaderValue::from_static("nl"));
            let geography = extract_edge_geography(&geo_headers).expect("geography");
            assert_eq!(geography.nearest_region, Some(NearestRegion::EuAms));
            assert_eq!(geography.client_country.as_deref(), Some("NL"));
            let mut forged = HeaderMap::new();
            forged.insert(
                "x-contextstream-suggested-home-region",
                axum::http::HeaderValue::from_static("amsterdam"),
            );
            forged.insert("cf-ipcountry", axum::http::HeaderValue::from_static("NLD"));
            assert!(extract_edge_geography(&forged).is_none());

            for rejected in ["customer", "Synthetic-Probe", "synthetic-probe,customer"] {
                headers.insert(TrafficClass::HEADER_NAME, rejected.parse().unwrap());
                let auth = extract_auth_override(&headers).expect("authenticated override");
                assert_eq!(auth.traffic_class, None);
            }

            headers.remove(header::AUTHORIZATION);
            headers.insert(
                TrafficClass::HEADER_NAME,
                TrafficClass::SYNTHETIC_PROBE_VALUE.parse().unwrap(),
            );
            assert!(
                extract_auth_override(&headers).is_none(),
                "an unauthenticated classification header must not create an override"
            );
        }

        #[test]
        fn client_identity_is_authenticated_and_only_a_known_harness() {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, "Bearer hosted-key".parse().unwrap());
            for (raw, expected) in [
                ("claude", Some(HarnessId::ClaudeCode)),
                ("Claude-Code", Some(HarnessId::ClaudeCode)),
                ("kimi", Some(HarnessId::KimiCode)),
                ("web-dashboard", None),
                ("my-own-client", None),
            ] {
                headers.insert("x-contextstream-client", raw.parse().unwrap());
                let auth = extract_auth_override(&headers).expect("authenticated override");
                assert_eq!(auth.client, expected, "{raw}");
            }

            // Without credentials the header creates no override at all.
            headers.remove(header::AUTHORIZATION);
            headers.insert("x-contextstream-client", "claude".parse().unwrap());
            assert!(extract_auth_override(&headers).is_none());
        }

        #[test]
        fn anonymous_http_sessions_are_partitioned_and_non_cacheable() {
            let (session_a, effective_a) =
                derive_http_session_context(None, None, None, Some("mcp-session-a"), "unused-a");
            let (session_a_repeat, effective_a_repeat) =
                derive_http_session_context(None, None, None, Some("mcp-session-a"), "unused-b");
            let (session_b, effective_b) =
                derive_http_session_context(None, None, None, Some("mcp-session-b"), "unused-c");

            assert_eq!(session_a, session_a_repeat);
            assert_eq!(effective_a.as_deref(), Some("mcp-session-a"));
            assert_eq!(effective_a, effective_a_repeat);
            assert_ne!(session_a, session_b);
            assert_eq!(effective_b.as_deref(), Some("mcp-session-b"));
            assert!(matches!(session_a, SessionKey::AnonymousHttp(_)));
            assert_eq!(session_a.atlas_user_scope_token(), None);
        }

        #[test]
        fn an_unverified_bearer_selects_only_its_own_session() {
            let session = |token: &str| {
                derive_http_session_context(None, None, Some(token), Some("shared-id"), "unused").0
            };
            assert_eq!(session("a.token.one"), session("a.token.one"));
            assert_ne!(session("a.token.one"), session("a.token.two"));
            let (anonymous, _) =
                derive_http_session_context(None, None, None, Some("shared-id"), "unused");
            assert_ne!(session("a.token.one"), anonymous);
            // As before, nothing is cached for a caller only the API can name.
            assert_eq!(session("a.token.one").atlas_user_scope_token(), None);
            assert!(!format!("{:?}", session("a.token.one")).contains("token"));
        }

        #[test]
        fn authenticated_cache_identity_is_stable_across_mcp_sessions() {
            let api_key = "api-key-that-must-not-enter-cache-identities";
            let (session_a, _) = derive_http_session_context(
                None,
                Some(api_key),
                None,
                Some("session-a"),
                "unused-a",
            );
            let (session_b, _) = derive_http_session_context(
                None,
                Some(api_key),
                None,
                Some("session-b"),
                "unused-b",
            );
            assert_ne!(
                session_a, session_b,
                "mutable session state must remain isolated"
            );

            let caller_a = derive_http_caller_cache_identity(None, Some(api_key))
                .expect("authenticated cache identity");
            let caller_b = derive_http_caller_cache_identity(None, Some(api_key))
                .expect("authenticated cache identity");
            assert_eq!(caller_a, caller_b);
            assert!(!caller_a.contains(api_key));

            let other = derive_http_caller_cache_identity(None, Some("different-api-key"))
                .expect("other authenticated cache identity");
            assert_ne!(caller_a, other);

            let jwt_subject = "jwt-subject-that-must-not-enter-cache-identities";
            let jwt = derive_http_caller_cache_identity(Some(jwt_subject), None)
                .expect("JWT caller identity");
            assert!(!jwt.contains(jwt_subject));
            assert_ne!(
                jwt, caller_a,
                "credential kinds must remain domain-separated"
            );
            // A request with both is asked of the API with the key, and kept for the key.
            assert_eq!(
                derive_http_caller_cache_identity(Some(jwt_subject), Some(api_key)),
                Some(caller_a.clone())
            );
            assert!(derive_http_caller_cache_identity(None, None).is_none());
        }

        #[test]
        fn anonymous_http_without_session_header_is_unique_per_request() {
            let (first, first_effective) =
                derive_http_session_context(None, None, None, None, "request-nonce-a");
            let (second, second_effective) =
                derive_http_session_context(None, None, None, None, "request-nonce-b");

            assert_ne!(first, second);
            assert_ne!(first_effective, second_effective);
            assert_eq!(
                first_effective.as_deref(),
                Some("anonymous-request:request-nonce-a")
            );
            assert_eq!(
                second_effective.as_deref(),
                Some("anonymous-request:request-nonce-b")
            );
            assert!(matches!(first, SessionKey::AnonymousHttp(_)));
            assert!(matches!(second, SessionKey::AnonymousHttp(_)));
        }

        #[test]
        fn authenticated_http_partition_does_not_retain_raw_identity() {
            let subject = "jwt-subject-sensitive";
            let api_key = "api-key-sensitive";
            let session_id = "mcp-session-sensitive";
            let (jwt, _) =
                derive_http_session_context(Some(subject), None, None, Some(session_id), "unused");
            let (api, _) =
                derive_http_session_context(None, Some(api_key), None, Some(session_id), "unused");

            let jwt_debug = format!("{jwt:?}");
            let api_debug = format!("{api:?}");
            assert!(!jwt_debug.contains(subject));
            assert!(!jwt_debug.contains(session_id));
            assert!(!api_debug.contains(api_key));
            assert!(!api_debug.contains(session_id));
        }

        #[test]
        fn test_extract_config_override_from_headers() {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-contextstream-context-pack-enabled",
                "false".parse().unwrap(),
            );
            headers.insert(
                "x-contextstream-transcripts-enabled",
                "false".parse().unwrap(),
            );
            headers.insert(
                "x-contextstream-auto-hide-integrations",
                "false".parse().unwrap(),
            );
            headers.insert("x-contextstream-search-limit", "25".parse().unwrap());
            headers.insert(
                "x-contextstream-search-full-code-rows",
                "5".parse().unwrap(),
            );
            headers.insert(
                "x-contextstream-tool-surface-profile",
                "openai_agentic".parse().unwrap(),
            );
            headers.insert(
                "x-contextstream-acceleration-enabled",
                "false".parse().unwrap(),
            );
            headers.insert("x-contextstream-atlas-enabled", "true".parse().unwrap());

            let override_config = extract_config_override(&headers).expect("config override");
            assert_eq!(override_config.context_pack_enabled, Some(false));
            assert_eq!(override_config.transcripts_enabled, Some(false));
            assert_eq!(override_config.auto_hide_integrations, Some(false));
            assert_eq!(override_config.search_limit, Some(25));
            assert_eq!(override_config.search_full_code_rows, Some(5));
            assert_eq!(
                override_config.tool_surface_profile,
                Some(ToolSurfaceProfile::OpenaiAgentic)
            );
            assert_eq!(override_config.acceleration_enabled, Some(false));
            assert_eq!(override_config.atlas_enabled, Some(true));
            assert_eq!(
                override_config.effective_acceleration_enabled(),
                Some(false),
                "new acceleration header must take precedence over deprecated Atlas alias"
            );
        }

        /// The header setup writes into a hosted client reaches the search as
        /// setup's own limit, which the search reads as the default.
        #[test]
        fn the_search_limit_header_setup_writes_reaches_the_search() {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-contextstream-search-limit",
                mcp_types::config::SETUP_SEARCH_LIMIT.parse().unwrap(),
            );
            let override_config = extract_config_override(&headers).expect("config override");
            let effective = mcp_types::Config::default().apply_override(&override_config);
            assert_eq!(
                effective.search_limit.to_string(),
                mcp_types::config::SETUP_SEARCH_LIMIT
            );
            assert!(effective.search_limit_configured);
        }

        #[test]
        fn test_extract_config_override_reads_the_go_ahead_header_to_the_safe_side() {
            let mut headers = HeaderMap::new();
            headers.insert("x-contextstream-search-limit", "25".parse().unwrap());
            assert_eq!(
                extract_config_override(&headers)
                    .expect("config override")
                    .go_ahead_asked_only,
                None,
                "a normal connection takes the agent's word as before"
            );
            for (sent, asked_only) in [
                ("asked", true),
                ("1", true),
                ("", true),
                ("agent", true),
                ("off", false),
                ("0", false),
            ] {
                let mut only = HeaderMap::new();
                only.insert("X-ContextStream-Go-Ahead", sent.parse().unwrap());
                assert_eq!(
                    extract_config_override(&only)
                        .expect("the header alone is an override")
                        .go_ahead_asked_only,
                    Some(asked_only),
                    "{sent:?}"
                );
            }
            // A value that is not text is still a setting that was meant.
            let mut unread = HeaderMap::new();
            unread.insert(
                "X-ContextStream-Go-Ahead",
                axum::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
            );
            assert_eq!(
                extract_config_override(&unread)
                    .expect("config override")
                    .go_ahead_asked_only,
                Some(true)
            );
        }

        #[test]
        fn test_extract_config_override_reads_the_spend_ceiling_header_to_the_safe_side() {
            let mut headers = HeaderMap::new();
            headers.insert("x-contextstream-search-limit", "25".parse().unwrap());
            assert_eq!(
                extract_config_override(&headers)
                    .expect("config override")
                    .max_spend_credits,
                None,
                "a normal connection sets no ceiling"
            );
            for (sent, ceiling) in [("30000", 30_000), ("0", 0), ("lots", 0), ("-5", 0), ("", 0)] {
                let mut only = HeaderMap::new();
                only.insert("X-ContextStream-Max-Spend-Credits", sent.parse().unwrap());
                assert_eq!(
                    extract_config_override(&only)
                        .expect("the header alone is an override")
                        .max_spend_credits,
                    Some(ceiling),
                    "{sent:?}"
                );
            }
        }

        #[test]
        fn test_extract_config_override_reads_the_studio_rehearsal_header_and_nothing_else_turns_it_on(
        ) {
            let mut headers = HeaderMap::new();
            assert!(
                extract_config_override(&headers).is_none(),
                "no header, no override"
            );
            headers.insert("x-contextstream-search-limit", "25".parse().unwrap());
            assert_eq!(
                extract_config_override(&headers)
                    .expect("config override")
                    .studio_rehearsal,
                None,
                "a normal connection never asks for a rehearsal"
            );
            headers.insert("x-contextstream-studio-rehearsal", "1".parse().unwrap());
            assert_eq!(
                extract_config_override(&headers)
                    .expect("config override")
                    .studio_rehearsal,
                Some(true)
            );
            let mut only = HeaderMap::new();
            only.insert("X-ContextStream-Studio-Rehearsal", "true".parse().unwrap());
            assert_eq!(
                extract_config_override(&only)
                    .expect("the header alone is an override")
                    .studio_rehearsal,
                Some(true)
            );
            only.insert("X-ContextStream-Studio-Rehearsal", "0".parse().unwrap());
            assert_eq!(
                extract_config_override(&only)
                    .expect("config override")
                    .studio_rehearsal,
                Some(false)
            );
        }

        #[test]
        fn test_extract_config_override_accepts_atlas_header_alias() {
            let mut headers = HeaderMap::new();
            headers.insert("x-contextstream-atlas-enabled", "false".parse().unwrap());

            let override_config = extract_config_override(&headers).expect("config override");
            assert_eq!(override_config.acceleration_enabled, None);
            assert_eq!(override_config.atlas_enabled, Some(false));
            assert_eq!(
                override_config.effective_acceleration_enabled(),
                Some(false)
            );
        }

        #[test]
        fn test_request_origin_prefers_https_for_public_hosts() {
            let mut headers = HeaderMap::new();
            headers.insert("host", "mcp.contextstream.io".parse().unwrap());
            headers.insert("x-forwarded-proto", "http".parse().unwrap());

            assert_eq!(request_origin(&headers), "https://mcp.contextstream.io");
        }

        #[test]
        fn test_authorization_server_origin_uses_public_fallback_for_private_api_url() {
            let _env_guard = crate::env_test_mutex()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let previous_api_url = std::env::var_os("CONTEXTSTREAM_API_URL");
            let previous_public_api_url = std::env::var_os("CONTEXTSTREAM_PUBLIC_API_URL");

            std::env::set_var("CONTEXTSTREAM_API_URL", "http://127.0.0.1:8080");
            std::env::remove_var("CONTEXTSTREAM_PUBLIC_API_URL");

            assert_eq!(
                authorization_server_origin(),
                "https://api.contextstream.io"
            );

            if let Some(value) = previous_api_url {
                std::env::set_var("CONTEXTSTREAM_API_URL", value);
            } else {
                std::env::remove_var("CONTEXTSTREAM_API_URL");
            }
            if let Some(value) = previous_public_api_url {
                std::env::set_var("CONTEXTSTREAM_PUBLIC_API_URL", value);
            } else {
                std::env::remove_var("CONTEXTSTREAM_PUBLIC_API_URL");
            }
        }

        #[test]
        fn test_request_origin_prefers_configured_public_origin() {
            let _env_guard = crate::env_test_mutex()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let previous_public_mcp_origin = std::env::var_os("CONTEXTSTREAM_PUBLIC_MCP_ORIGIN");
            std::env::set_var(
                "CONTEXTSTREAM_PUBLIC_MCP_ORIGIN",
                "https://mcp.contextstream.io",
            );

            let mut headers = HeaderMap::new();
            headers.insert("host", "internal.example".parse().unwrap());
            headers.insert("x-forwarded-proto", "http".parse().unwrap());

            assert_eq!(request_origin(&headers), "https://mcp.contextstream.io");

            if let Some(value) = previous_public_mcp_origin {
                std::env::set_var("CONTEXTSTREAM_PUBLIC_MCP_ORIGIN", value);
            } else {
                std::env::remove_var("CONTEXTSTREAM_PUBLIC_MCP_ORIGIN");
            }
        }

        #[test]
        fn only_a_gateway_for_this_machine_lends_its_credential() {
            for host in ["127.0.0.1", "localhost", "::1", "[::1]", "127.0.0.2"] {
                assert!(!caller_credential_required(None, host), "{host}");
            }
            for host in ["0.0.0.0", "::", "192.168.1.5", "gateway.example", ""] {
                assert!(caller_credential_required(None, host), "{host}");
                assert!(caller_credential_required(Some("maybe"), host), "{host}");
                assert!(!caller_credential_required(Some("false"), host), "{host}");
                assert!(!caller_credential_required(Some("0"), host), "{host}");
            }
            for setting in ["true", "1", " TRUE "] {
                assert!(caller_credential_required(Some(setting), "127.0.0.1"));
            }
        }

        #[tokio::test]
        async fn another_sites_page_cannot_use_the_gateways_credential() {
            let app = create_router(create_auth_state(false, None));
            let send =
                |path: &'static str, origin: Option<&'static str>, key: Option<&'static str>| {
                    let mut request = Request::builder()
                        .method("POST")
                        .uri(path)
                        .header("host", "127.0.0.1:8787")
                        .header("content-type", "application/json");
                    if let Some(origin) = origin {
                        request = request.header("origin", origin);
                    }
                    if let Some(key) = key {
                        request = request.header("x-api-key", key);
                    }
                    let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
                    app.clone().oneshot(request.body(Body::from(body)).unwrap())
                };

            for path in [
                "/api/v1/rpc",
                "/api/v1/initialize",
                "/api/v1/tools/call",
                "/api/v1/tools/workspace",
                "/mcp",
            ] {
                for origin in ["https://site.example", "http://site.example:8787", "null"] {
                    let response = send(path, Some(origin), None).await.unwrap();
                    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path} {origin}");
                }
            }

            let path = "/api/v1/rpc";
            for (origin, key) in [
                (None, None),
                (Some("http://localhost:3000"), None),
                (Some("https://site.example"), Some("callers-own-key")),
            ] {
                let response = send(path, origin, key).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{origin:?} {key:?}");
            }
        }

        #[tokio::test]
        async fn test_missing_auth_returns_oauth_challenge() {
            let app = create_router(create_auth_state(true, None));

            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(Body::from("{}"))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok()),
                Some(
                    r#"Bearer resource_metadata="https://mcp.contextstream.io/.well-known/oauth-protected-resource/mcp""#
                )
            );

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"], "unauthorized");
            assert_eq!(json["error_description"], "Bearer token required");
            assert_eq!(
                json["_meta"]["mcp/www_authenticate"]["error_description"],
                "No access token provided"
            );
        }

        #[tokio::test]
        async fn test_invalid_jwt_returns_oauth_challenge() {
            let app = create_router(create_auth_state(false, Some("test-secret")));

            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("authorization", "Bearer invalid.jwt.token")
                .body(Body::from("{}"))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok()),
                Some(
                    r#"Bearer resource_metadata="https://mcp.contextstream.io/.well-known/oauth-protected-resource/mcp""#
                )
            );

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"], "unauthorized");
            assert_eq!(json["error_description"], "Bearer token invalid or expired");
            assert_eq!(
                json["_meta"]["mcp/www_authenticate"]["error_description"],
                "Invalid or expired access token"
            );
        }

        #[tokio::test]
        async fn test_oauth_protected_resource_metadata_matches_mcp_origin() {
            let app = create_router(create_auth_state(true, None));

            let request = Request::builder()
                .method("GET")
                .uri("/.well-known/oauth-protected-resource")
                .header("host", "mcp.contextstream.io")
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["resource"], "https://mcp.contextstream.io");
            assert_eq!(
                json["authorization_servers"],
                json!(["https://api.contextstream.io"])
            );
        }

        // #329: the endpoint's own metadata, where directory checks look.
        #[tokio::test]
        async fn the_mcp_endpoint_has_its_own_protected_resource_metadata() {
            let app = create_router(create_auth_state(true, None));
            let request = Request::builder()
                .method("GET")
                .uri("/.well-known/oauth-protected-resource/mcp")
                .header("host", "mcp.contextstream.io")
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["resource"], "https://mcp.contextstream.io/mcp");
            assert_eq!(
                json["authorization_servers"],
                json!(["https://api.contextstream.io"])
            );
        }
    }

    // ========================================================================
    // Router Tests
    // ========================================================================

    mod router_tests {
        use super::*;
        use crate::server::build_registry;
        use mcp_client::{run_with_config_override, ContextStreamClient};
        use mcp_types::config::{Config, ConfigOverride, ToolSurfaceProfile};

        fn create_test_state() -> HttpState {
            let config = Config::default();
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(mcp_session::SessionManager::new(
                client.clone(),
                config.clone(),
            ));
            let registry = build_registry(&config, client.clone(), session.clone());
            HttpState {
                registry: Arc::new(registry),
                client: client.clone(),
                session: session.clone(),
                jwt_secret: None,
                require_auth: false,
                telemetry: AgenticTelemetry::new(client, session),
                tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
                ready_registries: Arc::default(),
                concurrency_semaphore: Arc::new(RequestSlots::new(8)),
                metrics_handle: None,
            }
        }

        fn create_router_mode_state() -> HttpState {
            let mut config = Config::default();
            config.router_mode = true;
            config.api_key = Some("test-api-key".to_string());

            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(mcp_session::SessionManager::new(
                client.clone(),
                config.clone(),
            ));
            let registry = build_registry(&config, client.clone(), session.clone());

            HttpState {
                registry: Arc::new(registry),
                client: client.clone(),
                session: session.clone(),
                jwt_secret: None,
                require_auth: false,
                telemetry: AgenticTelemetry::new(client, session),
                tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
                ready_registries: Arc::default(),
                concurrency_semaphore: Arc::new(RequestSlots::new(8)),
                metrics_handle: None,
            }
        }

        fn create_openai_agentic_state() -> HttpState {
            let mut config = Config::default();
            config.tool_surface_profile = mcp_types::config::ToolSurfaceProfile::OpenaiAgentic;
            config.api_key = Some("test-api-key".to_string());

            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(mcp_session::SessionManager::new(
                client.clone(),
                config.clone(),
            ));
            let registry = build_registry(&config, client.clone(), session.clone());

            HttpState {
                registry: Arc::new(registry),
                client: client.clone(),
                session: session.clone(),
                jwt_secret: None,
                require_auth: false,
                telemetry: AgenticTelemetry::new(client, session),
                tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
                ready_registries: Arc::default(),
                concurrency_semaphore: Arc::new(RequestSlots::new(8)),
                metrics_handle: None,
            }
        }

        async fn assert_tools_list_transport_parity(state: HttpState) {
            let expected = contextstream_tools_list(&state.registry, None);
            let app = create_router(state);

            let rest_response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/tools/list")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(rest_response.status(), StatusCode::OK);
            let rest_bytes = rest_response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes();
            let rest_json: Value = serde_json::from_slice(&rest_bytes).unwrap();

            let rpc_body = json!({
                "jsonrpc": "2.0",
                "id": "tools-list-parity",
                "method": "tools/list",
                "params": {}
            });
            let rpc_response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/rpc")
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&rpc_body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(rpc_response.status(), StatusCode::OK);
            let rpc_bytes = rpc_response.into_body().collect().await.unwrap().to_bytes();
            let rpc_json: Value = serde_json::from_slice(&rpc_bytes).unwrap();

            assert_eq!(rest_json["tools"], rpc_json["result"]["tools"]);
            assert_eq!(rest_json["tools"], Value::Array(expected));
        }

        #[tokio::test]
        async fn broad_router_and_openai_tool_lists_are_transport_identical() {
            for state in [
                create_test_state(),
                create_router_mode_state(),
                create_openai_agentic_state(),
            ] {
                assert_tools_list_transport_parity(state).await;
            }
        }

        #[test]
        fn test_create_router() {
            let state = create_test_state();
            let _router = create_router(state);
            // Router created successfully
        }

        #[tokio::test]
        async fn test_health_endpoint() {
            let state = create_test_state();
            let app = create_router(state);

            let request = Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert_eq!(json["status"], "ok");
            assert_eq!(json["server"], "contextstream-mcp");
            assert!(json["version"].is_string());
        }

        #[tokio::test]
        async fn test_api_health_endpoint() {
            let state = create_test_state();
            let app = create_router(state);

            let request = Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }

        #[tokio::test]
        async fn test_initialize_endpoint() {
            let state = create_test_state();
            let app = create_router(state);

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/initialize")
                .header("content-type", "application/json")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert_eq!(json["protocolVersion"], "2024-11-05");
            assert!(json["capabilities"].is_object());
            assert!(json["serverInfo"].is_object());
            assert!(json.get("instructions").is_none());
        }

        #[tokio::test]
        async fn test_list_tools_endpoint() {
            let state = create_test_state();
            let app = create_router(state);

            let request = Request::builder()
                .uri("/api/v1/tools/list")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert!(json["tools"].is_array());
        }

        #[tokio::test]
        async fn test_router_mode_list_tools_includes_meta_tools() {
            let state = create_router_mode_state();
            let app = create_router(state);

            let request = Request::builder()
                .uri("/api/v1/tools/list")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let names: Vec<&str> = json["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool.get("name").and_then(|name| name.as_str()))
                .collect();

            assert!(names.contains(&"operations"));
            assert!(names.contains(&"execute_operation"));
        }

        #[tokio::test]
        async fn test_openai_agentic_list_tools_includes_discovery_and_hides_long_tail() {
            let state = create_openai_agentic_state();
            let app = create_router(state);

            let request = Request::builder()
                .uri("/api/v1/tools/list")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let names: Vec<&str> = json["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool.get("name").and_then(|name| name.as_str()))
                .collect();

            assert!(names.contains(&"help"));
            assert!(names.contains(&"search"));
            assert!(names.contains(&"tool_search"));
            assert!(names.contains(&"execute_operation"));
            assert!(names.contains(&"batch_operations"));
            assert!(!names.contains(&"integration"));
        }

        #[tokio::test]
        async fn test_list_tools_cache_keys_by_effective_surface() {
            let state = create_test_state();

            assert_eq!(
                state
                    .tools_list_cache
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .len(),
                0
            );

            let default_response = handle_list_tools_method(&state, None)
                .await
                .expect("default tools list");
            let cache_len_after_default = state
                .tools_list_cache
                .read()
                .unwrap_or_else(|err| err.into_inner())
                .len();
            assert_eq!(cache_len_after_default, 1);

            let default_response_cached = handle_list_tools_method(&state, None)
                .await
                .expect("cached default tools list");
            assert_eq!(default_response, default_response_cached);
            assert_eq!(
                state
                    .tools_list_cache
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .len(),
                1
            );

            let agentic_response = run_with_config_override(
                ConfigOverride {
                    tool_surface_profile: Some(ToolSurfaceProfile::OpenaiAgentic),
                    ..ConfigOverride::default()
                },
                || async { handle_list_tools_method(&state, None).await },
            )
            .await
            .expect("agentic tools list");
            assert_ne!(default_response, agentic_response);
            assert_eq!(
                state
                    .tools_list_cache
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .len(),
                2
            );
        }

        #[tokio::test]
        async fn test_remote_tool_surface_override_exposes_agentic_meta_tools() {
            let state = create_test_state();
            let app = create_router(state);

            let request = Request::builder()
                .uri("/api/v1/tools/list")
                .header("x-contextstream-tool-surface-profile", "openai_agentic")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let names: Vec<&str> = json["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool.get("name").and_then(|name| name.as_str()))
                .collect();

            assert!(names.contains(&"tool_search"));
            assert!(names.contains(&"execute_operation"));
            assert!(names.contains(&"batch_operations"));
        }

        /// The lean toolset (`X-ContextStream-Toolset: lean`, ticket f2ef22bd) and the
        /// shared registry's own list are cached apart, whichever is asked first: a lean
        /// list is never served to a caller of another toolset, nor theirs to a lean
        /// caller. `graph_read` is listed only where `graph` is.
        #[tokio::test]
        async fn a_lean_toolset_list_is_never_served_to_another_toolset_or_back() {
            let mut headers = HeaderMap::new();
            headers.insert("x-contextstream-toolset", "lean".parse().unwrap());
            assert_eq!(
                extract_config_override(&headers).and_then(|o| o.toolset),
                Some(Toolset::Lean)
            );

            let state = create_test_state();
            let shared = &state;
            let names = move |toolset: Option<Toolset>| {
                let state = shared;
                async move {
                    let list = match toolset {
                        Some(toolset) => {
                            run_with_config_override(
                                ConfigOverride {
                                    toolset: Some(toolset),
                                    ..ConfigOverride::default()
                                },
                                || async { handle_list_tools_method(state, None).await },
                            )
                            .await
                        }
                        None => handle_list_tools_method(state, None).await,
                    }
                    .expect("tools list");
                    list["tools"]
                        .as_array()
                        .expect("tools array")
                        .iter()
                        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                        .collect::<Vec<String>>()
                }
            };
            let has = |names: &[String], name: &str| names.iter().any(|n| n == name);

            // Lean first, so its list is the cached one when the others ask, then back.
            let lean = names(Some(Toolset::Lean)).await;
            let default = names(None).await;
            let complete = names(Some(Toolset::Complete)).await;
            assert_eq!(names(Some(Toolset::Lean)).await, lean);
            assert_eq!(names(None).await, default);
            assert_eq!(names(Some(Toolset::Complete)).await, complete);

            assert_ne!(lean, default);
            assert_ne!(lean, complete);
            for name in [
                "init",
                "context",
                "search",
                "session_capture",
                "memory_read",
                "session_read",
                "graph",
                "graph_read",
            ] {
                assert!(has(&lean, name), "lean lost {name}: {lean:?}");
            }
            assert!(lean.len() <= 22, "{} lean tools: {lean:?}", lean.len());
            for list in [&lean, &default, &complete] {
                assert_eq!(has(list, "graph_read"), has(list, "graph"), "{list:?}");
            }
            assert_eq!(
                state
                    .tools_list_cache
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .len(),
                3,
                "one cached list per toolset"
            );
        }

        #[tokio::test]
        async fn test_jsonrpc_initialize() {
            let state = create_test_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert_eq!(json["jsonrpc"], "2.0");
            assert_eq!(json["id"], 1);
            assert!(json["result"].is_object());
            assert!(json["error"].is_null());
        }

        #[tokio::test]
        async fn test_jsonrpc_tools_list() {
            let state = create_test_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert_eq!(json["jsonrpc"], "2.0");
            assert!(json["result"]["tools"].is_array());
        }

        #[tokio::test]
        async fn test_router_mode_jsonrpc_tools_list_includes_meta_tools() {
            let state = create_router_mode_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/list",
                "params": {}
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let names: Vec<&str> = json["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool.get("name").and_then(|name| name.as_str()))
                .collect();

            assert!(names.contains(&"operations"));
            assert!(names.contains(&"execute_operation"));
        }

        #[tokio::test]
        async fn http_jsonrpc_and_legacy_rest_batch_reject_wire_budgeted_operations() {
            let batch_arguments = serde_json::json!({
                "operations": [{
                    "name": "search",
                    "arguments": {
                        "query": "auth middleware",
                        "tokenizer": "o200k_base"
                    }
                }]
            });

            let rpc_app = create_router(create_openai_agentic_state());
            let rpc_body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "batch-wire-budget",
                "method": "tools/call",
                "params": {
                    "name": "batch_operations",
                    "arguments": batch_arguments.clone()
                }
            });
            let rpc_response = rpc_app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/rpc")
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&rpc_body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(rpc_response.status(), StatusCode::OK);
            let rpc_bytes = rpc_response.into_body().collect().await.unwrap().to_bytes();
            let rpc_json: Value = serde_json::from_slice(&rpc_bytes).unwrap();
            assert_eq!(rpc_json["result"]["isError"], true);
            assert!(rpc_json["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("direct tool call"));

            let rest_app = create_router(create_openai_agentic_state());
            let rest_response = rest_app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/tools/batch_operations")
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&batch_arguments).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(rest_response.status(), StatusCode::OK);
            let rest_bytes = rest_response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes();
            let rest_json: Value = serde_json::from_slice(&rest_bytes).unwrap();
            assert_eq!(rest_json["isError"], true);
            assert!(rest_json["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("whole-wire token budget"));
        }

        #[tokio::test]
        async fn test_jsonrpc_method_not_found() {
            let state = create_test_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "unknown/method",
                "params": {}
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert_eq!(json["jsonrpc"], "2.0");
            assert!(json["result"].is_null());
            assert_eq!(json["error"]["code"], -32601);
            assert!(json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Method not found"));
        }

        #[tokio::test]
        async fn test_jsonrpc_notification() {
            let state = create_test_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "notifications/progress",
                "params": {"progress": 50}
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            // Notifications return empty result
            assert_eq!(json["result"], serde_json::json!({}));
        }

        #[tokio::test]
        async fn test_jsonrpc_tools_call_missing_name() {
            let state = create_test_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "arguments": {}
                }
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert_eq!(json["error"]["code"], -32602);
            assert!(json["error"]["message"].as_str().unwrap().contains("name"));
        }

        #[tokio::test]
        async fn test_jsonrpc_tools_call_non_object_arguments_are_invalid_params() {
            for (arguments, got) in [
                (json!("[1,2]"), "a string that is not a JSON object"),
                (json!(5), "an integer"),
                (json!([1]), "an array"),
            ] {
                let app = create_router(create_test_state());
                let body = json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "tools/call",
                    "params": {"name": "memory", "arguments": arguments}
                });
                let request = Request::builder()
                    .method("POST")
                    .uri("/api/v1/rpc")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap();

                let response = app.oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

                assert_eq!(json["error"]["code"], -32602, "{arguments}: {json}");
                let message = json["error"]["message"].as_str().unwrap();
                assert!(message.contains(&format!("(got {got})")), "{message}");
                assert!(json.get("result").is_none_or(Value::is_null), "{json}");
            }
        }

        #[tokio::test]
        async fn test_call_tool_not_found() {
            let state = create_test_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "tool": "nonexistent_tool",
                "input": {}
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/tools/call")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

            assert_eq!(json["isError"], true);
        }

        #[tokio::test]
        async fn test_router_mode_execute_operation_rest_dispatches() {
            let state = create_router_mode_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "tool": "execute_operation",
                "input": {
                    "name": "help",
                    "arguments": {
                        "action": "workflow",
                        "client_name": "codex-cli/1.2.3"
                    }
                }
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/tools/call")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["isError"], false);
            assert!(json["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "text"));
            assert_eq!(
                json["structured"]["teaching_version"],
                mcp_types::HARNESS_TEACHING_VERSION
            );
            assert!(
                json.get("structuredContent").is_none(),
                "legacy REST keeps its compatibility field"
            );
        }

        #[tokio::test]
        async fn test_router_mode_execute_operation_jsonrpc_dispatches() {
            let state = create_router_mode_state();
            let app = create_router(state);

            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 33,
                "method": "tools/call",
                "params": {
                    "name": "execute_operation",
                    "arguments": {
                        "name": "help",
                        "arguments": {
                            "action": "workflow",
                            "client_name": "codex-cli/1.2.3"
                        }
                    }
                }
            });

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"], serde_json::Value::Null);
            assert_eq!(json["result"]["isError"], false);
            assert_eq!(
                json["result"]["structuredContent"]["teaching_version"],
                mcp_types::HARNESS_TEACHING_VERSION
            );
            assert!(
                json["result"].get("structured").is_none(),
                "MCP JSON-RPC uses the standard structuredContent field"
            );
        }

        #[tokio::test]
        async fn test_call_tool_by_name_not_found() {
            let state = create_test_state();
            let app = create_router(state);

            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/tools/nonexistent")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }

        #[tokio::test]
        async fn test_not_found_route() {
            let state = create_test_state();
            let app = create_router(state);

            let request = Request::builder()
                .uri("/nonexistent/path")
                .body(Body::empty())
                .unwrap();

            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }

    // ========================================================================
    // State Tests
    // ========================================================================

    mod state_tests {
        use super::*;
        use crate::server::build_registry;
        use mcp_client::ContextStreamClient;
        use mcp_session::SessionManager;
        use mcp_types::config::Config;

        #[test]
        fn test_http_state_clone() {
            let config = Config::default();
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
            let registry = build_registry(&config, client.clone(), session.clone());

            let state = HttpState {
                registry: Arc::new(registry),
                client: client.clone(),
                session: session.clone(),
                jwt_secret: Some("secret".to_string()),
                require_auth: false,
                telemetry: AgenticTelemetry::new(client, session),
                tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
                ready_registries: Arc::default(),
                concurrency_semaphore: Arc::new(RequestSlots::new(8)),
                metrics_handle: None,
            };

            let cloned = state.clone();
            assert!(cloned.jwt_secret.is_some());
            assert_eq!(cloned.jwt_secret, Some("secret".to_string()));
        }

        #[test]
        fn test_http_state_without_jwt() {
            let config = Config::default();
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
            let registry = build_registry(&config, client.clone(), session.clone());

            let state = HttpState {
                registry: Arc::new(registry),
                client: client.clone(),
                session: session.clone(),
                jwt_secret: None,
                require_auth: false,
                telemetry: AgenticTelemetry::new(client, session),
                tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
                ready_registries: Arc::default(),
                concurrency_semaphore: Arc::new(RequestSlots::new(8)),
                metrics_handle: None,
            };

            assert!(state.jwt_secret.is_none());
        }
    }

    // ========================================================================
    // Route Coverage Tests
    // ========================================================================

    mod coverage_tests {
        #[test]
        fn test_api_routes_coverage() {
            // Document all API routes:
            //
            // POST /api/v1/rpc - JSON-RPC endpoint (handles all MCP methods)
            // POST /api/v1/initialize - MCP initialize
            // GET  /api/v1/tools/list - List available tools
            // POST /api/v1/tools/call - Call a tool by name (in body)
            // POST /api/v1/tools/{name} - Call a tool by name (in path)
            // GET  /api/v1/health - Health check
            // GET  /api/v1/stream - SSE streaming endpoint
            //
            // Also available at root:
            // GET  /health - Health check (alternative path)

            let routes = [
                ("POST", "/api/v1/rpc"),
                ("POST", "/api/v1/initialize"),
                ("GET", "/api/v1/tools/list"),
                ("POST", "/api/v1/tools/call"),
                ("POST", "/api/v1/tools/{name}"),
                ("GET", "/api/v1/health"),
                ("GET", "/api/v1/stream"),
                ("GET", "/health"),
            ];
            assert_eq!(routes.len(), 8);
        }

        #[test]
        fn test_jsonrpc_methods_coverage() {
            // Document JSON-RPC methods handled at /api/v1/rpc:
            //
            // initialize - Server initialization
            // tools/list - List available tools
            // tools/call - Call a specific tool
            // notifications/* - Handled as no-op (returns empty result)
            // * (other) - Returns -32601 Method not found

            let methods = ["initialize", "tools/list", "tools/call", "notifications/*"];
            assert_eq!(methods.len(), 4);
        }

        #[test]
        fn test_middleware_layers() {
            // Document middleware layers applied:
            //
            // 1. CORS - Allow any origin, method, headers
            // 2. TraceLayer - HTTP request tracing
            // 3. CompressionLayer - Response compression
            // 4. (Optional) JWT auth middleware

            let layers = ["CorsLayer", "TraceLayer", "CompressionLayer"];
            assert_eq!(layers.len(), 3);
        }
    }

    mod surface_detection_tests {
        use super::*;
        use crate::server::build_registry;
        use mcp_types::config::{Config, ToolSurfaceProfile};

        #[test]
        fn request_surface_follows_path_then_header_then_session_then_default() {
            use ToolSurfaceProfile::{Default as Full, OpenaiAgentic as Agentic};
            // An integration path always gets the full surface.
            assert_eq!(
                resolve_request_tool_surface_profile(
                    Some(Full),
                    Some(Agentic),
                    Some(Agentic),
                    Agentic
                ),
                Full
            );
            // The header beats the session.
            assert_eq!(
                resolve_request_tool_surface_profile(None, Some(Full), Some(Agentic), Agentic),
                Full
            );
            // The session beats the server default.
            assert_eq!(
                resolve_request_tool_surface_profile(None, None, Some(Agentic), Full),
                Agentic
            );
            assert_eq!(
                resolve_request_tool_surface_profile(None, None, None, Agentic),
                Agentic
            );
        }

        #[test]
        fn session_ids_carry_their_surface_and_stay_canonical_uuids() {
            for profile in [
                ToolSurfaceProfile::Default,
                ToolSurfaceProfile::OpenaiAgentic,
                ToolSurfaceProfile::Coach,
            ] {
                let session_id = mint_mcp_session_id(profile);
                let parsed = Uuid::parse_str(&session_id).expect("a UUID");
                assert_eq!(parsed.to_string(), session_id, "canonical form");
                assert_eq!(surface_profile_from_session_id(&session_id), Some(profile));
                assert_ne!(mint_mcp_session_id(profile), session_id, "ids stay unique");
            }

            // Ids minted before the code existed, and anything else, carry none.
            assert_eq!(
                surface_profile_from_session_id(&Uuid::new_v4().to_string()),
                None
            );
            assert_eq!(surface_profile_from_session_id("obsolete-session"), None);
            let mut bytes = *Uuid::new_v4().as_bytes();
            // Byte 14 is random; clear the marker from it, or one run in 256 reads as marked.
            bytes[14] = !SESSION_SURFACE_MARKER;
            bytes[15] = 1;
            let unmarked = uuid::Builder::from_custom_bytes(bytes)
                .into_uuid()
                .to_string();
            assert_eq!(surface_profile_from_session_id(&unmarked), None);
        }

        // Regression coverage for the codex-fugu "unsupported call: <tool>"
        // bug. Codex/Fugu connect with a gpt-5* model but are ordinary
        // full-surface clients; the model name must NOT narrow them to the
        // compact adaptive OpenAI surface (which hides search/memory/project/
        // etc behind discovery meta-tools).

        #[test]
        fn model_gpt5_does_not_trigger_agentic_surface() {
            for model in ["gpt-5", "gpt-5.5", "gpt-5-codex", "gpt-5-codex-high"] {
                let params = serde_json::json!({
                    "clientInfo": { "name": "codex" },
                    "model": model,
                });
                assert_eq!(
                    surface_profile_from_initialize_params(&params),
                    None,
                    "model={model} must not auto-select the agentic surface",
                );
            }
        }

        #[test]
        fn plain_codex_client_does_not_trigger_agentic_surface() {
            let params = serde_json::json!({ "clientInfo": { "name": "codex" } });
            assert_eq!(surface_profile_from_initialize_params(&params), None);
        }

        #[test]
        fn explicit_profile_param_still_wins() {
            let params = serde_json::json!({
                "clientInfo": { "name": "codex" },
                "model": "gpt-5.5",
                "tool_surface_profile": "openai_agentic",
            });
            assert_eq!(
                surface_profile_from_initialize_params(&params),
                Some(ToolSurfaceProfile::OpenaiAgentic),
            );
        }

        #[test]
        fn chatgpt_and_openai_client_names_still_trigger_agentic_surface() {
            for name in [
                "chatgpt",
                "ChatGPT",
                "chatgpt-gateway-e2e",
                "openai-responses",
            ] {
                let params = serde_json::json!({ "clientInfo": { "name": name } });
                assert_eq!(
                    surface_profile_from_initialize_params(&params),
                    Some(ToolSurfaceProfile::OpenaiAgentic),
                    "client name={name} should still select the agentic surface",
                );
            }
        }

        // Regression coverage for global tool-surface state bleed: the hosted
        // gateway shares one long-lived Arc<ToolRegistry> across tenants. A
        // prior client's auto-detected narrowing must not persist into the
        // next client that carries no profile signal.
        #[test]
        fn apply_initialize_surface_profile_resets_to_default_when_undetected() {
            let config = Config::default();
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(mcp_session::SessionManager::new(
                client.clone(),
                config.clone(),
            ));
            let registry = build_registry(&config, client, session);
            assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default,);

            // A gpt-5/chatgpt client connects and narrows the shared registry.
            registry.apply_initialize_surface_profile(Some(ToolSurfaceProfile::OpenaiAgentic));
            assert_eq!(
                registry.tool_surface_profile(),
                ToolSurfaceProfile::OpenaiAgentic,
            );

            // A subsequent plain client (no detected profile) must reset to the
            // construction-time default rather than inherit the narrowing.
            registry.apply_initialize_surface_profile(None);
            assert_eq!(registry.tool_surface_profile(), ToolSurfaceProfile::Default,);
        }

        #[test]
        fn apply_initialize_surface_profile_preserves_configured_default() {
            // Copilot (and other env/header opt-ins) construct the registry
            // with the agentic surface as its baseline. An undetected
            // initialize must fall back to THAT default, not force Default.
            let mut config = Config::default();
            config.tool_surface_profile = ToolSurfaceProfile::OpenaiAgentic;
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(mcp_session::SessionManager::new(
                client.clone(),
                config.clone(),
            ));
            let registry = build_registry(&config, client, session);

            registry.apply_initialize_surface_profile(None);
            assert_eq!(
                registry.tool_surface_profile(),
                ToolSurfaceProfile::OpenaiAgentic,
            );
        }
    }

    #[test]
    fn only_unrecognized_clients_are_logged_and_only_as_bounded_tokens() {
        let identity = |name: &str, version: &str| {
            unrecognized_client_identity(&json!({
                "clientInfo": {"name": name, "version": version}
            }))
        };
        // Known clients, including exact clientInfo names, are not logged.
        for known in ["claude-code", "cursor-vscode", "codex-mcp-client", "Zed"] {
            assert_eq!(identity(known, "1.0.0"), None, "{known}");
        }
        assert_eq!(
            identity("kimi-code-mcp-client", "0.4.1"),
            Some(("kimi-code-mcp-client".to_string(), "0.4.1".to_string()))
        );
        // Control characters and markup are dropped and length is bounded.
        let (name, version) =
            identity("Muse\n<script>Code</script>\u{1b}[31m", &"9".repeat(200)).unwrap();
        assert_eq!(name, "MusescriptCode/script31m");
        assert_eq!(version.len(), 64);
        assert_eq!(identity("\n\t<>", "1"), None);
        assert_eq!(unrecognized_client_identity(&json!({})), None);
    }

    #[test]
    fn failed_tool_calls_are_classed_without_their_values() {
        for (message, class) in [
            (
                "Validation error: invalid type: string \"maybe\", expected a boolean",
                "validation:invalid_type",
            ),
            (
                "Validation error: init: the arguments do not match the tool's input schema (invalid type: map, expected a string). `workspace_id` must be a string (got object).",
                "validation:schema_mismatch",
            ),
            ("Validation error: missing field `query`", "validation:missing_field"),
            (
                "Validation error: repository_url must identify a valid Git repository remote",
                "validation:repository_url",
            ),
            ("Validation error: something else", "validation:other"),
            (
                "Validation error: Exhaustive search scans one project, and none is set for this session. Pass project_id …",
                "validation:scope_required",
            ),
            (
                "Validation error: Project not found for current context. Call init(...) in this folder or pass a valid project_id explicitly.",
                "validation:scope_unresolved",
            ),
            (
                "Validation error: `memory_read` needs an action: one of search, decisions.",
                "validation:missing_action",
            ),
            (
                "Validation error: `memory_read` has no action `search_docs`. Did you mean `search`?",
                "validation:unknown_action",
            ),
            (
                "Validation error: `memory_read` only reads (actions: search). Use `memory` for `create_doc`.",
                "validation:unknown_action",
            ),
            ("Validation error: query is required for search", "validation:missing_argument"),
            // #490: entity's failures, before each source names its reason.
            (
                "Validation error: Unknown action: search. Available actions: list, get",
                "validation:unknown_action",
            ),
            (
                "Validation error: Unknown entity kind: 'task'. Valid kinds: ticket",
                "validation:unknown_kind",
            ),
            (
                "Validation error: No tickets found matching \"x\". Use entity(kind=\"ticket\", action=\"list\")",
                "validation:reference_not_found",
            ),
            (
                "Validation error: Unknown target_project 'x'. Projects in this workspace: a",
                "validation:scope_unresolved",
            ),
            (
                "Validation error: entity: `limit` can't be negative (got -1)",
                "validation:out_of_range",
            ),
            (
                "Validation error: linked_items[1].kind 'decision' is invalid; use one of: ticket",
                "validation:invalid_value",
            ),
            // ctxadmin, 2026-12-04 (ticket 24212726): every 400 the API answered was a bare
            // http:400, so why was nowhere. The API's common reasons get fixed names (never the
            // text, which can quote values); anything else stays the bare status.
            (
                "HTTP error (400): Repository access could not be verified",
                "http:400:repository_link",
            ),
            (
                "HTTP error (400): This project has no git repository",
                "http:400:repository_link",
            ),
            (
                "HTTP error (400): GitHub project missing both github_full_name in metadata and repository_url",
                "http:400:repository_link",
            ),
            ("HTTP error (400): Invalid github_full_name format", "http:400:repository_link"),
            (
                "HTTP error (400): to_user_id must be a member of the workspace.",
                "http:400:not_a_member",
            ),
            (
                "HTTP error (400): clear_capsule cannot be combined with capsule_id.",
                "http:400:conflicting_arguments",
            ),
            (
                "HTTP error (400): Invalid `status` value `secret-done`. Allowed: draft, pending, accepted, completed, cancelled.",
                "http:400:invalid_value",
            ),
            ("HTTP error (400): title must not be empty.", "http:400:missing_argument"),
            (
                "HTTP error (400): Could not parse capsule create request: missing field `secret`. Check field types and refer to the OpenAPI schema for the expected shape.",
                "http:400:schema_mismatch",
            ),
            ("HTTP error (400): something the API says that is new", "http:400"),
            ("HTTP error (500): Repository access could not be verified", "http:500"),
            ("HTTP error (403): workspace not accessible", "http:403"),
            ("Request timeout after 10 seconds", "timeout"),
            ("Invalid UUID: abc", "invalid_uuid"),
            ("a message that quotes secret-value", "other"),
        ] {
            let class_seen = tool_error_class(message);
            assert_eq!(class_seen, class, "{message}");
            assert!(!class_seen.contains("maybe") && !class_seen.contains("secret"));
        }
    }

    #[test]
    fn a_refused_call_names_the_declared_argument_it_was_about() {
        // Customers' refused calls carried only a class: which argument was
        // wrong was nowhere (2026-11-02). The text is read in-process only.
        let schema = serde_json::json!({
            "properties": {"action": {"enum": ["get"]}, "session_id": {}, "limit": {}}
        });
        let refused: Result<Value, JsonRpcError> = Err(JsonRpcError {
            code: -32602,
            message: "Validation error: session_id is required".to_string(),
            data: None,
        });
        let is_error: Result<Value, JsonRpcError> = Ok(serde_json::json!({
            "isError": true,
            "content": [{"type": "text", "text": "Validation error: `limit` is a string; send an integer."}]
        }));
        let argument = |result: &Result<Value, JsonRpcError>| {
            mcp_tools::registry::refused_argument(&schema, &tool_call_failure_text(result)?)
        };
        assert_eq!(argument(&refused).as_deref(), Some("session_id"));
        assert_eq!(argument(&is_error).as_deref(), Some("limit"));
        assert_eq!(argument(&Ok(serde_json::json!({"content": []}))), None);
    }

    #[test]
    fn a_name_that_is_no_tools_never_becomes_a_metric_label() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let config = Config::default();
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client, session);
        let failure = ToolCallFailure {
            class: "unknown_tool".to_string(),
            code: Some(-32602),
        };
        metrics::with_local_recorder(&recorder, || {
            for name in ["search", "execute_operation", "words-of-the-caller"] {
                let known = registry.is_known_name(name);
                log_failed_tool_call(&HeaderMap::new(), name, known, "other", None, &failure);
            }
        });
        let shown = handle.render();
        for label in ["search", "execute_operation", "unknown"] {
            assert!(shown.contains(&format!("tool=\"{label}\"")), "{shown}");
        }
        assert!(!shown.contains("words-of-the-caller"), "{shown}");
    }

    #[test]
    fn notice_buckets_are_bounded_and_the_longest_idle_one_goes_first() {
        let mut map = HashMap::new();
        for n in 0..HTTP_NOTICE_MAX_BUCKETS as u64 * 2 {
            let key = format!("caller:{n}");
            make_room_for_notice_bucket(&mut map, &key, n);
            map.entry(key)
                .or_insert(HttpNoticeBucket::default())
                .last_touch_ms = n;
            assert!(map.len() <= HTTP_NOTICE_MAX_BUCKETS);
        }
        assert!(!map.contains_key("caller:0"));
        assert!(map.contains_key(&format!("caller:{}", HTTP_NOTICE_MAX_BUCKETS * 2 - 1)));
    }

    #[tokio::test]
    async fn an_is_error_answer_is_a_failure_with_the_class_of_its_error() {
        // #490: a tool call answered with `isError` was counted as ok, and the
        // class came from the message text only.
        let (answer, typed) = TOOL_CALL_ERROR_CLASS
            .scope(std::cell::RefCell::new(None), async {
                let answer = tool_call_error_response(
                    mcp_types::Error::http(400, "Invalid status 'done'."),
                    None,
                    "icon",
                );
                let typed = TOOL_CALL_ERROR_CLASS
                    .with(|slot| slot.borrow_mut().take())
                    .map(|noted| noted.class);
                (answer, typed)
            })
            .await;
        let answer = Ok(answer);
        assert_eq!(typed.as_deref(), Some("http:400"));
        let failure =
            tool_call_failure(&answer, typed.as_deref()).expect("an isError answer fails");
        assert_eq!(
            failure,
            ToolCallFailure {
                class: "http:400".to_string(),
                code: None
            }
        );

        // A refusal with a reason is classed by the reason.
        let (refused, typed) = TOOL_CALL_ERROR_CLASS
            .scope(std::cell::RefCell::new(None), async {
                let answer = tool_call_error_response(
                    mcp_types::Error::refused(
                        mcp_types::ValidationReason::ReferenceNotFound,
                        "No tickets found matching \"x\".",
                    ),
                    None,
                    "icon",
                );
                let typed = TOOL_CALL_ERROR_CLASS
                    .with(|slot| slot.borrow_mut().take())
                    .map(|noted| noted.class);
                (answer, typed)
            })
            .await;
        assert_eq!(refused["isError"], true);
        assert_eq!(
            tool_call_failure(&Ok(refused), typed.as_deref()),
            Some(ToolCallFailure {
                class: "validation:reference_not_found".to_string(),
                code: None
            })
        );

        // A plain answer is no failure; an isError result with no class is
        // `tool_result`.
        assert_eq!(tool_call_failure(&Ok(json!({"content": []})), None), None);
        assert_eq!(
            tool_call_failure(&Ok(json!({"content": [], "isError": true})), None)
                .map(|failure| failure.class),
            Some("tool_result".to_string())
        );
    }

    #[tokio::test]
    async fn an_is_error_result_that_says_what_it_is_is_not_a_bare_tool_result() {
        // A decision capture whose `supersedes` named several decisions was
        // answered with candidates and counted as a bare `tool_result`.
        let noted = |result: mcp_types::tool::ToolResult| async move {
            TOOL_CALL_ERROR_CLASS
                .scope(std::cell::RefCell::new(None), async {
                    note_error_result_class(&result);
                    match TOOL_CALL_ERROR_CLASS.with(|slot| slot.borrow_mut().take()) {
                        Some(NotedError { class, argument }) => (Some(class), argument),
                        None => (None, None),
                    }
                })
                .await
        };
        let mut candidates = mcp_types::tool::ToolResult::with_structured(
            "[CANDIDATES] 2 decisions match \"cache\" equally well; nothing was recorded.",
            json!({"resolved": false, "argument": "supersedes", "reason": "ambiguous"}),
        );
        candidates.is_error = true;
        assert_eq!(
            noted(candidates).await,
            (
                Some("validation:ambiguous_reference".to_string()),
                Some("supersedes".to_string())
            )
        );
        let plan =
            mcp_types::tool::ToolResult::plan_restricted("Graph", Some("free"), "pro", false);
        assert_eq!(
            noted(plan).await,
            (Some("plan_restricted".to_string()), None)
        );
        let go_ahead = mcp_types::tool::ToolResult::error(format!(
            "Not done: {} (`session` does not ask them). Nothing was changed.",
            mcp_tools::go_ahead::NOT_ASKED
        ));
        assert_eq!(
            noted(go_ahead).await,
            (Some("go_ahead_not_asked".to_string()), None)
        );
        // Anything else stays `tool_result`, and a success is never classed.
        assert_eq!(
            noted(mcp_types::tool::ToolResult::error("it failed")).await,
            (None, None)
        );
        assert_eq!(
            noted(mcp_types::tool::ToolResult::text("[CANDIDATES] none")).await,
            (None, None)
        );
    }

    #[test]
    fn failed_tool_calls_name_the_client_that_initialized_the_session() {
        remember_session_client(
            "tool-error-log-test-session",
            &json!({"clientInfo": {"name": "mcporter", "version": "0.7.3"}}),
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "mcp-session-id",
            "tool-error-log-test-session".parse().unwrap(),
        );
        assert_eq!(
            session_client_identity(&headers),
            ("mcporter".to_string(), "0.7.3".to_string())
        );
        assert_eq!(
            session_client_identity(&HeaderMap::new()),
            ("unknown".to_string(), String::new())
        );
        // A tool call is told the same name; a stateless call's own `_meta`
        // comes first, and an unknown client has none.
        assert_eq!(
            tool_call_client_name(&headers, &json!({"name": "progress"})).as_deref(),
            Some("mcporter")
        );
        assert_eq!(
            tool_call_client_name(
                &headers,
                &json!({"name": "progress", "_meta": {
                    mcp_types::MCP_META_CLIENT_INFO: {"name": "claude-code", "version": "2.1"}
                }})
            )
            .as_deref(),
            Some("claude-code")
        );
        assert_eq!(
            tool_call_client_name(&HeaderMap::new(), &json!({"name": "progress"})),
            None
        );
        // Unprintable client names are reduced like the unrecognized-client log.
        assert_eq!(
            loggable_client_identity(&json!({"clientInfo": {"name": "bot\n<x>", "version": 7}})),
            ("botx".to_string(), String::new())
        );
    }

    // ========================================================================
    // Agent Coach Kit surface (/coach)
    // ========================================================================

    mod coach_surface_tests {
        use super::*;
        use crate::server::build_registry;
        use mcp_types::config::{Config, Toolset};

        /// As the hosted gateway runs: the complete toolset, consolidated.
        fn hosted_state(require_auth: bool) -> HttpState {
            let config = Config {
                api_key: Some("test-api-key".to_string()),
                is_http_transport: true,
                toolset: Toolset::Complete,
                consolidated_mode: true,
                ..Config::default()
            };
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
            let registry = build_registry(&config, client.clone(), session.clone());
            HttpState {
                registry: Arc::new(registry),
                client: client.clone(),
                session: session.clone(),
                jwt_secret: None,
                require_auth,
                telemetry: AgenticTelemetry::new(client, session),
                tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
                ready_registries: Arc::default(),
                concurrency_semaphore: Arc::new(RequestSlots::new(8)),
                metrics_handle: None,
            }
        }

        fn tool_names(response: &Value) -> Vec<String> {
            response["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .map(|tool| tool["name"].as_str().expect("name").to_string())
                .collect()
        }

        #[tokio::test]
        async fn the_hosted_surface_lists_the_tools_build_registry_registers() {
            // The gateway once kept a registry list of its own that never gained
            // answer, feed, vcs and capsule (nor chart and async_job, which also
            // need the acceleration connection): a fresh gateway listed them only
            // after a per-request registry had filled the tools/list cache.
            let state = hosted_state(false);
            let names = tool_names(&handle_list_tools_method(&state, None).await.expect("list"));
            for name in ["answer", "feed", "vcs", "capsule"] {
                assert!(
                    names.iter().any(|listed| listed == name),
                    "{name} missing: {names:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_per_request_registry_never_shares_another_registrys_tools_list() {
            // tools/list is cached per process. A registry with other tools (a
            // config override, the stateless transport) under the same config must
            // get its own entry, whichever registry asks first.
            let state = hosted_state(false);
            let config = Config {
                api_key: Some("test-api-key".to_string()),
                is_http_transport: true,
                toolset: Toolset::Complete,
                consolidated_mode: true,
                ..Config::default()
            };
            let mut smaller = mcp_tools::ToolRegistry::new(&config);
            mcp_tools::domains::help::register_help_tools(&mut smaller, state.client.clone());
            let smaller = Arc::new(smaller);

            let small_first = tool_names(
                &handle_list_tools_method(&state, Some(smaller.clone()))
                    .await
                    .expect("list"),
            );
            let full = tool_names(&handle_list_tools_method(&state, None).await.expect("list"));
            assert_eq!(small_first, vec!["help".to_string()]);
            assert!(
                full.len() > small_first.len(),
                "the shared registry got the smaller list: {full:?}"
            );
            assert_eq!(
                tool_names(
                    &handle_list_tools_method(&state, Some(smaller))
                        .await
                        .expect("list")
                ),
                small_first
            );
            assert_eq!(
                tool_names(&handle_list_tools_method(&state, None).await.expect("list")),
                full
            );
        }

        fn post(
            path: &str,
            session_id: Option<&str>,
            headers: &[(&str, &str)],
            body: Value,
        ) -> Request<Body> {
            let mut builder = Request::builder()
                .method("POST")
                .uri(path)
                .header("host", "mcp.contextstream.io")
                .header("x-forwarded-proto", "https")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream");
            if let Some(session_id) = session_id {
                builder = builder.header("mcp-session-id", session_id);
            }
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            builder
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap()
        }

        async fn rpc(
            app: &Router,
            path: &str,
            headers: &[(&str, &str)],
            method: &str,
            params: Value,
        ) -> (StatusCode, HeaderMap, Value) {
            let body = json!({"jsonrpc": "2.0", "id": method, "method": method, "params": params});
            let response = app
                .clone()
                .oneshot(post(path, None, headers, body))
                .await
                .unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            (status, headers, json_response(response).await)
        }

        fn names(list: &Value) -> Vec<String> {
            let mut names: Vec<String> = list["result"]["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_string))
                .collect();
            names.sort();
            names
        }

        #[tokio::test]
        async fn coach_lists_exactly_the_three_coach_tools_with_their_component() {
            let app = create_router(hosted_state(false));
            let (status, headers, init) = rpc(
                &app,
                "/coach",
                &[],
                "initialize",
                json!({"protocolVersion": mcp_types::MCP_PROTOCOL_2024_11_05,
                       "clientInfo": {"name": "openai-mcp", "version": "1.0.0"}, "capabilities": {}}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(init["result"]["serverInfo"]["name"], "agent-coach-kit");
            assert_eq!(init["result"]["serverInfo"]["title"], "Agent Coach Kit");
            assert!(init["result"]["capabilities"]["resources"].is_object());
            assert!(init["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("verbatim"));
            assert_eq!(init["result"]["toolCount"], 3);
            let session = headers["mcp-session-id"].to_str().unwrap().to_string();
            assert_eq!(
                surface_profile_from_session_id(&session),
                Some(ToolSurfaceProfile::Coach)
            );

            // A header asking for the full surface does not widen /coach.
            let (_, _, list) = rpc(
                &app,
                "/coach",
                &[("x-contextstream-tool-surface-profile", "default")],
                "tools/list",
                json!({}),
            )
            .await;
            assert_eq!(
                names(&list),
                ["workflow", "workflow_delete", "workflow_save"]
            );
            for tool in list["result"]["tools"].as_array().unwrap() {
                let name = tool["name"].as_str().unwrap();
                let annotations = &tool["annotations"];
                assert_eq!(annotations["openWorldHint"], false, "{name}");
                match name {
                    "workflow" => {
                        assert_eq!(annotations["readOnlyHint"], true);
                        assert_eq!(
                            tool["_meta"]["openai/outputTemplate"],
                            "ui://widget/coach.html"
                        );
                        assert_eq!(tool["securitySchemes"][0]["scopes"], json!(["read:coach"]));
                    }
                    "workflow_save" => {
                        assert_eq!(annotations["readOnlyHint"], false);
                        assert_eq!(annotations["destructiveHint"], false);
                        assert_eq!(annotations["idempotentHint"], true);
                        assert_eq!(
                            tool["_meta"]["openai/outputTemplate"],
                            "ui://widget/coach.html"
                        );
                        assert_eq!(tool["_meta"]["openai/fileParams"], json!(["file"]));
                        assert_eq!(
                            tool["_meta"]["securitySchemes"][0]["scopes"],
                            json!(["write:coach"])
                        );
                    }
                    _ => {
                        assert_eq!(annotations["destructiveHint"], true);
                        assert_eq!(tool["securitySchemes"][0]["scopes"], json!(["write:coach"]));
                    }
                }
            }

            // Every other surface stays as it was: no coach tools.
            for (path, headers) in [
                ("/mcp", vec![]),
                (
                    "/mcp",
                    vec![("x-contextstream-tool-surface-profile", "openai_agentic")],
                ),
                ("/chatgpt", vec![]),
                ("/claude", vec![]),
            ] {
                let (_, _, list) = rpc(&app, path, &headers, "tools/list", json!({})).await;
                let names = names(&list);
                assert!(!names.is_empty(), "{path}");
                for coach_tool in ["workflow", "workflow_save", "workflow_delete"] {
                    assert!(
                        !names.iter().any(|n| n == coach_tool),
                        "{path} lists {coach_tool}"
                    );
                }
            }
        }

        #[tokio::test]
        async fn coach_runs_no_tool_outside_its_surface() {
            let app = create_router(hosted_state(false));
            for name in ["memory", "execute_operation", "tool_search", "operations"] {
                let (_, _, response) = rpc(
                    &app,
                    "/coach",
                    &[],
                    "tools/call",
                    json!({"name": name, "arguments": {"action": "list"}}),
                )
                .await;
                let refused =
                    response.get("error").is_some() || response["result"]["isError"] == true;
                assert!(refused, "{name} ran on /coach: {response}");
            }
        }

        #[tokio::test]
        async fn coach_serves_its_component_and_mcp_does_not() {
            let app = create_router(hosted_state(false));
            let (_, _, listed) = rpc(&app, "/coach", &[], "resources/list", json!({})).await;
            assert_eq!(
                listed["result"]["resources"][0]["uri"],
                mcp_tools::domains::coach::WIDGET_URI
            );
            assert_eq!(
                listed["result"]["resources"][0]["mimeType"],
                "text/html+skybridge"
            );
            let (_, _, read) = rpc(
                &app,
                "/coach",
                &[],
                "resources/read",
                json!({"uri": mcp_tools::domains::coach::WIDGET_URI}),
            )
            .await;
            assert_eq!(
                read["result"]["contents"][0]["mimeType"],
                "text/html+skybridge"
            );
            assert!(read["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("coach-root"));
            let (_, _, missing) = rpc(
                &app,
                "/coach",
                &[],
                "resources/read",
                json!({"uri": "ui://widget/nope.html"}),
            )
            .await;
            assert_eq!(missing["error"]["code"], -32002);
            let (_, _, mcp) = rpc(&app, "/mcp", &[], "resources/list", json!({})).await;
            assert_eq!(mcp["error"]["code"], -32601);
        }

        #[tokio::test]
        async fn coach_has_its_own_protected_resource_metadata_and_challenge() {
            let app = create_router(hosted_state(true));
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/.well-known/oauth-protected-resource/coach")
                        .header("host", "mcp.contextstream.io")
                        .header("x-forwarded-proto", "https")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let metadata = json_response(response).await;
            assert_eq!(metadata["resource"], "https://mcp.contextstream.io/coach");
            assert_eq!(
                metadata["scopes_supported"],
                json!(["read:coach", "write:coach"])
            );
            assert_eq!(
                metadata["authorization_servers"],
                json!(["https://api.contextstream.io"])
            );

            let response = app
                .clone()
                .oneshot(post(
                    "/coach",
                    None,
                    &[],
                    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers()[header::WWW_AUTHENTICATE]
                    .to_str()
                    .unwrap(),
                r#"Bearer resource_metadata="https://mcp.contextstream.io/.well-known/oauth-protected-resource/coach", scope="read:coach write:coach""#
            );
            let body = json_response(response).await;
            assert_eq!(
                body["_meta"]["mcp/www_authenticate"]["error"],
                "invalid_token"
            );

            // /mcp keeps its own challenge.
            let response = app
                .clone()
                .oneshot(post(
                    "/mcp",
                    None,
                    &[],
                    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.headers()[header::WWW_AUTHENTICATE]
                    .to_str()
                    .unwrap(),
                r#"Bearer resource_metadata="https://mcp.contextstream.io/.well-known/oauth-protected-resource/mcp""#
            );
        }

        #[tokio::test]
        async fn studio_is_its_own_connector_with_one_tool() {
            let app = create_router(hosted_state(false));
            let (status, headers, init) = rpc(
                &app,
                "/studio",
                &[],
                "initialize",
                json!({"protocolVersion": mcp_types::MCP_PROTOCOL_2024_11_05,
                       "clientInfo": {"name": "claude-ai", "version": "1.0.0"}, "capabilities": {}}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(init["result"]["serverInfo"]["name"], "contextstudio");
            assert_eq!(init["result"]["serverInfo"]["title"], "ContextStudio");
            assert_eq!(init["result"]["toolCount"], 1);
            let session = headers["mcp-session-id"].to_str().unwrap().to_string();
            assert_eq!(
                surface_profile_from_session_id(&session),
                Some(ToolSurfaceProfile::Studio)
            );

            // Only `studio`, listed without asking the catalog, whatever a header asks for.
            let (_, _, list) = rpc(
                &app,
                "/studio",
                &[("x-contextstream-tool-surface-profile", "default")],
                "tools/list",
                json!({}),
            )
            .await;
            assert_eq!(names(&list), ["studio"]);
            // `help`, which serves the manual elsewhere, is not on this
            // surface: the listing carries it.
            let action = &list["result"]["tools"][0]["inputSchema"]["properties"]["action"];
            let manual = action["description"].as_str().unwrap_or_default();
            assert!(manual.contains("- email_diagnostics:"), "{manual}");
            assert!(!manual.contains("help("), "{manual}");

            // Nothing else runs there.
            for name in ["memory", "search", "execute_operation", "workflow"] {
                let (_, _, response) = rpc(
                    &app,
                    "/studio",
                    &[],
                    "tools/call",
                    json!({"name": name, "arguments": {}}),
                )
                .await;
                let refused =
                    response.get("error").is_some() || response["result"]["isError"] == json!(true);
                assert!(refused, "{name} ran on /studio: {response}");
            }

            // The full surfaces don't list it for a caller Create doesn't offer making to.
            for path in ["/mcp", "/claude"] {
                let (_, _, list) = rpc(&app, path, &[], "tools/list", json!({})).await;
                assert!(!names(&list).iter().any(|n| n == "studio"), "{path}");
            }
        }

        #[tokio::test]
        async fn studio_has_its_own_protected_resource_metadata_and_challenge() {
            let app = create_router(hosted_state(true));
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/.well-known/oauth-protected-resource/studio")
                        .header("host", "mcp.contextstream.io")
                        .header("x-forwarded-proto", "https")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let metadata = json_response(response).await;
            assert_eq!(metadata["resource"], "https://mcp.contextstream.io/studio");
            assert_eq!(
                metadata["scopes_supported"],
                json!(["read:studio", "write:studio"])
            );
            assert_eq!(metadata["resource_name"], "ContextStudio");

            let response = app
                .clone()
                .oneshot(post(
                    "/studio",
                    None,
                    &[],
                    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers()[header::WWW_AUTHENTICATE]
                    .to_str()
                    .unwrap(),
                r#"Bearer resource_metadata="https://mcp.contextstream.io/.well-known/oauth-protected-resource/studio", scope="read:studio write:studio""#
            );
            assert_eq!(
                path_surface_profile("/studio"),
                Some(ToolSurfaceProfile::Studio)
            );
            assert!(is_streamable_mcp_path("/studio"));
        }

        // #299: a discovery URL is never challenged for a token. One the
        // gateway does not publish is a 404, so the client uses the root one.
        #[tokio::test]
        async fn every_well_known_path_is_public() {
            let app = create_router(hosted_state(true));
            for (path, status) in [
                ("/.well-known/oauth-protected-resource", StatusCode::OK),
                (
                    "/.well-known/oauth-protected-resource/coach",
                    StatusCode::OK,
                ),
                (
                    "/.well-known/oauth-protected-resource/studio",
                    StatusCode::OK,
                ),
                ("/.well-known/oauth-protected-resource/mcp", StatusCode::OK),
                (
                    "/.well-known/oauth-protected-resource/claude",
                    StatusCode::NOT_FOUND,
                ),
                ("/.well-known/oauth-authorization-server", StatusCode::OK),
                ("/.well-known/openid-configuration", StatusCode::OK),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("GET")
                            .uri(path)
                            .header("host", "mcp.contextstream.io")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), status, "{path}");
                assert!(
                    !response.headers().contains_key(header::WWW_AUTHENTICATE),
                    "{path}"
                );
            }
        }

        // #300: the gateway's authorization-server document says what
        // api.contextstream.io's says: S256 only, every scope it grants.
        #[tokio::test]
        async fn authorization_server_metadata_matches_the_authorization_server() {
            let app = create_router(hosted_state(true));
            for path in [
                "/.well-known/oauth-authorization-server",
                "/.well-known/openid-configuration",
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("GET")
                            .uri(path)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{path}");
                let metadata = json_response(response).await;
                assert_eq!(
                    metadata["code_challenge_methods_supported"],
                    json!(["S256"])
                );
                assert_eq!(
                    metadata["scopes_supported"],
                    json!([
                        "read:workspaces",
                        "read:projects",
                        "read:search",
                        "read:memory",
                        "write:memory",
                        "read:coach",
                        "write:coach",
                        "read:agents",
                        "write:agents",
                        "read:studio",
                        "write:studio"
                    ])
                );
                assert_eq!(
                    metadata["token_endpoint_auth_methods_supported"],
                    json!([
                        "client_secret_basic",
                        "client_secret_post",
                        "none",
                        "private_key_jwt"
                    ])
                );
                assert_eq!(
                    metadata["token_endpoint_auth_signing_alg_values_supported"],
                    json!(["RS256", "ES256"])
                );
                assert_eq!(
                    metadata["authorization_response_iss_parameter_supported"],
                    true
                );
                assert_eq!(metadata["client_id_metadata_document_supported"], true);
            }
        }

        #[test]
        fn a_coach_only_server_never_widens() {
            use ToolSurfaceProfile::{Coach, Default as Full};
            assert_eq!(
                resolve_request_tool_surface_profile(Some(Full), Some(Full), Some(Full), Coach),
                Coach
            );
            assert_eq!(
                resolve_request_tool_surface_profile(Some(Coach), Some(Full), None, Full),
                Coach
            );
            assert_eq!(path_surface_profile("/coach"), Some(Coach));
            assert_eq!(path_surface_profile("/mcp"), None);
            assert!(is_streamable_mcp_path("/coach"));
        }
    }

    /// The hosted gateway serves everyone from one cached tool list; `agents`
    /// is added per caller, for the workspace their connection names, and only
    /// where that workspace has agents turned on.
    #[tokio::test]
    async fn hosted_tools_list_adds_slipstream_per_caller_workspace() {
        let open = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let closed = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let app = axum::Router::new().route(
            "/api/v1/tasks/agents",
            get(move |Query(query): Query<HashMap<String, String>>| async move {
                let asked = query.get("workspace_id").cloned().unwrap_or_default();
                if asked == open.to_string() {
                    (
                        StatusCode::OK,
                        Json(json!({"success": true, "data": {"agents": [
                            {"agent": {"id": "review", "version": "0.1.0", "name": "PR Reviewer",
                                       "description": "Reviews a pull request's diff against the workspace's decisions.",
                                       "price_credits": 1200,
                                       "input_schema": {"type": "object", "required": ["repo", "pull"],
                                                        "properties": {"repo": {"type": "string"},
                                                                       "pull": {"type": "integer"}}}},
                             "enabled": true}]}})),
                    )
                } else {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({"success": false, "data": null, "error": {
                            "code": "FORBIDDEN", "message": "Tasks are not available in this workspace yet"}})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind slipstream API");
        let address = listener.local_addr().expect("slipstream API address");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });

        let config = Config {
            api_url: format!("http://{address}"),
            api_key: Some("gateway-process-key".to_string()),
            is_http_transport: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        let state = HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: false,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        };
        let list_as = |caller: &'static str, workspace: Option<Uuid>, cap: Option<u32>| {
            let state = state.clone();
            async move {
                let auth = AuthOverride {
                    api_key: Some(format!("{caller}-key")),
                    workspace_id: workspace,
                    ..AuthOverride::default()
                };
                let config = ConfigOverride {
                    slipstream_auto_accept_max_credits: cap,
                    ..ConfigOverride::default()
                };
                run_with_caller_cache_identity(caller.to_string(), || async {
                    run_with_auth_override(auth, || async {
                        run_with_config_override(config, || async {
                            handle_list_tools_method(&state, None).await
                        })
                        .await
                    })
                    .await
                })
                .await
                .expect("tools/list")
            }
        };
        let slipstream = |list: &Value| {
            list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == "agents")
                .cloned()
        };

        let listed = list_as("caller-open", Some(open), None).await;
        let tool = slipstream(&listed).expect("listed for an open workspace");
        // The first name is never listed.
        assert!(!listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "slipstream"));
        let description = tool["description"].as_str().unwrap();
        assert!(description.contains("- review (1200) [pull, repo]: Reviews a pull request"));
        assert!(description.contains("It first returns the price"));

        // The caller's own auto-accept cap shapes their description only.
        let capped = list_as("caller-open", Some(open), Some(1500)).await;
        assert!(slipstream(&capped).unwrap()["description"]
            .as_str()
            .unwrap()
            .contains("A run priced at most 1500 credits starts at once"));

        // Another caller, another workspace: not listed, and nothing leaks across.
        let other = list_as("caller-closed", Some(closed), None).await;
        assert!(slipstream(&other).is_none());
        let unknown = list_as("caller-nowhere", None, None).await;
        assert!(slipstream(&unknown).is_none());
        assert_eq!(
            other["tools"].as_array().unwrap().len() + 1,
            listed["tools"].as_array().unwrap().len()
        );

        // The shared cache holds only what every caller sees.
        for cached in state
            .tools_list_cache
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .values()
        {
            assert!(slipstream(cached).is_none());
        }

        // The cap comes from the caller's header, never from the gateway.
        let mut headers = HeaderMap::new();
        headers.insert(
            mcp_tools::domains::slipstream::AUTO_ACCEPT_HEADER,
            "750".parse().unwrap(),
        );
        assert_eq!(
            extract_config_override(&headers).and_then(|c| c.slipstream_auto_accept_max_credits),
            Some(750)
        );
        headers.insert(
            mcp_tools::domains::slipstream::AUTO_ACCEPT_HEADER,
            "lots".parse().unwrap(),
        );
        assert!(extract_config_override(&headers).is_none());

        // The header's first name still works, and the current one wins over it.
        let mut headers = HeaderMap::new();
        headers.insert(
            mcp_tools::domains::slipstream::LEGACY_AUTO_ACCEPT_HEADER,
            "300".parse().unwrap(),
        );
        assert_eq!(
            extract_config_override(&headers).and_then(|c| c.slipstream_auto_accept_max_credits),
            Some(300)
        );
        headers.insert(
            mcp_tools::domains::slipstream::AUTO_ACCEPT_HEADER,
            "900".parse().unwrap(),
        );
        assert_eq!(
            extract_config_override(&headers).and_then(|c| c.slipstream_auto_accept_max_credits),
            Some(900)
        );
    }

    /// `questions` is added per caller too, for the workspace their connection names, and
    /// only where that workspace has saved questions switched on (the API serves its
    /// routes only to the pilot's workspaces, and answers 404 everywhere else).
    #[tokio::test]
    async fn hosted_tools_list_adds_questions_per_caller_workspace() {
        let pilot = Uuid::new_v4();
        let elsewhere = Uuid::new_v4();
        let app = axum::Router::new().route(
            "/api/v1/questions/templates",
            get(move |Query(query): Query<HashMap<String, String>>| async move {
                if query.get("workspace_id") == Some(&pilot.to_string()) {
                    (
                        StatusCode::OK,
                        Json(json!({"success": true, "data": {"templates": []}})),
                    )
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({"success": false, "error": {"code": "NOT_FOUND",
                            "message": "Endpoint not found. Verify the API path and workspace_id."}})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind questions API");
        let address = listener.local_addr().expect("questions API address");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });

        let config = Config {
            api_url: format!("http://{address}"),
            api_key: Some("gateway-process-key".to_string()),
            is_http_transport: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        let state = HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: false,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        };
        let list_as = |caller: &'static str, workspace: Option<Uuid>| {
            let state = state.clone();
            async move {
                let auth = AuthOverride {
                    api_key: Some(format!("{caller}-key")),
                    workspace_id: workspace,
                    ..AuthOverride::default()
                };
                run_with_caller_cache_identity(caller.to_string(), || async {
                    run_with_auth_override(auth, || async {
                        handle_list_tools_method(&state, None).await
                    })
                    .await
                })
                .await
                .expect("tools/list")
            }
        };
        let has_questions = |list: &Value| {
            list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "questions")
        };

        // A streamable client can first list before choosing its workspace.
        assert!(!has_questions(&list_as("questions-pilot", None).await));
        let listed = list_as("questions-pilot", Some(pilot)).await;
        let questions = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "questions")
            .expect("questions after selecting workspace");
        assert!(questions["description"]
            .as_str()
            .unwrap()
            .contains("Decision Tables"));
        assert_eq!(
            questions["_meta"]["contextstream"]["status"]["actions"]["tables"],
            "Listing decision tables"
        );
        assert!(questions["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action == "tables"));
        // Another caller, another workspace: not listed, and nothing leaks across.
        let other = list_as("questions-elsewhere", Some(elsewhere)).await;
        assert!(!has_questions(&other));
        assert_eq!(
            other["tools"].as_array().unwrap().len() + 1,
            listed["tools"].as_array().unwrap().len()
        );
        // The switch is per workspace: the same caller does not get it in another one.
        assert!(!has_questions(
            &list_as("questions-pilot", Some(elsewhere)).await
        ));
        // No workspace named: nothing to ask about.
        assert!(!has_questions(&list_as("questions-nowhere", None).await));

        // The shared cache holds only what every caller sees.
        for cached in state
            .tools_list_cache
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .values()
        {
            assert!(!has_questions(cached));
        }
    }
}

#[cfg(test)]
mod cors_preflight_contract {
    //! The ContextStream MCP gateway Worker answers OPTIONS itself (no round trip, no dependency on an origin's
    //! hostname). Its answer is pinned to this layer through `transport/cors/mcp-preflight.json`, identical to the
    //! contextstream repository's copy beside the gateway Worker, whose tests check the edge
    //! against it. This test drives `cors_layer()` over every case and requires the exact status, headers and body.
    use super::cors_layer;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use std::collections::BTreeMap;
    use tower::ServiceExt as _;

    const FIXTURE: &str = include_str!("cors/mcp-preflight.json");

    async fn answer(case: &serde_json::Value) -> serde_json::Value {
        let app = Router::new()
            .fallback(|| async { (StatusCode::NOT_FOUND, "routed past the CORS layer") })
            .layer(cors_layer());
        let mut request = Request::builder()
            .method(case["method"].as_str().expect("method"))
            .uri(case["path"].as_str().expect("path"));
        for (name, value) in case["headers"].as_object().expect("headers") {
            request = request.header(name.as_str(), value.as_str().expect("header value"));
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let mut headers = BTreeMap::new();
        for (name, value) in response.headers() {
            let previous = headers.insert(
                name.as_str().to_string(),
                value.to_str().unwrap().to_string(),
            );
            assert!(previous.is_none(), "{name} sent twice");
        }
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        serde_json::json!({
            "status": status,
            "body": String::from_utf8(body.to_vec()).unwrap(),
            "headers": headers,
        })
    }

    #[tokio::test]
    async fn every_fixture_case_is_what_the_mcp_cors_layer_answers() {
        let fixture: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let cases = fixture["cases"].as_array().expect("cases");
        assert!(cases.len() >= 8, "the fixture lost its cases");
        let names: std::collections::BTreeSet<_> = cases
            .iter()
            .map(|case| case["name"].as_str().unwrap().to_string())
            .collect();
        for required in [
            "missing-origin",
            "private-network",
            "not-a-preflight",
            "opaque-null-origin",
        ] {
            assert!(
                names.contains(required),
                "the fixture must cover {required}"
            );
        }
        let mut mismatches = Vec::new();
        for case in cases {
            assert_eq!(case["method"], "OPTIONS", "{}", case["name"]);
            let got = answer(case).await;
            if got != case["expect"] {
                mismatches.push(format!(
                    "{}:\n  fixture {}\n  layer   {}",
                    case["name"], case["expect"], got
                ));
            }
        }
        assert!(
            mismatches.is_empty(),
            "the MCP CORS layer no longer answers as the edge does (update this fixture, the contextstream copy and \
             the gateway Worker's preflight answer together):\n{}",
            mismatches.join("\n")
        );
    }

    #[tokio::test]
    async fn a_non_options_request_is_routed_past_the_layer() {
        let case = serde_json::json!({"method": "POST", "path": "/mcp",
            "headers": {"origin": "https://claude.ai"}});
        let got = answer(&case).await;
        assert_eq!(got["status"], 404);
        assert_eq!(got["body"], "routed past the CORS layer");
    }
}

#[cfg(test)]
mod initialize_key_tests {
    use super::*;
    use crate::server::build_registry;
    use http_body_util::BodyExt;
    use mcp_types::acceleration_layer::{
        AccelerationSignalError, AccelerationSignalEvent, McpAccelerationLayer, SignalProvider,
    };
    use mcp_types::config::Config;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt as _;

    /// An API that answers every request with `status_line`, counting them.
    async fn api_answering(status_line: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let address = listener.local_addr().expect("api address");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buffer = vec![0u8; 16 * 1024];
                let _ = socket.read(&mut buffer).await;
                let body = r#"{"success":false,"error":"no"}"#;
                let response = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (format!("http://{address}"), hits)
    }

    /// The hosted gateway: credentials come with each request.
    fn hosted_gateway(api_url: String) -> axum::Router {
        hosted_gateway_with(Config {
            api_url,
            api_key: None,
            is_http_transport: true,
            ..Config::default()
        })
        .0
    }

    /// A gateway that asks for credentials and holds no JWT secret, with the
    /// sessions it keeps.
    fn hosted_gateway_with(config: Config) -> (axum::Router, Arc<SessionManager>) {
        hosted_gateway_of(config, 8)
    }

    /// [`hosted_gateway_with`], serving `slots` requests at once.
    fn hosted_gateway_of(config: Config, slots: usize) -> (axum::Router, Arc<SessionManager>) {
        hosted_gateway_reporting(config, slots, None)
    }

    /// [`hosted_gateway_of`], with what it reports its calls to.
    fn hosted_gateway_reporting(
        config: Config,
        slots: usize,
        reports: Option<Arc<dyn McpAccelerationLayer>>,
    ) -> (axum::Router, Arc<SessionManager>) {
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let mut registry = build_registry(&config, client.clone(), session.clone());
        if let Some(reports) = reports {
            registry.set_acceleration_layer(reports);
        }
        let router = create_router(HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: true,
            telemetry: AgenticTelemetry::new(client, session.clone()),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(slots)),
            metrics_handle: None,
        });
        (router, session)
    }

    /// `tool(action="list")` on the session-id contract, in `session_id`
    /// (empty: the request names no session).
    async fn call_in_session(
        router: axum::Router,
        tool: &str,
        session_id: &str,
        headers: &[(&str, String)],
    ) -> Response {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if !session_id.is_empty() {
            builder = builder.header("mcp-session-id", session_id);
        }
        for (name, value) in headers {
            builder = builder.header(*name, value.as_str());
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": {"action": "list"}}});
        router
            .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response")
    }

    async fn initialize(router: axum::Router, api_key: &str) -> Value {
        let response = initialize_with(router, "x-contextstream-api-key", api_key).await;
        json_body(response).await
    }

    async fn initialize_with(router: axum::Router, header: &str, value: &str) -> Response {
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header(header, value)
                    .body(Body::from(
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "initialize",
                            "params": {
                                "protocolVersion": "2024-11-05",
                                "clientInfo": {"name": "qa", "version": "1.0"},
                                "capabilities": {}
                            }
                        })
                        .to_string(),
                    ))
                    .expect("initialize request"),
            )
            .await
            .expect("initialize response")
    }

    async fn json_body(response: Response) -> Value {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        // Plain JSON, or one server-sent event carrying it.
        let json_text = text
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .unwrap_or(&text)
            .trim()
            .to_string();
        serde_json::from_str(&json_text).unwrap_or_else(|_| panic!("JSON body: {text}"))
    }

    /// A refused credential fails initialize like a missing one: HTTP 401 with
    /// WWW-Authenticate (#252: a JSON-RPC error in a 200 still read "Connected").
    async fn assert_refused(response: Response, says: &str) {
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
        let body = json_body(response).await;
        assert!(
            body["error_description"]
                .as_str()
                .is_some_and(|message| message.contains(says)),
            "{body}"
        );
    }

    #[tokio::test]
    async fn hosted_initialize_refuses_a_key_the_api_rejects_and_remembers_it() {
        let (api_url, hits) = api_answering("HTTP/1.1 401 Unauthorized").await;
        let gateway = hosted_gateway(api_url.clone());
        let response = initialize_with(gateway, "x-contextstream-api-key", "refused-key-252").await;
        assert_refused(response, "did not accept the API key").await;
        let asked = hits.load(Ordering::SeqCst);
        assert!(asked >= 1);

        // A reconnect within the cache window is refused without asking again.
        let gateway = hosted_gateway(api_url);
        let response = initialize_with(gateway, "x-contextstream-api-key", "refused-key-252").await;
        assert_refused(response, "did not accept the API key").await;
        assert_eq!(hits.load(Ordering::SeqCst), asked);
    }

    #[tokio::test]
    async fn hosted_initialize_checks_a_bearer_token_it_cannot_verify_itself() {
        // #303: a garbage JWT passed initialize on the hosted gateway.
        let (api_url, hits) = api_answering("HTTP/1.1 401 Unauthorized").await;
        let response = initialize_with(
            hosted_gateway(api_url),
            "authorization",
            "Bearer eyJhbGciOiJIUzI1NiJ9.eyJleHAiOjF9.x303",
        )
        .await;
        assert_refused(response, "did not accept the access token").await;
        assert!(hits.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn an_empty_credential_header_is_no_credential() {
        // #303: an editor config naming an unset variable sends an empty key.
        let (api_url, hits) = api_answering("HTTP/1.1 200 OK").await;
        for (header, value) in [("x-api-key", ""), ("x-contextstream-api-key", "   ")] {
            let response = initialize_with(hosted_gateway(api_url.clone()), header, value).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{header}");
            let body = json_body(response).await;
            assert_eq!(
                body["error_description"], "Bearer token required",
                "{header}"
            );
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "nothing was asked of the API"
        );
    }

    /// A request under the stateless 2026-07-28 contract, as Claude Code
    /// 2.1.312 sends its health check.
    async fn stateless_with(router: axum::Router, method: &str, api_key: &str) -> Response {
        let version = "2026-07-28";
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header(MCP_PROTOCOL_VERSION_HEADER, version)
                    .header(MCP_METHOD_HEADER, method)
                    .header("x-contextstream-api-key", api_key)
                    .body(Body::from(
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": method,
                            "params": {
                                "_meta": {
                                    mcp_types::MCP_META_PROTOCOL_VERSION: version,
                                    mcp_types::MCP_META_CLIENT_INFO: {
                                        "name": "claude-code",
                                        "version": "2.1.312"
                                    },
                                    mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .expect("stateless request"),
            )
            .await
            .expect("stateless response")
    }

    #[tokio::test]
    async fn a_stateless_health_check_with_a_refused_key_is_refused() {
        // #252: Claude Code sends no initialize; its server/discover and
        // tools/list answered 200, so a refused key showed "Connected".
        let (api_url, hits) = api_answering("HTTP/1.1 401 Unauthorized").await;
        let response = stateless_with(
            hosted_gateway(api_url.clone()),
            "server/discover",
            "refused-key-252-stateless",
        )
        .await;
        assert_refused(response, "did not accept the API key").await;
        let asked = hits.load(Ordering::SeqCst);
        assert!(asked >= 1);

        let response = stateless_with(
            hosted_gateway(api_url),
            "tools/list",
            "refused-key-252-stateless",
        )
        .await;
        assert_refused(response, "did not accept the API key").await;
        assert_eq!(hits.load(Ordering::SeqCst), asked, "the verdict is reused");
    }

    #[tokio::test]
    async fn a_stateless_request_goes_through_when_the_api_cannot_answer() {
        let (api_url, _) = api_answering("HTTP/1.1 503 Service Unavailable").await;
        let response = stateless_with(
            hosted_gateway(api_url),
            "server/discover",
            "transient-key-252-stateless",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert!(body.get("result").is_some(), "{body}");
    }

    #[tokio::test]
    async fn hosted_initialize_goes_through_when_the_api_cannot_answer() {
        let (api_url, _) = api_answering("HTTP/1.1 503 Service Unavailable").await;
        let body = initialize(hosted_gateway(api_url), "transient-key-252").await;
        assert!(body.get("result").is_some(), "{body}");
        assert!(body.get("error").is_none(), "{body}");
    }

    /// What the stub API saw: each request's path and headers.
    type Seen = Arc<std::sync::Mutex<Vec<(String, HeaderMap)>>>;

    /// An API that accepts the keys and tokens given and refuses anything
    /// else with a 401: `GET /auth/me` answers a user, every other call an
    /// empty list. It records each request's path and headers.
    async fn api_accepting(keys: &[&str], tokens: &[&str]) -> (String, Seen) {
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        let tokens: Vec<String> = tokens.iter().map(|token| token.to_string()).collect();
        let seen: Seen = Arc::default();
        let record = seen.clone();
        let app = axum::Router::new().fallback(move |request: Request<Body>| {
            let (keys, tokens, record) = (keys.clone(), tokens.clone(), record.clone());
            async move {
                let path = request.uri().path().to_owned();
                let headers = request.headers().clone();
                record.lock().unwrap().push((path.clone(), headers.clone()));
                let key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
                let token = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("Bearer "));
                let accepted = key.is_some_and(|key| keys.iter().any(|k| k == key))
                    || token.is_some_and(|token| tokens.iter().any(|t| t == token));
                if !accepted {
                    let refusal = json!({"success": false, "error": "Unauthorized"});
                    return (StatusCode::UNAUTHORIZED, Json(refusal)).into_response();
                }
                if path.ends_with("/auth/me") {
                    let user = json!({
                        "id": Uuid::nil(),
                        "email": "person@example.com",
                        "created_at": "2026-12-18T00:00:00Z"
                    });
                    return Json(json!({"success": true, "data": user})).into_response();
                }
                Json(json!({"success": true, "data": {"items": [], "total": 0}})).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let address = listener.local_addr().expect("api address");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        (format!("http://{address}"), seen)
    }

    /// A JWT-shaped token expiring at `exp` (seconds since the epoch). Each
    /// test names its own: the gateway remembers verdicts per credential.
    fn token_expiring(exp: u64, name: &str) -> String {
        let segment = |value: Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
        };
        format!(
            "{}.{}.{name}",
            segment(json!({"alg": "HS256", "typ": "JWT"})),
            segment(json!({"sub": name, "exp": exp}))
        )
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs()
    }

    /// A token valid for the next hour.
    fn live_token(name: &str) -> String {
        token_expiring(now_secs() + 3600, name)
    }

    /// A request under the stateless contract, as Claude Code 2.1.353 sends
    /// it, with the headers given (a `tools/call` names its tool).
    async fn claude_code_request(
        router: axum::Router,
        method: &str,
        mut params: Value,
        headers: &[(&str, String)],
    ) -> Response {
        let version = "2026-07-28";
        params["_meta"] = json!({
            mcp_types::MCP_META_PROTOCOL_VERSION: version,
            mcp_types::MCP_META_CLIENT_INFO: {"name": "claude-code", "version": "2.1.353"},
            mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
        });
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", "mcp.contextstream.io")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header(MCP_PROTOCOL_VERSION_HEADER, version)
            .header(MCP_METHOD_HEADER, method);
        if let Some(name) = params.get("name").and_then(Value::as_str) {
            builder = builder.header(MCP_NAME_HEADER, name);
        }
        for (name, value) in headers {
            builder = builder.header(*name, value.as_str());
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        router
            .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response")
    }

    /// The workspace list, a tool call that reaches the API with the
    /// request's credential.
    async fn list_workspaces(router: axum::Router, headers: &[(&str, String)]) -> Response {
        let params = json!({"name": "workspace", "arguments": {"action": "list"}});
        claude_code_request(router, "tools/call", params, headers).await
    }

    /// The headers of the calls that reached the API other than the gateway's
    /// own `/auth/me` checks: the tool's, and any work it detached.
    fn api_calls(seen: &Seen) -> Vec<HeaderMap> {
        let seen = seen.lock().unwrap();
        seen.iter()
            .filter(|(path, _)| !path.ends_with("/auth/me"))
            .map(|(_, headers)| headers.clone())
            .collect()
    }

    fn value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// The tool reached the API with `name: expected`, and no call carried
    /// any of `absent`.
    fn sent_with(seen: &Seen, name: &str, expected: &str, absent: &[&str]) {
        let calls = api_calls(seen);
        assert!(
            calls.iter().any(|call| value(call, name) == Some(expected)),
            "no call to the API carried the credential used"
        );
        for other in absent {
            assert!(
                calls.iter().all(|call| !call.contains_key(*other)),
                "a call to the API carried {other}"
            );
        }
    }

    /// How often the gateway asked `/auth/me` with this header value.
    fn checks_with(seen: &Seen, name: &str, value: &str) -> usize {
        let seen = seen.lock().unwrap();
        seen.iter()
            .filter(|(path, headers)| {
                path.ends_with("/auth/me")
                    && headers.get(name).and_then(|v| v.to_str().ok()) == Some(value)
            })
            .count()
    }

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    #[tokio::test]
    async fn a_new_sign_in_is_used_beside_a_revoked_key_in_the_config() {
        // Claude Code sends the config's X-ContextStream-API-Key with the
        // Bearer token of the sign-in; a revoked key used to win, and every
        // sign-in ended "rejected them on reconnect".
        let token = live_token("bearer-beside-revoked-key");
        let (api_url, seen) = api_accepting(&[], &[&token]).await;
        let workspace = Uuid::from_u128(0x5eed_0001).to_string();
        let headers = [
            (
                "x-contextstream-api-key",
                "revoked-key-beside-bearer".to_string(),
            ),
            ("x-contextstream-workspace-id", workspace.clone()),
            ("authorization", bearer(&token)),
        ];

        let response = list_workspaces(hosted_gateway(api_url.clone()), &headers).await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert!(body["result"]["isError"] != json!(true), "{body}");
        sent_with(
            &seen,
            "authorization",
            &bearer(&token),
            &["x-api-key", "x-workspace-id"],
        );
        assert_eq!(checks_with(&seen, "authorization", &bearer(&token)), 1);
        assert_eq!(
            checks_with(&seen, "x-api-key", "revoked-key-beside-bearer"),
            0
        );

        // Its health check passes too, from the remembered verdict.
        let response = claude_code_request(
            hosted_gateway(api_url),
            "server/discover",
            json!({}),
            &headers,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(checks_with(&seen, "authorization", &bearer(&token)), 1);
    }

    #[tokio::test]
    async fn a_valid_sign_in_wins_over_a_valid_key_with_its_own_workspace() {
        let token = live_token("bearer-beside-valid-key");
        let key = "valid-key-beside-bearer";
        let (api_url, seen) = api_accepting(&[key], &[&token]).await;
        let headers = [
            ("x-contextstream-api-key", key.to_string()),
            (
                "x-contextstream-workspace-id",
                Uuid::from_u128(0x5eed_0002).to_string(),
            ),
            (
                "x-contextstream-project-id",
                Uuid::from_u128(0x5eed_0003).to_string(),
            ),
            ("authorization", bearer(&token)),
        ];

        let response = list_workspaces(hosted_gateway(api_url), &headers).await;

        assert_eq!(response.status(), StatusCode::OK);
        // The workspace and project pinned beside the key are the key's
        // account's; the request is the sign-in's.
        sent_with(
            &seen,
            "authorization",
            &bearer(&token),
            &["x-api-key", "x-workspace-id", "x-project-id"],
        );
        assert_eq!(checks_with(&seen, "x-api-key", key), 0);
    }

    #[tokio::test]
    async fn a_working_key_is_used_beside_an_expired_or_revoked_sign_in() {
        let key = "valid-key-beside-stale-bearer";
        let revoked = live_token("revoked-bearer-beside-valid-key");
        let expired = token_expiring(now_secs() - 60, "expired-bearer-beside-valid-key");
        let (api_url, seen) = api_accepting(&[key], &[]).await;
        let workspace = Uuid::from_u128(0x5eed_0004).to_string();

        for token in [&expired, &revoked] {
            let headers = [
                ("x-contextstream-api-key", key.to_string()),
                ("x-contextstream-workspace-id", workspace.clone()),
                ("authorization", bearer(token)),
            ];
            let response = list_workspaces(hosted_gateway(api_url.clone()), &headers).await;
            assert_eq!(response.status(), StatusCode::OK);
        }

        sent_with(&seen, "x-api-key", key, &["authorization"]);
        // The key's own workspace goes with it.
        assert!(api_calls(&seen).iter().any(|call| {
            value(call, "x-api-key") == Some(key)
                && value(call, "x-workspace-id") == Some(workspace.as_str())
        }));
        // An expired token is set aside without asking; a revoked one is asked once.
        assert_eq!(checks_with(&seen, "authorization", &bearer(&expired)), 0);
        assert_eq!(checks_with(&seen, "authorization", &bearer(&revoked)), 1);
        assert_eq!(checks_with(&seen, "x-api-key", key), 1);
    }

    #[tokio::test]
    async fn both_refused_is_the_oauth_challenge_naming_both_without_their_values() {
        let key = "revoked-key-beside-revoked-bearer";
        let token = live_token("revoked-bearer-beside-revoked-key");
        let (api_url, seen) = api_accepting(&[], &[]).await;
        let headers = [
            ("x-contextstream-api-key", key.to_string()),
            ("authorization", bearer(&token)),
        ];

        for method in ["server/discover", "tools/list"] {
            let response =
                claude_code_request(hosted_gateway(api_url.clone()), method, json!({}), &headers)
                    .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
            let challenge = response.headers()[header::WWW_AUTHENTICATE]
                .to_str()
                .expect("a challenge")
                .to_string();
            assert!(challenge.contains("resource_metadata="), "{challenge}");
            let body = json_body(response).await;
            let description = body["error_description"].as_str().expect("a description");
            assert!(description.contains("access token"), "{description}");
            assert!(description.contains("API key"), "{description}");
            let text = body.to_string();
            assert!(!text.contains(key) && !text.contains(&token), "{text}");
        }
        // Each verdict was asked once and remembered.
        assert_eq!(checks_with(&seen, "authorization", &bearer(&token)), 1);
        assert_eq!(checks_with(&seen, "x-api-key", key), 1);
    }

    #[tokio::test]
    async fn one_credential_alone_is_used_as_before() {
        let key = "valid-key-alone";
        let token = live_token("valid-bearer-alone");
        let (api_url, seen) = api_accepting(&[key], &[&token]).await;
        let workspace = Uuid::from_u128(0x5eed_0005).to_string();

        let key_only = [
            ("x-contextstream-api-key", key.to_string()),
            ("x-contextstream-workspace-id", workspace.clone()),
        ];
        let response = list_workspaces(hosted_gateway(api_url.clone()), &key_only).await;
        assert_eq!(response.status(), StatusCode::OK);
        sent_with(&seen, "x-api-key", key, &["authorization"]);
        assert!(api_calls(&seen).iter().any(|call| {
            value(call, "x-api-key") == Some(key)
                && value(call, "x-workspace-id") == Some(workspace.as_str())
        }));
        seen.lock().unwrap().clear();

        let bearer_only = [
            ("authorization", bearer(&token)),
            ("x-contextstream-workspace-id", workspace.clone()),
        ];
        let response = list_workspaces(hosted_gateway(api_url), &bearer_only).await;
        assert_eq!(response.status(), StatusCode::OK);
        sent_with(&seen, "authorization", &bearer(&token), &["x-api-key"]);
        // A workspace sent with a sign-in alone is the sign-in's to name.
        assert!(api_calls(&seen).iter().any(|call| {
            value(call, "authorization") == Some(bearer(&token).as_str())
                && value(call, "x-workspace-id") == Some(workspace.as_str())
        }));
    }

    #[tokio::test]
    async fn a_gateway_that_checks_no_credentials_keeps_reading_the_key_first() {
        // Without require_auth the gateway asks the API nothing about a
        // credential, so it has nothing to choose by.
        let key = "key-on-an-open-gateway";
        let token = live_token("bearer-on-an-open-gateway");
        let (api_url, seen) = api_accepting(&[key], &[&token]).await;
        let config = Config {
            api_url,
            api_key: None,
            is_http_transport: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        let open_gateway = create_router(HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: false,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        });
        let headers = [
            ("x-contextstream-api-key", key.to_string()),
            ("authorization", bearer(&token)),
        ];

        let response = list_workspaces(open_gateway, &headers).await;

        assert_eq!(response.status(), StatusCode::OK);
        sent_with(&seen, "x-api-key", key, &["authorization"]);
        assert_eq!(checks_with(&seen, "authorization", &bearer(&token)), 0);
    }

    /// A gateway that asks for a credential, on a machine whose own key is
    /// saved: what the caller sent is what the API is asked with, so a token
    /// the API refuses gets nothing.
    #[tokio::test]
    async fn a_callers_token_is_never_replaced_by_the_gateways_own_key() {
        let own_key = "key-of-the-machine-the-gateway-runs-on";
        let (api_url, seen) = api_accepting(&[own_key], &[]).await;
        let config = Config {
            api_url,
            api_key: Some(own_key.to_string()),
            is_http_transport: true,
            ..Config::default()
        };
        let headers = [("authorization", bearer("not.a.token-of-anyone"))];

        let router = hosted_gateway_with(config.clone()).0;
        let response = list_workspaces(router, &headers).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Nor on the session-id contract, whose calls are not checked first.
        let router = hosted_gateway_with(config).0;
        let answer = json_body(call_in_session(router, "workspace", "s", &headers).await).await;
        assert_eq!(answer["result"]["isError"], json!(true), "{answer}");
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        for (path, sent) in seen.iter() {
            assert!(!sent.contains_key("x-api-key"), "{path}");
        }
    }

    /// Two OAuth callers of a gateway that holds no JWT secret, one of them
    /// sending the other's session id.
    #[tokio::test]
    async fn a_session_id_does_not_open_another_token_holders_session() {
        let (one, two) = (live_token("holder-one"), live_token("holder-two"));
        let (api_url, _) = api_accepting(&[], &[&one, &two]).await;
        let (router, session) = hosted_gateway_with(Config {
            api_url,
            is_http_transport: true,
            ..Config::default()
        });
        for token in [&one, &one, &two] {
            let headers = [("authorization", bearer(token))];
            let answer = call_in_session(router.clone(), "workspace", "one-id", &headers).await;
            assert_eq!(answer.status(), StatusCode::OK);
        }
        assert_eq!(session.session_count(), 2);
    }

    /// What the API below says of a token.
    #[derive(Clone, Copy, PartialEq)]
    enum Says {
        /// It belongs to this user.
        Account(Uuid),
        Refused,
        /// Nothing in time.
        Hangs,
        Fails,
    }

    /// A record created: its route, and the workspace the request names.
    type Saved = (String, Option<String>);

    /// An API that names the account of each token it knows, and refuses the
    /// others. What it says of a token can change.
    #[derive(Clone, Default)]
    struct Accounts {
        says: Arc<std::sync::Mutex<HashMap<String, Says>>>,
        /// Each request's path with its query, and the token it came with.
        asked: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        saved: Arc<std::sync::Mutex<Vec<Saved>>>,
        scopes: Arc<std::sync::Mutex<ScopeRoute>>,
        /// The projects it has: the workspace of each and the folder it was
        /// indexed from.
        projects: Arc<std::sync::Mutex<HashMap<String, (Uuid, String)>>>,
        /// The project a search finds something in.
        found_in: Arc<std::sync::Mutex<Option<Uuid>>>,
    }

    /// `/session/scope` of the API.
    #[derive(Default)]
    struct ScopeRoute {
        does: ScopeDoes,
        /// By account and session id: what the gateway gave.
        kept: HashMap<(Uuid, String), Value>,
        /// The same for what `init` answered, under the id its request sent.
        by_init: HashMap<(Uuid, String), Value>,
        /// Each request to it: whether it reads, and the session id.
        asked: Vec<(bool, String)>,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    enum ScopeDoes {
        /// An API from before the route.
        #[default]
        Missing,
        Works,
        /// Reads what `init` stored, and takes no scope from the gateway.
        OnlyInit,
        /// Answers with this status, and keeps nothing. With 403 for a scope
        /// given to it, it drops the one it had.
        Answers(u16),
        Hangs,
    }

    impl Accounts {
        fn say(&self, token: &str, says: Says) {
            self.says.lock().unwrap().insert(token.to_string(), says);
        }

        /// How often the API was asked whose `token` is.
        fn checks_of(&self, token: &str) -> usize {
            let asked = self.asked.lock().unwrap();
            let checks = asked
                .iter()
                .filter(|(path, by)| path.ends_with("/auth/me") && by == token);
            checks.count()
        }

        async fn start(&self) -> (axum::Router, Arc<SessionManager>) {
            hosted_gateway_of(self.serve().await, 40)
        }

        /// Serves the API: the configuration of a gateway in front of it.
        async fn serve(&self) -> Config {
            let api = self.clone();
            let app = axum::Router::new().fallback(move |request: Request<Body>| {
                let api = api.clone();
                async move { api.answer(request).await }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api_url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
            Config {
                api_url,
                is_http_transport: true,
                // As the hosted gateway: without it `search` asks for a key
                // of the process.
                allow_header_auth: true,
                ..Config::default()
            }
        }

        async fn answer(&self, request: Request<Body>) -> Response {
            let path = request.uri().to_string();
            let token = value(request.headers(), "authorization")
                .and_then(|sent| sent.strip_prefix("Bearer "))
                .or_else(|| value(request.headers(), "x-api-key"))
                .unwrap_or_default()
                .to_string();
            let post = request.method() == Method::POST;
            let reads = request.method() == Method::GET;
            let body = request.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            self.asked
                .lock()
                .unwrap()
                .push((path.clone(), token.clone()));
            let says = self.says.lock().unwrap().get(&token).copied();
            let refused = |status: StatusCode| {
                (status, Json(json!({"success": false, "error": "no"}))).into_response()
            };
            let account = match says.unwrap_or(Says::Refused) {
                Says::Account(account) => account,
                Says::Refused => return refused(StatusCode::UNAUTHORIZED),
                Says::Fails => return refused(StatusCode::INTERNAL_SERVER_ERROR),
                Says::Hangs => {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return refused(StatusCode::GATEWAY_TIMEOUT);
                }
            };
            if path.contains("/session/scope") {
                return self.scope(account, reads, &path, &body).await;
            }
            let when = "2026-12-18T00:00:00Z";
            let data = if path.ends_with("/auth/me") {
                json!({"id": account, "email": "person@example.com", "created_at": when})
            } else if path.contains("/session/init") {
                if let Some(session) = body["session_id"].as_str() {
                    let scope = json!({"workspace_id": body["workspace_id"], "project_id": null});
                    let mut route = self.scopes.lock().unwrap();
                    route.by_init.insert((account, session.to_string()), scope);
                }
                json!({"status": "connected", "workspace_id": body["workspace_id"],
                       "workspace_name": "One", "session_id": body["session_id"]})
            } else if path.contains("/search/") {
                let found_in = json!(*self.found_in.lock().unwrap());
                let found = found_in.is_string() && body["project_id"] == found_in;
                let row = json!({"id": "1", "file_path": "src/a.rs", "content": "found",
                                 "start_line": 1, "score": 1.0});
                json!({"results": vec![row; found.into()], "total": usize::from(found)})
            } else if let Some(id) = path.split("/projects/").nth(1) {
                let id = id.split(['/', '?']).next().unwrap();
                let known = self.projects.lock().unwrap().get(id).cloned();
                let Some((workspace, folder)) = known else {
                    return refused(StatusCode::NOT_FOUND);
                };
                json!({"id": id, "name": "Two", "workspace_id": workspace,
                       "path": folder,
                       "created_at": when, "updated_at": when})
            } else if path.contains("/workspaces/") {
                let id = path.split('/').next_back().unwrap().split('?').next();
                json!({"id": id, "name": "One", "created_at": when, "updated_at": when})
            } else if post && SAVES.iter().any(|save| path.ends_with(save.0)) {
                let named = body["workspace_id"].as_str().map(str::to_string);
                let route = path.rsplit("/api/v1").next().unwrap().to_string();
                self.saved.lock().unwrap().push((route, named));
                json!({"id": Uuid::new_v4(), "event_type": "manual_note", "content": "x", "title": "x", "created_at": when, "updated_at": when})
            } else {
                json!({"items": [], "total": 0})
            };
            Json(json!({"success": true, "data": data})).into_response()
        }

        async fn scope(&self, account: Uuid, reads: bool, path: &str, body: &Value) -> Response {
            let session = match path.split_once("session_id=") {
                Some((_, id)) => id.to_string(),
                None => body["session_id"].as_str().unwrap_or_default().to_string(),
            };
            let does = {
                let mut route = self.scopes.lock().unwrap();
                route.asked.push((reads, session.clone()));
                route.does
            };
            let refused = |status: StatusCode| {
                (status, Json(json!({"success": false, "error": "no"}))).into_response()
            };
            match does {
                ScopeDoes::Missing => return refused(StatusCode::NOT_FOUND),
                ScopeDoes::Answers(status) => {
                    if status == 403 && !reads {
                        self.scopes.lock().unwrap().kept.remove(&(account, session));
                    }
                    return refused(StatusCode::from_u16(status).unwrap());
                }
                ScopeDoes::Hangs => tokio::time::sleep(Duration::from_secs(60)).await,
                ScopeDoes::Works | ScopeDoes::OnlyInit => {}
            }
            let mut route = self.scopes.lock().unwrap();
            let key = (account, session);
            if does == ScopeDoes::OnlyInit {
                return match route.by_init.get(&key).filter(|_| reads) {
                    Some(scope) => Json(scope).into_response(),
                    None if reads => refused(StatusCode::NOT_FOUND),
                    None => refused(StatusCode::METHOD_NOT_ALLOWED),
                };
            }
            if !reads {
                let kept = json!({"workspace_id": body["workspace_id"],
                    "project_id": body["project_id"], "current": true});
                match body["workspace_id"].is_string() {
                    true => route.kept.insert(key, kept),
                    false => route.kept.remove(&key),
                };
                return StatusCode::NO_CONTENT.into_response();
            }
            match route.kept.get(&key) {
                Some(kept) => Json(kept).into_response(),
                None => refused(StatusCode::NOT_FOUND),
            }
        }

        fn scope_route(&self, does: ScopeDoes) {
            self.scopes.lock().unwrap().does = does;
        }

        /// How often a scope was asked for since the last time.
        fn scope_questions(&self) -> usize {
            let asked = std::mem::take(&mut self.scopes.lock().unwrap().asked);
            asked.iter().filter(|(reads, _)| *reads).count()
        }

        fn take_saved(&self) -> Vec<Saved> {
            std::mem::take(&mut *self.saved.lock().unwrap())
        }

        /// Runs `init` for `workspace` in the session.
        async fn open(&self, router: &Router, token: &str, session_id: &str, workspace: Uuid) {
            let arguments = json!({"workspace_id": workspace, "allow_no_workspace": true});
            call_tool(router, token, session_id, "init", arguments).await;
        }

        /// Whether a call of `token` in the session, which names no workspace,
        /// asks the API about `workspace`.
        async fn is_in(
            &self,
            router: &Router,
            token: &str,
            session_id: &str,
            workspace: Uuid,
        ) -> bool {
            let before = self.asked.lock().unwrap().len();
            let arguments = json!({"action": "list_plans", "limit": 2});
            call_tool(router, token, session_id, "session", arguments).await;
            let asked = self.asked.lock().unwrap();
            asked[before..].iter().any(|(path, by)| {
                by == token && path.contains("/plans") && path.contains(&workspace.to_string())
            })
        }
    }

    async fn call_tool(
        router: &Router,
        token: &str,
        session_id: &str,
        tool: &str,
        arguments: Value,
    ) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}});
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if !session_id.is_empty() {
            request = request.header("mcp-session-id", session_id);
        }
        // The transport reports a call of the workspace its headers name.
        if let Some(workspace) = body["params"]["arguments"]["workspace_id"].as_str() {
            request = request.header("x-contextstream-workspace-id", workspace);
        }
        request = match token.contains('.') {
            true => request.header("authorization", bearer(token)),
            false => request.header("x-api-key", token),
        };
        let request = request.body(Body::from(body.to_string())).expect("request");
        let response = router.clone().oneshot(request).await.expect("response");
        json_body(response).await
    }

    /// The saves an agent makes: the route each creates a record at, the tool
    /// and its arguments, which name no workspace.
    const SAVES: &[(&str, &str, &str)] = &[
        (
            "/todos",
            "memory",
            r#"{"action":"create_todo","title":"x"}"#,
        ),
        (
            "/docs",
            "memory",
            r#"{"action":"create_doc","title":"x","content":"x"}"#,
        ),
        (
            "/diagrams",
            "memory",
            r#"{"action":"create_diagram","title":"x","diagram_type":"flowchart","content":"graph TD; a-->b"}"#,
        ),
        (
            "/memory/events",
            "memory",
            r#"{"action":"create_event","event_type":"note","title":"x","content":"x"}"#,
        ),
        (
            "/memory/nodes",
            "memory",
            r#"{"action":"create_node","node_type":"fact","title":"x","content":"x"}"#,
        ),
        (
            "/lessons",
            "session",
            r#"{"action":"capture_lesson","title":"x","trigger":"x","impact":"x","prevention":"x","severity":"low"}"#,
        ),
        (
            "/plans",
            "session",
            r#"{"action":"capture_plan","title":"x","steps":[{"id":"1","title":"x","order":1,"description":"x"}]}"#,
        ),
        (
            "/memory/events",
            "session_capture",
            r#"{"event_type":"note","title":"x","content":"x"}"#,
        ),
        (
            "/session/remember",
            "session",
            r#"{"action":"remember","content":"x"}"#,
        ),
        (
            "/reminders",
            "reminder",
            r#"{"action":"create","title":"x","content":"x","remind_at":"2099-01-01T00:00:00Z"}"#,
        ),
        (
            "/tickets",
            "entity",
            r#"{"kind":"ticket","action":"create","body":{"title":"x"}}"#,
        ),
        (
            "/handoffs",
            "entity",
            r#"{"kind":"handoff","action":"create","body":{"title":"x","summary":"x","scope":"x"}}"#,
        ),
        (
            "/incidents",
            "entity",
            r#"{"kind":"incident","action":"create","body":{"title":"x"}}"#,
        ),
        (
            "/releases",
            "entity",
            r#"{"kind":"release","action":"create","body":{"name":"x","version":"1"}}"#,
        ),
        (
            "/risks",
            "entity",
            r#"{"kind":"risk","action":"create","body":{"title":"x"}}"#,
        ),
        (
            "/goals",
            "entity",
            r#"{"kind":"goal","action":"create","body":{"title":"x"}}"#,
        ),
    ];

    async fn save(
        router: &Router,
        credential: &str,
        session_id: &str,
        (_, tool, arguments): &(&str, &str, &str),
    ) -> Value {
        let arguments = serde_json::from_str(arguments).expect("arguments");
        call_tool(router, credential, session_id, tool, arguments).await
    }

    /// The session id the gateway answers `initialize` with.
    async fn opened_session(router: &Router, credential: &str) -> String {
        let (header, sent) = match credential.contains('.') {
            true => ("authorization", bearer(credential)),
            false => ("x-api-key", credential.to_string()),
        };
        let answer = initialize_with(router.clone(), header, &sent).await;
        assert_eq!(answer.status(), StatusCode::OK);
        value(answer.headers(), "mcp-session-id")
            .expect("a session id")
            .to_string()
    }

    /// The same client, session id and credential, at another process.
    #[tokio::test]
    async fn a_save_after_a_restart_is_refused_until_init_and_never_goes_to_the_default() {
        let person = Uuid::new_v4();
        let key = format!("cbiq_{}", Uuid::new_v4().simple());
        for credential in [token_of(person, "oauth"), key] {
            let api = Accounts::default();
            api.say(&credential, Says::Account(person));
            let workspace = Uuid::new_v4();
            let (before, _) = api.start().await;
            let session = opened_session(&before, &credential).await;
            api.open(&before, &credential, &session, workspace).await;
            let mut unmade = Vec::new();
            for one in SAVES {
                let answer = save(&before, &credential, &session, one).await;
                if answer["result"]["isError"] == json!(true) {
                    unmade.push((one, answer["result"]["content"][0]["text"].clone()));
                }
            }
            assert_eq!(unmade, [], "saves in a known session");
            let saved = std::mem::take(&mut *api.saved.lock().unwrap());
            for (route, _, _) in SAVES {
                assert!(
                    saved.iter().any(|(to, _)| to == route),
                    "{route}: {saved:?}"
                );
            }
            let named = Some(workspace.to_string());
            for (route, to) in &saved {
                // A reminder says where it goes only when the call does.
                let expected = named.as_ref().filter(|_| route != "/reminders");
                assert_eq!(to.as_ref(), expected, "{route}");
            }

            let (after, _) = api.start().await;
            let mut not_refused = Vec::new();
            for one in SAVES {
                let answer = save(&after, &credential, &session, one).await;
                let said = answer["result"]["content"][0]["text"].to_string();
                if answer["result"]["isError"] != json!(true)
                    || !said.contains("workspace_id is required")
                    || !said.contains("Run init")
                {
                    not_refused.push((one, said));
                }
            }
            assert_eq!(not_refused, [], "saves in an unknown session");
            assert_eq!(*api.saved.lock().unwrap(), vec![]);

            // A read is answered, and a save that says where it goes is made.
            let listed = json!({"action": "list"});
            let listed = call_tool(&after, &credential, &session, "project", listed).await;
            assert_ne!(listed["result"]["isError"], json!(true), "{listed}");
            let elsewhere = Uuid::new_v4();
            let todo = json!({"action": "create_todo", "title": "x", "workspace_id": elsewhere});
            let answer = call_tool(&after, &credential, &session, "memory", todo).await;
            assert_ne!(answer["result"]["isError"], json!(true), "{answer}");
            let saved = std::mem::take(&mut *api.saved.lock().unwrap());
            assert_eq!(saved, [("/todos".to_string(), Some(elsewhere.to_string()))]);

            api.open(&after, &credential, &session, workspace).await;
            save(&after, &credential, &session, &SAVES[0]).await;
            let saved = std::mem::take(&mut *api.saved.lock().unwrap());
            assert_eq!(saved, [("/todos".to_string(), named)]);
        }
    }

    /// Who opened the session here and never ran `init` saves in the default
    /// workspace, as does a request that names no session.
    #[tokio::test]
    async fn a_session_opened_here_without_init_still_saves_in_the_default() {
        let person = Uuid::new_v4();
        let key = format!("cbiq_{}", Uuid::new_v4().simple());
        for credential in [token_of(person, "no-init"), key] {
            let api = Accounts::default();
            api.say(&credential, Says::Account(person));
            let (router, _) = api.start().await;
            let session = opened_session(&router, &credential).await;
            for session in [session.as_str(), session.as_str(), ""] {
                let answer = save(&router, &credential, session, &SAVES[0]).await;
                assert_ne!(answer["result"]["isError"], json!(true), "{answer}");
            }
            let arguments = json!({"name": "memory",
                "arguments": {"action": "create_todo", "title": "x"}});
            let header = match credential.contains('.') {
                true => ("authorization", bearer(&credential)),
                false => ("x-api-key", credential.clone()),
            };
            let stateless = [header, ("mcp-session-id", "not-read".to_string())];
            claude_code_request(router, "tools/call", arguments, &stateless).await;
            let saved = api.saved.lock().unwrap().clone();
            assert_eq!(saved, vec![("/todos".to_string(), None); 4]);
        }
    }

    #[tokio::test]
    async fn a_session_goes_on_in_its_workspace_at_another_process() {
        let person = Uuid::new_v4();
        let key = format!("cbiq_{}", Uuid::new_v4().simple());
        for credential in [token_of(person, "moved"), key] {
            let api = Accounts::default();
            api.scope_route(ScopeDoes::Works);
            api.say(&credential, Says::Account(person));
            let workspace = Uuid::new_v4();
            let (before, _) = api.start().await;
            let session = opened_session(&before, &credential).await;
            api.open(&before, &credential, &session, workspace).await;
            assert_eq!(api.scope_questions(), 0, "opened here");

            let (after, _) = api.start().await;
            // `help` needs no scope, and a call that names its own does not either.
            let version = json!({"action": "version"});
            call_tool(&after, &credential, &session, "help", version).await;
            let named = json!({"action": "list", "workspace_id": Uuid::new_v4()});
            call_tool(&after, &credential, &session, "project", named).await;
            assert_eq!(api.scope_questions(), 0);

            // Twenty at once, saves and reads: one question.
            let calls = (0..20).map(|n| {
                let one = match n % 2 {
                    0 => &SAVES[0],
                    _ => &("", "session", r#"{"action":"list_plans","limit":2}"#),
                };
                save(&after, &credential, &session, one)
            });
            for answer in futures::future::join_all(calls).await {
                assert_eq!(answer["result"]["isError"], json!(false), "{answer}");
            }
            assert_eq!(api.scope_questions(), 1);
            let saved = api.take_saved();
            let named = Some(workspace.to_string());
            assert_eq!(saved, vec![("/todos".to_string(), named); 10]);
            assert!(api.is_in(&after, &credential, &session, workspace).await);

            // Nothing more is asked or given while the scope stays.
            save(&after, &credential, &session, &SAVES[1]).await;
            assert!(api.scopes.lock().unwrap().asked.is_empty());
        }
    }

    /// The counts say how often a session was carried on and how often a save
    /// was refused, and nothing of whose it was.
    #[test]
    fn restored_sessions_and_refused_saves_are_counted() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let person = Uuid::new_v4();
        let credential = token_of(person, "counted");
        let workspace = Uuid::new_v4();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session = metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                let api = Accounts::default();
                api.say(&credential, Says::Account(person));
                api.scope_route(ScopeDoes::Works);
                let (before, _) = api.start().await;
                let session = opened_session(&before, &credential).await;
                api.open(&before, &credential, &session, workspace).await;
                save(&before, &credential, &session, &SAVES[0]).await;

                // Carried on: one question, then two saves.
                let (after, _) = api.start().await;
                save(&after, &credential, &session, &SAVES[0]).await;
                save(&after, &credential, &session, &SAVES[1]).await;

                // The API has nothing of this one, and then it fails.
                save(&after, &credential, "never-opened", &SAVES[0]).await;
                api.scope_route(ScopeDoes::Answers(503));
                let (third, _) = api.start().await;
                save(&third, &credential, &session, &SAVES[0]).await;
                save(&third, &credential, &session, &SAVES[1]).await;
                session
            })
        });
        let shown = handle.render();
        for line in [
            r#"mcp_session_scope_restore_total{outcome="restored"} 1"#,
            r#"mcp_session_scope_restore_total{outcome="none"} 1"#,
            r#"mcp_session_scope_restore_total{outcome="failed"} 1"#,
            "mcp_session_save_refused_total 3",
        ] {
            assert!(shown.lines().any(|shown| shown == line), "{line}\n{shown}");
        }
        for private in [
            session.as_str(),
            &person.to_string(),
            &workspace.to_string(),
            "never-opened",
        ] {
            assert!(!shown.contains(private), "{shown}");
        }
    }

    #[tokio::test]
    async fn no_other_account_is_given_a_sessions_scope() {
        let api = Accounts::default();
        api.scope_route(ScopeDoes::Works);
        let (person, stranger, workspace) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let own = token_of(person, "own");
        api.say(&own, Says::Account(person));
        let (before, _) = api.start().await;
        api.open(&before, &own, "s", workspace).await;

        let (after, _) = api.start().await;
        let (other, forged) = (token_of(person, "claims"), token_of(person, "forged"));
        api.say(&other, Says::Account(stranger));
        for token in [&other, &forged] {
            for _ in 0..3 {
                let answer = save(&after, token, "s", &SAVES[0]).await;
                assert_eq!(answer["result"]["isError"], json!(true), "{answer}");
                assert!(!answer.to_string().contains(&workspace.to_string()));
            }
        }
        assert_eq!(api.take_saved(), vec![]);
        // The API refused the forged one, whatever session it names next.
        api.scope_questions();
        let before = api.asked.lock().unwrap().len();
        for n in 0..5 {
            save(&after, &forged, &format!("s-{n}"), &SAVES[0]).await;
        }
        let asked = api.asked.lock().unwrap()[before..].to_vec();
        assert_eq!(asked, vec![], "nothing is asked for a refused credential");

        save(&after, &own, "s", &SAVES[0]).await;
        let saved = api.take_saved();
        assert_eq!(saved, [("/todos".to_string(), Some(workspace.to_string()))]);
    }

    /// Whatever keeps the API from saying: the save is refused, soon, and the
    /// API is not asked for every call.
    #[tokio::test]
    async fn without_the_apis_word_a_save_is_refused_as_before() {
        for does in [
            ScopeDoes::Missing,
            ScopeDoes::OnlyInit,
            ScopeDoes::Hangs,
            ScopeDoes::Answers(402),
            ScopeDoes::Answers(403),
            ScopeDoes::Answers(429),
            ScopeDoes::Answers(500),
            ScopeDoes::Answers(503),
        ] {
            let api = Accounts::default();
            api.scope_route(if does == ScopeDoes::OnlyInit {
                does
            } else {
                ScopeDoes::Works
            });
            let (person, workspace) = (Uuid::new_v4(), Uuid::new_v4());
            let token = token_of(person, "own");
            api.say(&token, Says::Account(person));
            let (before, _) = api.start().await;
            api.open(&before, &token, "s", workspace).await;
            api.scope_route(does);
            let (after, _) = api.start().await;
            api.scope_questions();
            let asked_at = Instant::now();
            for _ in 0..3 {
                let answer = save(&after, &token, "s", &SAVES[0]).await;
                let said = answer["result"]["content"][0]["text"].to_string();
                assert!(said.contains("Run init"), "{does:?}: {said}");
            }
            assert!(asked_at.elapsed() < Duration::from_secs(4), "{does:?}");
            assert_eq!(api.scope_questions(), 1, "{does:?}");
            assert_eq!(api.take_saved(), vec![], "{does:?}");
            // `init` works at once, whatever was remembered.
            api.open(&after, &token, "s", workspace).await;
            save(&after, &token, "s", &SAVES[0]).await;
            assert_eq!(api.take_saved().len(), 1, "{does:?}");
        }
    }

    /// Other calls than `init` move a session, and `init` may name another
    /// session id than the transport's. The next process goes on where the
    /// session was last, never where its `init` once put it.
    #[tokio::test]
    async fn a_session_that_moved_is_restored_where_it_moved_to() {
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let moves: [(&str, Value); 3] = [
            (
                "context",
                json!({"user_message": "go on there", "workspace_id": second}),
            ),
            (
                "init",
                json!({"workspace_id": second, "session_id": "a-name-of-its-own"}),
            ),
            ("init", json!({"workspace_id": second})),
        ];
        for (tool, arguments) in moves {
            let api = Accounts::default();
            api.scope_route(ScopeDoes::Works);
            let person = Uuid::new_v4();
            let token = token_of(person, "own");
            api.say(&token, Says::Account(person));
            let (before, _) = api.start().await;
            api.open(&before, &token, "s", first).await;
            call_tool(&before, &token, "s", tool, arguments.clone()).await;
            save(&before, &token, "s", &SAVES[0]).await;

            let (after, _) = api.start().await;
            save(&after, &token, "s", &SAVES[0]).await;
            let moved = ("/todos".to_string(), Some(second.to_string()));
            assert_eq!(
                api.take_saved(),
                [moved.clone(), moved],
                "{tool} {arguments}"
            );

            // What `init` stored alone is out of date for two of the three.
            let route = api.scopes.lock().unwrap();
            let by_init = route.by_init[&(person, "s".to_string())]["workspace_id"].clone();
            let init_moved_it = tool == "init" && arguments.get("session_id").is_none();
            let expected = if init_moved_it { second } else { first };
            assert_eq!(by_init, json!(expected), "{tool} {arguments}");
        }
    }

    /// The scope the API keeps for the session `s` of `person`, of the kind
    /// the gateway gave it: the workspace and the project.
    fn kept_scope(api: &Accounts, person: Uuid) -> Option<(Value, Value)> {
        let route = api.scopes.lock().unwrap();
        let kept = route.kept.get(&(person, "s".to_string()))?;
        Some((kept["workspace_id"].clone(), kept["project_id"].clone()))
    }

    /// A move the API does not take, whatever it answers, and while it still
    /// has the scope before the move (a 503 can leave it): the session goes on
    /// where it moved to, the API is not given the move with every call, and
    /// it gets it with the first call five seconds later. From then on the
    /// next process goes on there too.
    #[tokio::test]
    async fn a_move_the_api_missed_reaches_it_later() {
        let missed = [402, 409, 429, 500, 503].map(|status| async move {
            let api = Accounts::default();
            api.scope_route(ScopeDoes::Works);
            let (person, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let token = token_of(person, "own");
            api.say(&token, Says::Account(person));
            let (before, _) = api.start().await;
            api.open(&before, &token, "s", first).await;
            api.scope_route(ScopeDoes::Answers(status));
            api.scopes.lock().unwrap().asked.clear();
            api.open(&before, &token, "s", second).await;
            for _ in 0..3 {
                save(&before, &token, "s", &SAVES[0]).await;
            }
            let moved = ("/todos".to_string(), Some(second.to_string()));
            assert_eq!(api.take_saved(), vec![moved; 3], "{status}");
            assert_eq!(api.scopes.lock().unwrap().asked.len(), 1, "{status}");
            let was = Some((json!(first), Value::Null));
            assert_eq!(kept_scope(&api, person), was, "{status}");

            api.scope_route(ScopeDoes::Works);
            tokio::time::sleep(Duration::from_millis(5_200)).await;
            save(&before, &token, "s", &SAVES[0]).await;
            let is = Some((json!(second), Value::Null));
            assert_eq!(kept_scope(&api, person), is, "{status}");
            api.take_saved();
            let (after, _) = api.start().await;
            save(&after, &token, "s", &SAVES[0]).await;
            let there = ("/todos".to_string(), Some(second.to_string()));
            assert_eq!(api.take_saved(), [there], "{status}");
        });
        futures::future::join_all(missed).await;
    }

    /// The API refuses the scope a session moved to and drops the one before:
    /// this process goes on, and the next one asks for `init` instead of
    /// going back.
    #[tokio::test]
    async fn after_a_move_the_api_refuses_the_next_process_does_not_go_back() {
        let api = Accounts::default();
        api.scope_route(ScopeDoes::Works);
        let (person, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let token = token_of(person, "own");
        api.say(&token, Says::Account(person));
        let (before, _) = api.start().await;
        api.open(&before, &token, "s", first).await;
        api.scope_route(ScopeDoes::Answers(403));
        api.scopes.lock().unwrap().asked.clear();
        api.open(&before, &token, "s", second).await;
        for _ in 0..3 {
            save(&before, &token, "s", &SAVES[0]).await;
        }
        assert_eq!(api.take_saved().len(), 3);
        assert_eq!(api.scopes.lock().unwrap().asked.len(), 1);
        assert_eq!(kept_scope(&api, person), None);

        api.scope_route(ScopeDoes::Works);
        let (after, _) = api.start().await;
        let answer = save(&after, &token, "s", &SAVES[0]).await;
        assert!(answer.to_string().contains("Run init"), "{answer}");
        assert_eq!(api.take_saved(), vec![]);
    }

    /// A session that never ran `init` is given a scope by the first project
    /// it reads, and the next process goes on in it.
    #[tokio::test]
    async fn the_scope_a_project_action_gives_a_session_is_carried_on() {
        let api = Accounts::default();
        api.scope_route(ScopeDoes::Works);
        let (person, workspace, project) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let token = token_of(person, "own");
        api.say(&token, Says::Account(person));
        let known = (project.to_string(), (workspace, "/example".to_string()));
        api.projects.lock().unwrap().extend([known]);
        let (before, _) = api.start().await;
        let overview = json!({"action": "overview", "project_id": project});
        call_tool(&before, &token, "s", "project", overview).await;
        let given = Some((json!(workspace), json!(project)));
        assert_eq!(kept_scope(&api, person), given);

        let (after, session) = api.start().await;
        save(&after, &token, "s", &SAVES[0]).await;
        let saved = ("/todos".to_string(), Some(workspace.to_string()));
        assert_eq!(api.take_saved(), [saved]);
        let key = SessionKey::for_http_api_account(person, "s");
        let scope = run_with_session_key(key, || session.state()).await;
        assert_eq!(scope.project_id, Some(project));
    }

    /// A search that finds nothing in the session's project and something in
    /// a related one. It moves the session there when this process has that
    /// project's folder, as a gateway on its user's own machine can, and leaves
    /// the session where it is otherwise, as the hosted one. The next process
    /// goes on in the project the session is in.
    #[tokio::test]
    async fn the_scope_a_search_leaves_a_session_in_is_carried_on() {
        let here = tempfile::tempdir().unwrap();
        let here = here.path().to_string_lossy().into_owned();
        for (folder, moves) in [(here, true), ("/example/second".to_string(), false)] {
            let api = Accounts::default();
            api.scope_route(ScopeDoes::Works);
            let (person, workspace) = (Uuid::new_v4(), Uuid::new_v4());
            let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
            let token = token_of(person, "own");
            api.say(&token, Says::Account(person));
            api.projects.lock().unwrap().extend([
                (first.to_string(), (workspace, "/example/first".to_string())),
                (second.to_string(), (workspace, folder.clone())),
            ]);
            *api.found_in.lock().unwrap() = Some(second);

            let (before, session) = api.start().await;
            let open = json!({"action": "overview", "project_id": first});
            call_tool(&before, &token, "s", "project", open).await;
            let key = SessionKey::for_http_api_account(person, "s");
            let related = mcp_session::RelatedProjectInfo {
                project_id: second.to_string(),
                name: "Two".to_string(),
                path: folder,
                relation: mcp_session::ProjectRelationKind::Sibling,
            };
            let related = HashMap::from([("two".to_string(), related)]);
            run_with_session_key(key.clone(), || session.set_project_relations(related)).await;
            let search = json!({"query": "where is it", "mode": "keyword"});
            let answer = call_tool(&before, &token, "s", "search", search).await;
            assert!(answer.to_string().contains("src/a.rs"), "{answer}");

            let expected = if moves { second } else { first };
            let scope = run_with_session_key(key.clone(), || session.state()).await;
            assert_eq!(scope.project_id, Some(expected), "{moves}: {answer}");
            let kept = Some((json!(workspace), json!(expected)));
            assert_eq!(kept_scope(&api, person), kept, "{moves}");

            let (after, session) = api.start().await;
            save(&after, &token, "s", &SAVES[0]).await;
            let scope = run_with_session_key(key, || session.state()).await;
            assert_eq!(
                scope.project_id,
                Some(expected),
                "{moves}: the next process"
            );
        }
    }

    #[tokio::test]
    async fn a_save_with_a_renewed_token_goes_to_the_sessions_workspace_or_nowhere() {
        let api = Accounts::default();
        let (router, _) = api.start().await;
        let (person, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let (first, renewed, unsure) = (
            token_of(person, "first"),
            token_of(person, "renewed"),
            token_of(person, "unsure"),
        );
        api.say(&first, Says::Account(person));
        api.say(&renewed, Says::Account(person));
        let session = opened_session(&router, &first).await;
        api.open(&router, &first, &session, workspace).await;
        save(&router, &renewed, &session, &SAVES[0]).await;
        let saved = std::mem::take(&mut *api.saved.lock().unwrap());
        assert_eq!(saved, [("/todos".to_string(), Some(workspace.to_string()))]);

        // Whose this one is the API does not say: the session was opened here,
        // and still the save does not go to the default workspace.
        api.say(&unsure, Says::Fails);
        let answer = save(&router, &unsure, &session, &SAVES[0]).await;
        let said = answer["result"]["content"][0]["text"].to_string();
        assert!(said.contains("Run init"), "{said}");
        assert_eq!(*api.saved.lock().unwrap(), vec![]);
    }

    /// A token that claims the account `sub`; `name` tells it from the others.
    fn token_of(sub: Uuid, name: &str) -> String {
        let claims = json!({"sub": sub, "exp": now_secs() + 3600}).to_string();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        format!("eyJhbGciOiJIUzI1NiJ9.{claims}.{name}-{}", Uuid::new_v4())
    }

    #[tokio::test]
    async fn a_renewed_token_keeps_its_accounts_session() {
        let api = Accounts::default();
        let (router, _) = api.start().await;
        let (person, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let (first, renewed) = (token_of(person, "first"), token_of(person, "renewed"));
        api.say(&first, Says::Account(person));
        api.open(&router, &first, "s", workspace).await;
        assert!(api.is_in(&router, &first, "s", workspace).await);

        // The first one ends, as it does when it is renewed.
        api.say(&first, Says::Refused);
        api.say(&renewed, Says::Account(person));
        for _ in 0..3 {
            assert!(api.is_in(&router, &renewed, "s", workspace).await);
        }
        assert_eq!(api.checks_of(&renewed), 1, "asked once whose it is");
        // Its `init` read the account as well.
        assert_eq!(api.checks_of(&first), 1 + 1, "asked once whose it is");
        // Another session of the same account is its own.
        let other = token_of(person, "other-session");
        api.say(&other, Says::Account(person));
        assert!(!api.is_in(&router, &other, "another", workspace).await);
    }

    /// Keeps what the gateway reports of its calls.
    struct Reports(tokio::sync::mpsc::UnboundedSender<AccelerationSignalEvent>);

    #[async_trait::async_trait]
    impl SignalProvider for Reports {
        async fn emit(
            &self,
            event: AccelerationSignalEvent,
        ) -> std::result::Result<(), AccelerationSignalError> {
            let sent = self.0.send(event);
            sent.map_err(|error| AccelerationSignalError::Unavailable(error.to_string()))
        }
    }

    struct ReportingLayer(Arc<Reports>);

    impl McpAccelerationLayer for ReportingLayer {
        fn is_enabled(&self) -> bool {
            true
        }

        fn has_connection(&self) -> bool {
            true
        }

        fn signals(&self) -> Option<Arc<dyn SignalProvider>> {
            Some(self.0.clone())
        }
    }

    /// The account of a call is read once a minute for the credential it came
    /// with, and never answers for another: not for the other person on the
    /// same process, not for a token that replaced the first, not for one
    /// person's credential on the other's session, and not in the next
    /// process.
    #[tokio::test]
    async fn a_call_is_reported_under_the_account_of_its_own_credential() {
        let api = Accounts::default();
        let [ada, bo, workspace] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let (first, renewed) = (token_of(ada, "first"), token_of(ada, "renewed"));
        let (other, key) = (
            token_of(bo, "other"),
            format!("cbiq_{}", Uuid::new_v4().simple()),
        );
        for (credential, account) in [(&first, ada), (&renewed, ada), (&other, bo), (&key, bo)] {
            api.say(credential, Says::Account(account));
        }
        for process in ["the first process", "the next process"] {
            let (sender, mut reports) = tokio::sync::mpsc::unbounded_channel();
            let layer = Arc::new(ReportingLayer(Arc::new(Reports(sender))));
            let (router, _) = hosted_gateway_reporting(api.serve().await, 40, Some(layer));
            for (credential, session, account) in [
                (&first, "of-ada", ada),
                (&other, "of-bo", bo),
                (&first, "of-ada", ada),
                (&renewed, "of-ada", ada),
                (&other, "of-ada", bo),
                (&key, "of-ada", bo),
                (&first, "of-ada", ada),
            ] {
                let decisions = json!({"action": "decisions", "workspace_id": workspace});
                call_tool(&router, credential, session, "memory", decisions).await;
                // The tool reports its answer, the transport the call.
                for _ in 0..2 {
                    let report = tokio::time::timeout(Duration::from_secs(60), reports.recv());
                    let report = report.await.expect("a report in time").expect("a report");
                    assert_eq!(
                        report.actor_user_id,
                        Some(account),
                        "{process}, {credential} in {session}: {:?}; asked: {:#?}",
                        report.kind,
                        api.asked.lock().unwrap()
                    );
                }
            }
            assert!(reports.try_recv().is_err(), "{process}: one more report");
        }
    }

    #[tokio::test]
    async fn the_first_calls_with_a_renewed_token_may_come_together() {
        let api = Accounts::default();
        let (router, _) = api.start().await;
        let (person, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let (first, renewed) = (token_of(person, "first"), token_of(person, "renewed"));
        api.say(&first, Says::Account(person));
        api.say(&renewed, Says::Account(person));
        api.open(&router, &first, "s", workspace).await;
        let calls = (0..6).map(|_| api.is_in(&router, &renewed, "s", workspace));
        assert_eq!(futures::future::join_all(calls).await, [true; 6]);
    }

    /// The session's id, and a claim to be its owner, open it for nobody else.
    #[tokio::test]
    async fn no_other_account_reaches_a_session() {
        let api = Accounts::default();
        let (router, _) = api.start().await;
        let (person, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let first = token_of(person, "first");
        api.say(&first, Says::Account(person));
        api.open(&router, &first, "s", workspace).await;

        let stranger = Uuid::new_v4();
        let own = token_of(stranger, "own");
        // A token the API accepts for another account than the one it claims.
        let mislabelled = token_of(person, "mislabelled");
        for token in [&own, &mislabelled] {
            api.say(token, Says::Account(stranger));
        }
        let (forged, hanging, failing) = (
            token_of(person, "forged"),
            token_of(person, "hanging"),
            token_of(person, "failing"),
        );
        api.say(&hanging, Says::Hangs);
        api.say(&failing, Says::Fails);
        for token in [&own, &mislabelled, &forged, &hanging, &failing] {
            for _ in 0..2 {
                let reached = async { api.is_in(&router, token, "s", workspace).await };
                // A tool's own call hangs too: what it asked is on record.
                let reached = tokio::time::timeout(Duration::from_secs(4), reached).await;
                assert_ne!(reached, Ok(true), "{token}");
            }
            let asked = api.asked.lock().unwrap();
            let named = |path: &String| path.contains(&workspace.to_string());
            assert!(!asked.iter().any(|(path, by)| by == token && named(path)));
        }
        // Whose a stranger's own token is, was no question.
        assert_eq!(api.checks_of(&own), 0);
        // The refused, and all the others, left the session as it was.
        assert!(api.is_in(&router, &first, "s", workspace).await);
        let renewed = token_of(person, "renewed");
        api.say(&renewed, Says::Account(person));
        assert!(api.is_in(&router, &renewed, "s", workspace).await);
    }

    /// Whoever used a session id first under a claim the API never confirmed
    /// does not have the claimed account's caller in its session.
    #[tokio::test]
    async fn a_claimed_account_is_not_drawn_into_the_claimers_session() {
        let api = Accounts::default();
        let (router, _) = api.start().await;
        let (person, stranger, laid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mislabelled = token_of(person, "mislabelled");
        api.say(&mislabelled, Says::Account(stranger));
        api.open(&router, &mislabelled, "s", laid).await;
        assert!(api.is_in(&router, &mislabelled, "s", laid).await);
        let real = token_of(person, "real");
        api.say(&real, Says::Account(person));
        assert!(!api.is_in(&router, &real, "s", laid).await);
    }

    /// However many callers the API refuses, or cannot say anything about,
    /// are waiting on it, a caller it accepted is served.
    #[tokio::test]
    async fn callers_the_api_did_not_accept_cannot_take_every_slot() {
        let key = "accepted-beside-the-refused";
        // `/auth/me` answers the others at once with what is no verdict; their
        // tool calls hang.
        let app = axum::Router::new().fallback(move |request: Request<Body>| async move {
            let accepted = request.headers().get("x-api-key").is_some_and(|v| v == key);
            let me = request.uri().path().ends_with("/auth/me");
            if !accepted {
                if !me {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
                let status = if me {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                };
                return (status, Json(json!({"success": false, "error": "no"}))).into_response();
            }
            let data = if me {
                json!({"id": Uuid::nil(), "email": "person@example.com",
                       "created_at": "2026-12-18T00:00:00Z"})
            } else {
                json!({"items": [], "total": 0})
            };
            Json(json!({"success": true, "data": data})).into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        let (router, _) = hosted_gateway_with(Config {
            api_url,
            is_http_transport: true,
            ..Config::default()
        });

        let opened = initialize_with(router.clone(), "x-api-key", key).await;
        assert_eq!(opened.status(), StatusCode::OK);

        let mut others = tokio::task::JoinSet::new();
        for n in 0..12 {
            let router = router.clone();
            others.spawn(async move {
                let headers = [("x-api-key", format!("unknown-{n}"))];
                let answer = call_in_session(router, "workspace", "", &headers).await;
                answer.status()
            });
        }
        // Six find the slots open to them taken; six hold theirs.
        for _ in 0..6 {
            let answered = others.join_next().await.expect("an answer").unwrap();
            assert_eq!(answered, StatusCode::SERVICE_UNAVAILABLE);
        }
        for _ in 0..4 {
            let headers = [("x-api-key", key.to_string())];
            let answer = call_in_session(router.clone(), "workspace", "one", &headers).await;
            assert_eq!(answer.status(), StatusCode::OK);
        }
        assert_eq!(others.len(), 6);
        others.abort_all();
    }

    #[test]
    fn a_server_without_the_setting_takes_32_requests_at_once() {
        for (setting, slots) in [
            (None, 32),
            (Some("many"), 32),
            (Some("8"), 8),
            (Some("64"), 64),
        ] {
            assert_eq!(slots_by(setting), slots, "{setting:?}");
        }
    }

    #[test]
    fn a_quarter_of_the_slots_is_kept_for_accepted_callers() {
        for (slots, open) in [(1, 1), (3, 3), (4, 3), (8, 6), (40, 30)] {
            let requests = RequestSlots::new(slots);
            let unproven: Vec<_> = std::iter::from_fn(|| requests.take(false)).collect();
            assert_eq!(unproven.len(), open, "{slots}");
            let proven: Vec<_> = std::iter::from_fn(|| requests.take(true)).collect();
            assert_eq!(proven.len(), slots - open, "{slots}");
            drop(unproven);
            assert!(requests.take(false).is_some(), "{slots}");
        }
    }

    /// Requests that name no session leave nothing behind, whoever sends them.
    #[tokio::test]
    async fn a_request_without_a_session_keeps_no_session() {
        let token = live_token("no-session");
        let (api_url, _) = api_accepting(&[], &[&token]).await;
        let (router, session) = hosted_gateway_with(Config {
            api_url,
            is_http_transport: true,
            ..Config::default()
        });
        for _ in 0..3 {
            let headers = [("authorization", bearer(&token))];
            let answer = call_in_session(router.clone(), "workspace", "", &headers).await;
            assert_eq!(answer.status(), StatusCode::OK);
        }
        assert_eq!(session.session_count(), 0);
    }

    #[test]
    fn a_tokens_expiry_is_read_from_its_claims() {
        assert!(jwt_expired(&token_expiring(1, "long-gone")));
        assert!(jwt_expired(&token_expiring(now_secs() - 1, "just-gone")));
        assert!(!jwt_expired(&live_token("still-good")));
        // Anything unreadable is not called expired: the API is asked instead.
        for unreadable in ["not-a-jwt", "a.b.c", "a.e30.c", "a..c", ""] {
            assert!(!jwt_expired(unreadable), "{unreadable}");
        }
    }
}

#[cfg(test)]
mod tool_call_error_tests {
    use super::*;

    #[test]
    fn session_tool_errors_are_tool_results_not_internal_errors() {
        let validation = mcp_types::Error::Validation(
            "target_id is required for dependencies action".to_string(),
        );
        let response = tool_call_error_response(
            validation,
            Some("Reading code graph from ContextStream"),
            "◎",
        );
        assert_eq!(response["isError"], true);
        assert_eq!(response["title"], "Reading code graph from ContextStream");
        assert!(response["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("target_id is required")));

        let api = mcp_types::Error::http(404, "Not Found");
        let response = tool_call_error_response(api, None, "◎");
        assert_eq!(response["isError"], true);
    }

    #[test]
    fn billing_and_credential_refusals_have_their_own_classes() {
        let credits = mcp_types::Error::InsufficientCredits {
            message: "You've run out of credits.".to_string(),
            required: Some(20),
            available: Some(3),
        };
        assert_eq!(typed_tool_error_class(&credits), "credits_exhausted");
        assert_eq!(
            typed_tool_error_class(&mcp_types::Error::MissingCredentials),
            "missing_credentials"
        );
        let past_due = mcp_types::Error::PaymentRequired {
            message: "Your subscription payment is past due.".to_string(),
        };
        assert_eq!(typed_tool_error_class(&past_due), "payment_required");
        // The class of a JSON-RPC error read from its text agrees.
        assert_eq!(tool_error_class(&past_due.to_string()), "payment_required");
        assert_eq!(
            tool_error_class(&mcp_types::Error::MissingCredentials.to_string()),
            "missing_credentials"
        );
    }

    #[test]
    fn a_payment_refusal_is_answered_with_its_message_not_as_out_of_credits() {
        let past_due = mcp_types::Error::PaymentRequired {
            message: "Your subscription payment is past due. Please update your payment method \
                      to continue using premium features.\n\nManage billing: \
                      https://contextstream.io/account/billing"
                .to_string(),
        };
        let response = tool_call_error_response(past_due, None, "◎");
        assert_eq!(response["isError"], true);
        let text = response["content"][0]["text"].as_str().expect("text");
        assert!(
            text.contains("Your subscription payment is past due."),
            "{text}"
        );
        assert!(
            text.contains("https://contextstream.io/account/billing"),
            "{text}"
        );
        assert!(!text.contains("CREDITS_EXHAUSTED"), "{text}");
        assert!(!text.contains("run out of credits"), "{text}");
    }

    #[test]
    fn a_wrong_argument_is_a_tool_result_the_model_can_correct() {
        for err in [
            mcp_types::Error::Validation("title is required".to_string()),
            mcp_types::Error::http(409, "title is required"),
        ] {
            let response = tool_call_error_response(err, None, "◎");
            assert_eq!(response["isError"], true);
            let text = response["content"][0]["text"].as_str().expect("text");
            assert!(text.contains("title is required"), "{text}");
        }
    }
}

#[cfg(test)]
mod jsonrpc_envelope_tests {
    use super::*;

    #[test]
    fn a_request_needs_version_2_0_and_an_id_that_is_not_null() {
        // #368: "1.0" was served, and an id of null was read as a notification.
        let refused = |message: Value| {
            jsonrpc_message_from_value(message)
                .err()
                .map(|(_, why)| why)
        };
        assert_eq!(
            refused(serde_json::json!({"jsonrpc": "1.0", "id": 9, "method": "ping"})),
            Some("\"jsonrpc\" must be \"2.0\"")
        );
        assert!(
            refused(serde_json::json!({"jsonrpc": "2.0", "id": null, "method": "ping"}))
                .is_some_and(|why| why.contains("must not be null"))
        );
        match jsonrpc_message_from_value(serde_json::json!({
            "jsonrpc": "2.0", "id": null, "method": "notifications/initialized"
        })) {
            Ok(IncomingMcpMessage::Request(request)) => assert!(request.id.is_none()),
            _ => panic!("a notification sent with a null id is still a notification"),
        }
        match jsonrpc_message_from_value(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        ) {
            Ok(IncomingMcpMessage::Request(request)) => {
                assert_eq!(request.id, Some(serde_json::json!(1)))
            }
            _ => panic!("a 2.0 request is a request"),
        }
    }
}

#[cfg(test)]
mod agent_name_header_tests {
    use super::{agent_handle_from_headers, HeaderMap};
    use mcp_client::agent_handle::{HEADER, HEADER_LOWERCASE};

    fn sent(value: &[u8]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            HEADER_LOWERCASE,
            axum::http::HeaderValue::from_bytes(value).expect("a header value"),
        );
        headers
    }

    #[test]
    fn a_name_is_read_in_its_canonical_form_whatever_the_case_of_the_header_name() {
        assert_eq!(
            agent_handle_from_headers(&sent(b"floor-live-runs")).as_deref(),
            Some("floor-live-runs")
        );
        assert_eq!(
            agent_handle_from_headers(&sent(b"Agent-CC-QA")).as_deref(),
            Some("cc-qa")
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::HeaderName::from_bytes(HEADER.as_bytes()).expect("a header name"),
            "floor-alive-4".parse().expect("a header value"),
        );
        assert_eq!(
            agent_handle_from_headers(&headers).as_deref(),
            Some("floor-alive-4")
        );
    }

    #[test]
    fn anything_else_is_ignored_as_if_no_header_had_been_sent() {
        assert_eq!(agent_handle_from_headers(&HeaderMap::new()), None);
        let long = "x".repeat(65);
        for refused in [
            &b""[..],
            b"   ",
            b"two words",
            b"a/b",
            b"floor\xff",
            long.as_bytes(),
        ] {
            assert_eq!(
                agent_handle_from_headers(&sent(refused)),
                None,
                "{refused:?}"
            );
        }
    }
}

#[cfg(test)]
mod review_credential_http_tests {
    use super::*;
    use axum::body::to_bytes;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    fn sha256_hex(text: &str) -> String {
        let mut h = Sha256::new();
        h.update(text.as_bytes());
        hex::encode(h.finalize())
    }

    struct HttpMockApi {
        base_url: String,
        requests: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for HttpMockApi {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl HttpMockApi {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = requests.clone();
            let md = "# Review capsule 0123456789abcdef  (part 1 of 1)\n\nHTTP body".to_string();
            let sha = sha256_hex(&md);
            let digest =
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string();

            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let recorded = recorded.clone();
                    let md = md.clone();
                    let sha = sha.clone();
                    let digest = digest.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let head = loop {
                            let mut chunk = [0u8; 4096];
                            let n = socket.read(&mut chunk).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                                continue;
                            };
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            let len: usize = head
                                .lines()
                                .filter_map(|l| l.split_once(':'))
                                .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, v)| v.trim().parse().ok())
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + len {
                                break head;
                            }
                        };
                        let line = head.lines().next().unwrap_or_default().to_string();
                        recorded.lock().unwrap().push((line.clone(), head));

                        let (status, reason, ctype, extra, body) = if line
                            .starts_with("GET /api/v1/capsules/review/open ")
                        {
                            (
                                200,
                                "OK",
                                "application/json",
                                String::new(),
                                json!({
                                    "success": true,
                                    "data": {
                                        "review": {
                                            "label": "rev",
                                            "digest": digest,
                                            "repo": "org/repo",
                                            "base": "a",
                                            "head": "b",
                                            "files": 1,
                                            "files_shown": 1,
                                            "parts": 1
                                        },
                                        "manifest": {
                                            "contract_version": 1,
                                            "digest": digest,
                                            "label": "rev",
                                            "source": "client",
                                            "repo": "org/repo",
                                            "base": "a",
                                            "head": "b",
                                            "title": "T",
                                            "task": "Task",
                                            "part_chars": 4000,
                                            "parts": [{ "n": 1, "chars": md.len(), "sha256": sha }]
                                        }
                                    }
                                })
                                .to_string(),
                            )
                        } else if line.starts_with("GET /api/v1/capsules/review/open/prompt.md") {
                            (
                                    200,
                                    "OK",
                                    "text/markdown; charset=utf-8",
                                    format!(
                                        "X-Capsule-Digest: {digest}\r\nX-Capsule-Part-SHA256: {sha}\r\n"
                                    ),
                                    md,
                                )
                        } else if line.starts_with("POST /api/v1/capsules/review/open/answers ") {
                            (
                                201,
                                "Created",
                                "application/json",
                                String::new(),
                                json!({
                                    "success": true,
                                    "data": {
                                        "valid": true,
                                        "verdict": "SAFE TO LAND",
                                        "must": 0,
                                        "should": 0,
                                        "status": "approved"
                                    }
                                })
                                .to_string(),
                            )
                        } else {
                            (
                                500,
                                "Unexpected",
                                "application/json",
                                String::new(),
                                json!({"error": format!("unexpected route: {line}")}).to_string(),
                            )
                        };

                        let resp = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    });
                }
            });

            Self {
                base_url,
                requests,
                task,
            }
        }

        fn captured(&self) -> Vec<(String, String)> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn test_gateway_router(api_url: String) -> axum::Router {
        // Simulate an ambient gateway key in Config to verify review-credential
        // requests NEVER fall back to it!
        let cfg = Config {
            api_url,
            api_key: Some("cbiq_gateway_ambient_do_not_leak".to_string()),
            allow_header_auth: true,
            is_http_transport: true,
            capsule_enabled: true,
            ..Default::default()
        };
        let client = ContextStreamClient::new(cfg.clone());
        let session = Arc::new(SessionManager::new(client.clone(), cfg.clone()));
        let registry = Arc::new(build_registry(&cfg, client.clone(), session.clone()));
        let state = HttpState {
            registry,
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: true,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        };
        create_router(state)
    }

    #[tokio::test]
    async fn review_credential_mixed_with_member_headers_is_rejected_400() {
        let app = test_gateway_router("http://127.0.0.1:9".to_string());
        for (member_header, member_value) in [
            ("x-api-key", "cbiq_member"),
            ("x-contextstream-api-key", "cbiq_member"),
            ("x-contextstream-jwt", "a.b.c"),
            ("authorization", "Bearer cbiq_member"),
        ] {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-capsule-credential", "capsule_rev_secret")
                .header(member_header, member_value)
                .body(Body::from(
                    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string(),
                ))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 when mixing X-Capsule-Credential with {member_header}"
            );
        }
    }

    #[tokio::test]
    async fn review_credential_require_auth_gateway_isolates_mcp_and_rest_routes() {
        let mock = HttpMockApi::start().await;
        let app = test_gateway_router(mock.base_url.clone());

        // 1. initialize on /mcp succeeds with toolCount: 1 and does NOT call me().
        let init_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-capsule-credential", "capsule_http_tok")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocolVersion": "2025-03-26", "clientInfo": { "name": "chatgpt" } }
                })
                .to_string(),
            ))
            .unwrap();
        let init_resp = app.clone().oneshot(init_req).await.unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let init_json: Value =
            serde_json::from_slice(&to_bytes(init_resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(init_json["result"]["toolCount"], 1);
        assert!(mock.captured().is_empty(), "initialize must not call /me");

        // 2. tools/list even on /chatgpt (which normally forces OpenaiAgentic/Default)
        // lists ONLY `capsule`.
        let list_req = Request::builder()
            .method(Method::POST)
            .uri("/chatgpt")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-capsule-credential", "capsule_http_tok")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).to_string(),
            ))
            .unwrap();
        let list_resp = app.clone().oneshot(list_req).await.unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value =
            serde_json::from_slice(&to_bytes(list_resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        let names: Vec<&str> = list_json["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["capsule"]);

        // 3. Legacy /api/v1/tools/list also returns ONLY `capsule`, and /api/v1/tools/call blocks `search`.
        let rest_list_req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/tools/list")
            .header("x-capsule-credential", "capsule_http_tok")
            .body(Body::empty())
            .unwrap();
        let rest_list_resp = app.clone().oneshot(rest_list_req).await.unwrap();
        assert_eq!(rest_list_resp.status(), StatusCode::OK);
        let rest_list_json: Value = serde_json::from_slice(
            &to_bytes(rest_list_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let rest_names: Vec<&str> = rest_list_json["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(rest_names, vec!["capsule"]);

        let rest_blocked_req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/tools/call")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-capsule-credential", "capsule_http_tok")
            .body(Body::from(
                json!({"tool": "search", "input": {"query": "x"}}).to_string(),
            ))
            .unwrap();
        let rest_blocked_resp = app.clone().oneshot(rest_blocked_req).await.unwrap();
        assert_eq!(rest_blocked_resp.status(), StatusCode::BAD_REQUEST);

        // 4. Member tools/list on the same app still sees the full catalog
        // (proving tools_list_cache does not cross-contaminate).
        let member_list_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-api-key", "cbiq_member_real")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}).to_string(),
            ))
            .unwrap();
        let member_list_resp = app.clone().oneshot(member_list_req).await.unwrap();
        let member_list_json: Value = serde_json::from_slice(
            &to_bytes(member_list_resp.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            member_list_json["result"]["tools"]
                .as_array()
                .unwrap()
                .len()
                > 5
        );

        // Member tools/list succeeded without crossing review-cred cache; record
        // baseline mock count (in case member listing probed slipstream).
        let baseline_count = mock.captured().len();

        // 5. Blocked tools and blocked capsule actions fail with ZERO HTTP requests.
        for blocked_payload in [
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "search", "arguments": {"query": "x"}}}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "tool_search", "arguments": {"query": "x"}}}),
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "capsule", "arguments": {"action": "review_answers", "capsule_id": "c1"}}}),
        ] {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-capsule-credential", "capsule_http_tok")
                .body(Body::from(blocked_payload.to_string()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let body: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                    .unwrap();
            assert!(
                body.get("error").is_some() || body["result"]["isError"] == true,
                "blocked call succeeded: {body}"
            );
        }
        assert_eq!(
            mock.captured().len(),
            baseline_count,
            "blocked calls hit API mock: {:?}",
            mock.captured()
        );

        // 6. open + review_answer work and send ONLY X-Capsule-Credential (never
        // ambient gateway api_key or forged workspace header).
        let open_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-capsule-credential", "capsule_http_tok")
            .header("x-workspace-id", Uuid::new_v4().to_string())
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "capsule", "arguments": {"action": "open"}}})
                    .to_string(),
            ))
            .unwrap();
        let open_resp = app.clone().oneshot(open_req).await.unwrap();
        assert_eq!(open_resp.status(), StatusCode::OK);
        let open_json: Value =
            serde_json::from_slice(&to_bytes(open_resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_ne!(open_json["result"]["isError"], true, "{open_json}");

        let ans_req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-capsule-credential", "capsule_http_tok")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 8,
                    "method": "tools/call",
                    "params": {
                        "name": "capsule",
                        "arguments": { "action": "review_answer", "answer": "CAPSULE: 0123456789abcdef\nVERDICT: SAFE TO LAND" }
                    }
                })
                .to_string(),
            ))
            .unwrap();
        let ans_resp = app.clone().oneshot(ans_req).await.unwrap();
        assert_eq!(ans_resp.status(), StatusCode::OK);
        let ans_json: Value =
            serde_json::from_slice(&to_bytes(ans_resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_ne!(ans_json["result"]["isError"], true, "{ans_json}");

        let all_reqs = mock.captured();
        let reqs = &all_reqs[baseline_count..];
        assert_eq!(reqs.len(), 3, "expected 3 review requests, got: {reqs:?}");
        for (line, headers) in reqs {
            let lower = headers.to_ascii_lowercase();
            assert!(
                lower.contains("x-capsule-credential: capsule_http_tok"),
                "{line}: {headers}"
            );
            assert!(
                !lower.contains("x-api-key:")
                    && !lower.contains("authorization:")
                    && !lower.contains("x-workspace-id:"),
                "leaked header on {line}: {headers}"
            );
        }
    }
}

#[cfg(test)]
mod review_cache_reader_identity_tests {
    //! Review test (ticket 243775e8). The warm cache keeps an answer under its reader: the
    //! caller cache identity this transport derives. A request can carry an API key and a JWT
    //! (`X-API-Key` and `X-ContextStream-JWT`). The API is asked with the key, so the answer
    //! must not be kept under the JWT subject's identity, where that subject's later requests
    //! with the token alone would be given it.
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn review_an_answer_for_one_credential_is_never_kept_for_another_credentials_reader() {
        // The API, as the gateway asks it: the one request is kept.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_url = format!("http://{}", listener.local_addr().unwrap());
        let workspace = Uuid::from_u128(0x4380_0501);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buffer = [0u8; 4096];
            while !raw.windows(4).any(|end| end == b"\r\n\r\n") {
                match socket.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => raw.extend_from_slice(&buffer[..read]),
                }
            }
            let body = json!({
                "success": true,
                "data": {"id": workspace, "name": "Review workspace"},
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            String::from_utf8_lossy(&raw).to_ascii_lowercase()
        });
        let client = ContextStreamClient::new(Config {
            api_url,
            api_key: None,
            ..Default::default()
        });
        let both = AuthOverride {
            api_key: Some("member-b-own-key".to_string()),
            jwt: Some("header.member-a.signature".to_string()),
            ..Default::default()
        };
        let _ = run_with_auth_override(both, || client.get_workspace(workspace)).await;
        let asked = server.await.unwrap();
        assert!(asked.contains("x-api-key: member-b-own-key"), "{asked}");
        assert!(!asked.contains("authorization: bearer"), "{asked}");

        // The reader that answer is kept for, next to the token's own reader.
        let kept_for =
            derive_http_caller_cache_identity(Some("member-a-subject"), Some("member-b-own-key"));
        let token_alone = derive_http_caller_cache_identity(Some("member-a-subject"), None);
        assert_ne!(
            kept_for, token_alone,
            "an answer the API gave for member B's key is kept for member A's token, whose next request with the token alone is given it"
        );
    }
}

/// On/off by folder on the hosted gateway: the caller's machine states its
/// folder's answer in `x-contextstream-active`.
#[cfg(test)]
mod off_folder_tests {
    use super::*;
    use crate::server::build_registry;
    use http_body_util::BodyExt;
    use mcp_client::folder_active::{ACTIVE_HEADER, OFF_FOLDER_REFUSAL};
    use mcp_types::config::Config;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt as _;

    /// An API that counts every request that reaches it and answers 404.
    async fn counting_api() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let address = listener.local_addr().expect("api address");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buffer = vec![0u8; 16 * 1024];
                let _ = socket.read(&mut buffer).await;
                let body = r#"{"success":false,"error":"no"}"#;
                let response = format!(
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (format!("http://{address}"), hits)
    }

    /// The hosted gateway: credentials come with each request, and it cannot
    /// read the caller's folders.
    fn hosted_gateway(api_url: String) -> Router {
        let config = Config {
            api_url,
            api_key: None,
            is_http_transport: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let registry = build_registry(&config, client.clone(), session.clone());
        create_router(HttpState {
            registry: Arc::new(registry),
            client: client.clone(),
            session: session.clone(),
            jwt_secret: None,
            require_auth: true,
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Arc::new(RwLock::new(HashMap::new())),
            ready_registries: Arc::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        })
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Generation {
        /// 2026-07-28: every request stands alone.
        Stateless,
        /// Initialize-era (2025-11-25 and older).
        Legacy,
    }

    /// A `tools/list` or `tools/call` at `/mcp` with the header as `active`
    /// (None: not sent).
    fn mcp_request(
        generation: Generation,
        api_key: &str,
        active: Option<&str>,
        method: &str,
        call: Option<(&str, Value)>,
    ) -> Request<Body> {
        let mut params = match generation {
            Generation::Stateless => json!({
                "_meta": {
                    mcp_types::MCP_META_PROTOCOL_VERSION: MCP_PROTOCOL_2026_07_28,
                    mcp_types::MCP_META_CLIENT_INFO: {"name": "claude-code", "version": "2.1.351"},
                    mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
                }
            }),
            Generation::Legacy => json!({}),
        };
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("x-contextstream-api-key", api_key);
        if generation == Generation::Stateless {
            builder = builder
                .header(MCP_PROTOCOL_VERSION_HEADER, MCP_PROTOCOL_2026_07_28)
                .header(MCP_METHOD_HEADER, method);
        }
        if let Some((name, arguments)) = call {
            params["name"] = json!(name);
            params["arguments"] = arguments;
            if generation == Generation::Stateless {
                builder = builder.header(MCP_NAME_HEADER, name);
            }
        }
        if let Some(active) = active {
            builder = builder.header(ACTIVE_HEADER, active);
        }
        builder
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}).to_string(),
            ))
            .expect("request")
    }

    async fn answer(router: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
        let response = router.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
            .to_vec();
        (status, body)
    }

    fn parsed(body: &[u8]) -> Value {
        serde_json::from_slice(body).expect("a JSON answer")
    }

    #[tokio::test]
    async fn header_off_lists_no_tools_and_refuses_every_call_without_a_request_to_the_api() {
        let (api_url, hits) = counting_api().await;
        let router = hosted_gateway(api_url);
        for generation in [Generation::Stateless, Generation::Legacy] {
            let key = format!("off-folder-{generation:?}");
            for active in ["off", "OFF", " off "] {
                let (status, body) = answer(
                    &router,
                    mcp_request(generation, &key, Some(active), "tools/list", None),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{generation:?} {active:?}");
                let listed = parsed(&body);
                assert_eq!(listed["id"], 7);
                assert_eq!(listed["result"]["tools"], json!([]), "{listed}");
                match generation {
                    Generation::Stateless => {
                        // Cached as an on folder's list is: by its own
                        // caller only.
                        assert_eq!(listed["result"]["resultType"], "complete");
                        assert_eq!(listed["result"]["ttlMs"], MCP_TOOLS_LIST_TTL_MS);
                        assert_eq!(listed["result"]["cacheScope"], "private");
                    }
                    Generation::Legacy => {
                        assert_eq!(listed["result"], json!({"tools": []}));
                    }
                }
            }
            // Whatever was listed, and whatever the call asks for: a tool
            // that exists, one that does not, one that writes.
            for (name, arguments) in [
                ("init", json!({"folder_path": "/home/ada/clients/acme"})),
                ("search", json!({"query": "anything"})),
                ("no_such_tool", json!({})),
                (
                    "session_capture",
                    json!({"title": "a note", "content": "kept nowhere"}),
                ),
            ] {
                let (status, body) = answer(
                    &router,
                    mcp_request(
                        generation,
                        &key,
                        Some("off"),
                        "tools/call",
                        Some((name, arguments)),
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{generation:?} {name}");
                let refused = parsed(&body);
                assert!(refused.get("error").is_none(), "{refused}");
                assert_eq!(refused["result"]["isError"], true, "{refused}");
                assert_eq!(
                    refused["result"]["content"],
                    json!([{"type": "text", "text": OFF_FOLDER_REFUSAL}]),
                    "{generation:?} {name}"
                );
                if generation == Generation::Stateless {
                    assert_eq!(refused["result"]["resultType"], "complete");
                }
            }
        }
        // A batch of an initialize-era client is answered member by member.
        let batch = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("x-contextstream-api-key", "off-folder-batch")
            .header(ACTIVE_HEADER, "off")
            .body(Body::from(
                json!([
                    {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
                    {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                     "params": {"name": "init", "arguments": {}}}
                ])
                .to_string(),
            ))
            .unwrap();
        let (status, body) = answer(&router, batch).await;
        assert_eq!(status, StatusCode::OK);
        let members = parsed(&body);
        assert_eq!(members[0]["result"], json!({"tools": []}));
        assert_eq!(
            members[1]["result"]["content"][0]["text"],
            OFF_FOLDER_REFUSAL
        );

        // Nothing was read or written: no request left the process.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // The control: the same listing without the header asks the API
        // (the credential check of a stateless request), so the count above
        // would have seen a request.
        let (status, _) = answer(
            &router,
            mcp_request(
                Generation::Stateless,
                "off-folder-control",
                None,
                "tools/list",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(hits.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test]
    async fn header_on_missing_or_unknown_answers_exactly_as_before() {
        let (api_url, _hits) = counting_api().await;
        let router = hosted_gateway(api_url);
        for generation in [Generation::Stateless, Generation::Legacy] {
            let key = format!("on-folder-{generation:?}");
            // A client already in the field sends no header.
            let (status, expected_list) = answer(
                &router,
                mcp_request(generation, &key, None, "tools/list", None),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let listed = parsed(&expected_list);
            assert!(
                listed["result"]["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "init")),
                "{generation:?}: the full list"
            );
            let call = || Some(("no_such_tool", json!({"anything": 1})));
            let (expected_status, expected_call) = answer(
                &router,
                mcp_request(generation, &key, None, "tools/call", call()),
            )
            .await;
            assert!(
                !String::from_utf8_lossy(&expected_call).contains(OFF_FOLDER_REFUSAL),
                "{generation:?}"
            );

            for active in ["on", "ON", "", "true", "0", "disabled", "off,on"] {
                let (status, list) = answer(
                    &router,
                    mcp_request(generation, &key, Some(active), "tools/list", None),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{generation:?} {active:?}");
                assert_eq!(
                    list, expected_list,
                    "{generation:?} {active:?}: the list, byte for byte"
                );
                let (status, called) = answer(
                    &router,
                    mcp_request(generation, &key, Some(active), "tools/call", call()),
                )
                .await;
                assert_eq!(status, expected_status, "{generation:?} {active:?}");
                assert_eq!(
                    called, expected_call,
                    "{generation:?} {active:?}: the call, byte for byte"
                );
            }
        }
    }

    #[tokio::test]
    async fn header_off_answers_the_same_on_the_json_rpc_and_rest_routes() {
        let (api_url, hits) = counting_api().await;
        let router = hosted_gateway(api_url);
        let send = |method: &str, path: &str, body: Option<Value>| {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header("x-contextstream-api-key", "off-folder-rest")
                .header(ACTIVE_HEADER, "off");
            if body.is_some() {
                builder = builder.header("content-type", "application/json");
            }
            builder
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .unwrap()
        };

        let (status, body) = answer(
            &router,
            send(
                "POST",
                "/api/v1/rpc",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(parsed(&body)["result"], json!({"tools": []}));
        let (status, body) = answer(
            &router,
            send(
                "POST",
                "/api/v1/rpc",
                Some(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                            "params": {"name": "search", "arguments": {"query": "x"}}})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            parsed(&body)["result"]["content"][0]["text"],
            OFF_FOLDER_REFUSAL
        );

        let (status, body) = answer(&router, send("GET", "/api/v1/tools/list", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(parsed(&body), json!({"tools": []}));
        for (path, body) in [
            (
                "/api/v1/tools/call",
                json!({"tool": "search", "input": {"query": "x"}}),
            ),
            ("/api/v1/tools/search", json!({"query": "x"})),
        ] {
            let (status, answered) = answer(&router, send("POST", path, Some(body))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            let answered = parsed(&answered);
            assert_eq!(answered["isError"], true);
            assert_eq!(answered["content"][0]["text"], OFF_FOLDER_REFUSAL);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// The handshake of each generation at `/mcp`, with the header as
    /// `active`.
    fn handshake(generation: Generation, api_key: &str, active: Option<&str>) -> Request<Body> {
        let (method, params) = match generation {
            Generation::Stateless => (
                "server/discover",
                json!({"_meta": {
                    mcp_types::MCP_META_PROTOCOL_VERSION: MCP_PROTOCOL_2026_07_28,
                    mcp_types::MCP_META_CLIENT_INFO: {"name": "claude-code", "version": "2.1.351"},
                    mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
                }}),
            ),
            Generation::Legacy => (
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "claude-code", "version": "2.1.351"}
                }),
            ),
        };
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("x-contextstream-api-key", api_key);
        if generation == Generation::Stateless {
            builder = builder
                .header(MCP_PROTOCOL_VERSION_HEADER, MCP_PROTOCOL_2026_07_28)
                .header(MCP_METHOD_HEADER, method);
        }
        if let Some(active) = active {
            builder = builder.header(ACTIVE_HEADER, active);
        }
        builder
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 3, "method": method, "params": params}).to_string(),
            ))
            .expect("request")
    }

    #[tokio::test]
    async fn header_off_takes_the_guidance_out_of_the_handshake_and_nothing_else() {
        let (api_url, _hits) = counting_api().await;
        let router = hosted_gateway(api_url);
        for generation in [Generation::Stateless, Generation::Legacy] {
            let key = format!("handshake-{generation:?}");
            let (status, before) = answer(&router, handshake(generation, &key, None)).await;
            assert_eq!(status, StatusCode::OK, "{generation:?}");
            let before = parsed(&before);
            if crate::protocol_harness_teaching_enabled() {
                assert!(
                    before["result"]["instructions"].is_string(),
                    "{generation:?}: the handshake carries guidance without the header: {before}"
                );
            }

            let (status, off) = answer(&router, handshake(generation, &key, Some("off"))).await;
            assert_eq!(status, StatusCode::OK, "{generation:?}");
            let off = parsed(&off);
            assert!(
                off["result"].get("instructions").is_none(),
                "{generation:?}: {off}"
            );
            // Only that is gone.
            let mut expected = before.clone();
            expected["result"]
                .as_object_mut()
                .unwrap()
                .remove("instructions");
            assert_eq!(off, expected, "{generation:?}");

            // Header `on`: the handshake of before.
            let (_, on) = answer(&router, handshake(generation, &key, Some("on"))).await;
            assert_eq!(parsed(&on), before, "{generation:?}");
        }
    }

    #[tokio::test]
    async fn guidance_is_taken_out_only_for_an_off_folders_handshake() {
        let result = || json!({"instructions": "Call init first.", "capabilities": {}});
        let stripped = json!({"capabilities": {}});
        let (initialize, discover, list) =
            mcp_client::folder_active::run_with_caller_active(CallerActive::Off, || async {
                (
                    without_off_folder_guidance("initialize", result()),
                    without_off_folder_guidance("server/discover", result()),
                    without_off_folder_guidance("tools/list", result()),
                )
            })
            .await;
        assert_eq!(initialize, stripped);
        assert_eq!(discover, stripped);
        assert_eq!(list, result());
        let on = mcp_client::folder_active::run_with_caller_active(CallerActive::On, || async {
            without_off_folder_guidance("initialize", result())
        })
        .await;
        assert_eq!(on, result());
        assert_eq!(
            without_off_folder_guidance("initialize", result()),
            result()
        );
    }

    #[test]
    fn only_the_words_on_and_off_are_read_from_the_header() {
        let with = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(ACTIVE_HEADER, value.parse().unwrap());
            caller_active(&headers)
        };
        assert_eq!(caller_active(&HeaderMap::new()), None);
        assert_eq!(with("on"), Some(CallerActive::On));
        assert_eq!(with("off"), Some(CallerActive::Off));
        assert_eq!(with("projects"), None);
        assert_eq!(with("/home/ada/clients/acme"), None);
    }
}

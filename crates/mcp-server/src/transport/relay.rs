//! `contextstream-mcp relay`: the hosted server, behind a local process that
//! keeps ContextStream off in a folder where it is off.
//!
//! The hosted gateway cannot see a client's folder. Claude Code says it in a
//! header it gets from a command it runs when it connects
//! (`hook_handlers::mcp_headers`); a client that cannot run a command then
//! (Codex CLI, `agy`) can only start a local process, in its session's
//! folder. Setup registers this command for such a client on a machine that
//! uses off by folder (`setup::mcp_config::relay`), in place of the hosted
//! entry. It is not the local server: it runs no tool, holds no session state
//! of its own and needs no local index; `local_mcp_allowed` has no say in it.
//!
//! - It decides with the local server's gate (`active_gate`) and the same
//!   roots logic (`stdio_roots`): the folder it was started in, else the
//!   client's one root, else not known. Not known (started in the home folder
//!   or `/` with no usable root): it serves, and a call that names a folder
//!   is judged by that folder, as the local server does there.
//! - **Off**: it answers the handshake itself with the local server's off
//!   answers (same identity, no instructions), lists no tools and answers
//!   every call with the one line (`OFF_FOLDER_REFUSAL`). It opens no
//!   connection, reads no key and writes nothing.
//! - **On**: each message goes as it came (the same bytes) to the hosted
//!   server over Streamable HTTP, at the URL of the hosted entry
//!   ([`URL_ENV`]), with that entry's headers ([`HEADERS_ENV`]), its key
//!   ([`KEY_ENV`], else the saved credentials), and what Claude Code's connect
//!   command adds: `x-contextstream-active` ([`ActiveHeader::of`]), the
//!   connection's id (`mcp_client::client_session`) unless live progress is
//!   turned off, and the agent's name where signs of life are on. The answer
//!   goes back as it came, except that the handshake says
//!   `tools.listChanged: true`: this process tells the client when the folder
//!   turns on or off.
//! - It decides again from local files before each listing and call, after
//!   the client's roots change, and every [`RECHECK_EVERY`] once the client
//!   has listed the tools; when the answer changed since that listing it
//!   sends `notifications/tools/list_changed`. A legacy session that was off
//!   opens its hosted session when it turns on.
//! - Every wait is bounded. When the hosted server cannot be reached the
//!   handshake is answered here, and each listing and call gets one line that
//!   names the cause.

use crate::active_gate::{self, LocalActiveGate};
use crate::hook_handlers::mcp_headers::ActiveHeader;
use crate::transport::stdio_peer::{read_client, ClientLine, LineWriter, StdioPeer};
use crate::transport::stdio_roots::ClientRoots;
use base64::Engine as _;
use mcp_client::folder_active::ACTIVE_HEADER;
use mcp_tools::peer::PeerChannel;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWrite, BufReader};
use tracing::debug;

/// The hosted server's MCP endpoint: the hosted entry's `url`.
pub const URL_ENV: &str = "CONTEXTSTREAM_MCP_HTTP_URL";

/// The hosted entry's headers, as one JSON object of strings, without the
/// key: what the client sent to the hosted server before.
pub const HEADERS_ENV: &str = "CONTEXTSTREAM_RELAY_HEADERS";

/// The key, as a local entry passes it.
pub const KEY_ENV: &str = "CONTEXTSTREAM_API_KEY";

/// The relay's argument on the command line.
pub const COMMAND: &str = "relay";

/// How long a connection to the hosted server may take.
const CONNECT_WAIT: Duration = Duration::from_secs(5);

/// How long the hosted server has for a handshake, before this process
/// answers it itself: a client's start never waits on the network longer.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(8);

/// How long the hosted server has for a listing or any other request.
const REQUEST_WAIT: Duration = Duration::from_secs(30);

/// How long the hosted server has for a tool call. A client gives up on its
/// own sooner and says so.
const CALL_WAIT: Duration = Duration::from_secs(600);

/// After the hosted server could not be reached, requests in this time fail
/// at once with the same cause instead of each waiting again.
const FAIL_FAST_FOR: Duration = Duration::from_secs(5);

/// How often the folder is decided again while a session is open, so that a
/// client hears `list_changed` when the folder is turned on or off between
/// its requests. Local files only.
const RECHECK_EVERY: Duration = Duration::from_secs(2);

/// Values of `CONTEXTSTREAM_RUN_PROGRESS` that turn live progress off: no
/// connection id is sent then (as `hook mcp-headers` does).
fn progress_is_off(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off" | "disabled"
        )
    })
}

/// Headers this process sets itself, never taken from [`HEADERS_ENV`]: the
/// key, the protocol's own, and the ones that say where the session is.
fn is_own_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "authorization"
            | "x-api-key"
            | "x-contextstream-api-key"
            | "x-contextstream-jwt"
            | "content-type"
            | "content-length"
            | "accept"
            | "host"
            | "connection"
            | "mcp-session-id"
            | "mcp-protocol-version"
            | "mcp-method"
            | "mcp-name"
    ) || name == ACTIVE_HEADER
        || name == mcp_client::client_session::HEADER_LOWERCASE
        || name == mcp_client::agent_handle::HEADER_LOWERCASE
}

/// The hosted entry's headers from [`HEADERS_ENV`]: string values with a
/// name and value HTTP accepts, minus [`is_own_header`].
fn entry_headers(raw: Option<&str>) -> Vec<(String, String)> {
    let Some(Value::Object(map)) = raw.and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    else {
        return Vec::new();
    };
    map.into_iter()
        .filter_map(|(name, value)| Some((name, value.as_str()?.to_string())))
        .filter(|(name, value)| {
            !is_own_header(name)
                && reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_ok()
                && reqwest::header::HeaderValue::from_str(value).is_ok()
        })
        .collect()
}

/// `Mcp-Name` as the 2026-07-28 transport spells a name: as it is when it
/// is printable ASCII with no space at either end, else base64.
fn mcp_name_header(name: &str) -> String {
    let bytes = name.as_bytes();
    let plain = !bytes.is_empty()
        && !matches!(bytes.first(), Some(b' ' | b'\t'))
        && !matches!(bytes.last(), Some(b' ' | b'\t'))
        && bytes.iter().all(|byte| matches!(byte, b'\t' | 0x20..=0x7e));
    if plain {
        name.to_string()
    } else {
        format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    }
}

/// The name a stateless request routes by (`Mcp-Name`), for the methods
/// that require one.
fn routing_name<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    match method {
        "tools/call" | "prompts/get" => params.get("name").and_then(Value::as_str),
        "resources/read" => params
            .get("name")
            .or_else(|| params.get("uri"))
            .and_then(Value::as_str),
        _ => None,
    }
}

fn result_line(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

fn error_line(id: &Value, code: i32, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

/// A result of this process's own, in the shape of the request's protocol
/// generation (a 2026-07-28 result carries its type and the server's name).
fn own_result(id: &Value, method: &str, stateless: bool, result: Value) -> String {
    let line = result_line(id, result);
    if stateless {
        crate::server::decorate_stateless_json_rpc_response(line, method)
    } else {
        line
    }
}

/// Say in a handshake answer that the tool list can change.
fn announce_list_changes(result: &mut Value) {
    if let Some(result) = result.as_object_mut() {
        let capabilities = result
            .entry("capabilities".to_string())
            .or_insert_with(|| json!({}));
        if !capabilities.is_object() {
            *capabilities = json!({});
        }
        let tools = capabilities
            .as_object_mut()
            .expect("capabilities is an object")
            .entry("tools".to_string())
            .or_insert_with(|| json!({}));
        if !tools.is_object() {
            *tools = json!({});
        }
        tools
            .as_object_mut()
            .expect("tools is an object")
            .insert("listChanged".to_string(), Value::Bool(true));
    }
}

/// The hosted server's handshake answer, with `tools.listChanged: true`.
/// Anything that is not a result passes as it came.
fn with_list_changes(line: &str) -> String {
    let Ok(mut answer) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };
    match answer.get_mut("result") {
        Some(result) => announce_list_changes(result),
        None => return line.to_string(),
    }
    answer.to_string()
}

/// One line for the client, as JSON-RPC over stdio needs it: the answer as
/// it came when it is on one line, else the same message on one.
fn one_line(body: &str) -> Option<String> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    if !body.contains('\n') && !body.contains('\r') {
        return Some(body.to_string());
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .map(|value| value.to_string())
}

/// Whether `line` is a JSON-RPC answer (or a batch of them).
fn is_answer(line: &str) -> bool {
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(object)) => object.contains_key("result") || object.contains_key("error"),
        Ok(Value::Array(items)) => !items.is_empty(),
        _ => false,
    }
}

/// Whether a tool call's answer says it succeeded.
fn call_succeeded(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|answer| {
        answer
            .get("result")
            .is_some_and(|result| result.get("isError").and_then(Value::as_bool) != Some(true))
    })
}

/// The host of `url`, for the one line that names where it could not go.
fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| {
            url.host_str().map(|host| match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            })
        })
        .unwrap_or_else(|| url.to_string())
}

/// The innermost cause of an error, which says what happened ("Connection
/// refused", "failed to lookup address information").
fn root_cause(error: &(dyn std::error::Error + 'static)) -> String {
    let mut cause = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    let text = cause.to_string();
    let text = text.trim().trim_end_matches('.');
    if text.is_empty() {
        error.to_string()
    } else {
        text.to_string()
    }
}

/// Why a request could not be answered by the hosted server: one line for
/// the person.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Unanswered {
    line: String,
    /// The hosted server was not reached (no connection, or no answer in
    /// time): requests fail at once for [`FAIL_FAST_FOR`].
    unreachable: bool,
}

impl Unanswered {
    fn unreachable(line: String) -> Self {
        Self {
            line,
            unreachable: true,
        }
    }

    fn refused(line: String) -> Self {
        Self {
            line,
            unreachable: false,
        }
    }
}

fn transport_failure(host: &str, error: &reqwest::Error, wait: Duration) -> Unanswered {
    if error.is_timeout() {
        let seconds = if error.is_connect() {
            CONNECT_WAIT.as_secs()
        } else {
            wait.as_secs()
        };
        return Unanswered::unreachable(format!(
            "ContextStream's hosted server ({host}) did not answer within {seconds} seconds."
        ));
    }
    Unanswered::unreachable(format!(
        "ContextStream could not reach its hosted server ({host}): {}.",
        root_cause(error)
    ))
}

fn status_failure(host: &str, status: reqwest::StatusCode, has_key: bool) -> Unanswered {
    match status.as_u16() {
        401 if !has_key => Unanswered::refused(format!(
            "ContextStream has no API key for its hosted server ({host}): run `contextstream-mcp setup` to sign in."
        )),
        401 => Unanswered::refused(format!(
            "ContextStream's hosted server ({host}) refused the API key (HTTP 401): run `contextstream-mcp setup` to sign in again."
        )),
        code => Unanswered::refused(format!(
            "ContextStream's hosted server ({host}) answered HTTP {code}{}.",
            status
                .canonical_reason()
                .map(|reason| format!(" {reason}"))
                .unwrap_or_default()
        )),
    }
}

/// The answer to a request the hosted server could not answer: a call gets
/// an error result with the line (the agent reads it); anything else a
/// JSON-RPC error.
fn unanswered_line(id: &Value, method: &str, stateless: bool, why: &Unanswered) -> String {
    if method == "tools/call" {
        own_result(
            id,
            method,
            stateless,
            json!({"content": [{"type": "text", "text": why.line}], "isError": true}),
        )
    } else {
        error_line(id, -32000, &why.line)
    }
}

/// What one message of the hosted server's answer stream was.
enum Streamed {
    /// The answer to the request.
    Answer(String),
    /// A message for the client on the way (a notification, a progress).
    Other(String),
}

/// The JSON-RPC messages of a server-sent event stream, as far as `buffer`
/// holds whole events. What is left of an event stays in `buffer`.
fn take_events(buffer: &mut String) -> Vec<String> {
    let mut messages = Vec::new();
    loop {
        let normalized_end = buffer
            .find("\n\n")
            .map(|at| (at, 2))
            .or_else(|| buffer.find("\r\n\r\n").map(|at| (at, 4)));
        let Some((end, separator)) = normalized_end else {
            break;
        };
        let event: String = buffer.drain(..end + separator).collect();
        let data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|data| data.strip_prefix(' ').unwrap_or(data))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(line) = one_line(&data) {
            messages.push(line);
        }
    }
    messages
}

/// The protocol session an initialize-era client has with the hosted server.
#[derive(Clone, Debug, Default)]
struct HostedSession {
    /// `Mcp-Session-Id` the hosted server gave at initialize.
    id: Option<String>,
    /// The revision it answered with, sent as `MCP-Protocol-Version`.
    version: Option<String>,
}

/// Where requests go when the folder is on. Made at the first request that
/// goes there: an off session never builds a client or reads a key.
struct Hosted {
    url: String,
    host: String,
    headers: Vec<(String, String)>,
    /// `Bearer <key>`, when there is a key.
    credential: Option<String>,
    client: reqwest::Client,
}

impl Hosted {
    fn from_process() -> Result<Self, Unanswered> {
        let url = std::env::var(URL_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(crate::setup::mcp_config::default_remote_mcp_url);
        let host = host_of(&url);
        let headers = entry_headers(std::env::var(HEADERS_ENV).ok().as_deref());
        let credential = std::env::var(KEY_ENV)
            .ok()
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .or_else(crate::setup::get_api_key)
            .or_else(crate::setup::get_jwt)
            .map(|key| format!("Bearer {}", key.trim()));
        let client = mcp_client::http::client_builder()
            .user_agent(format!(
                "contextstream-mcp-relay/{}",
                mcp_types::config::VERSION
            ))
            .connect_timeout(CONNECT_WAIT)
            .build()
            .map_err(|error| {
                Unanswered::unreachable(format!(
                    "ContextStream could not reach its hosted server ({host}): {}.",
                    root_cause(&error)
                ))
            })?;
        Ok(Self {
            url,
            host,
            headers,
            credential,
            client,
        })
    }
}

/// The state of the session this process serves.
#[derive(Debug, Default)]
struct Session {
    /// The client's `initialize` parameters, to open a hosted session later
    /// (an initialize-era session that was off, or that could not reach the
    /// hosted server at its start).
    initialize: Option<Value>,
    /// Whether the client's handshake was the initialize-era one.
    legacy: bool,
    hosted: Option<HostedSession>,
    /// Whether the client was last told the tools are there: by its last
    /// listing. `None` before its first.
    told: Option<bool>,
    /// The folder the last `init` that succeeded named: a call that names
    /// none follows it (the local server's session folder).
    folder: Option<String>,
    /// When the hosted server was last not reached, and why.
    unreachable: Option<(Instant, Unanswered)>,
}

struct Relay<W> {
    gate: Arc<LocalActiveGate>,
    writer: Arc<LineWriter<W>>,
    hosted: tokio::sync::OnceCell<Result<Hosted, Unanswered>>,
    session: Mutex<Session>,
    /// Held while a hosted session is opened, so that it is opened once.
    opening: tokio::sync::Mutex<()>,
    /// This connection's id (`X-ContextStream-Client-Session`), unless live
    /// progress is turned off. Kept in memory for the life of the process.
    connection: Option<String>,
}

impl<W: AsyncWrite + Unpin + Send + Sync + 'static> Relay<W> {
    fn new(gate: Arc<LocalActiveGate>, writer: Arc<LineWriter<W>>) -> Self {
        let connection =
            (!progress_is_off(std::env::var("CONTEXTSTREAM_RUN_PROGRESS").ok().as_deref()))
                .then(mcp_client::client_session::new_token);
        Self {
            gate,
            writer,
            hosted: tokio::sync::OnceCell::new(),
            session: Mutex::new(Session::default()),
            opening: tokio::sync::Mutex::new(()),
            connection,
        }
    }

    fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn write(&self, line: &str) {
        if let Err(error) = self.writer.write_line(line).await {
            debug!(%error, "relay: an answer could not be written");
        }
    }

    /// Whether the tools are there for the session now: the local server's
    /// answer ([`LocalActiveGate::session_is_on`]).
    fn tools_shown(&self) -> bool {
        self.gate.session_is_on()
    }

    /// `x-contextstream-active` for a request that names no folder: the
    /// session's folder decides, else the environment, else nothing is said
    /// (`default`).
    fn session_header(&self) -> ActiveHeader {
        if let Some(decision) = self.gate.session_decision() {
            return ActiveHeader::of(&decision);
        }
        let env_on = std::env::var(mcp_session::active::ACTIVE_ENV)
            .ok()
            .as_deref()
            .and_then(mcp_session::active::parse_active_env)
            .is_some_and(|state| state.is_on());
        if env_on {
            ActiveHeader::On
        } else {
            ActiveHeader::Default
        }
    }

    /// `x-contextstream-active` for a tool call: the folder it names, else
    /// the folder of the session's last `init`, else the session's.
    fn call_header(&self, arguments: &Value) -> ActiveHeader {
        let folder =
            active_gate::first_named_folder(arguments).or_else(|| self.session().folder.clone());
        match folder {
            Some(folder) => ActiveHeader::of(&self.gate.decision(std::path::Path::new(&folder))),
            None => self.session_header(),
        }
    }

    /// Tell the client the tool list changed when the folder turned on or
    /// off since it was last told.
    async fn recheck(&self) {
        let told = self.session().told;
        let Some(told) = told else {
            return;
        };
        let now = self.tools_shown();
        if now == told {
            return;
        }
        let changed = {
            let mut session = self.session();
            let changed = session.told == Some(told);
            if changed {
                session.told = Some(now);
            }
            changed
        };
        if changed {
            self.write(crate::server::TOOLS_LIST_CHANGED_NOTIFICATION)
                .await;
        }
    }

    async fn hosted(&self) -> Result<&Hosted, Unanswered> {
        self.hosted
            .get_or_init(|| async { Hosted::from_process() })
            .await
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Send one message to the hosted server. `Ok(None)`: it was taken and
    /// needs no answer (202).
    async fn post(
        &self,
        body: &str,
        method: &str,
        params: &Value,
        id: Option<&Value>,
        active: ActiveHeader,
        wait: Duration,
    ) -> Result<Option<String>, Unanswered> {
        let unreachable = self.session().unreachable.clone();
        if let Some((at, why)) = unreachable {
            if at.elapsed() < FAIL_FAST_FOR {
                return Err(why);
            }
        }
        let hosted = self.hosted().await?;
        let answer = self
            .post_to(hosted, body, method, params, id, active, wait)
            .await;
        if let Err(why) = &answer {
            if why.unreachable {
                self.session().unreachable = Some((Instant::now(), why.clone()));
            }
        } else {
            self.session().unreachable = None;
        }
        answer
    }

    #[allow(clippy::too_many_arguments)]
    async fn post_to(
        &self,
        hosted: &Hosted,
        body: &str,
        method: &str,
        params: &Value,
        id: Option<&Value>,
        active: ActiveHeader,
        wait: Duration,
    ) -> Result<Option<String>, Unanswered> {
        let mut request = hosted
            .client
            .post(&hosted.url)
            .timeout(wait)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            );
        for (name, value) in &hosted.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(credential) = &hosted.credential {
            request = request.header(reqwest::header::AUTHORIZATION, credential.as_str());
        }
        request = request.header(ACTIVE_HEADER, active.as_str());
        if active != ActiveHeader::Off {
            if let Some(token) = &self.connection {
                request = request.header(mcp_client::client_session::HEADER, token.as_str());
            }
            if let Some(name) = self.agent_name() {
                request = request.header(mcp_client::agent_handle::HEADER, name);
            }
        }
        if let Some(version) = mcp_types::stateless_protocol_version(params) {
            request = request
                .header("MCP-Protocol-Version", version)
                .header("Mcp-Method", method);
            if let Some(name) = routing_name(method, params) {
                request = request.header("Mcp-Name", mcp_name_header(name));
            }
        } else if method != "initialize" {
            let hosted_session = self.session().hosted.clone();
            if let Some(hosted_session) = hosted_session {
                if let Some(session_id) = hosted_session.id {
                    request = request.header("Mcp-Session-Id", session_id);
                }
                if let Some(version) = hosted_session.version {
                    request = request.header("MCP-Protocol-Version", version);
                }
            }
        }
        let mut response = request
            .body(body.to_string())
            .send()
            .await
            .map_err(|error| transport_failure(&hosted.host, &error, wait))?;
        let status = response.status();
        if method == "initialize" && status.is_success() {
            let session_id = response
                .headers()
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let mut session = self.session();
            session.hosted = Some(HostedSession {
                id: session_id,
                version: session.hosted.as_ref().and_then(|s| s.version.clone()),
            });
        }
        if status == reqwest::StatusCode::ACCEPTED || id.is_none() {
            return Ok(None);
        }
        let event_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if event_stream && status.is_success() {
            return self
                .read_event_stream(&mut response, id, &hosted.host, wait)
                .await
                .map(Some);
        }
        let text = response
            .text()
            .await
            .map_err(|error| transport_failure(&hosted.host, &error, wait))?;
        match one_line(&text).filter(|line| is_answer(line)) {
            // The hosted server's own answer, an error of its protocol
            // (400, 404) included.
            Some(line) => Ok(Some(line)),
            None if status.is_success() => Err(Unanswered::refused(format!(
                "ContextStream's hosted server ({}) sent no answer.",
                hosted.host
            ))),
            None => Err(status_failure(
                &hosted.host,
                status,
                hosted.credential.is_some(),
            )),
        }
    }

    /// Read an answer that comes as server-sent events: messages on the way
    /// go to the client as they come; the answer to `id` ends it.
    async fn read_event_stream(
        &self,
        response: &mut reqwest::Response,
        id: Option<&Value>,
        host: &str,
        wait: Duration,
    ) -> Result<String, Unanswered> {
        let mut buffer = String::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|error| transport_failure(host, &error, wait))?;
            let Some(chunk) = chunk else {
                return Err(Unanswered::refused(format!(
                    "ContextStream's hosted server ({host}) ended its answer stream without an answer."
                )));
            };
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            for message in take_events(&mut buffer) {
                match classify(&message, id) {
                    Streamed::Answer(line) => return Ok(line),
                    Streamed::Other(line) => self.write(&line).await,
                }
            }
        }
    }

    fn agent_name(&self) -> Option<String> {
        if !crate::hook_handlers::run_progress::Settings::from_env().signs {
            return None;
        }
        let folder = self
            .gate
            .known_folder()
            .map(|folder| folder.to_string_lossy().to_string());
        mcp_client::agent_handle::agent_handle(folder.as_deref())
    }

    /// Open the hosted session of an initialize-era client whose handshake
    /// did not reach the hosted server (the folder was off, or the server
    /// could not be reached then): its `initialize` again, and
    /// `notifications/initialized`.
    async fn open_hosted_session(&self, active: ActiveHeader) -> Result<(), Unanswered> {
        let _opening = self.opening.lock().await;
        let params = {
            let session = self.session();
            if !session.legacy || session.hosted.is_some() {
                return Ok(());
            }
            match session.initialize.clone() {
                Some(params) => params,
                None => return Ok(()),
            }
        };
        let id = json!("contextstream-relay-initialize");
        let body = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": params})
            .to_string();
        let answer = self
            .post(
                &body,
                "initialize",
                &params,
                Some(&id),
                active,
                HANDSHAKE_WAIT,
            )
            .await?;
        let answer = answer
            .as_deref()
            .and_then(|line| serde_json::from_str::<Value>(line).ok());
        let version = answer.as_ref().and_then(|answer| {
            answer
                .pointer("/result/protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let Some(version) = version else {
            self.session().hosted = None;
            let why = answer
                .as_ref()
                .and_then(|answer| answer.pointer("/error/message"))
                .and_then(Value::as_str)
                .unwrap_or("no answer");
            return Err(Unanswered::refused(format!(
                "ContextStream's hosted server did not open a session: {why}."
            )));
        };
        self.session()
            .hosted
            .get_or_insert_with(HostedSession::default)
            .version = Some(version);
        let initialized =
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
        let _ = self
            .post(
                &initialized,
                "notifications/initialized",
                &json!({}),
                None,
                active,
                REQUEST_WAIT,
            )
            .await;
        Ok(())
    }

    /// Forward a request the hosted server answers. A legacy session opens
    /// its hosted session first when it has none.
    async fn forward(
        &self,
        body: &str,
        method: &str,
        params: &Value,
        id: &Value,
        active: ActiveHeader,
        wait: Duration,
    ) -> Result<String, Unanswered> {
        if !mcp_types::has_stateless_protocol_metadata(params) && method != "initialize" {
            self.open_hosted_session(active).await?;
        }
        match self
            .post(body, method, params, Some(id), active, wait)
            .await?
        {
            Some(line) => Ok(line),
            None => Err(Unanswered::refused(format!(
                "ContextStream's hosted server ({}) sent no answer.",
                self.hosted()
                    .await
                    .map(|h| h.host.clone())
                    .unwrap_or_default()
            ))),
        }
    }

    /// The answer to one request. `body` is the request as the client sent
    /// it, forwarded unchanged.
    async fn answer(&self, body: &str, request: &Value) -> Option<String> {
        let id = request.get("id")?.clone();
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let stateless = mcp_types::has_stateless_protocol_metadata(&params);
        match method {
            "server/discover" => Some(self.discover(body, &params, &id).await),
            "initialize" if !stateless => Some(self.initialize(body, &params, &id).await),
            "ping" if !stateless => Some(result_line(&id, json!({}))),
            "tools/list" => Some(self.list(body, &params, &id, stateless).await),
            "tools/call" => Some(self.call(body, &params, &id, stateless).await),
            _ if !self.tools_shown() => Some(error_line(
                &id,
                -32601,
                &format!("Method not found: {method}"),
            )),
            _ => Some(
                match self
                    .forward(
                        body,
                        method,
                        &params,
                        &id,
                        self.session_header(),
                        REQUEST_WAIT,
                    )
                    .await
                {
                    Ok(line) => line,
                    Err(why) => unanswered_line(&id, method, stateless, &why),
                },
            ),
        }
    }

    /// `server/discover` (2026-07-28). Off: the local server's off answer.
    /// On: the hosted server's. Not known yet while the client's roots may
    /// still say the folder: the answer the hosted server gives, made here,
    /// so nothing is sent before the folder is known.
    async fn discover(&self, body: &str, params: &Value, id: &Value) -> String {
        if !self.tools_shown() {
            let mut result = mcp_types::build_stateless_discover_result(None);
            announce_list_changes(&mut result);
            return result_line(id, result);
        }
        let roots_may_decide = self.gate.reads_roots()
            && !self.gate.roots_settled()
            && crate::transport::stdio_roots::declares_roots(Some("server/discover"), params);
        if !roots_may_decide {
            if let Ok(line) = self
                .forward(
                    body,
                    "server/discover",
                    params,
                    id,
                    self.session_header(),
                    HANDSHAKE_WAIT,
                )
                .await
            {
                return with_list_changes(&line);
            }
        }
        let mut result = crate::server::build_contextstream_stateless_discover_result();
        announce_list_changes(&mut result);
        result_line(id, result)
    }

    /// `initialize` (initialize-era clients). Off: the local server's off
    /// answer. On: the hosted server's, whose session this process keeps.
    async fn initialize(&self, body: &str, params: &Value, id: &Value) -> String {
        let version = mcp_types::negotiate_legacy_protocol_version(
            params.get("protocolVersion").and_then(Value::as_str),
        );
        {
            let mut session = self.session();
            session.initialize = Some(params.clone());
            session.legacy = true;
        }
        if !self.tools_shown() {
            let mut result = crate::server::off_folder_initialize_result(version);
            announce_list_changes(&mut result);
            return result_line(id, result);
        }
        let _opening = self.opening.lock().await;
        match self
            .post(
                body,
                "initialize",
                params,
                Some(id),
                self.session_header(),
                HANDSHAKE_WAIT,
            )
            .await
        {
            Ok(Some(line)) => {
                let answered = serde_json::from_str::<Value>(&line).ok();
                let negotiated = answered
                    .as_ref()
                    .and_then(|answer| answer.pointer("/result/protocolVersion"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let mut session = self.session();
                match negotiated {
                    Some(negotiated) => {
                        session
                            .hosted
                            .get_or_insert_with(HostedSession::default)
                            .version = Some(negotiated);
                    }
                    // An error: no hosted session yet.
                    None => session.hosted = None,
                }
                drop(session);
                with_list_changes(&line)
            }
            _ => {
                self.session().hosted = None;
                let mut result = crate::server::off_folder_initialize_result(version);
                if let Some(result) = result.as_object_mut() {
                    result.remove("toolCount");
                }
                announce_list_changes(&mut result);
                result_line(id, result)
            }
        }
    }

    async fn list(&self, body: &str, params: &Value, id: &Value, stateless: bool) -> String {
        let shown = self.tools_shown();
        self.session().told = Some(shown);
        if !shown {
            return own_result(id, "tools/list", stateless, active_gate::empty_tools_list());
        }
        match self
            .forward(
                body,
                "tools/list",
                params,
                id,
                self.session_header(),
                REQUEST_WAIT,
            )
            .await
        {
            Ok(line) => line,
            Err(why) => unanswered_line(id, "tools/list", stateless, &why),
        }
    }

    async fn call(&self, body: &str, params: &Value, id: &Value, stateless: bool) -> String {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        let folder = self.session().folder.clone();
        if self
            .gate
            .call_is_refused(name, &arguments, folder.as_deref())
        {
            self.recheck().await;
            return own_result(
                id,
                "tools/call",
                stateless,
                active_gate::refused_call_result(),
            );
        }
        self.recheck().await;
        let answer = self
            .forward(
                body,
                "tools/call",
                params,
                id,
                self.call_header(&arguments),
                CALL_WAIT,
            )
            .await;
        let succeeded = answer.as_deref().is_ok_and(call_succeeded);
        self.gate.note_call_answered(name, &arguments, succeeded);
        if succeeded && active_gate::is_init_call(name, &arguments) {
            if let Some(named) = active_gate::first_named_folder(&arguments) {
                self.session().folder = Some(named);
            }
        }
        match answer {
            Ok(line) => line,
            Err(why) => unanswered_line(id, "tools/call", stateless, &why),
        }
    }

    /// A notification from the client. The hosted server hears it when the
    /// session is on and initialize-era (the 2026-07-28 transport takes
    /// none); `roots/list_changed` is this process's own.
    async fn notice(&self, body: &str, method: &str, params: &Value) {
        if method == crate::transport::stdio_roots::ROOTS_LIST_CHANGED
            || mcp_types::has_stateless_protocol_metadata(params)
            || !self.tools_shown()
        {
            return;
        }
        let ready = {
            let session = self.session();
            session.legacy && session.hosted.is_some()
        };
        if ready {
            let _ = self
                .post(
                    body,
                    method,
                    params,
                    None,
                    self.session_header(),
                    REQUEST_WAIT,
                )
                .await;
        }
    }
}

fn classify(message: &str, id: Option<&Value>) -> Streamed {
    let answers_id = serde_json::from_str::<Value>(message)
        .ok()
        .is_some_and(|value| {
            value.get("method").is_none()
                && (value.get("result").is_some() || value.get("error").is_some())
                && value.get("id") == id
        });
    if answers_id {
        Streamed::Answer(message.to_string())
    } else {
        Streamed::Other(message.to_string())
    }
}

/// Run the relay on this process's stdin and stdout until the client goes.
pub async fn run() -> anyhow::Result<()> {
    let gate = active_gate::install(LocalActiveGate::from_process());
    let writer = Arc::new(LineWriter::new(tokio::io::stdout()));
    let peer = Arc::new(StdioPeer::new(writer.clone()));
    let (queue, mut incoming) = tokio::sync::mpsc::channel::<ClientLine>(64);
    let roots_changed = Arc::new(tokio::sync::Notify::new());
    let mut client_roots = ClientRoots::new(roots_changed.clone());
    tokio::spawn(read_client(
        BufReader::new(tokio::io::stdin()),
        peer.pending(),
        queue,
        roots_changed,
        None,
    ));
    let relay = Arc::new(Relay::new(gate, writer));
    let mut recheck = tokio::time::interval(RECHECK_EVERY);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            line = incoming.recv() => {
                let Some(line) = line else { break };
                // A handshake waits for the hosted server on this loop. A
                // client that ends its session meanwhile (it closes this
                // process's input) ends the wait and this process at once,
                // as it ends the listings and calls still on their way; what
                // is answered here without waiting is still written.
                tokio::select! {
                    biased;
                    _ = take(&relay, line.text, &mut client_roots, peer.as_ref()) => {}
                    _ = input_ended(&incoming) => break,
                }
            }
            _ = recheck.tick() => relay.recheck().await,
        }
    }
    Ok(())
}

/// Resolves once the client's input has ended (the reader has stopped).
async fn input_ended(incoming: &tokio::sync::mpsc::Receiver<ClientLine>) {
    while !incoming.is_closed() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One line from the client, in the order it came: what must happen before
/// the next line (the client's roots, a handshake) happens here; a listing
/// or call that goes to the hosted server is answered on its own task.
async fn take<W: AsyncWrite + Unpin + Send + Sync + 'static>(
    relay: &Arc<Relay<W>>,
    line: String,
    roots: &mut ClientRoots,
    peer: &dyn PeerChannel,
) {
    let message: Value = match serde_json::from_str(&line) {
        Ok(message) => message,
        Err(_) => {
            relay
                .write(&error_line(&Value::Null, -32700, "Parse error"))
                .await;
            return;
        }
    };
    if let Some(batch) = message.as_array() {
        let mut answers = Vec::new();
        for member in batch {
            let method = member.get("method").and_then(Value::as_str);
            let params = member.get("params").cloned().unwrap_or_else(|| json!({}));
            roots.note(method, &params);
            if matches!(method, Some("tools/list" | "tools/call")) {
                roots.settle(peer).await;
            }
            let member_body = member.to_string();
            match member.get("id") {
                Some(_) => {
                    if let Some(answer) = relay.answer(&member_body, member).await {
                        if let Ok(answer) = serde_json::from_str::<Value>(&answer) {
                            answers.push(answer);
                        }
                    }
                }
                None => {
                    if let Some(method) = method {
                        relay.notice(&member_body, method, &params).await;
                        roots.after(Some(method), peer).await;
                    }
                }
            }
        }
        if !answers.is_empty() {
            relay.write(&Value::Array(answers).to_string()).await;
        }
        relay.recheck().await;
        return;
    }
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    roots.note(method.as_deref(), &params);
    let Some(method) = method else {
        // An answer to a request of the hosted server's: there are none
        // (it answers every request with one message).
        debug!("relay: a message with no method that answers nothing of this process's");
        return;
    };
    if message.get("id").is_none() {
        relay.notice(&line, &method, &params).await;
        roots.after(Some(&method), peer).await;
        relay.recheck().await;
        return;
    }
    if matches!(method.as_str(), "tools/list" | "tools/call") {
        roots.settle(peer).await;
    }
    if matches!(method.as_str(), "initialize" | "server/discover") {
        if let Some(answer) = relay.answer(&line, &message).await {
            relay.write(&answer).await;
        }
        return;
    }
    let relay = relay.clone();
    tokio::spawn(async move {
        if let Some(answer) = relay.answer(&line, &message).await {
            relay.write(&answer).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entry_headers_never_carry_what_the_relay_sets_itself() {
        let raw = json!({
            "X-ContextStream-Toolset": "complete",
            "X-ContextStream-Client": "codex",
            "Authorization": "Bearer secret",
            "X-ContextStream-API-Key": "secret",
            "x-contextstream-active": "on",
            "Mcp-Session-Id": "abc",
            "Bad Name": "x",
            "X-Number": 5,
        })
        .to_string();
        let headers = entry_headers(Some(&raw));
        let names: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["X-ContextStream-Client", "X-ContextStream-Toolset"]);
        assert!(entry_headers(Some("not json")).is_empty());
        assert!(entry_headers(None).is_empty());
    }

    #[test]
    fn a_name_that_is_not_plain_ascii_travels_in_base64() {
        assert_eq!(mcp_name_header("init"), "init");
        assert_eq!(mcp_name_header(" init"), "=?base64?IGluaXQ=?=");
        assert_eq!(mcp_name_header("café"), "=?base64?Y2Fmw6k=?=");
        assert_eq!(
            routing_name("resources/read", &json!({"uri": "file:///a"})),
            Some("file:///a")
        );
        assert_eq!(routing_name("tools/list", &json!({"name": "x"})), None);
    }

    #[test]
    fn the_handshake_says_the_tool_list_can_change_and_nothing_else_moves() {
        let hosted = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"tools":{"listChanged":false},"prompts":{}},"serverInfo":{"name":"contextstream-mcp"}}}"#;
        let patched: Value = serde_json::from_str(&with_list_changes(hosted)).unwrap();
        assert_eq!(
            patched["result"]["capabilities"]["tools"]["listChanged"],
            true
        );
        assert_eq!(patched["result"]["capabilities"]["prompts"], json!({}));
        assert_eq!(patched["result"]["serverInfo"]["name"], "contextstream-mcp");
        // An error passes as it came.
        let error = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32022,"message":"x"}}"#;
        assert_eq!(with_list_changes(error), error);
    }

    #[test]
    fn an_answer_goes_back_as_it_came_when_it_is_one_line() {
        let body = "{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"b\":1,\"a\":2}}\n";
        assert_eq!(
            one_line(body).as_deref(),
            Some("{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"b\":1,\"a\":2}}")
        );
        let pretty = "{\n  \"jsonrpc\": \"2.0\",\n  \"id\": 7,\n  \"result\": {}\n}";
        let flat = one_line(pretty).unwrap();
        assert!(!flat.contains('\n'));
        assert_eq!(serde_json::from_str::<Value>(&flat).unwrap()["id"], 7);
        assert_eq!(one_line("  "), None);
    }

    #[test]
    fn an_event_stream_gives_its_messages_and_keeps_what_is_not_whole() {
        let mut buffer = String::from(
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
             data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n\ndata: {\"jsonrpc\"",
        );
        let messages = take_events(&mut buffer);
        assert_eq!(messages.len(), 2);
        assert!(matches!(
            classify(&messages[0], Some(&json!(3))),
            Streamed::Other(_)
        ));
        assert!(matches!(
            classify(&messages[1], Some(&json!(3))),
            Streamed::Answer(_)
        ));
        assert_eq!(buffer, "data: {\"jsonrpc\"");
    }

    #[test]
    fn a_failure_is_one_line_that_names_the_cause() {
        let refused = status_failure("mcp.example", reqwest::StatusCode::UNAUTHORIZED, true);
        assert!(refused.line.contains("refused the API key (HTTP 401)"));
        assert!(!refused.unreachable);
        let none = status_failure("mcp.example", reqwest::StatusCode::UNAUTHORIZED, false);
        assert!(none.line.contains("has no API key"));
        let busy = status_failure(
            "mcp.example",
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            true,
        );
        assert_eq!(
            busy.line,
            "ContextStream's hosted server (mcp.example) answered HTTP 503 Service Unavailable."
        );
        let call = unanswered_line(&json!(4), "tools/call", false, &busy);
        let call: Value = serde_json::from_str(&call).unwrap();
        assert_eq!(call["result"]["isError"], true);
        assert_eq!(call["result"]["content"][0]["text"], busy.line);
        let list = unanswered_line(&json!(5), "tools/list", false, &busy);
        let list: Value = serde_json::from_str(&list).unwrap();
        assert_eq!(list["error"]["message"], busy.line);
        assert_eq!(
            host_of("https://mcp.contextstream.io/mcp?x=1"),
            "mcp.contextstream.io"
        );
        assert_eq!(host_of("http://127.0.0.1:9/mcp"), "127.0.0.1:9");
    }

    #[test]
    fn live_progress_turned_off_sends_no_connection_id() {
        for off in ["0", "false", "No", " off ", "disabled"] {
            assert!(progress_is_off(Some(off)), "{off}");
        }
        for on in ["1", "on", "", "yes"] {
            assert!(!progress_is_off(Some(on)), "{on}");
        }
        assert!(!progress_is_off(None));
    }
}

//! The stream a hosted tool's call is answered on, over a WebSocket.
//!
//! The API names the endpoint and a one-call token. This client opens the
//! socket with that token (never its API key), sends a `hello` describing the
//! call and the checkout, then the pack of the changed files, and answers what
//! the service asks for until it sends the result.
//!
//! A frame is one type byte, a four-byte big-endian length and the payload:
//! `J` is JSON, `D` binary data (a git pack, or a zlib-compressed listing),
//! `O` output text, `A` a piece of a file the service sends back. Frames
//! travel as binary messages of at most 1 MiB each.
//!
//! A run a person waits on has a key ([`Run`]): a random word in its hello.
//! A service that knows of keys keeps such a run going for a short time when
//! its stream breaks, and says so in an `info` frame with `"kept": true`. A
//! call that comes back with the same key and the bytes this client holds of
//! the run's frames (`have`) is answered `{"joined": true}` and then gets the
//! rest, so no output is lost or repeated. A service that knows nothing of
//! keys ignores both fields and never says `kept`, and nothing changes.
//!
//! The frames reach this client through a gateway that relays them without
//! waiting for it, so a call that takes files back (`take`) paces the transfer
//! with the service: the caller says how many payload bytes of the call's `A`
//! frames it has taken ([`Acknowledger`]), this client sends each count as a
//! `J` frame `{"type": "take_ack", "received": N}`, and the service sends no
//! further than one window past the last one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::{watch, Mutex};
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::WebSocketStream;

use crate::checkout_snapshot::CheckoutSnapshot;

/// The protocol name an API answer must give for its stream.
pub const PROTOCOL: &str = "frames/1";

/// The most one frame may carry.
pub const FRAME_MAX: usize = 64 << 20;

/// The most one message to the service carries: its runtime closes a socket
/// on a larger message, so a frame goes in pieces.
pub const MESSAGE_MAX: usize = 1 << 20;

/// How long a call waits for the service's first word after its hello. Silence
/// this long means the call is stuck somewhere between here and the worker.
pub const FIRST_FRAME_WAIT: Duration = Duration::from_secs(20);

/// Time allowed past the limits a call declares: the service closes a call at
/// its limits plus 30 seconds, and this client gives up shortly after.
pub const DEADLINE_SLACK: Duration = Duration::from_secs(45);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long closing a socket may take: the closing frame, and the service's
/// answer to it.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Why a call on a stream did not end in a result.
#[derive(Debug, thiserror::Error)]
pub enum ExchangeError {
    #[error("the service did not answer in {0:?}")]
    Silent(Duration),
    #[error("the connection ended before a result")]
    Ended,
    #[error("it ran past its limits")]
    Deadline,
    #[error("the service said something this client does not understand ({0})")]
    Protocol(String),
    #[error("the connection failed ({0})")]
    Wire(String),
    #[error("the checkout could not be offered ({0})")]
    Snapshot(String),
    /// The caller's [`Stop`] was set: the socket was closed with a closing
    /// frame, so the service stops the run at once.
    #[error("it was stopped here")]
    Stopped,
    /// A call came back for a run whose stream broke and was not given it.
    #[error("the run could not be joined again ({0})")]
    NotJoined(String),
    /// A call came back for a run whose stream broke and was turned away
    /// before it reached the run (its machine's door did not open, say). The
    /// run may still be there, so another call may come back for it.
    #[error("the run could not be reached ({0})")]
    NotReached(String),
    /// A session with a grant could not carry the call, and nothing of the
    /// call was run on it ([`crate::grant_session`]): the call is made as
    /// every call was before, with a token of its own.
    #[error("the session could not carry the call ({0})")]
    Session(crate::grant_session::Unmade),
}

/// What a running call tells its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Output text, as it arrives.
    Output(Vec<u8>),
    /// The service is still working on it.
    Heartbeat,
    /// Stage progress from a multi-step check.
    StageProgress {
        stage: String,
        step: u64,
        total: u64,
        message: Option<String>,
    },
    /// A line of this client's own for the person, in order with the output:
    /// the stream broke and the run is being joined again.
    Notice(String),
    /// What the service says for the person, in order with the output and
    /// no part of it: the text of an `info` frame that is only its text, as
    /// one plain line of [`INFO_TEXT_MAX`] characters at most. An `info` frame
    /// that carries anything besides is the service's word to this client,
    /// and comes as [`Event::Heartbeat`] or [`Event::StageProgress`] as before.
    Info(String),
    /// A file the service sends back after the run, when the hello asked for
    /// it (`take`): the `artifact` frame that names it, or the `artifact_end`
    /// frame after its bytes, as the service sent it.
    Artifact(Value),
    /// A piece of the file the last [`Event::Artifact`] named: an `A` frame.
    ArtifactData(Vec<u8>),
    /// Where the service has this checkout for the run, said before the
    /// command starts to a call that asked for files back (`take`): the
    /// `tree_at` of an `info` frame, as the service sent it. What is built
    /// there carries this path.
    TreeAt(String),
}

/// The most characters of an `info` frame's text that are passed on.
pub const INFO_TEXT_MAX: usize = 500;

/// What an `info` frame says for the person, when it says anything for one:
/// its text, plain, when the frame is `type` and `text` and nothing else. The
/// service sends such a frame for what a person or an agent must know and that
/// is no part of the command's output (a machine that lacks a library the
/// tests need, a build that waits for another). Every `info` frame it sends
/// this client instead carries something besides, and its text is a label
/// for a log: `accepted` (with the machine's name in the text), `beat`,
/// `kept`, `joined` and `have`, the gateway's `gateway_timings_ms`, a stage's
/// `stage`, `step` and `total`, a take-back's `tree_at`. A field this client
/// does not know is taken the same way, so nothing a newer service says to a
/// newer client is shown by this one.
fn said_for_the_person(frame: &Value) -> Option<String> {
    let fields = frame.as_object()?;
    if fields.keys().any(|key| key != "type" && key != "text") {
        return None;
    }
    let text = fields.get("text").and_then(Value::as_str)?;
    display_line(text, INFO_TEXT_MAX)
}

/// Where an `info` frame says the service has this checkout, when it says it.
fn tree_at_from_info(frame: &Value) -> Option<String> {
    let path = frame.get("tree_at").and_then(Value::as_str)?;
    Some(path.to_string())
}

fn stage_progress_from_info(frame: &Value) -> Option<Event> {
    let stage = frame
        .get("stage")
        .and_then(Value::as_str)
        .and_then(display_text)
        .map(|s| s.chars().take(80).collect::<String>())?;
    let step = frame
        .get("step")
        .and_then(Value::as_u64)
        .filter(|&s| s >= 1)?;
    let total = frame
        .get("total")
        .and_then(Value::as_u64)
        .filter(|&t| t >= step)?;
    let message = frame
        .get("message")
        .and_then(Value::as_str)
        .and_then(display_text);
    Some(Event::StageProgress {
        stage,
        step,
        total,
        message,
    })
}

/// The worker's explanation when it declined a run: the `refused` (or
/// `reason`) text of a result that did not run, with exit 75 (not now: the
/// machine is busy, none could be had, the host or the tree stood in the way)
/// or exit 2 (the gateway does not run the command as written). A command
/// that ran and exited with 75 or 2 still has its own result.
pub fn declined_reason(frame: &Value) -> Option<String> {
    if frame.get("ran").and_then(Value::as_bool) == Some(true)
        || !matches!(frame.get("exit").and_then(Value::as_i64), Some(2 | 75))
    {
        return None;
    }
    words_of(frame)
}

/// The words a result gives for having no outcome.
fn words_of(frame: &Value) -> Option<String> {
    ["refused", "reason"].into_iter().find_map(|key| {
        frame
            .get(key)
            .and_then(Value::as_str)
            .and_then(display_text)
    })
}

/// What is said where a machine stopped on an error before a result (exit 70:
/// its store or git there failed, or what it was sent did not fit together).
/// Nobody declined the command, and whose fault it is stays open.
pub fn error_there(frame: &Value) -> Option<String> {
    if frame.get("ran").and_then(Value::as_bool) == Some(true)
        || frame.get("exit").and_then(Value::as_i64) != Some(70)
    {
        return None;
    }
    let stopped = "the remote machine stopped on an error";
    Some(words_of(frame).map_or(stopped.to_string(), |words| format!("{stopped} ({words})")))
}

/// Whether the service itself gave this result, and no machine: it turned the
/// call down, ended the run, or could not reach the machine any more. It then
/// names `gateway` as its host, where a machine's result names the machine.
pub fn from_the_service_itself(frame: &Value) -> bool {
    frame.get("host").and_then(Value::as_str) == Some("gateway")
}

/// Whether a result that did not run was refused for the command itself, so
/// that asking again soon gets the same answer: the gateway does not run the
/// command as written (`command_not_run`), or the refusal's class is `repo`
/// (the tree or the command stood in the way). A busy machine, no machine to
/// be had, the host's own trouble (class `host`), a call whose token or ticket
/// was not taken (it has exit 2 too) or any other refusal is for now only.
pub fn refused_for_the_command(frame: &Value) -> bool {
    let says = |key: &str, word: &str| frame.get(key).and_then(Value::as_str) == Some(word);
    frame.get("ran").and_then(Value::as_bool) != Some(true)
        && (says("refused_code", "command_not_run") || says("refused_class", "repo"))
}

/// Whether a run that its host does not stand by would end the same way the next time: `cause` (the
/// result's `environment`) is about what the command needs and the host does not have (class `repo`
/// or `session`), or the run itself called the network, which a run there never has. The host's own
/// trouble (class `host`: its memory, its disk) and any other cause is for now only.
pub fn doubted_for_the_command(cause: &Value) -> bool {
    let says = |key: &str, words: &[&str]| {
        cause
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|said| words.contains(&said))
    };
    says("refused_class", &["repo", "session"]) || says("refused_code", &["network_failed"])
}

/// Bounded, single-line text from the service for a tool result or terminal.
pub fn display_text(value: &str) -> Option<String> {
    display_line(value, 300)
}

/// [`display_text`] of `most` characters at most.
fn display_line(value: &str, most: usize) -> Option<String> {
    let mut at_space = true;
    let mut text: String = value
        .chars()
        .filter(|ch| {
            (!ch.is_control() || ch.is_whitespace())
                && !matches!(
                    ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .filter_map(|ch| {
            let was_space = at_space;
            at_space = ch.is_whitespace();
            match (at_space, was_space) {
                (false, _) => Some(ch),
                (true, false) => Some(' '),
                (true, true) => None,
            }
        })
        .take(most)
        .collect();
    text.truncate(text.trim_end().len());
    (!text.is_empty()).then_some(text)
}

/// A reason without its last clause where that one only says that the command
/// now runs in the session ("..., so this check runs in the session", "...,
/// so it runs there", "...: it runs in the session", "...; the session runs it
/// itself"). The caller says where it runs, if it does: with `--remote-only`,
/// and where a stream broke after output, it runs nowhere.
pub fn decline_explanation(reason: &str) -> &str {
    let only_says_where = |joint: &str, last: &str| match joint {
        // A reason's own words stand behind a colon too.
        ": " => last == "it runs in the session",
        _ => {
            last.ends_with(" runs in the session")
                || last.ends_with(" runs there")
                || matches!(
                    last,
                    "the session runs it" | "the session runs it itself" | "run it here"
                )
        }
    };
    [", so ", "; ", ": "]
        .into_iter()
        .filter_map(|joint| Some((joint, reason.rsplit_once(joint)?)))
        .filter(|(joint, (text, last))| !text.is_empty() && only_says_where(joint, last))
        .map(|(_, (text, _))| text)
        .max_by_key(|text| text.len())
        .unwrap_or(reason)
}

/// Whether `url` may receive a call: `wss`, or `ws` to this machine.
pub fn stream_url_allowed(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "wss" => parsed.host_str().is_some(),
        "ws" => matches!(
            parsed.host_str(),
            Some("localhost") | Some("127.0.0.1") | Some("[::1]")
        ),
        _ => false,
    }
}

/// One frame, ready to send.
pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Bytes received so far, cut into frames.
#[derive(Debug, Default)]
pub struct FrameBuffer {
    bytes: Vec<u8>,
}

impl FrameBuffer {
    pub fn push(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
    }

    /// The next whole frame, if one has arrived.
    pub fn next_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>, ExchangeError> {
        if self.bytes.len() < 5 {
            return Ok(None);
        }
        let size = u32::from_be_bytes([self.bytes[1], self.bytes[2], self.bytes[3], self.bytes[4]])
            as usize;
        if size > FRAME_MAX {
            return Err(ExchangeError::Protocol(format!(
                "a frame of {size} bytes is over the limit"
            )));
        }
        if self.bytes.len() < 5 + size {
            return Ok(None);
        }
        let kind = self.bytes[0];
        let payload = self.bytes[5..5 + size].to_vec();
        self.bytes.drain(..5 + size);
        Ok(Some((kind, payload)))
    }
}

/// Whether a variable may be forwarded to the service: a plain name that does
/// not look like it holds a credential.
pub fn env_name_forwardable(name: &str) -> bool {
    let plain = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !plain {
        return false;
    }
    !tells_of_a_secret(name)
}

/// Whether a variable's or an option's name holds a word that secrets go by.
pub(crate) fn tells_of_a_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    const SECRET_WORDS: [&str; 12] = [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
        "SESSION",
        "PRIVATE",
        "SIGNATURE",
        "CONTEXTSTREAM",
    ];
    SECRET_WORDS.iter().any(|word| upper.contains(word))
}

/// The values of the variables a call names, for those that may be forwarded
/// and are set: at most 32 of them, each at most 4 KiB, none that look like a
/// URL with a login in it.
pub fn forwarded_env(
    request: &Value,
    lookup: impl Fn(&str) -> Option<String>,
) -> Map<String, Value> {
    let mut env = Map::new();
    let Some(names) = request.get("env_names").and_then(Value::as_array) else {
        return env;
    };
    for name in names.iter().filter_map(Value::as_str) {
        if env.len() >= 32 {
            break;
        }
        if !env_name_forwardable(name) {
            continue;
        }
        let Some(value) = lookup(name) else {
            continue;
        };
        if value.len() > 4096 || value.contains('\0') || has_login_in_url(&value) {
            continue;
        }
        env.insert(name.to_string(), Value::String(value));
    }
    env
}

/// The first variable the call names in `local_if_set` that is set here. The
/// API lists there the variables that change what the call's command does and
/// that it never asks the value of: a build tool's own options, another set of
/// dependencies, a search path of this machine. A call that names one that is
/// set is not made, and the command is run here instead; the names are looked
/// up on this machine only, and nothing is sent to decide it. Only plain names
/// count (letters, digits and `_`, at most 64 characters), the first 64 of them.
pub fn set_here(request: &Value, is_set: impl Fn(&str) -> bool) -> Option<String> {
    request
        .get("local_if_set")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 64
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .take(64)
        .find(|name| is_set(name))
        .map(str::to_string)
}

/// Whether `value` holds `scheme://user:password@host`.
pub(crate) fn has_login_in_url(value: &str) -> bool {
    value.split("://").skip(1).any(|rest| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        authority
            .split_once('@')
            .is_some_and(|(login, _)| login.contains(':'))
    })
}

/// How the caller takes what a call produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The service makes the tool's result itself and sends no output as it
    /// goes (`tool_result`).
    ToolResult,
    /// The caller takes the output when the call ends, so the service may hold
    /// it until it has decided the result (`buffered`).
    Buffered,
    /// The caller shows output as it arrives.
    Streamed,
}

/// The `hello` for a call: what the API decided (`request`), what the
/// checkout is (`fields`), the forwarded variables, and how the caller takes
/// the output. Nothing else; the local environment is added by
/// [`with_environment`].
pub fn hello(
    request: &Value,
    fields: Map<String, Value>,
    env: Map<String, Value>,
    delivery: Delivery,
) -> Result<Value, String> {
    let text = |key: &str| {
        request
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the API's request has no {key}"))
    };
    let number = |key: &str| {
        request
            .get(key)
            .filter(|value| value.is_number())
            .cloned()
            .ok_or_else(|| format!("the API's request has no {key}"))
    };
    let mut hello = Map::new();
    hello.insert("type".into(), json!("hello"));
    hello.insert("v".into(), json!(1));
    hello.insert("id".into(), json!(text("id")?));
    hello.insert("repo_key".into(), json!(text("repo_key")?));
    hello.insert("cwd".into(), json!(text("cwd").unwrap_or("")));
    hello.insert("command".into(), json!(text("command")?));
    hello.insert("timeout_s".into(), number("timeout_s")?);
    hello.insert("wait_s".into(), number("wait_s")?);
    if let Some(pipefail) = request.get("pipefail").filter(|value| value.is_boolean()) {
        hello.insert("pipefail".into(), pipefail.clone());
    }
    // The check is asked for anew: no kept answer, though nothing changed since.
    if let Some(fresh) = request.get("fresh").filter(|value| value.is_boolean()) {
        hello.insert("fresh".into(), fresh.clone());
    }
    if let Some(prepare) = request.get("prepare").filter(|value| value.is_boolean()) {
        hello.insert("prepare".into(), prepare.clone());
    }
    if let Some(speculative) = request
        .get("speculative")
        .filter(|value| value.is_boolean())
    {
        hello.insert("speculative".into(), speculative.clone());
    }
    if let Some(languages) = request.get("languages").and_then(Value::as_array) {
        let strings: Vec<Value> = languages
            .iter()
            .filter_map(Value::as_str)
            .map(|lang| Value::String(lang.to_string()))
            .collect();
        hello.insert("languages".into(), Value::Array(strings));
    }
    // What a call asks to take back with its result (`contextstream-mcp run
    // --tests-here`), put in the request by the client itself.
    if let Some(take) = request.get("take").filter(|value| value.is_object()) {
        hello.insert("take".into(), take.clone());
    }
    for (key, value) in fields {
        hello.insert(key, value);
    }
    hello.insert("env".into(), Value::Object(env));
    match delivery {
        Delivery::ToolResult => {
            hello.insert("tool_result".into(), json!(true));
        }
        Delivery::Buffered => {
            hello.insert("buffered".into(), json!(true));
        }
        Delivery::Streamed => {}
    }
    Ok(Value::Object(hello))
}

/// `hello` with the description of the local environment
/// ([`crate::environment::describe`]) added as `environment`.
pub fn with_environment(mut hello: Value, environment: Option<Value>) -> Value {
    if let (Some(environment), Some(fields)) = (environment, hello.as_object_mut()) {
        fields.insert("environment".into(), environment);
    }
    hello
}

/// How long a call may take, as its request declares it.
pub fn deadline_of(request: &Value) -> Duration {
    let seconds = |key: &str| {
        request
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(0.0)
    };
    Duration::from_secs_f64(seconds("timeout_s") + seconds("wait_s").min(3600.0)) + DEADLINE_SLACK
}

/// The client the sockets of this process are opened with, built once: its
/// set-up (the trusted certificates, the resolver) is the same for every call.
/// It keeps no connection for a later request, so every socket still has a
/// connection of its own, as when each call built a client. With the session
/// grant switched off ([`crate::grant_session::ENV_SWITCH`]) every call
/// builds its own, as before.
fn socket_client() -> Result<reqwest::Client, ExchangeError> {
    let builder = || {
        crate::http::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .connect_timeout(CONNECT_TIMEOUT)
    };
    let wire = |e: reqwest::Error| ExchangeError::Wire(e.without_url().to_string());
    if crate::grant_session::off_in_env() {
        return builder().build().map_err(wire);
    }
    static SHARED: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(shared) = SHARED.get() {
        return Ok(shared.clone());
    }
    let built = builder().pool_max_idle_per_host(0).build().map_err(wire)?;
    Ok(SHARED.get_or_init(|| built).clone())
}

/// Open the socket for a call. The call's token goes to `url` only: this
/// client's own credentials never do, and a redirect is never followed.
pub async fn connect(
    url: &str,
    token: &str,
) -> Result<WebSocketStream<reqwest::Upgraded>, ExchangeError> {
    connect_as(url, &format!("Bearer {token}")).await
}

/// [`connect`] with the whole `Authorization` value: a call's token is
/// `Bearer`, a session's grant is `Grant` ([`crate::grant_session`]).
pub async fn connect_as(
    url: &str,
    authorization: &str,
) -> Result<WebSocketStream<reqwest::Upgraded>, ExchangeError> {
    if !stream_url_allowed(url) {
        return Err(ExchangeError::Protocol(
            "the stream is not a wss address".to_string(),
        ));
    }
    let mut http_url =
        reqwest::Url::parse(url).map_err(|e| ExchangeError::Protocol(e.to_string()))?;
    let scheme = if http_url.scheme() == "wss" {
        "https"
    } else {
        "http"
    };
    http_url
        .set_scheme(scheme)
        .map_err(|_| ExchangeError::Protocol("the stream address cannot be used".to_string()))?;
    let http = socket_client()?;
    let mut authorization = reqwest::header::HeaderValue::from_str(authorization)
        .map_err(|_| ExchangeError::Protocol("the call's token cannot be sent".to_string()))?;
    authorization.set_sensitive(true);
    let key = generate_key();
    let request = http
        .get(http_url)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", &key)
        .send();
    let response = match tokio::time::timeout(CONNECT_TIMEOUT, request).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return Err(ExchangeError::Wire(error.without_url().to_string())),
        Err(_) => return Err(ExchangeError::Silent(CONNECT_TIMEOUT)),
    };
    if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        return Err(ExchangeError::Wire(format!(
            "the service answered HTTP {}",
            response.status().as_u16()
        )));
    }
    let expected = derive_accept_key(key.as_bytes());
    let accepted = response
        .headers()
        .get("sec-websocket-accept")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == expected);
    if !accepted {
        return Err(ExchangeError::Protocol(
            "the upgrade answer did not match".to_string(),
        ));
    }
    let upgraded = response
        .upgrade()
        .await
        .map_err(|e| ExchangeError::Wire(e.without_url().to_string()))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(FRAME_MAX + 1024))
        .max_frame_size(Some(FRAME_MAX + 1024));
    Ok(WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(config)).await)
}

/// A new key for one run: `r-` and 32 hex digits, 128 random bits (drawn from
/// two random UUIDs). It names nothing: not the account, the machine, the
/// repository or the command.
pub fn run_key() -> String {
    let mut seed = Sha256::new();
    seed.update(uuid::Uuid::new_v4().as_bytes());
    seed.update(uuid::Uuid::new_v4().as_bytes());
    format!("r-{}", hex::encode(&seed.finalize()[..16]))
}

/// `hello` with the run's key as `run_key` and, for a call that comes back
/// for a run whose stream broke, the bytes this client holds of the run's
/// frames as `have`. A service that knows neither field ignores both.
pub fn with_run_key(mut hello: Value, key: &str, have: Option<u64>) -> Value {
    if let Some(fields) = hello.as_object_mut() {
        fields.insert("run_key".into(), json!(key));
        if let Some(have) = have {
            fields.insert("have".into(), json!(have));
        }
    }
    hello
}

/// How a call's stream ended when it ended before a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEnd {
    /// How far into the call it was.
    pub after: Duration,
    /// The code of the service's closing frame; `None` when the connection
    /// ended with no closing exchange.
    pub close_code: Option<u16>,
    /// The service's closing word, when it gave one.
    pub close_reason: Option<String>,
    /// What failed, when the connection failed rather than ended.
    pub error: Option<String>,
}

impl StreamEnd {
    /// One clause for the person: which way the stream ended, and when.
    pub fn words(&self) -> String {
        let seconds = self.after.as_secs();
        match (self.close_code, &self.close_reason, &self.error) {
            (Some(code), Some(reason), _) => format!(
                "the service closed the stream {seconds} s into the call with close code {code}, \"{reason}\""
            ),
            (Some(code), None, _) => {
                format!("the service closed the stream {seconds} s into the call with close code {code}")
            }
            (None, _, Some(error)) => {
                format!("the stream failed {seconds} s into the call: {error}")
            }
            (None, _, None) => {
                format!("the stream was cut {seconds} s into the call, with no closing exchange")
            }
        }
    }
}

/// The word that a run is to stop, from whoever waits on it (the person's
/// Ctrl-C, a caller that gives up). It stays set once given.
#[derive(Debug, Clone)]
pub struct Stop(watch::Receiver<bool>);

/// The giving end of a [`Stop`]. Any of its clones gives it.
#[derive(Debug, Clone)]
pub struct Stopper(watch::Sender<bool>);

/// A [`Stop`] and the [`Stopper`] that sets it.
pub fn stop_switch() -> (Stopper, Stop) {
    let (sender, receiver) = watch::channel(false);
    (Stopper(sender), Stop(receiver))
}

impl Stopper {
    /// Say that the run is to stop.
    pub fn stop(&self) {
        self.0.send_replace(true);
    }
}

impl Stop {
    /// A stop that is never given.
    pub fn never() -> Self {
        stop_switch().1
    }

    /// Whether the stop was given.
    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }

    /// Returns once the stop is given; never when it cannot be any more.
    pub async fn given(&mut self) {
        if self.0.wait_for(|set| *set).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Where whoever takes the files a call sends back (`take`) says how much of
/// them it has taken: the payload bytes of the call's `A` frames, all files of
/// the call together, as they travelled. The service is told each count
/// ([`Run::acknowledge`]) and sends no further than one window past the last.
/// A count is what has left the caller's hands for good, never what has only
/// arrived: a caller that is behind then holds the service back.
#[derive(Debug, Clone)]
pub struct Acknowledger(UnboundedSender<(u64, bool)>);

/// The other end of an [`Acknowledger`], for the run whose calls tell the
/// service ([`Run::acknowledge`]).
#[derive(Debug, Clone)]
pub struct Acknowledged(Arc<Mutex<Heard>>);

/// What the calls of a run have heard from its [`Acknowledger`].
#[derive(Debug)]
struct Heard {
    said: UnboundedReceiver<(u64, bool)>,
    /// The largest count any call of the run took from the caller, whether or not the service
    /// had it: the call that comes back for the run says it again first.
    last: u64,
}

/// An [`Acknowledger`] and the [`Acknowledged`] that hears it.
pub fn acknowledgements() -> (Acknowledger, Acknowledged) {
    let (sender, receiver) = unbounded_channel();
    (
        Acknowledger(sender),
        Acknowledged(Arc::new(Mutex::new(Heard {
            said: receiver,
            last: 0,
        }))),
    )
}

impl Acknowledger {
    /// `received` bytes have been taken so far.
    pub fn taken(&self, received: u64) {
        // A run that is over hears nothing more, and needs nothing more.
        let _ = self.0.send((received, false));
    }

    /// The same at the end of a file (its `artifact_end` frame): the service
    /// is told once more, even when the count is the one it was told last.
    pub fn taken_at_end(&self, received: u64) {
        let _ = self.0.send((received, true));
    }
}

impl Acknowledged {
    /// What was said next: the bytes taken so far, and whether that was said
    /// at the end of a file. `None` once nobody is left to say more.
    pub async fn next(&self) -> Option<(u64, bool)> {
        let mut heard = self.0.lock().await;
        let next = heard.said.recv().await;
        // Noted as it is taken, before anything waits: a call that ends from here on has
        // not lost it.
        if let Some((received, _)) = next {
            heard.last = heard.last.max(received);
        }
        next
    }

    /// The largest count any call of the run has taken so far (0 before the first).
    async fn last(&self) -> u64 {
        self.0.lock().await.last
    }
}

/// One run, across the calls that carry it: its key, how many bytes of the
/// service's frames this client holds, how the last call's stream ended, and
/// the word that stops it.
#[derive(Debug)]
pub struct Run {
    key: String,
    have: u64,
    kept: bool,
    joining: bool,
    joined: bool,
    end: Option<StreamEnd>,
    stop: Stop,
    acknowledged: Option<Acknowledged>,
}

impl Run {
    /// A run with a new key ([`run_key`]), stopped when `stop` is given.
    pub fn new(stop: Stop) -> Self {
        Self {
            key: run_key(),
            have: 0,
            kept: false,
            joining: false,
            joined: false,
            end: None,
            stop,
            acknowledged: None,
        }
    }

    /// Have every call of this run tell the service what `acknowledged`
    /// hears was taken of the files it sends back, as it hears it.
    pub fn acknowledge(&mut self, acknowledged: Acknowledged) {
        self.acknowledged = Some(acknowledged);
    }

    /// The key every hello of this run carries.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The bytes of the run's frames this client holds: five and the payload
    /// for every frame it took whole. The `joined` frame is not one of the
    /// run's, and bytes of a frame the break cut short are not held.
    pub fn have(&self) -> u64 {
        self.have
    }

    /// Whether the service said it keeps this run when its stream breaks.
    pub fn kept(&self) -> bool {
        self.kept
    }

    /// Whether the last call was given the run it came back for.
    pub fn joined(&self) -> bool {
        self.joined
    }

    /// How the last call's stream ended, when it was open and ended before a
    /// result.
    pub fn end(&self) -> Option<&StreamEnd> {
        self.end.as_ref()
    }

    /// The next call comes back for this run: its hello says what is held.
    pub fn join_next(&mut self) {
        self.joining = true;
        self.joined = false;
        self.end = None;
    }
}

type Sink<S> = SplitSink<WebSocketStream<S>, Message>;

/// Send one frame, as messages of at most [`MESSAGE_MAX`]. The sink stays
/// locked for the whole frame, so two frames never interleave.
async fn send_frame<S>(sink: &Mutex<Sink<S>>, kind: u8, payload: &[u8]) -> Result<(), ExchangeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let frame = encode_frame(kind, payload);
    let mut sink = sink.lock().await;
    for piece in frame.chunks(MESSAGE_MAX) {
        sink.send(Message::binary(piece.to_vec()))
            .await
            .map_err(|e| ExchangeError::Wire(e.to_string()))?;
    }
    Ok(())
}

/// Tell the service what the caller says it has taken of the files the call
/// sends back, as it says so: a `take_ack` frame for each count larger than
/// the last, and one for each count said at the end of a file. The sink is
/// locked for one frame at a time, and never while the caller's next word is
/// waited for: the frames the reader sends itself wait for one of these at
/// most.
///
/// A call that comes back for the run first says again the last count the
/// run took from the caller. The call before may have sent it on a socket
/// that broke under it, or ended before it sent it, and a caller that has
/// taken all it was sent says nothing new: the service, whose window that
/// count opens, would wait for it until its own wait ran out. A count it had
/// already changes nothing there.
async fn send_acknowledgements<S>(
    sink: &Mutex<Sink<S>>,
    acknowledged: &Acknowledged,
) -> Result<(), ExchangeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let mut said = acknowledged.last().await;
    if said > 0 {
        let frame = json!({"type": "take_ack", "received": said});
        send_frame(sink, b'J', frame.to_string().as_bytes()).await?;
    }
    while let Some((received, at_end)) = acknowledged.next().await {
        if received <= said && !at_end {
            continue;
        }
        said = said.max(received);
        let frame = json!({"type": "take_ack", "received": said});
        send_frame(sink, b'J', frame.to_string().as_bytes()).await?;
    }
    Ok(())
}

/// Aborts its task when dropped, so a call that is given up on stops sending.
struct AbortOnDrop(tokio::task::JoinHandle<Result<(), ExchangeError>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run one call on `ws`: send the hello and the pack of the changes, answer
/// what the service asks for of the checkout, report what it says on the way
/// through `events`, and return its `result` frame. The call is over by
/// `deadline`; the service gets [`FIRST_FRAME_WAIT`] to say its first word.
pub async fn exchange<S>(
    ws: WebSocketStream<S>,
    hello: &Value,
    snapshot: &CheckoutSnapshot,
    deadline: Duration,
    events: UnboundedSender<Event>,
) -> Result<Value, ExchangeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let first_pack = snapshot
        .initial_pack()
        .await
        .map_err(|e| ExchangeError::Snapshot(e.to_string()))?;
    exchange_with_pack(ws, hello, first_pack, snapshot, deadline, events).await
}

/// [`exchange`] with the pack of the changes already built, for a caller that
/// builds it while the socket is being opened.
pub async fn exchange_with_pack<S>(
    ws: WebSocketStream<S>,
    hello: &Value,
    first_pack: Vec<u8>,
    snapshot: &CheckoutSnapshot,
    deadline: Duration,
    events: UnboundedSender<Event>,
) -> Result<Value, ExchangeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    exchange_frames(ws, hello, first_pack, snapshot, deadline, events, None).await
}

/// [`exchange_with_pack`] for a run with a key. The hello carries the run's
/// key, and what is held of the run when the call comes back for it
/// ([`Run::join_next`]). `run` then holds what this call took of the run's
/// frames and how its stream ended. When the run's [`Stop`] is given the
/// socket is closed with a closing frame, as it is when the call ends here
/// for any reason but the stream's own end, so the service never keeps a run
/// nobody will come back for. A run that acknowledges what it takes
/// ([`Run::acknowledge`]) sends its `take_ack` frames on the same socket from
/// the task that sent the hello and the pack, so the service's frames are
/// read meanwhile.
///
/// A call that comes back is answered `{"joined": true}` before anything of
/// the run. If it is answered anything else the service no longer has the
/// run: the socket is closed and the error is [`ExchangeError::NotJoined`].
/// A call that was turned away for now, with nothing run
/// ([`turned_away_for_now`]), says nothing of the run: that error is
/// [`ExchangeError::NotReached`].
pub async fn exchange_run<S>(
    ws: WebSocketStream<S>,
    hello: &Value,
    first_pack: Vec<u8>,
    snapshot: &CheckoutSnapshot,
    deadline: Duration,
    events: UnboundedSender<Event>,
    run: &mut Run,
) -> Result<Value, ExchangeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let hello = with_run_key(hello.clone(), &run.key, run.joining.then_some(run.have));
    run.joined = false;
    run.end = None;
    exchange_frames(
        ws,
        &hello,
        first_pack,
        snapshot,
        deadline,
        events,
        Some(run),
    )
    .await
}

/// Closes the socket with a closing frame if the call is dropped while its
/// stream is open (a caller that gave up on it), so the service is not left
/// keeping the run.
struct CloseOnDrop<S>(Option<Arc<Mutex<Sink<S>>>>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static;

impl<S> Drop for CloseOnDrop<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn drop(&mut self) {
        let Some(sink) = self.0.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { send_close(&sink).await });
        }
    }
}

/// Send the closing frame of a call that ends here: a normal close, which
/// the service reads as "stopped", never as a stream that broke.
async fn send_close<S>(sink: &Mutex<Sink<S>>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let _ = tokio::time::timeout(CLOSE_WAIT, async {
        let mut sink = sink.lock().await;
        let frame = CloseFrame {
            code: CloseCode::Normal,
            reason: "stopped".into(),
        };
        let _ = sink.send(Message::Close(Some(frame))).await;
        let _ = sink.close().await;
    })
    .await;
}

/// Whether an `info` frame is the gateway's own and not one of the run's: it
/// is sent before the run's first frame and is not among the bytes the
/// service counts.
fn gateways_own(frame: &Value) -> bool {
    frame.get("gateway_timings_ms").is_some()
}

/// Whether this is the answer of a call that could not be taken now: a result
/// with nothing run and exit 75, "try again later". For a call that came back
/// for its run it is the gateway's word that the machine's door did not open
/// (502, 503, 504), not the machine's word that the run is gone: a machine
/// that no longer has the run begins it again, and never says this first.
fn turned_away_for_now(frame: &Value) -> bool {
    frame.get("type").and_then(Value::as_str) == Some("result")
        && frame.get("ran") == Some(&json!(false))
        && frame.get("exit") == Some(&json!(75))
}

/// Why a call that came back for its run was answered with something else.
fn not_joined_reason(kind: u8, payload: &[u8]) -> String {
    let frame = (kind == b'J')
        .then(|| serde_json::from_slice::<Value>(payload).ok())
        .flatten()
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("result"));
    frame
        .and_then(|frame| {
            ["refused", "reason", "detail", "refused_code"]
                .into_iter()
                .find_map(|key| {
                    frame
                        .get(key)
                        .and_then(Value::as_str)
                        .and_then(display_text)
                })
        })
        .map(|words| decline_explanation(&words).to_string())
        .unwrap_or_else(|| "the service no longer had it".to_string())
}

async fn exchange_frames<S>(
    ws: WebSocketStream<S>,
    hello: &Value,
    first_pack: Vec<u8>,
    snapshot: &CheckoutSnapshot,
    deadline: Duration,
    events: UnboundedSender<Event>,
    mut run: Option<&mut Run>,
) -> Result<Value, ExchangeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let hello_bytes =
        serde_json::to_vec(hello).map_err(|e| ExchangeError::Protocol(e.to_string()))?;
    let (sink, mut stream) = ws.split();
    let sink = Arc::new(Mutex::new(sink));
    let acknowledged = run.as_ref().and_then(|run| run.acknowledged.clone());
    let _sender = AbortOnDrop(tokio::spawn({
        let sink = sink.clone();
        async move {
            send_frame(&sink, b'J', &hello_bytes).await?;
            send_frame(&sink, b'D', &first_pack).await?;
            // From here to the call's end: what the caller takes of the files that come back.
            match acknowledged {
                Some(acknowledged) => send_acknowledgements(&sink, &acknowledged).await,
                None => Ok(()),
            }
        }
    }));
    let mut open = CloseOnDrop(run.is_some().then(|| sink.clone()));

    let started = Instant::now();
    let outcome = read_frames(&sink, &mut stream, snapshot, deadline, &events, &mut run).await;
    // From here the socket is closed below, or its stream is over: the guard has nothing to do.
    open.0 = None;
    let Some(run) = run else {
        return outcome.map_err(|(error, _)| error);
    };
    match outcome {
        Ok(frame) => Ok(frame),
        Err((error, ended)) => {
            match ended {
                // The stream ended by itself: this is what the next call comes back from.
                Some(mut end) => {
                    end.after = started.elapsed();
                    run.end = Some(end);
                }
                // The call ends here with its stream open (stopped, past its limits, a frame
                // this client cannot use, a run that was not there to join): the service is
                // told with a closing frame, and given a moment to answer it.
                None => {
                    send_close(&sink).await;
                    let _ = tokio::time::timeout(CLOSE_WAIT, async {
                        while let Some(Ok(_)) = stream.next().await {}
                    })
                    .await;
                }
            }
            Err(error)
        }
    }
}

/// Read a call's frames to its result. The error carries how the stream
/// ended when it ended by itself; `None` there means it is still open.
async fn read_frames<S>(
    sink: &Arc<Mutex<Sink<S>>>,
    stream: &mut futures::stream::SplitStream<WebSocketStream<S>>,
    snapshot: &CheckoutSnapshot,
    deadline: Duration,
    events: &UnboundedSender<Event>,
    run: &mut Option<&mut Run>,
) -> Result<Value, (ExchangeError, Option<StreamEnd>)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let open = |error: ExchangeError| -> (ExchangeError, Option<StreamEnd>) { (error, None) };
    // `closing` is the service's closing frame, when the stream ended with one. A closing
    // frame that names no code is 1005, as everywhere.
    let ended = |closing: Option<Option<CloseFrame>>| StreamEnd {
        after: Duration::ZERO,
        close_code: closing
            .as_ref()
            .map(|frame| frame.as_ref().map_or(1005, |frame| u16::from(frame.code))),
        close_reason: closing.as_ref().and_then(Option::as_ref).and_then(|frame| {
            display_text(frame.reason.as_str()).map(|text| text.chars().take(60).collect())
        }),
        error: None,
    };
    // A call that comes back for its run is answered `joined` before anything of the run.
    let mut awaiting_join = run.as_ref().is_some_and(|run| run.joining);
    let started = Instant::now();
    let mut heard = false;
    let mut buffer = FrameBuffer::default();
    loop {
        let left = deadline
            .checked_sub(started.elapsed())
            .filter(|left| !left.is_zero())
            .ok_or(open(ExchangeError::Deadline))?;
        let wait = if heard {
            left
        } else {
            left.min(FIRST_FRAME_WAIT)
        };
        let next = tokio::time::timeout(wait, stream.next());
        let next = match run.as_mut() {
            Some(run) => tokio::select! {
                biased;
                () = run.stop.given() => return Err(open(ExchangeError::Stopped)),
                next = next => next,
            },
            None => next.await,
        };
        let message = match next {
            Err(_) if heard => return Err(open(ExchangeError::Deadline)),
            Err(_) => return Err(open(ExchangeError::Silent(FIRST_FRAME_WAIT))),
            // A connection that is closed, or dropped without the closing exchange, is over.
            Ok(None)
            | Ok(Some(Err(
                WsError::ConnectionClosed
                | WsError::AlreadyClosed
                | WsError::Io(_)
                | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake),
            ))) => return Err((ExchangeError::Ended, Some(ended(None)))),
            Ok(Some(Err(error))) => {
                let text = error.to_string();
                let end = StreamEnd {
                    error: display_text(&text),
                    ..ended(None)
                };
                return Err((ExchangeError::Wire(text), Some(end)));
            }
            Ok(Some(Ok(message))) => message,
        };
        match message {
            Message::Binary(bytes) => buffer.push(&bytes),
            Message::Close(close) => return Err((ExchangeError::Ended, Some(ended(Some(close))))),
            _ => continue,
        }
        while let Some((kind, payload)) = buffer.next_frame().map_err(open)? {
            heard = true;
            let message: Option<Value> = match kind {
                b'J' => Some(serde_json::from_slice(&payload).map_err(|_| {
                    open(ExchangeError::Protocol(
                        "a frame that is not JSON".to_string(),
                    ))
                })?),
                _ => None,
            };
            let info = message
                .as_ref()
                .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("info"));
            if let Some(run) = run.as_mut() {
                let own = info.is_some_and(gateways_own);
                let joined = info.is_some_and(|frame| frame.get("joined") == Some(&json!(true)));
                if awaiting_join && !own {
                    if !joined {
                        let why = not_joined_reason(kind, &payload);
                        return Err(open(if message.as_ref().is_some_and(turned_away_for_now) {
                            ExchangeError::NotReached(why)
                        } else {
                            ExchangeError::NotJoined(why)
                        }));
                    }
                    let from = info
                        .and_then(|frame| frame.get("have"))
                        .and_then(Value::as_u64);
                    if from.is_some_and(|from| from != run.have) {
                        return Err(open(ExchangeError::Protocol(
                            "the run was joined at another place than this client holds"
                                .to_string(),
                        )));
                    }
                    awaiting_join = false;
                    run.joined = true;
                }
                if !own && !joined {
                    run.have += 5 + payload.len() as u64;
                }
                if info.is_some_and(|frame| frame.get("kept") == Some(&json!(true))) {
                    run.kept = true;
                }
            }
            match kind {
                b'O' => {
                    let _ = events.send(Event::Output(payload));
                }
                b'J' => {
                    let Some(message) = message else {
                        continue;
                    };
                    match message.get("type").and_then(Value::as_str) {
                        Some("need") => {
                            let data = snapshot
                                .answer_need(&message)
                                .await
                                .map_err(|e| open(ExchangeError::Snapshot(e.to_string())))?;
                            send_frame(sink, b'D', &data).await.map_err(open)?;
                        }
                        Some("info") => {
                            let event = stage_progress_from_info(&message)
                                .or_else(|| tree_at_from_info(&message).map(Event::TreeAt))
                                .or_else(|| said_for_the_person(&message).map(Event::Info))
                                .unwrap_or(Event::Heartbeat);
                            let _ = events.send(event);
                        }
                        Some("artifact" | "artifact_end") => {
                            let _ = events.send(Event::Artifact(message.clone()));
                        }
                        Some("result") => {
                            // Closing is a courtesy; the call is done either way.
                            let _ = tokio::time::timeout(CLOSE_WAIT, async {
                                sink.lock().await.close().await
                            })
                            .await;
                            return Ok(message);
                        }
                        _ => {}
                    }
                }
                // A piece of a file the service sends back: the caller asked for it.
                b'A' => {
                    let _ = events.send(Event::ArtifactData(payload));
                }
                // Frame types from a newer service are not needed here.
                _ => {}
            }
        }
    }
}

#[cfg(test)]
#[path = "frames_tests.rs"]
mod tests;

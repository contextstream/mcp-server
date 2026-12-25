//! A session grant, and the session its calls run on.
//!
//! A hosted call asks the API for a one-call token, and the service asks the
//! API again before it runs the call. A grant is the API's answer for a whole
//! session, signed once (`POST /mcp/hosted-tools/grant`): the service checks
//! it by itself, so a call under a grant waits for neither.
//!
//! The grant opens one socket (`/v2/session`, `Authorization: Grant mcg1...`)
//! that is kept for the workspace, and each call is a stream on it. A record
//! is one binary message: a kind byte, the stream's number and the payload's
//! length (four bytes each, big-endian), then the payload. `OPEN` carries the
//! first bytes of a call's frames ([`crate::frames`]) and `DATA` the rest,
//! either way; `END` from the service ends the stream, and with the one byte
//! `1` also the socket; `CREDIT` returns what was taken of a window of 8 MiB
//! each way; `CANCEL` stops a stream from here.
//!
//! [`Sessions::open`] gives a call a socket of its own to exchange its frames
//! on ([`crate::frames::exchange_run`]), carried by the session, so a call
//! reads and writes what it would on a socket opened for it alone.
//!
//! What ends a session, and what follows here. The service's rule is that an
//! `OPEN` it was sent is never sent again unless it said itself that it ran
//! nothing:
//! - the service closes a session idle for a minute, or retires it (`END`
//!   `1`): the next call opens a new one;
//! - close 4002, the grant is over (expired, or its budget spent). The
//!   service sends it between calls only, so a call that met it with nothing
//!   back ran nothing ([`Unmade::Over`]);
//! - close 1008, the grant was refused ([`Unmade::Refused`]); a refusal of
//!   the call's hello that leaves the session open ([`Unmade::Declined`]); a
//!   session that did not open ([`Unmade::NotOpened`]) or closed before the
//!   `OPEN` was sent ([`Unmade::Unsent`]). In each the call ran nothing, and
//!   is made once as every call was before, with a token of its own;
//! - any other close, or anything this client does not expect, once the
//!   `OPEN` was sent: the call may have run. It is not made again, and ends
//!   as a call on a socket of its own ends when its socket closes that way.
//!
//! After a session that was refused, did not open, or ended in any way but
//! with its stream's own end or 4002, the workspace's calls are made as
//! before for ten minutes ([`Grants::failed`]).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use futures::stream::SplitSink;
use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::DuplexStream;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::frames;
use crate::grant_store::{self, Store};

/// Set to `off` to make every hosted call as before: a token for each call,
/// a socket for each call, and no grant asked for.
pub const ENV_SWITCH: &str = "CONTEXTSTREAM_SESSION_GRANT";

/// Whether the value of [`ENV_SWITCH`] turns the session grant off.
pub fn off_by(value: Option<&str>) -> bool {
    crate::command_hints::switched_off(value)
}

/// Whether [`ENV_SWITCH`] turns the session grant off in this process.
pub fn off_in_env() -> bool {
    off_by(std::env::var(ENV_SWITCH).ok().as_deref())
}

/// What every grant starts with.
pub const TOKEN_PREFIX: &str = "mcg1.";
/// The most a grant is long.
const TOKEN_MAX: usize = 4096;
/// The most seconds a grant has left: the API issues one for five minutes,
/// and the service takes none that lasts over ten.
pub const LIFE_MAX_S: u64 = 600;
/// The close code of a session whose grant is over.
pub const GRANT_OVER: u16 = 4002;
/// The close code of a session whose grant was refused.
pub const GRANT_REFUSED: u16 = 1008;

/// A grant is asked for again once it has less than this many seconds
/// left: behind the call that uses it where the process stays (the MCP
/// server), and beside a call made as before where the process ends with
/// its call (`contextstream-mcp run`), which does not use it then.
pub const REFRESH_UNDER_S: u64 = 60;
/// A grant with less than this many seconds left is not used by a process
/// that stays: its call would meet its end.
pub const USABLE_OVER_S: u64 = 5;
/// How long a workspace that was told it has no grant (or whose session did
/// not work) is not asked for one again.
const OFF_FOR: Duration = Duration::from_secs(grant_store::OFF_FOR_S);
/// How long a workspace for which the API had no grant for now (no credit,
/// too many calls, a failure) is not asked for one again.
const LATER_FOR: Duration = Duration::from_secs(grant_store::LATER_FOR_S);
/// The most workspaces grants and sessions are held for.
const HELD_MAX: usize = 64;

const OPEN: u8 = 1;
const DATA: u8 = 2;
const CANCEL: u8 = 3;
const END: u8 = 4;
const CREDIT: u8 = 5;
/// What may be sent on a stream, each way, before the other side returns
/// some of it.
const WINDOW: usize = 8 << 20;
/// The most payload one record carries, so that its message is no larger
/// than one of a call's own ([`frames::MESSAGE_MAX`]).
const RECORD_MAX: usize = frames::MESSAGE_MAX - 9;
/// The service is told what was taken of its window once this much was.
const CREDIT_EVERY: usize = 256 << 10;
/// The service closes a session idle for a minute; one idle this long is
/// not used again.
const IDLE_MAX: Duration = Duration::from_secs(50);
/// The service retires a session at fifteen minutes.
const AGE_MAX: Duration = Duration::from_secs(15 * 60 - 5);
/// How long a session is given to open. Past it the call is made as before.
const CONNECT_WAIT: Duration = Duration::from_secs(3);
/// How long the stream's end is waited for after the call's result.
const END_WAIT: Duration = Duration::from_secs(4);
/// How long it is waited for after a call that is given up on.
const CANCEL_WAIT: Duration = Duration::from_secs(2);
/// How long the closing frame is waited for after an `END` that retires.
const RETIRE_WAIT: Duration = Duration::from_secs(1);

/// Whether `token` is a session grant, not a call's token.
pub fn is_grant(token: &str) -> bool {
    token.starts_with(TOKEN_PREFIX)
}

/// The API's answer for a session.
#[derive(Clone, PartialEq, Eq)]
pub struct Grant {
    /// `mcg1.<payload>.<signature>`, read by the service only.
    pub token: String,
    /// When it ends, in Unix seconds.
    pub exp: u64,
    /// The session's address.
    pub url: String,
}

/// The grant in the API's answer, when it is one this client can use: a
/// grant by its form, an end, and an address a call may go to
/// ([`frames::stream_url_allowed`]).
pub fn grant_of(data: &Value) -> Option<Grant> {
    let token = data.get("grant").and_then(Value::as_str)?;
    let url = data.get("url").and_then(Value::as_str)?;
    let exp = data.get("exp").and_then(Value::as_u64)?;
    let grant = Grant {
        token: token.to_string(),
        exp,
        url: url.to_string(),
    };
    grant.usable().then_some(grant)
}

impl Grant {
    /// Whether this is a grant by its form, for an address a call may go to,
    /// that ends no later than a grant the API issues can ([`LIFE_MAX_S`]).
    pub fn usable(&self) -> bool {
        is_grant(&self.token)
            && self.token.len() <= TOKEN_MAX
            && frames::stream_url_allowed(&self.url)
            && self.exp <= unix_now() + LIFE_MAX_S
    }

    /// Whether the grant's session is at the service `url` is at: the same
    /// scheme, host and port. A grant is used only for the service the API
    /// names for the workspace's calls.
    pub fn at_the_service_of(&self, url: &str) -> bool {
        let place = |url: &str| {
            let url = reqwest::Url::parse(url).ok()?;
            let host = url.host_str()?.to_ascii_lowercase();
            Some((url.scheme().to_string(), host, url.port_or_known_default()))
        };
        place(&self.url).is_some_and(|session| Some(session) == place(url))
    }
}

/// A grant's token opens a session for its account: it is never shown whole.
impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("token", &format_args!("{TOKEN_PREFIX}…"))
            .field("exp", &self.exp)
            .field("url", &self.url)
            .finish()
    }
}

/// Why there is no grant for a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoGrant {
    /// Grants are not enabled for the caller: not asked again for a while.
    Off,
    /// None this time (no credit, too many calls, an API that did not
    /// answer): the call is made as before, which says so in its own words,
    /// and nobody asks again for a minute.
    NotNow,
}

/// How a grant is asked for.
pub type Fetch = Arc<dyn Fn() -> BoxFuture<'static, Result<Grant, NoGrant>> + Send + Sync>;

#[derive(Default)]
struct Held {
    grant: Option<Grant>,
    off_since: Option<Instant>,
    /// When the API had no grant for now.
    later_since: Option<Instant>,
    /// An ask for this workspace's grant is on its way.
    asking: bool,
}

/// An ask behind a call, on its way: counted, and noted for its workspace,
/// until it has its answer or its task is given up on.
struct Asking {
    grants: Arc<Grants>,
    key: String,
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.grants.asking.fetch_sub(1, Ordering::SeqCst);
        if let Some(entry) = self.grants.held().get_mut(&self.key) {
            entry.asking = false;
        }
    }
}

/// What is on hand for a workspace, without asking the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holding {
    /// A grant with more left than was asked for.
    Grant(Grant),
    /// The API has no grant for the caller, or the last one did not work
    /// (said less than ten minutes ago), or the API had none for now (less
    /// than a minute ago): nothing to use, and nothing to ask for.
    Off,
    /// Neither.
    Nothing,
}

/// The grants of this process, one for each workspace, and behind them the
/// ones kept on disk ([`Store`]), which every process of the user shares.
#[derive(Default)]
pub struct Grants {
    held: Mutex<HashMap<String, Held>>,
    store: Option<Store>,
    /// How many asks are on their way.
    asking: AtomicUsize,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

impl Grants {
    /// The grants every call of this process shares, kept in the user's
    /// store as well.
    pub fn global() -> Arc<Self> {
        static GRANTS: OnceLock<Arc<Grants>> = OnceLock::new();
        GRANTS
            .get_or_init(|| Arc::new(Self::kept_in(Store::user())))
            .clone()
    }

    /// Grants kept in `store` as well as in this process.
    pub fn kept_in(store: Option<Store>) -> Self {
        Self {
            store,
            ..Default::default()
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<String, Held>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many asks behind a call are on their way.
    pub fn asking(&self) -> usize {
        self.asking.load(Ordering::SeqCst)
    }

    /// What is on hand for `key`, without asking: a grant with more than
    /// `least_s` seconds left, or the note that there is none. What this
    /// process holds is looked at first, then what is kept on disk.
    pub fn holding(&self, key: &str, least_s: u64) -> Holding {
        let now = unix_now();
        if let Some(entry) = self.held().get(key) {
            if entry.off_since.is_some_and(|at| at.elapsed() < OFF_FOR) {
                return Holding::Off;
            }
            if let Some(grant) = entry.grant.as_ref().filter(|g| g.exp > now + least_s) {
                return Holding::Grant(grant.clone());
            }
            if entry.later_since.is_some_and(|at| at.elapsed() < LATER_FOR) {
                return Holding::Off;
            }
        }
        match self.store.as_ref().and_then(|store| store.grant(key)) {
            Some(grant_store::Kept::Off) => Holding::Off,
            Some(grant_store::Kept::Grant(grant)) if grant.exp > now + least_s => {
                // Held here from now on, so that its end is known by its token.
                self.entry(key, |entry| entry.grant = Some(grant.clone()));
                Holding::Grant(grant)
            }
            _ => Holding::Nothing,
        }
    }

    fn entry(&self, key: &str, change: impl FnOnce(&mut Held)) {
        let mut held = self.held();
        if held.len() >= HELD_MAX && !held.contains_key(key) {
            held.clear();
        }
        change(held.entry(key.to_string()).or_default());
    }

    /// Ask for the grant of `key` and keep the answer, here and on disk.
    pub async fn ask(&self, key: &str, fetch: Fetch) -> Result<Grant, NoGrant> {
        let fetched = fetch().await;
        self.fetched(key, &fetched);
        fetched
    }

    /// [`Grants::ask`] on a task of its own, which nobody waits for. One ask
    /// for a workspace is on its way at a time.
    pub fn ask_behind(self: &Arc<Self>, key: &str, fetch: Fetch) {
        let mut already = false;
        self.entry(key, |entry| {
            already = entry.asking;
            entry.asking = true;
        });
        if already {
            return;
        }
        self.asking.fetch_add(1, Ordering::SeqCst);
        let asking = Asking {
            grants: self.clone(),
            key: key.to_string(),
        };
        tokio::spawn(async move {
            let _ = asking.grants.ask(&asking.key, fetch).await;
        });
    }

    fn fetched(&self, key: &str, fetched: &Result<Grant, NoGrant>) {
        self.entry(key, |entry| {
            entry.asking = false;
            match fetched {
                Ok(grant) => {
                    entry.grant = Some(grant.clone());
                    entry.off_since = None;
                }
                Err(NoGrant::Off) => {
                    entry.grant = None;
                    entry.off_since = Some(Instant::now());
                }
                // The one held, if any, is used until it ends; nobody asks again for a minute.
                Err(NoGrant::NotNow) => entry.later_since = Some(Instant::now()),
            }
        });
        if let Some(store) = &self.store {
            match fetched {
                Ok(grant) => {
                    store.keep_grant(key, grant);
                }
                Err(NoGrant::Off) => {
                    store.keep_off(key);
                }
                Err(NoGrant::NotNow) => {
                    store.keep_later(key);
                }
            }
        }
    }

    /// The workspaces this process holds `token` for, with the grant taken
    /// from each.
    fn dropped(&self, token: &str, off: bool) -> Vec<String> {
        let mut keys = Vec::new();
        for (key, entry) in self.held().iter_mut() {
            if entry.grant.as_ref().is_some_and(|held| held.token == token) {
                entry.grant = None;
                if off {
                    entry.off_since = Some(Instant::now());
                }
                keys.push(key.clone());
            }
        }
        keys
    }

    /// `token` is over (the service closed its session with 4002): it is
    /// dropped here and on disk, and the next call asks for a new grant.
    pub fn over(&self, token: &str) {
        for key in self.dropped(token, false) {
            if let Some(store) = &self.store {
                store.forget_grant(&key, token);
            }
        }
    }

    /// `token` did not work (refused with 1008, a session that did not open
    /// or did what this client does not expect): it is dropped, and its
    /// workspace's calls are made as before for a while, in every process.
    pub fn failed(&self, token: &str) {
        for key in self.dropped(token, true) {
            if let Some(store) = &self.store {
                store.keep_off(&key);
            }
        }
    }
}

/// Why a session did not carry a call. In every case the service ran nothing
/// of the call, by its own word or because the call's `OPEN` was never sent,
/// so the call is made once as every call was before. A call whose `OPEN`
/// was sent and that the service said nothing of is never one of these: it
/// may have run, and is not sent again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unmade {
    /// The grant is over (close 4002): the service sends that between calls
    /// only.
    #[error("its grant is over")]
    Over,
    /// The service does not take the grant (close 1008).
    #[error("its grant was refused")]
    Refused,
    /// The service refused the call's hello (a result that ran nothing, with
    /// exit 2) and left the session open.
    #[error("the service did not take the call")]
    Declined,
    /// No session could be opened with the grant.
    #[error("it did not open: {0}")]
    NotOpened(String),
    /// The session closed, or did what this client does not expect of one,
    /// before the call's `OPEN` was sent.
    #[error("it closed before the call was sent")]
    Unsent,
}

/// How a call's stream on a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallEnd {
    /// The service ended the stream, or the call was over and its end was
    /// not waited for any longer.
    Ended,
    /// The session was closed with 4002: the grant is over.
    Over,
    /// The session was closed with 1008: the grant was refused.
    Refused,
    /// The session's socket closed or failed under the call.
    Closed,
    /// The session did what this client does not expect.
    Surprise(String),
}

type Socket = WebSocketStream<reqwest::Upgraded>;

/// A session's socket between two calls.
struct Kept {
    ws: Socket,
    token: String,
    /// The number of the last stream opened on it.
    last: u32,
    opened: Instant,
    idle_since: Instant,
}

/// The sessions of this process: one kept for each workspace.
#[derive(Default)]
pub struct Sessions {
    kept: Mutex<HashMap<String, Kept>>,
}

/// A call's stream on a session, for the one who runs the call: said when
/// the call is over ([`Stream::end`]), it says how the stream ended. Dropped
/// without a word, the stream is cancelled.
pub struct Stream {
    done: oneshot::Sender<bool>,
    carried: tokio::task::JoinHandle<Ending>,
}

/// How a call's stream on a session ended, and whether the call's `OPEN`
/// had been sent by then: one that was not sent ran nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ending {
    pub end: CallEnd,
    pub sent: bool,
}

impl Stream {
    /// The call is over, with its result (`got_result`) or without: how its
    /// stream ended. A stream whose call has its result is left to end by
    /// itself; any other is cancelled.
    pub async fn end(self, got_result: bool) -> Ending {
        let _ = self.done.send(got_result);
        // A task that was lost says nothing of the `OPEN`: it counts as sent.
        self.carried.await.unwrap_or(Ending {
            end: CallEnd::Closed,
            sent: true,
        })
    }
}

impl Sessions {
    /// The sessions every call of this process shares.
    pub fn global() -> Arc<Self> {
        static SESSIONS: OnceLock<Arc<Sessions>> = OnceLock::new();
        SESSIONS.get_or_init(Default::default).clone()
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, HashMap<String, Kept>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A stream for one call on the session kept for `key`, opened at `url`
    /// with `token` when none is kept, the one kept is another grant's, or it
    /// may no longer be open at the service (idle or old, or closed already).
    /// The socket returned is the call's own: its frames go on the stream.
    /// The error is why no session could be opened.
    pub async fn open(
        self: &Arc<Self>,
        key: &str,
        url: &str,
        token: &str,
    ) -> Result<(WebSocketStream<DuplexStream>, Stream), String> {
        let held = self.kept().remove(key);
        let usable = held.and_then(|mut held| {
            let usable = held.token == token
                && held.idle_since.elapsed() < IDLE_MAX
                && held.opened.elapsed() < AGE_MAX
                && quiet(&mut held.ws);
            if usable {
                return Some(held);
            }
            tokio::spawn(async move {
                let _ = tokio::time::timeout(CANCEL_WAIT, held.ws.close(None)).await;
            });
            None
        });
        let mut kept = match usable {
            Some(kept) => kept,
            None => {
                // A session that is slow to open saves its call nothing: the call is made
                // as before instead.
                let authorization = format!("Grant {token}");
                let opening = frames::connect_as(url, &authorization);
                let ws = match tokio::time::timeout(CONNECT_WAIT, opening).await {
                    Ok(opened) => opened.map_err(|error| error.to_string())?,
                    Err(_) => return Err(format!("no answer in {CONNECT_WAIT:?}")),
                };
                Kept {
                    ws,
                    token: token.to_string(),
                    last: 0,
                    opened: Instant::now(),
                    idle_since: Instant::now(),
                }
            }
        };
        kept.last += 1;
        let (near, far) = tokio::io::duplex(256 << 10);
        let config = WebSocketConfig::default()
            .max_message_size(Some(frames::FRAME_MAX + 1024))
            .max_frame_size(Some(frames::FRAME_MAX + 1024));
        let near = WebSocketStream::from_raw_socket(near, Role::Client, Some(config)).await;
        let far = WebSocketStream::from_raw_socket(far, Role::Server, Some(config)).await;
        let (done, said) = oneshot::channel();
        let carried = tokio::spawn(carry(self.clone(), key.to_string(), kept, far, said));
        Ok((near, Stream { done, carried }))
    }

    /// End every session kept here with a closing frame, for a process that
    /// makes one call and ends. The service's answer is not waited for.
    pub async fn end_all(&self) {
        let kept: Vec<Kept> = self.kept().drain().map(|(_, kept)| kept).collect();
        for mut kept in kept {
            let done = CloseFrame {
                code: CloseCode::Normal,
                reason: "done".into(),
            };
            let _ = tokio::time::timeout(RETIRE_WAIT, kept.ws.close(Some(done))).await;
        }
    }

    /// Keep a session for the next call of `key`, for as long as the service
    /// would: one no call has used by then is closed from here.
    fn keep(self: &Arc<Self>, key: String, kept: Kept) {
        let since = kept.idle_since;
        {
            let mut all = self.kept();
            if all.len() >= HELD_MAX && !all.contains_key(&key) {
                all.clear();
            }
            all.insert(key.clone(), kept);
        }
        let sessions = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(IDLE_MAX).await;
            let idle = {
                let mut all = sessions.kept();
                match all.get(&key) {
                    Some(kept) if kept.idle_since == since => all.remove(&key),
                    _ => None,
                }
            };
            if let Some(mut idle) = idle {
                let _ = tokio::time::timeout(CANCEL_WAIT, idle.ws.close(None)).await;
            }
        });
    }
}

/// Whether nothing has come on a socket between two calls. Anything but a
/// ping means the service is done with it (its closing frame, or the end of
/// the connection).
fn quiet(ws: &mut Socket) -> bool {
    loop {
        match ws.next().now_or_never() {
            None => return true,
            Some(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            Some(_) => return false,
        }
    }
}

async fn send_record(ws: &mut Socket, kind: u8, stream: u32, payload: &[u8]) -> Result<(), ()> {
    let mut record = Vec::with_capacity(9 + payload.len());
    record.push(kind);
    record.extend_from_slice(&stream.to_be_bytes());
    record.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    record.extend_from_slice(payload);
    ws.send(Message::binary(record)).await.map_err(|_| ())
}

/// What goes to the call's own socket.
enum Down {
    /// Bytes of the service's frames.
    Data(Vec<u8>),
    /// The closing frame the call is to read.
    Close(Option<CloseFrame>),
    /// The call closed its side: answer its closing frame and end.
    Stop,
}

/// Write to the call's socket what the service sent, in order, and say how
/// much of it the call has taken. Dropping the sink at the end ends the
/// call's side.
async fn write_down(
    mut sink: SplitSink<WebSocketStream<DuplexStream>, Message>,
    mut down: UnboundedReceiver<Down>,
    taken: UnboundedSender<usize>,
) {
    while let Some(next) = down.recv().await {
        match next {
            Down::Data(bytes) => {
                let size = bytes.len();
                // A call that is over reads no more; the service is still told it was taken.
                let _ = sink.send(Message::binary(bytes)).await;
                let _ = taken.send(size);
            }
            Down::Close(frame) => {
                let _ = sink.send(Message::Close(frame)).await;
                break;
            }
            Down::Stop => {
                let _ = sink.flush().await;
                break;
            }
        }
    }
}

/// Carry one call's stream on a session: the call's messages go out as
/// records within the service's window, the service's records come in as the
/// call's messages, and the stream's end decides whether the session is kept.
async fn carry(
    sessions: Arc<Sessions>,
    key: String,
    mut kept: Kept,
    far: WebSocketStream<DuplexStream>,
    mut said: oneshot::Receiver<bool>,
) -> Ending {
    let stream = kept.last;
    let (far_sink, far_stream) = far.split();
    // Held until the call closes its side. The call's own socket ends once both halves of this
    // end of it are gone, and a call that is stopped waits for that before it says it is over.
    let mut far_stream = Some(far_stream);
    let (down, down_rx) = unbounded_channel();
    let (taken_tx, mut taken) = unbounded_channel();
    tokio::spawn(write_down(far_sink, down_rx, taken_tx));
    // What may still be sent on the stream, and what of the call's waits for it.
    let mut credit = WINDOW;
    let mut waiting: VecDeque<Vec<u8>> = VecDeque::new();
    let mut opened = false;
    let mut writer_gone = false;
    let mut heard = false;
    let mut until: Option<tokio::time::Instant> = None;
    let mut untold = 0usize;
    // How the stream ended, and whether the socket can carry another.
    let (end, reusable) = 'stream: loop {
        while waiting.front().is_some_and(|piece| piece.len() <= credit) {
            let Some(piece) = waiting.pop_front() else {
                break;
            };
            let kind = if opened { DATA } else { OPEN };
            if !opened {
                // What the service said before the `OPEN` goes out is looked at first: a
                // session it has closed already is sent nothing, and its call ran nothing.
                match kept.ws.next().now_or_never() {
                    None | Some(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
                    Some(Some(Ok(Message::Close(frame)))) => {
                        let code = frame.as_ref().map(|frame| u16::from(frame.code));
                        let _ = down.send(Down::Close(frame));
                        break 'stream (closed_with(code), false);
                    }
                    Some(Some(Ok(_))) => {
                        let why = "a record before any stream was opened".to_string();
                        break 'stream (CallEnd::Surprise(why), false);
                    }
                    Some(_) => break 'stream (CallEnd::Closed, false),
                }
            }
            if send_record(&mut kept.ws, kind, stream, &piece)
                .await
                .is_err()
            {
                let why = "the session's socket took no more".to_string();
                break 'stream (CallEnd::Surprise(why), false);
            }
            opened = true;
            credit -= piece.len();
        }
        if untold >= CREDIT_EVERY {
            let told = (untold as u32).to_be_bytes();
            untold = 0;
            let _ = send_record(&mut kept.ws, CREDIT, stream, &told).await;
        }
        let wait_until = until;
        let wait = async move {
            match wait_until {
                Some(until) => tokio::time::sleep_until(until).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            message = async {
                match far_stream.as_mut() {
                    Some(far_stream) => far_stream.next().await,
                    None => None,
                }
            }, if far_stream.is_some() && waiting.is_empty() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    waiting.extend(bytes.chunks(RECORD_MAX).map(<[u8]>::to_vec));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                // The call closed its side, or went away.
                _ => {
                    far_stream = None;
                    let _ = down.send(Down::Stop);
                }
            },
            word = &mut said, if !heard => {
                heard = true;
                let got_result = word.unwrap_or(false);
                if !opened {
                    // Nothing of the call was sent: the socket is as it was.
                    kept.last -= 1;
                    break 'stream (CallEnd::Ended, true);
                }
                if got_result {
                    until = Some(tokio::time::Instant::now() + END_WAIT);
                } else {
                    let _ = send_record(&mut kept.ws, CANCEL, stream, &[]).await;
                    until = Some(tokio::time::Instant::now() + CANCEL_WAIT);
                }
            }
            () = wait => break 'stream (CallEnd::Ended, false),
            size = taken.recv(), if !writer_gone => match size {
                Some(size) => untold += size,
                None => writer_gone = true,
            },
            // Until the `OPEN` is out, what the service says is looked at in one place only:
            // just before the `OPEN` is sent, above.
            message = kept.ws.next(), if opened => {
                let record = match message {
                    Some(Ok(Message::Binary(record))) => record,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.as_ref().map(|frame| u16::from(frame.code));
                        let _ = down.send(Down::Close(frame));
                        break 'stream (closed_with(code), false);
                    }
                    // The connection ended with no closing frame: so does the call's.
                    _ => break 'stream (CallEnd::Closed, false),
                };
                let surprise = |why: &str| (CallEnd::Surprise(why.to_string()), false);
                if record.len() < 9 {
                    break 'stream surprise("a record that is too short");
                }
                let of = u32::from_be_bytes([record[1], record[2], record[3], record[4]]);
                let size = u32::from_be_bytes([record[5], record[6], record[7], record[8]]) as usize;
                let payload = &record[9..];
                if size != payload.len() {
                    break 'stream surprise("a record of another length than it says");
                }
                // What is left of a stream that ended is not this call's.
                if of != stream {
                    if of < stream && record[0] == CREDIT {
                        continue;
                    }
                    break 'stream surprise("a record of another stream");
                }
                match record[0] {
                    DATA if size > 0 => {
                        if down.send(Down::Data(payload.to_vec())).is_err() {
                            untold += size;
                        }
                    }
                    CREDIT if size == 4 => {
                        let more = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                        if more == 0 || more > WINDOW - credit {
                            break 'stream surprise("credit past the stream's window");
                        }
                        credit += more;
                    }
                    END if payload.is_empty() => {
                        let done = CloseFrame { code: CloseCode::Normal, reason: "done".into() };
                        let _ = down.send(Down::Close(Some(done)));
                        break 'stream (CallEnd::Ended, true);
                    }
                    // The stream's end, and the socket's: its closing frame says why.
                    END if payload == [1] => {
                        let done = CloseFrame { code: CloseCode::Normal, reason: "done".into() };
                        let _ = down.send(Down::Close(Some(done)));
                        let closing = tokio::time::timeout(RETIRE_WAIT, async {
                            loop {
                                match kept.ws.next().await {
                                    Some(Ok(Message::Close(frame))) => {
                                        return frame.map(|frame| u16::from(frame.code));
                                    }
                                    Some(Ok(_)) => continue,
                                    _ => return None,
                                }
                            }
                        })
                        .await
                        .unwrap_or(None);
                        let end = match closed_with(closing) {
                            CallEnd::Closed => CallEnd::Ended,
                            end => end,
                        };
                        break 'stream (end, false);
                    }
                    _ => break 'stream surprise("a record of a kind this client does not know"),
                }
            }
        }
    };
    drop(down);
    if reusable {
        kept.idle_since = Instant::now();
        sessions.keep(key, kept);
    }
    Ending { end, sent: opened }
}

/// What a session's closing code says of its grant.
fn closed_with(code: Option<u16>) -> CallEnd {
    match code {
        Some(GRANT_OVER) => CallEnd::Over,
        Some(GRANT_REFUSED) => CallEnd::Refused,
        _ => CallEnd::Closed,
    }
}

#[cfg(test)]
#[path = "grant_session_tests.rs"]
mod tests;

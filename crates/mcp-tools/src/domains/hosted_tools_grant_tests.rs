//! The session grant: a call the API described before goes on the session its workspace's grant
//! opens, and anything that keeps the session from carrying it leaves the call to be made as
//! every call was. Against a stand-in API and a stand-in service on this machine; the service
//! answers a call with a token on `/v1/run` and a grant's session on `/v2/session`.

use super::*;
use std::collections::VecDeque;
use tokio_tungstenite::tungstenite::handshake::server::ErrorResponse;
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

/// A call for the checkout its session works in.
async fn run_as(
    client: &ContextStreamClient,
    session: &SessionManager,
    tool: &HostedTool,
    arguments: Value,
    trace: Option<uuid::Uuid>,
    grant_off: bool,
) -> ToolResult {
    let folder = session.state().await.folder_path.unwrap();
    let top = Some(Path::new(&folder));
    super::super::run_as(client, session, tool, arguments, top, trace, grant_off).await
}

const CALL: &str = "/mcp/hosted-tools/check/call";
const GRANT: &str = "/mcp/hosted-tools/grant";

/// What the stand-in service does with a stream opened on a session, once it has the stream's
/// hello and pack.
#[derive(Clone)]
enum OnOpen {
    /// Answer with these frames and end the stream. The session stays open.
    Answer(Vec<Value>),
    /// Answer, end the stream and the socket with it (`END` `1`), and close with this code.
    AnswerAndRetire(Vec<Value>, u16),
    /// Answer, and end the stream only this many milliseconds later.
    AnswerAndEndLate(Vec<Value>, u64),
    /// Close with this code, and no answer.
    Close(u16),
    /// Send a record of no kind a session has.
    Unknown,
    /// Close the session with this code as soon as it is opened, before any stream.
    CloseAtOnce(u16),
    /// Answer the session's upgrade with an error.
    NoUpgrade,
}

/// A stream the stand-in service saw opened: on which of its sockets (in the order they were
/// opened, the ones for a call with a token too), under which number, with which hello.
#[derive(Debug, Clone)]
struct Opened {
    socket: usize,
    stream: u32,
    hello: Value,
}

#[derive(Default)]
struct ServiceSeen {
    /// Each socket's path and `Authorization`.
    sockets: Vec<(String, Option<String>)>,
    /// The streams opened on sessions.
    opened: Vec<Opened>,
    /// The hellos of calls with a token.
    hellos: Vec<Value>,
    /// Whether a stream that was to end late has been ended.
    ended_late: bool,
    /// How many sessions' upgrades were answered with an error.
    not_upgraded: usize,
}

type ServiceSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

fn record(kind: u8, stream: u32, payload: &[u8]) -> Message {
    let mut record = vec![kind];
    record.extend_from_slice(&stream.to_be_bytes());
    record.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    record.extend_from_slice(payload);
    Message::binary(record)
}

fn frames_of(frames: &[Value]) -> Vec<u8> {
    frames
        .iter()
        .flat_map(|frame| encode_frame(b'J', frame.to_string().as_bytes()))
        .collect()
}

async fn close_with(ws: &mut ServiceSocket, code: u16) {
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: "".into(),
    };
    let _ = ws.close(Some(frame)).await;
    while ws.next().await.is_some() {}
}

/// A call with a token: its hello and pack, then `frames`, as the service answers one today.
async fn serve_run(mut ws: ServiceSocket, frames: Vec<Value>, log: Arc<StdMutex<ServiceSeen>>) {
    let mut buffer = FrameBuffer::default();
    let mut got = Vec::new();
    while got.len() < 2 {
        match ws.next().await {
            Some(Ok(Message::Binary(bytes))) => {
                buffer.push(&bytes);
                while let Some(frame) = buffer.next_frame().unwrap() {
                    got.push(frame);
                }
            }
            _ => return,
        }
    }
    let hello = serde_json::from_slice(&got[0].1).unwrap();
    log.lock().unwrap().hellos.push(hello);
    let _ = ws.send(Message::binary(frames_of(&frames))).await;
    while ws.next().await.is_some() {}
}

/// A session: each stream opened on it gets the next of `script` (the last one again after that).
async fn serve_session(
    mut ws: ServiceSocket,
    socket: usize,
    script: Arc<StdMutex<VecDeque<OnOpen>>>,
    log: Arc<StdMutex<ServiceSeen>>,
) {
    let mut buffer = FrameBuffer::default();
    let mut got: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut current = 0u32;
    while let Some(Ok(message)) = ws.next().await {
        let Message::Binary(bytes) = message else {
            continue;
        };
        let stream = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        let payload = &bytes[9..];
        match bytes[0] {
            1 => {
                current = stream;
                buffer = FrameBuffer::default();
                got.clear();
                buffer.push(payload);
            }
            2 if stream == current => buffer.push(payload),
            3 if stream == current => {
                current = 0;
                let _ = ws.send(record(4, stream, &[])).await;
                continue;
            }
            _ => continue,
        }
        while let Some(frame) = buffer.next_frame().unwrap() {
            got.push(frame);
        }
        if got.len() < 2 {
            continue;
        }
        let hello = serde_json::from_slice(&got[0].1).unwrap();
        log.lock().unwrap().opened.push(Opened {
            socket,
            stream,
            hello,
        });
        current = 0;
        got.clear();
        let step = {
            let mut script = script.lock().unwrap();
            if script.len() > 1 {
                script.pop_front().unwrap()
            } else {
                script.front().cloned().unwrap()
            }
        };
        match step {
            OnOpen::Answer(frames) => {
                let _ = ws.send(record(2, stream, &frames_of(&frames))).await;
                let _ = ws.send(record(4, stream, &[])).await;
            }
            OnOpen::AnswerAndRetire(frames, code) => {
                let _ = ws.send(record(2, stream, &frames_of(&frames))).await;
                let _ = ws.send(record(4, stream, &[1])).await;
                return close_with(&mut ws, code).await;
            }
            OnOpen::AnswerAndEndLate(frames, late_ms) => {
                let _ = ws.send(record(2, stream, &frames_of(&frames))).await;
                tokio::time::sleep(Duration::from_millis(late_ms)).await;
                log.lock().unwrap().ended_late = true;
                let _ = ws.send(record(4, stream, &[])).await;
            }
            OnOpen::Close(code) | OnOpen::CloseAtOnce(code) => {
                return close_with(&mut ws, code).await
            }
            OnOpen::NoUpgrade => return close_with(&mut ws, 1011).await,
            OnOpen::Unknown => {
                let _ = ws.send(record(9, stream, b"?")).await;
            }
        }
    }
}

/// A stand-in service: the address of its sessions, and what it saw. A call with a token is
/// answered with `run_frames`, a session's streams as `script` says.
#[allow(clippy::result_large_err)]
async fn service(
    run_frames: Vec<Value>,
    script: Vec<OnOpen>,
) -> (String, String, Arc<StdMutex<ServiceSeen>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(StdMutex::new(ServiceSeen::default()));
    let script = Arc::new(StdMutex::new(VecDeque::from(script)));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (log, script, run_frames) = (log.clone(), script.clone(), run_frames.clone());
            tokio::spawn(async move {
                let head = Arc::new(StdMutex::new(None));
                let capture = head.clone();
                let first = script.lock().unwrap().front().cloned();
                let (refusing, refused) = (first.clone(), log.clone());
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(
                    stream,
                    move |request: &Request, response: Response| {
                        let session = request.uri().path() == "/v2/session";
                        if session && matches!(refusing, Some(OnOpen::NoUpgrade)) {
                            refused.lock().unwrap().not_upgraded += 1;
                            let mut error = ErrorResponse::new(None);
                            *error.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                            return Err(error);
                        }
                        let authorization = request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string);
                        *capture.lock().unwrap() =
                            Some((request.uri().path().to_string(), authorization));
                        Ok(response)
                    },
                )
                .await
                else {
                    return;
                };
                let (path, authorization) = head.lock().unwrap().take().unwrap();
                let socket = {
                    let mut seen = log.lock().unwrap();
                    seen.sockets.push((path.clone(), authorization));
                    seen.sockets.len() - 1
                };
                if path == "/v2/session" {
                    if let Some(OnOpen::CloseAtOnce(code)) = first {
                        return close_with(&mut ws, code).await;
                    }
                    serve_session(ws, socket, script, log).await;
                } else {
                    serve_run(ws, run_frames, log).await;
                }
            });
        }
    });
    (
        format!("ws://{address}/v1/run"),
        format!("ws://{address}/v2/session"),
        seen,
    )
}

/// A grant no other test has: the sessions and grants of a process are shared by its tests.
fn new_grant() -> String {
    format!("mcg1.{}.signature", uuid::Uuid::new_v4().simple())
}

/// The API's answer with a grant that has `left_s` seconds left, for a session at `url`.
fn granted(token: &str, left_s: u64, url: &str) -> (u16, Value) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = json!({"grant": token, "exp": now + left_s, "url": url});
    (200, json!({"success": true, "data": data}))
}

/// The service's refusal of a stream: a result that ran nothing.
fn refusal(exit: i64, reason: &str) -> Value {
    json!({"type": "result", "ran": false, "exit": exit, "refused": reason, "host": "gateway"})
}

fn as_json(result: &ToolResult) -> Value {
    serde_json::to_value(result).unwrap()
}

/// A checkout, an API that describes its `check` calls and answers for grants in the order
/// given (the last answer again after that), and a service.
struct Scene {
    client: ContextStreamClient,
    session: SessionManager,
    tool: HostedTool,
    api_seen: Arc<StdMutex<Vec<Seen>>>,
    service_seen: Arc<StdMutex<ServiceSeen>>,
    /// The API was asked for a grant, and how many such requests it has answered.
    grant_asked: Arc<std::sync::atomic::AtomicBool>,
    grants_answered: Arc<std::sync::atomic::AtomicUsize>,
    _repo: tempfile::TempDir,
}

impl Scene {
    async fn begin(
        grants: impl FnOnce(&str) -> Vec<(u16, Value)>,
        run_frames: Vec<Value>,
        script: Vec<OnOpen>,
    ) -> Self {
        Self::begin_taking(grants, run_frames, script, Duration::ZERO).await
    }

    /// [`Scene::begin`] with an API that takes `grant_takes` to answer a request for a grant.
    /// The stand-in API answers on the thread that read the request, which it holds for that
    /// long: a test that uses it runs on more threads than one.
    async fn begin_taking(
        grants: impl FnOnce(&str) -> Vec<(u16, Value)>,
        run_frames: Vec<Value>,
        script: Vec<OnOpen>,
        grant_takes: Duration,
    ) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let grant_asked = Arc::new(AtomicBool::new(false));
        let grants_answered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (asked, answered) = (grant_asked.clone(), grants_answered.clone());
        let (run_url, session_url, service_seen) = service(run_frames, script).await;
        let answer = stream_answer(&run_url, "frames/1");
        let grants = StdMutex::new(VecDeque::from(grants(&session_url)));
        let mut definition = echo_definition("stream");
        definition["name"] = json!("check");
        definition["attachments"] = json!(["checkout_snapshot"]);
        let (url, api_seen) = stub(Arc::new(move |method, path, body| match (method, path) {
            ("GET", "/mcp/hosted-tools") => {
                (200, json!({"tools": [definition.clone()]}).to_string())
            }
            // The repository's key is the API's to make, from who the repository is.
            ("POST", CALL) => {
                let mut answer = answer.clone();
                let repo = &body["checkout"]["repo"];
                answer["stream"]["request"]["repo_key"] = json!(prepare_repo_key(
                    repo["name"].as_str().unwrap(),
                    repo["origin_sha256"].as_str().unwrap()
                ));
                // A command the API makes a prepare or a speculative run of, whatever the
                // arguments said.
                for kind in ["prepare", "speculative"] {
                    if body["arguments"]["command"] == format!("a {kind} in disguise") {
                        answer["stream"]["request"][kind] = json!(true);
                    }
                }
                (200, answer.to_string())
            }
            ("POST", GRANT) => {
                asked.store(true, Ordering::SeqCst);
                std::thread::sleep(grant_takes);
                answered.fetch_add(1, Ordering::SeqCst);
                let mut grants = grants.lock().unwrap();
                let (status, body) = if grants.len() > 1 {
                    grants.pop_front().unwrap()
                } else {
                    grants.front().cloned().unwrap()
                };
                (status, body.to_string())
            }
            _ => (404, "{}".to_string()),
        }))
        .await;
        let client = client_in_workspace(&url);
        let (repo, session) = changed_checkout(&client).await;
        let tool = check_tool(&client, &session).await;
        Self {
            client,
            session,
            tool,
            api_seen,
            service_seen,
            grant_asked,
            grants_answered,
            _repo: repo,
        }
    }

    /// The same call each time, as a tool call makes it; `off` is the session grant's switch.
    /// A grant asked for beside or behind the call is waited for here, so that the next call
    /// finds the answer: the call itself never waits for one.
    async fn call_with_switch(&self, off: bool) -> ToolResult {
        let arguments = json!({"command": "run the thing"});
        let result = run_as(
            &self.client,
            &self.session,
            &self.tool,
            arguments,
            None,
            off,
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(60);
        while grant_session::Grants::global().asking() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        result
    }

    async fn call(&self) -> ToolResult {
        self.call_with_switch(false).await
    }

    /// How many times the API was asked at `path`.
    fn asked(&self, path: &str) -> usize {
        self.asks(path).len()
    }

    fn asks(&self, path: &str) -> Vec<Value> {
        let seen = self.api_seen.lock().unwrap();
        seen.iter()
            .filter(|s| s.method == "POST" && s.path == path)
            .map(|s| s.body.clone())
            .collect()
    }

    /// What each session was opened with, in order.
    fn sessions(&self) -> Vec<String> {
        let seen = self.service_seen.lock().unwrap();
        seen.sockets
            .iter()
            .filter(|(path, _)| path == "/v2/session")
            .map(|(_, authorization)| authorization.clone().unwrap_or_default())
            .collect()
    }

    /// The sockets opened for a call with a token.
    fn runs(&self) -> usize {
        let seen = self.service_seen.lock().unwrap();
        seen.sockets
            .iter()
            .filter(|(path, _)| path == "/v1/run")
            .count()
    }

    /// The streams opened on sessions: each one's socket and number.
    fn streams(&self) -> Vec<(usize, u32)> {
        let seen = self.service_seen.lock().unwrap();
        seen.opened.iter().map(|o| (o.socket, o.stream)).collect()
    }
}

fn made() -> Vec<Value> {
    vec![json!({"type": "info", "text": "accepted"}), made_result()]
}

#[tokio::test]
async fn a_call_the_api_described_before_goes_on_the_grants_session_and_the_grant_is_fetched_once()
{
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    // The first call is the API's to describe: a token and a socket of its own. The
    // workspace's grant is asked for beside it, by the key the API gives the repository.
    let first = scene.call().await;
    assert_eq!(text_of(&first), ["1 test failed"]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (1, 1));
    assert_eq!((scene.runs(), scene.sessions().len()), (1, 0));
    let repo_key = scene.service_seen.lock().unwrap().hellos[0]["repo_key"].clone();
    assert_eq!(
        scene.asks(GRANT)[0],
        json!({"workspace": repo_key, "workspace_id": WORKSPACE})
    );

    // The same call again asks the API for nothing.
    let second = scene.call().await;
    assert_eq!(text_of(&second), ["1 test failed"]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (1, 1));
    // The session is opened with the grant, never the API key.
    assert_eq!(scene.sessions(), [format!("Grant {grant}")]);
    assert_eq!(scene.runs(), 1);

    // And once more: the grant held is used.
    let third = scene.call().await;
    assert_eq!(text_of(&third), ["1 test failed"]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (1, 1));
}

#[tokio::test]
async fn two_calls_on_one_session_use_one_connection() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    for _ in 0..3 {
        assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    }
    // One socket for the described call, one session for the two after it: two streams on it.
    assert_eq!(scene.sessions().len(), 1);
    assert_eq!(scene.streams(), [(1, 1), (1, 2)]);
}

#[tokio::test]
async fn a_grant_with_under_a_minute_left_is_used_and_a_new_one_is_fetched_behind_the_call() {
    let (first, second) = (new_grant(), new_grant());
    let scene = Scene::begin(
        |url| vec![granted(&first, 30, url), granted(&second, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    scene.call().await;
    assert_eq!(scene.asked(GRANT), 1);
    // The grant held has half a minute left: this call uses it, and a new one is asked for
    // behind it.
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    assert_eq!(scene.sessions(), [format!("Grant {first}")]);
    assert_eq!(scene.asked(GRANT), 2);
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    // The next call's session is opened with the new grant; the API described one call in all.
    assert_eq!(
        scene.sessions(),
        [format!("Grant {first}"), format!("Grant {second}")]
    );
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (1, 2));
}

#[tokio::test]
async fn a_call_that_meets_4002_is_made_as_before_and_the_next_goes_on_a_new_grants_session() {
    let (first, second) = (new_grant(), new_grant());
    let scene = Scene::begin(
        |url| vec![granted(&first, 300, url), granted(&second, 300, url)],
        made(),
        vec![
            OnOpen::Answer(made()),
            OnOpen::Close(4002),
            OnOpen::Answer(made()),
        ],
    )
    .await;
    scene.call().await;
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    // This call's stream meets the grant's end, which the service says ran nothing: the call
    // is made as before, once, and a new grant is asked for beside it.
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    assert_eq!(scene.sessions(), [format!("Grant {first}")]);
    assert_eq!(scene.streams(), [(1, 1), (1, 2)]);
    assert_eq!((scene.asked(CALL), scene.runs()), (2, 2));
    assert_eq!(scene.asked(GRANT), 2);
    // The call after goes on a session opened with the new grant.
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    assert_eq!(
        scene.sessions(),
        [format!("Grant {first}"), format!("Grant {second}")]
    );
    assert_eq!(scene.streams(), [(1, 1), (1, 2), (3, 1)]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (2, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_that_meets_4002_does_not_wait_for_a_new_grant() {
    use std::sync::atomic::Ordering;
    // The API takes three seconds over a grant: less than this client would wait for one.
    let (first, second) = (new_grant(), new_grant());
    let scene = Scene::begin_taking(
        |url| vec![granted(&first, 300, url), granted(&second, 300, url)],
        made(),
        vec![OnOpen::Close(4002), OnOpen::Answer(made())],
        Duration::from_secs(3),
    )
    .await;
    let today = scene.call().await;
    assert_eq!(scene.grants_answered.load(Ordering::SeqCst), 1);
    let arguments = json!({"command": "run the thing"});
    let again = run_as(
        &scene.client,
        &scene.session,
        &scene.tool,
        arguments,
        None,
        false,
    )
    .await;
    // The call is back, made as before, before the API has answered about the new grant.
    assert_eq!(scene.grants_answered.load(Ordering::SeqCst), 1);
    assert_eq!(as_json(&again), as_json(&today));
    assert_eq!((scene.asked(CALL), scene.sessions().len()), (2, 1));
}

#[tokio::test]
async fn a_grant_that_ends_behind_a_calls_result_leaves_the_result_and_sends_nothing_again() {
    let (first, second) = (new_grant(), new_grant());
    let scene = Scene::begin(
        |url| vec![granted(&first, 300, url), granted(&second, 300, url)],
        made(),
        vec![
            OnOpen::AnswerAndRetire(made(), 4002),
            OnOpen::Answer(made()),
        ],
    )
    .await;
    scene.call().await;
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    assert_eq!(scene.streams(), [(1, 1)]);
    // The grant is over. The next call does not wait for a new one: it is made as before,
    // and the grant is asked for beside it.
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    assert_eq!(scene.streams(), [(1, 1)]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (2, 2));
    // The one after goes on a session again (the service's fourth socket).
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    assert_eq!(scene.streams(), [(1, 1), (3, 1)]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (2, 2));
}

#[tokio::test]
async fn a_session_the_service_retires_behind_an_answer_is_opened_again_with_the_same_grant() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![
            OnOpen::AnswerAndRetire(made(), 4001),
            OnOpen::Answer(made()),
        ],
    )
    .await;
    for _ in 0..3 {
        assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    }
    assert_eq!(scene.streams(), [(1, 1), (2, 1)]);
    assert_eq!(scene.sessions(), vec![format!("Grant {grant}"); 2]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (1, 1));
}

#[tokio::test]
async fn a_call_whose_open_was_sent_is_never_sent_again_when_its_session_closes_with_nothing_back()
{
    // On a new session and on a kept one (the first stream is answered, the second is not),
    // with every close that says nothing of the grant.
    for (code, kept) in [
        (1011u16, false),
        (1002, false),
        (4001, false),
        (1000, false),
        (4001, true),
        (1011, true),
    ] {
        let grant = new_grant();
        let script = match kept {
            true => vec![OnOpen::Answer(made()), OnOpen::Close(code)],
            false => vec![OnOpen::Close(code)],
        };
        let scene = Scene::begin(|url| vec![granted(&grant, 300, url)], made(), script).await;
        let first = scene.call().await;
        if kept {
            assert_eq!(as_json(&scene.call().await), as_json(&first), "{code}");
        }
        let streams = scene.streams().len();
        // The call may have run: it is not made again, here or as before. It ends as a call
        // on a socket of its own ends when the service closes its socket with that code.
        let closed = scene.call().await;
        let words = text_of(&closed).concat();
        assert!(
            words.contains(&format!("close code {code}")),
            "{code}: {words}"
        );
        assert_eq!((scene.asked(CALL), scene.runs()), (1, 1), "{code}");
        assert_eq!(scene.streams().len(), streams + 1, "{code}");
        // The workspace's calls are made as before from here: no session, no grant asked for.
        for _ in 0..2 {
            assert_eq!(as_json(&scene.call().await), as_json(&first), "{code}");
        }
        assert_eq!((scene.asked(CALL), scene.runs()), (3, 3), "{code}");
        assert_eq!(scene.streams().len(), streams + 1, "{code}");
        assert_eq!(
            (scene.sessions().len(), scene.asked(GRANT)),
            (1, 1),
            "{code}"
        );
    }
}

#[tokio::test]
async fn a_session_that_closes_before_the_call_was_sent_leaves_the_call_to_be_made_as_before() {
    for code in [1011u16, 4001, 1000] {
        let grant = new_grant();
        let scene = Scene::begin(
            |url| vec![granted(&grant, 300, url)],
            made(),
            vec![OnOpen::CloseAtOnce(code)],
        )
        .await;
        let first = scene.call().await;
        // Nothing of this call was sent on the session: it is made as before, now.
        assert_eq!(as_json(&scene.call().await), as_json(&first), "{code}");
        assert_eq!((scene.asked(CALL), scene.runs()), (2, 2), "{code}");
        assert!(scene.streams().is_empty(), "{code}");
        // And so are the calls after it, with no session tried.
        assert_eq!(as_json(&scene.call().await), as_json(&first), "{code}");
        assert_eq!(
            (scene.asked(CALL), scene.sessions().len()),
            (3, 1),
            "{code}"
        );
        assert_eq!(scene.asked(GRANT), 1, "{code}");
    }
}

#[tokio::test]
async fn an_account_without_grants_is_told_403_and_its_calls_are_made_as_before() {
    let scene = Scene::begin(
        |_| {
            let refused = json!({"success": false, "error": {"code": "FORBIDDEN",
                "message": "Session grants are not enabled for this account."}});
            vec![(403, refused)]
        },
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    let first = scene.call().await;
    for _ in 0..2 {
        assert_eq!(as_json(&scene.call().await), as_json(&first));
    }
    // Each call had a token and a socket of its own, and the API was asked for a grant once.
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (3, 1));
    assert_eq!((scene.runs(), scene.sessions().len()), (3, 0));
}

#[tokio::test]
async fn a_grant_the_service_refuses_with_1008_leaves_the_call_to_be_made_as_before() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::AnswerAndRetire(
            vec![refusal(
                2,
                "the session grant is not one this service takes",
            )],
            1008,
        )],
    )
    .await;
    let first = scene.call().await;
    // The refusal is the service's word on the grant, not the call's result.
    let second = scene.call().await;
    assert_eq!(as_json(&second), as_json(&first));
    assert_eq!(text_of(&second), ["1 test failed"]);
    assert_eq!((scene.asked(CALL), scene.runs()), (2, 2));
    assert_eq!(scene.streams(), [(1, 1)]);
    // The grant is not tried again on the next call.
    assert_eq!(as_json(&scene.call().await), as_json(&first));
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (3, 1));
    assert_eq!(scene.streams(), [(1, 1)]);
}

#[tokio::test]
async fn a_session_that_does_not_open_leaves_the_call_to_be_made_as_before() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::NoUpgrade],
    )
    .await;
    let first = scene.call().await;
    assert_eq!(as_json(&scene.call().await), as_json(&first));
    assert_eq!((scene.asked(CALL), scene.runs()), (2, 2));
    assert_eq!(scene.service_seen.lock().unwrap().not_upgraded, 1);
    // The calls after it are made as before, with no session tried.
    assert_eq!(as_json(&scene.call().await), as_json(&first));
    assert_eq!(scene.service_seen.lock().unwrap().not_upgraded, 1);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (3, 1));
}

#[tokio::test]
async fn a_grant_for_another_address_than_the_calls_own_is_not_used() {
    // The API's answer names a session at another service than its calls' streams go to.
    let (_, elsewhere, other_seen) = service(made(), vec![OnOpen::Answer(made())]).await;
    let grant = new_grant();
    let scene = Scene::begin(
        |_| vec![granted(&grant, 300, &elsewhere)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    let first = scene.call().await;
    for _ in 0..2 {
        assert_eq!(as_json(&scene.call().await), as_json(&first));
    }
    assert_eq!((scene.asked(CALL), scene.runs()), (3, 3));
    assert!(other_seen.lock().unwrap().sockets.is_empty());
    assert!(scene.sessions().is_empty());
}

#[tokio::test]
async fn a_session_that_does_the_unexpected_after_the_call_was_sent_does_not_send_it_again() {
    // The session answers a stream with a record of no kind this client knows.
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Unknown],
    )
    .await;
    let first = scene.call().await;
    let cut = scene.call().await;
    assert!(
        text_of(&cut).concat().contains("no closing exchange"),
        "{cut:?}"
    );
    assert_eq!((scene.asked(CALL), scene.runs()), (1, 1));
    assert_eq!(scene.streams(), [(1, 1)]);
    // The calls after it are made as before.
    assert_eq!(as_json(&scene.call().await), as_json(&first));
    assert_eq!((scene.asked(CALL), scene.streams().len()), (2, 1));
}

#[tokio::test]
async fn a_refusal_for_the_calls_a_minute_is_the_calls_own_75_and_the_session_stays() {
    let grant = new_grant();
    let reason = "the session grant allows 60 calls a minute, and this minute's are used";
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![
            OnOpen::Answer(vec![refusal(75, reason)]),
            OnOpen::Answer(made()),
        ],
    )
    .await;
    scene.call().await;
    let refused = scene.call().await;
    // What a call with a token of its own makes of the same refusal.
    let Streamed::NotRun(expected) =
        interpret("check", "run the thing", "pkg", &refusal(75, reason))
    else {
        panic!("a refusal is a run that was not made");
    };
    assert_eq!(as_json(&refused), as_json(&expected));
    let structured = refused.structured_content.as_ref().unwrap();
    assert_eq!(structured["declined_reason"], reason);
    assert!(text_of(&refused).concat().contains(reason), "{refused:?}");
    // It is not made again with a token, and the next call goes on the same session.
    assert_eq!((scene.asked(CALL), scene.runs()), (1, 1));
    assert_eq!(text_of(&scene.call().await), ["1 test failed"]);
    assert_eq!(scene.streams(), [(1, 1), (1, 2)]);
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (1, 1));
}

#[tokio::test]
async fn switched_off_every_call_is_made_as_before_and_no_grant_is_asked_for() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    let first = scene.call_with_switch(true).await;
    for _ in 0..2 {
        assert_eq!(
            as_json(&scene.call_with_switch(true).await),
            as_json(&first)
        );
    }
    assert_eq!((scene.asked(CALL), scene.asked(GRANT)), (3, 0));
    assert_eq!((scene.runs(), scene.sessions().len()), (3, 0));
}

#[tokio::test]
async fn a_call_on_a_session_says_and_returns_what_the_same_call_with_a_token_does() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    let with_token = scene.call().await;
    let on_session = scene.call().await;
    assert_eq!(scene.streams(), [(1, 1)]);
    assert_eq!(as_json(&on_session), as_json(&with_token));

    // The service is told the same of both: the hellos differ in the call's id and the run's
    // key, which are new for every call.
    let seen = scene.service_seen.lock().unwrap();
    let (mut token_hello, mut session_hello) =
        (seen.hellos[0].clone(), seen.opened[0].hello.clone());
    assert_eq!(token_hello["id"], "call-1");
    let id = session_hello["id"].as_str().unwrap();
    assert!(id.starts_with("mc-") && id.len() == 19, "{id}");
    for hello in [&mut token_hello, &mut session_hello] {
        let fields = hello.as_object_mut().unwrap();
        assert!(fields.remove("id").is_some() && fields.remove("run_key").is_some());
    }
    assert_eq!(session_hello, token_hello);
}

#[tokio::test]
async fn a_call_that_has_its_result_does_not_wait_for_a_stream_the_service_ends_late() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::AnswerAndEndLate(made(), 3500)],
    )
    .await;
    scene.call().await;
    let arguments = json!({"command": "run the thing"});
    let result = run_as(
        &scene.client,
        &scene.session,
        &scene.tool,
        arguments,
        None,
        false,
    )
    .await;
    // The call is back before the service has ended its stream: it waited a moment for the
    // end, not for as long as the end took.
    assert!(!scene.service_seen.lock().unwrap().ended_late);
    assert_eq!(text_of(&result), ["1 test failed"]);
    assert_eq!((scene.asked(CALL), scene.streams()), (1, vec![(1, 1)]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_check_does_not_wait_for_the_answer_about_a_grant() {
    use std::sync::atomic::Ordering;
    // The API takes three seconds to say that the caller has no grant: less than this client
    // would wait for the answer if it waited for it.
    let scene = Scene::begin_taking(
        |_| {
            vec![(
                403,
                json!({"success": false, "error": {"code": "FORBIDDEN"}}),
            )]
        },
        made(),
        vec![OnOpen::Answer(made())],
        Duration::from_secs(3),
    )
    .await;
    let arguments = json!({"command": "run the thing"});
    let result = run_as(
        &scene.client,
        &scene.session,
        &scene.tool,
        arguments,
        None,
        false,
    )
    .await;
    // The check is back before the API has answered about the grant.
    assert_eq!(scene.grants_answered.load(Ordering::SeqCst), 0);
    assert_eq!(text_of(&result), ["1 test failed"]);
    // And the API was asked, beside the call.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !scene.grant_asked.load(Ordering::SeqCst) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(scene.grant_asked.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_refusal_of_the_calls_hello_ran_nothing_and_the_call_is_made_as_before() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(vec![refusal(
            2,
            "the hello's timeout is over the grant's limit",
        )])],
    )
    .await;
    let first = scene.call().await;
    // The service's word is that it ran nothing: the call is made as before, and what the
    // caller reads is that call's result, not the refusal.
    let second = scene.call().await;
    assert_eq!(as_json(&second), as_json(&first));
    assert_eq!((scene.asked(CALL), scene.runs()), (2, 2));
    assert_eq!(scene.streams(), [(1, 1)]);
}

#[tokio::test]
async fn one_workspaces_grant_or_its_lack_of_one_says_nothing_of_another_workspace() {
    // The same caller and the same checkout, in two workspaces.
    let another = |scene: &Scene| {
        let session = session_for(&scene.client);
        let folder = scene._repo.path().to_string_lossy().to_string();
        async move {
            let other = uuid::Uuid::new_v4();
            session
                .initialize(Some(other), None, Some(folder), None)
                .await;
            (session, other.to_string())
        }
    };
    let call_in = |scene: &Scene, session: SessionManager| {
        let (client, tool) = (scene.client.clone(), scene.tool.clone());
        async move {
            let arguments = json!({"command": "run the thing"});
            let result = run_as(&client, &session, &tool, arguments, None, false).await;
            let deadline = Instant::now() + Duration::from_secs(60);
            while grant_session::Grants::global().asking() > 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            (result, session)
        }
    };
    let workspaces = |scene: &Scene| -> Vec<String> {
        let asks = scene.asks(GRANT);
        asks.iter()
            .map(|body| body["workspace_id"].as_str().unwrap().to_string())
            .collect()
    };

    // The first workspace has a grant. A call in the second does not go on its session: the
    // API is asked for the second's own, and the next call goes on that one's.
    let (first, second) = (new_grant(), new_grant());
    let scene = Scene::begin(
        |url| vec![granted(&first, 300, url), granted(&second, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    scene.call().await;
    let (session, other) = another(&scene).await;
    let (_, session) = call_in(&scene, session).await;
    assert!(scene.sessions().is_empty());
    assert_eq!(workspaces(&scene), [WORKSPACE.to_string(), other.clone()]);
    call_in(&scene, session).await;
    assert_eq!(scene.sessions(), [format!("Grant {second}")]);

    // The API has no grant for the first workspace. The second is asked for all the same.
    let grant = new_grant();
    let scene = Scene::begin(
        |url| {
            let refused = json!({"success": false, "error": {"code": "FORBIDDEN"}});
            vec![(403, refused), granted(&grant, 300, url)]
        },
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    scene.call().await;
    scene.call().await;
    assert_eq!(scene.asked(GRANT), 1);
    let (session, other) = another(&scene).await;
    let (_, session) = call_in(&scene, session).await;
    assert_eq!(workspaces(&scene), [WORKSPACE.to_string(), other]);
    call_in(&scene, session).await;
    assert_eq!(scene.sessions(), [format!("Grant {grant}")]);
}

#[tokio::test]
async fn a_speculative_run_or_a_prepare_never_goes_on_a_session() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    // The workspace has its grant.
    scene.call().await;
    for kind in ["speculative", "prepare"] {
        for _ in 0..2 {
            let arguments = json!({"command": "run the thing", kind: true});
            run_as(
                &scene.client,
                &scene.session,
                &scene.tool,
                arguments,
                None,
                false,
            )
            .await;
        }
    }
    assert!(scene.sessions().is_empty());
    assert_eq!(scene.asked(CALL), 5);
}

#[tokio::test]
async fn what_the_api_made_of_a_call_is_used_for_that_call_and_no_other() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    let call = |client: ContextStreamClient, session: SessionManager, command: &'static str| {
        let tool = scene.tool.clone();
        async move {
            let arguments = json!({ "command": command });
            let result = run_as(&client, &session, &tool, arguments, None, false).await;
            let deadline = Instant::now() + Duration::from_secs(60);
            while grant_session::Grants::global().asking() > 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            (result, session)
        }
    };
    // The API has described "run the thing" for this caller, workspace and checkout, and the
    // workspace has its grant: that call goes on a session.
    scene.call().await;
    scene.call().await;
    assert_eq!((scene.asked(CALL), scene.sessions().len()), (1, 1));

    // Other arguments: the API describes that call itself.
    let session = session_for(&scene.client);
    let folder = scene._repo.path().to_string_lossy().to_string();
    let here = uuid::Uuid::parse_str(WORKSPACE).unwrap();
    session
        .initialize(Some(here), None, Some(folder.clone()), None)
        .await;
    let (_, session) = call(scene.client.clone(), session, "run another thing").await;
    assert_eq!((scene.asked(CALL), scene.streams().len()), (2, 1));
    drop(session);

    // Another workspace, which has a grant of its own by now (asked for beside a call the
    // API had not described anywhere): "run the thing" was described in the first only.
    let session = session_for(&scene.client);
    session
        .initialize(Some(uuid::Uuid::new_v4()), None, Some(folder.clone()), None)
        .await;
    let (_, session) = call(scene.client.clone(), session, "run a third thing").await;
    let (calls, streams) = (scene.asked(CALL), scene.streams().len());
    let (_, session) = call(scene.client.clone(), session, "run the thing").await;
    assert_eq!(
        (scene.asked(CALL), scene.streams().len()),
        (calls + 1, streams)
    );
    drop(session);

    // Another caller, in the first workspace, with a grant of its own by now.
    let mut config = scene.client.config().await;
    config.api_key = Some(format!("another-key-{}", uuid::Uuid::new_v4().simple()));
    let other = ContextStreamClient::new(config);
    let session = session_for(&other);
    session
        .initialize(Some(here), None, Some(folder), None)
        .await;
    let (_, session) = call(other.clone(), session, "run a fourth thing").await;
    let (calls, streams) = (scene.asked(CALL), scene.streams().len());
    call(other, session, "run the thing").await;
    assert_eq!(
        (scene.asked(CALL), scene.streams().len()),
        (calls + 1, streams)
    );
}

#[tokio::test]
async fn a_call_the_api_made_a_prepare_or_a_speculative_run_of_is_not_kept_for_a_session() {
    let grant = new_grant();
    let scene = Scene::begin(
        |url| vec![granted(&grant, 300, url)],
        made(),
        vec![OnOpen::Answer(made())],
    )
    .await;
    // The workspace has its grant.
    scene.call().await;
    for command in ["a prepare in disguise", "a speculative in disguise"] {
        for _ in 0..2 {
            let arguments = json!({ "command": command });
            run_as(
                &scene.client,
                &scene.session,
                &scene.tool,
                arguments,
                None,
                false,
            )
            .await;
        }
    }
    assert!(scene.sessions().is_empty());
    assert_eq!(scene.asked(CALL), 5);
}

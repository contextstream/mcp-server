//! A session of Codex is one agent for the API, and each of its subagents is
//! one of its own that works for it.
//!
//! Codex's hooks name the session they run in. Its tool calls come over MCP,
//! where every thread, a subagent's too, has a connection of its own, and what
//! `init` and `context` told the API named the session by another id alone. The
//! API took each session for two agents, and each subagent for one more. The
//! `_meta` of a call says whose it is: these tests run the built binary, over
//! stdio and as the gateway, and call it the way Codex 0.180.0 does. A local
//! API keeps every request.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
/// The session as Codex names it, to its hooks and in each call.
const SESSION: &str = "01900000-0000-7000-8000-000000000001";
const SUBAGENT: &str = "01900000-0000-7000-8000-000000000002";
/// Where a call looks for the messages that wait for its agent.
const THE_INBOX: &str = "GET /coordination/inbox";

/// A request the API got: `POST /session/init`, and its body, or what its
/// address asks for when it has none.
type Asked = (String, Value);

/// An API that answers every request and keeps it.
#[derive(Clone, Default)]
struct Api {
    port: u16,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Api {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let api = Self {
            port: listener.local_addr().expect("address").port(),
            ..Self::default()
        };
        let server = api.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = server.clone();
                std::thread::spawn(move || server.serve(stream));
            }
        });
        api
    }

    fn serve(&self, mut stream: TcpStream) -> Option<()> {
        let (head, body) = read_message(&mut stream)?;
        let mut line = head.split(' ');
        let (method, target) = (line.next()?, line.next()?);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let call = format!("{method} {}", path.trim_start_matches("/api/v1"));
        let query = query.split('&').filter_map(|pair| pair.split_once('='));
        let body: Value = serde_json::from_slice(&body)
            .unwrap_or_else(|_| query.map(|(name, value)| (name, json!(value))).collect());
        // A session keeps the id it comes with, or gets one.
        let session = body["session_id"].as_str().unwrap_or("cs-1");
        let day = "2026-01-01T00:00:00Z";
        let data = match call.as_str() {
            "GET /docs" | "GET /memory/decisions" | "GET /lessons" => json!([]),
            _ => json!({
                "id": WORKSPACE_ID, "name": "shop", "session_id": session,
                "workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID,
                "workspace": {"id": WORKSPACE_ID, "name": "shop", "created_at": day, "updated_at": day},
                "created_at": day, "updated_at": day,
                "context": "ready", "items": [], "results": [],
            }),
        };
        self.asked.lock().expect("log").push((call, body));
        let answer = json!({"success": true, "data": data}).to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        );
        Some(())
    }

    /// The bodies of the requests that tell the API who is at work, each kind
    /// once `done` says that all are there.
    fn told(&self, done: impl Fn(&[Asked]) -> bool) -> Vec<Asked> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let told: Vec<Asked> = self
                .asked
                .lock()
                .expect("log")
                .iter()
                .filter(|(call, _)| {
                    [
                        "POST /session/init",
                        "POST /context/smart",
                        "POST /context/hook",
                        "POST /coordination/check-in",
                        THE_INBOX,
                    ]
                    .contains(&call.as_str())
                })
                .cloned()
                .collect();
            if done(&told) {
                return told;
            }
            assert!(Instant::now() < deadline, "{told:#?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The head and the body of an HTTP message.
fn read_message(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut message = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if let Some(end) = message.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&message[..end]).to_string();
            let length = header(&head, "content-length").and_then(|value| value.parse().ok());
            let body_at = end + 4;
            if message.len() >= body_at + length.unwrap_or(0) {
                return Some((head, message[body_at..].to_vec()));
            }
        }
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        message.extend_from_slice(&chunk[..read]);
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// A home and a folder of their own.
struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    folder: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp");
        let (home, folder) = (temp.path().join("home"), temp.path().join("shop"));
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(folder.join(".contextstream")).expect("folder");
        std::fs::write(
            folder.join(".contextstream/config.json"),
            json!({"workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID}).to_string(),
        )
        .expect("config");
        Self {
            _temp: temp,
            home,
            folder,
        }
    }

    fn command(&self, api: &Api) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env(
                "CONTEXTSTREAM_API_URL",
                format!("http://127.0.0.1:{}", api.port),
            )
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_DISABLE_SELF_UPDATE", "1")
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("NO_COLOR", "1")
            .current_dir(&self.folder)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// What Codex's hook before a tool call leaves on the machine.
    fn hook_runs(&self, api: &Api, session: &str) {
        let mut hook = self
            .command(api)
            .args(["hook", "mid-run-notices"])
            .env("CONTEXTSTREAM_API_KEY", "a-key")
            .stdin(Stdio::piped())
            .spawn()
            .expect("run the hook");
        let input = json!({
            "session_id": session, "cwd": self.folder, "hook_event_name": "PreToolUse",
            "tool_name": "shell", "tool_input": {"command": "ls"}, "turn_id": "turn-1",
        });
        let mut stdin = hook.stdin.take().expect("stdin");
        stdin
            .write_all(input.to_string().as_bytes())
            .expect("write");
        drop(stdin);
        assert!(hook.wait().expect("the hook").success());
    }
}

/// One thread's connection to a server.
trait Connection {
    fn send(&mut self, method: &str, params: Value) -> Value;

    fn initialize(&mut self) {
        self.send(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "codex-mcp-client", "title": "Codex", "version": "0.180.0"},
            }),
        );
    }

    fn call(&mut self, thread: Option<Thread>, tool: &str, arguments: Value) {
        let mut params = json!({"name": tool, "arguments": arguments});
        if let Some(thread) = thread {
            params["_meta"] = thread.meta();
        }
        let answer = self.send("tools/call", params);
        assert!(
            answer.get("error").is_none() && answer["result"]["isError"] != json!(true),
            "{tool}: {answer}"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Thread {
    Root,
    Subagent,
}

impl Thread {
    /// What Codex says of the thread a call comes from.
    fn meta(self) -> Value {
        let mut turn = json!({
            "session_id": SESSION, "thread_id": SESSION, "thread_source": "user",
            "turn_id": "turn-1", "codex_version": "0.180.0",
        });
        if self == Self::Subagent {
            turn["thread_id"] = json!(SUBAGENT);
            turn["parent_thread_id"] = json!(SESSION);
            turn["thread_source"] = json!("subagent");
            turn["subagent_kind"] = json!("thread_spawn");
        }
        json!({"callId": "call-1", "progressToken": 1, "x-codex-turn-metadata": turn})
    }

    /// The ids the API reads of its agent.
    fn ids(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::Root => (SESSION, None),
            Self::Subagent => (SUBAGENT, Some(SESSION)),
        }
    }
}

struct Local {
    child: Child,
    stdin: ChildStdin,
    answers: BufReader<ChildStdout>,
    id: i64,
}

impl Local {
    fn start(machine: &Machine, api: &Api) -> Self {
        let mut child = machine
            .command(api)
            .env("CONTEXTSTREAM_API_KEY", "a-key")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("run the server");
        let mut server = Self {
            stdin: child.stdin.take().expect("stdin"),
            answers: BufReader::new(child.stdout.take().expect("stdout")),
            child,
            id: 0,
        };
        server.initialize();
        server
    }
}

impl Connection for Local {
    fn send(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let request = json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params});
        writeln!(self.stdin, "{request}").expect("write");
        loop {
            let mut line = String::new();
            let read = self.answers.read_line(&mut line).expect("read");
            assert!(read > 0, "the server ended in {method}");
            match serde_json::from_str::<Value>(&line) {
                Ok(answer) if answer["id"] == self.id && answer.get("method").is_none() => {
                    return answer
                }
                _ => {}
            }
        }
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Gateway {
    port: u16,
    process: Child,
    _machine: Machine,
}

impl Gateway {
    /// A gateway as the hosted one: every request brings its own credential.
    fn start(api: &Api) -> Self {
        for _ in 0..5 {
            if let Some(gateway) = Self::try_start(api) {
                return gateway;
            }
        }
        panic!("the gateway did not start");
    }

    fn try_start(api: &Api) -> Option<Self> {
        let machine = Machine::new();
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        let process = machine
            .command(api)
            .args(["http", "--host", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .arg("-q")
            .env("MCP_HTTP_REQUIRE_AUTH", "true")
            .env("CONTEXTSTREAM_ALLOW_HEADER_AUTH", "true")
            .spawn()
            .expect("run the gateway");
        let mut gateway = Self {
            port,
            process,
            _machine: machine,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            // Gone: another process took the port.
            if gateway.process.try_wait().expect("the gateway").is_some() {
                return None;
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                std::thread::sleep(Duration::from_millis(300));
                let running = gateway.process.try_wait().expect("the gateway").is_none();
                return running.then_some(gateway);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn connect(&self) -> OverHttp {
        let mut connection = OverHttp {
            port: self.port,
            session: None,
        };
        connection.initialize();
        assert!(connection.session.is_some(), "no id for the connection");
        connection
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct OverHttp {
    port: u16,
    /// The id the gateway gave the connection.
    session: Option<String>,
}

impl Connection for OverHttp {
    fn send(&mut self, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let body = body.to_string();
        let session = self
            .session
            .as_ref()
            .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
            .unwrap_or_default();
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("the gateway");
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nX-API-Key: a-key\r\nX-ContextStream-Workspace-Id: {WORKSPACE_ID}\r\n{session}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write");
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 200"), "{method}: {answer}");
        let (head, body) = answer.split_once("\r\n\r\n").expect("a body");
        if let Some(id) = header(head, "mcp-session-id") {
            self.session = Some(id.to_string());
        }
        // Whole, as an event, or in chunks: the answer is the one line of JSON.
        body.lines()
            .map(|line| line.trim_start_matches("data:").trim())
            .find_map(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .filter(Value::is_object)
            })
            .unwrap_or_else(|| panic!("{method}: {answer}"))
    }
}

fn in_the_project(mut arguments: Value) -> Value {
    arguments["workspace_id"] = json!(WORKSPACE_ID);
    arguments["project_id"] = json!(PROJECT_ID);
    arguments
}

fn is_a_poll(asked: &Asked) -> bool {
    asked.1["hook_type"] == "mid_run_poll"
}

/// A start, a whole turn, a quick one, a look for earlier work and one at the
/// lessons, whose answer takes messages along: every kind of request that says
/// who is at work.
fn work(connection: &mut dyn Connection, thread: Option<Thread>) {
    connection.call(thread, "init", in_the_project(json!({})));
    let turn = json!({"user_message": "Rename the cart"});
    connection.call(thread, "context", in_the_project(turn.clone()));
    let mut quick = turn;
    quick["mode"] = json!("fast");
    connection.call(thread, "context", in_the_project(quick));
    let ground = json!({"action": "ground", "user_message": "Rename the cart"});
    connection.call(thread, "session", in_the_project(ground));
    look(connection, thread);
}

fn look(connection: &mut dyn Connection, thread: Option<Thread>) {
    let lessons = json!({"action": "get_lessons", "query": "the cart"});
    connection.call(thread, "session", in_the_project(lessons));
}

fn ids(body: &Value) -> (Option<&str>, Option<&str>) {
    let said = |field: &str| body.get(field).and_then(Value::as_str);
    (said("host_session_id"), said("parent_session_id"))
}

/// Everything that was told while `thread` did its [`work`].
fn all_told(api: &Api) -> Vec<Asked> {
    let told = api.told(|told| {
        let of = |kind: &str| told.iter().filter(|asked| asked.0 == kind).count();
        told.iter().any(is_a_poll)
            && of("POST /session/init") > 0
            && of("POST /context/smart") > 0
            && of("POST /context/hook") > 1
            // With `init`, with the whole turn and with the look for earlier work.
            && of(THE_INBOX) > 2
            // One with `init` and one with each turn.
            && of("POST /coordination/check-in") > 2
    });
    api.asked.lock().expect("log").clear();
    told
}

fn every_request_names(api: &Api, thread: Option<Thread>) {
    let expected = match thread.map(Thread::ids) {
        Some((id, parent)) => (Some(id), parent),
        None => (None, None),
    };
    for (call, body) in all_told(api) {
        // A subagent's messages are its own: no parent is named there.
        let parent = expected.1.filter(|_| call != THE_INBOX);
        assert_eq!(ids(&body), (expected.0, parent), "{thread:?} {call} {body}");
    }
}

#[test]
fn over_stdio_every_request_names_the_session_of_its_thread() {
    for thread in [Some(Thread::Root), Some(Thread::Subagent), None] {
        let (machine, api) = (Machine::new(), Api::start());
        let mut server = Local::start(&machine, &api);
        work(&mut server, thread);
        every_request_names(&api, thread);
    }
}

#[test]
fn on_the_gateway_every_request_names_the_session_of_its_thread() {
    let api = Api::start();
    let gateway = Gateway::start(&api);
    for thread in [Some(Thread::Root), Some(Thread::Subagent), None] {
        work(&mut gateway.connect(), thread);
        every_request_names(&api, thread);
    }
}

/// A subagent mostly calls a tool or two and never `init`. Its messages were
/// asked for under the id of its connection, and each stood on the Agent Hub
/// as an agent of its own that did nothing.
#[test]
fn a_subagent_that_only_calls_a_tool_is_asked_about_by_its_own_name() {
    let (machine, api) = (Machine::new(), Api::start());
    let gateway = Gateway::start(&api);
    let mut local = Local::start(&machine, &api);
    let mut hosted = gateway.connect();
    let connections: [(&str, &mut dyn Connection); 2] =
        [("http", &mut hosted), ("stdio", &mut local)];
    for (transport, connection) in connections {
        look(connection, Some(Thread::Subagent));
        let asked = |asked: &Asked| is_a_poll(asked) && asked.1["transport"] == transport;
        let told = api.told(|told| told.iter().any(asked));
        let poll = &told.iter().find(|told| asked(told)).expect("a poll").1;
        assert_eq!(ids(poll), (Some(SUBAGENT), Some(SESSION)), "{poll}");
        // A local server has begun a session by itself by then, the gateway none.
        let session = if transport == "http" {
            SUBAGENT
        } else {
            "cs-1"
        };
        assert_eq!(poll["session_id"], session, "{poll}");
    }
}

/// Where Codex's hook asks for messages, a local server leaves it to the hook:
/// it did not know that both work for the same session, asked too, and each
/// message was shown twice.
#[test]
fn a_local_server_leaves_messages_to_the_hooks_of_the_same_session() {
    let (machine, api) = (Machine::new(), Api::start());
    machine.hook_runs(&api, SESSION);
    let polls = |api: &Api| -> Vec<Value> {
        let told = api.told(|_| true);
        told.into_iter()
            .filter(is_a_poll)
            .map(|asked| asked.1)
            .collect()
    };
    api.told(|told| told.iter().any(is_a_poll));
    assert_eq!(polls(&api)[0]["transport"], "hook");

    let mut server = Local::start(&machine, &api);
    server.call(Some(Thread::Root), "init", in_the_project(json!({})));
    look(&mut server, Some(Thread::Root));
    // The subagent's own messages reach no hook, so its server asks for them.
    let mut of_the_subagent = Local::start(&machine, &api);
    look(&mut of_the_subagent, Some(Thread::Subagent));
    api.told(|told| {
        let asked = |asked: &Asked| is_a_poll(asked) && asked.1["transport"] == "stdio";
        told.iter().any(asked)
    });
    let of_servers: Vec<Value> = polls(&api)
        .into_iter()
        .filter(|poll| poll["transport"] == "stdio")
        .collect();
    assert_eq!(of_servers.len(), 1, "{of_servers:#?}");
    assert_eq!(ids(&of_servers[0]), (Some(SUBAGENT), Some(SESSION)));
}

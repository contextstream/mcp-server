//! What a tool call asks the API for besides the call itself, found by running
//! the built binary against a local API that keeps every request.
//!
//! Over stdio:
//!
//! - The project that calls name is asked for once and then kept for some
//!   minutes, for a client that speaks the protocol with sessions and for one
//!   that sends its whole context with each request (2026-07-28).
//! - `context` and `init` learn the account beside their other requests, not
//!   after them.
//! - `init` asks for the state of the index, the session before a compaction and
//!   the messages that wait beside its session, and uses only what it asked for
//!   the scope that the session gets.
//! - A code search looks nothing up in the graph for the files it found, and
//!   asks the linked repositories only for a question that names what they hold,
//!   while it runs.
//! - A recall's evidence is read while the recall still runs, as is all else
//!   that `ground` reads.
//! - A project the API refuses is kept no longer: the next call asks for it.
//! - A write that relied on a kept project goes where the same write goes in a
//!   process that keeps nothing, or the API refuses it and it is written
//!   nowhere. The write after a refusal ends as in the other process.
//! - What a session sends beside its calls is in `docs/data-handling.md`.
//!
//! On the gateway, where many people share one process:
//!
//! - Nothing kept for one credential answers another, not even in the same MCP
//!   session: each asks the API itself, and is told of its own account.
#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const OTHER_WORKSPACE_ID: &str = "22222222-2222-4222-8222-222222222222";
/// The project the calls name.
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
/// The project the folder is mapped to: always there.
const FOLDER_PROJECT_ID: &str = "44444444-4444-4444-8444-444444444444";
const RECORD_ID: &str = "55555555-5555-4555-8555-555555555555";
/// The files a search finds.
const FILES: [&str; 3] = ["src/Cart.tsx", "src/prices.rs", "src/checkout.rs"];
/// What a search asks the linked repositories with.
const VCS_SEARCH: &str =
    "GET /integrations/workspaces/11111111-1111-4111-8111-111111111111/vcs/search";
/// A word that only what is written holds.
const MARK: &str = "plumtree";
const KEY: &str = "cs_requests_test_not_a_real_key";

/// Where the project the calls name is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Named {
    Here,
    /// Deleted, or one the caller may not open: the API answers both alike.
    Gone,
    /// In another workspace the caller is a member of.
    Elsewhere,
}

#[derive(Clone, Debug)]
struct Asked {
    /// `POST /session/init`: without the API's prefix and the query.
    call: String,
    query: String,
    credential: String,
    /// Its `X-Workspace-Id`.
    workspace: Option<String>,
    body: Value,
    status: u16,
}

impl Asked {
    fn names(&self, id: &str) -> bool {
        self.call.contains(id) || self.query.contains(id) || self.body.to_string().contains(id)
    }

    fn accepted_write(&self) -> bool {
        !self.call.starts_with("GET ")
            && (200..300).contains(&self.status)
            && self.body.to_string().contains(MARK)
    }
}

#[derive(Default)]
struct Log {
    asked: Vec<Asked>,
    /// `asked GET /auth/me`, `answered POST /session/init`, as they happened.
    order: Vec<String>,
    named: Option<Named>,
    /// Accounts to which the named project is not there.
    without_project: HashSet<String>,
    /// Credentials the API no longer takes.
    revoked: HashSet<String>,
    /// Whether there is something to find: a decision, a doc and, for a search,
    /// [`FILES`].
    found: bool,
    /// The answer to the first call waits until the others were asked.
    hold: Vec<(&'static str, Vec<&'static str>)>,
    /// Whether there is a session from before a compaction, a message that
    /// waits and an index: each names the project it was asked for.
    waiting: bool,
    /// Whether that session is found only once a start has been answered.
    linked_by_the_start: bool,
    /// The state of that index, by whether a start has been answered and by the
    /// query of the question. Without it: ready, as is the checkout it names.
    index: Option<fn(bool, &str) -> Value>,
    /// The project that `POST /session/init` answers for, whatever it is sent.
    starts_in: Option<&'static str>,
    /// Whether `POST /session/init` is refused.
    refuses_to_start: bool,
    /// Whether [`ASKED_BESIDE_INIT`] is refused until a start has been answered.
    refuses_beside_a_start: bool,
}

/// A stand-in for the API that keeps every request. A credential is
/// `<account>~<number>`, so one person can have several.
#[derive(Clone)]
struct Api {
    port: u16,
    log: Arc<(Mutex<Log>, Condvar)>,
}

impl Api {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let api = Self {
            port: listener.local_addr().expect("address").port(),
            log: Arc::default(),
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

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn log(&self) -> MutexGuard<'_, Log> {
        self.log
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn put_the_project(&self, named: Named) {
        self.log().named = Some(named);
    }

    fn asked(&self) -> Vec<Asked> {
        self.log().asked.clone()
    }

    fn count(&self, call: &str) -> usize {
        self.asked()
            .iter()
            .filter(|asked| asked.call == call)
            .count()
    }

    /// Wait until no request has come for a moment: some leave after the
    /// answer of the call that caused them.
    fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut seen = self.log().asked.len();
        loop {
            std::thread::sleep(Duration::from_millis(600));
            let now = self.log().asked.len();
            if now == seen || Instant::now() >= deadline {
                return;
            }
            seen = now;
        }
    }

    /// Begin anew, with a session, a message and an index that wait.
    fn forget(&self) {
        self.settle();
        let mut log = self.log();
        log.asked.clear();
        log.order.clear();
        log.waiting = true;
    }

    fn serve(&self, mut stream: TcpStream) {
        let Some((method, target, head, body)) = read_request(&mut stream) else {
            return;
        };
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        let path = path.strip_prefix("/api/v1").unwrap_or(path);
        let call = format!("{method} {path}");
        let credential = header(&head, "x-api-key")
            .or_else(|| header(&head, "authorization"))
            .map(|value| value.trim_start_matches("Bearer ").to_string())
            .unwrap_or_default();
        let asked = {
            let mut log = self.log();
            log.order.push(format!("asked {call}"));
            self.log.1.notify_all();
            let mut asked = Asked {
                call: call.clone(),
                query: query.to_string(),
                credential,
                workspace: header(&head, "x-workspace-id").map(str::to_string),
                body,
                status: 200,
            };
            let (status, answer) = answer(&log, &asked);
            asked.status = status;
            log.asked.push(asked);
            (status, answer)
        };
        self.wait_while_held(&call);
        self.log().order.push(format!("answered {call}"));
        let (status, answer) = asked;
        let text = answer.to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            if status == 200 { "OK" } else { "Refused" },
            text.len()
        );
    }

    fn wait_while_held(&self, call: &str) {
        let log = self.log();
        let held = log.hold.iter().find(|(held, _)| *held == call);
        let Some((_, until)) = held.cloned() else {
            return;
        };
        let _ = self
            .log
            .1
            .wait_timeout_while(log, Duration::from_secs(20), |log| {
                !until
                    .iter()
                    .all(|other| log.order.contains(&format!("asked {other}")))
            });
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, String, Value)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    let (head_end, length) = loop {
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        request.extend_from_slice(&chunk[..read]);
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]);
            let length = header(&head, "content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            break (end + 4, length);
        }
    };
    while request.len() < head_end + length {
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        request.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&request[..head_end]).into_owned();
    let mut line = head.lines().next()?.split(' ');
    let (method, target) = (line.next()?.to_string(), line.next()?.to_string());
    let body = serde_json::from_slice(&request[head_end..]).unwrap_or(Value::Null);
    Some((method, target, head, body))
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn account_of(credential: &str) -> &str {
    credential.split('~').next().unwrap_or(credential)
}

/// Bo works alone, everybody else in a team.
fn account_type(credential: &str) -> &'static str {
    match account_of(credential) {
        "bo" => "individual",
        _ => "team",
    }
}

fn refusal(status: u16, code: &str, message: &str) -> (u16, Value) {
    (
        status,
        json!({"success": false, "error": {"code": code, "message": message}}),
    )
}

/// A ready index of so many files, and whether the checkout that the question
/// names is confirmed.
fn an_index(files: usize, query: &str, confirmed: bool) -> Value {
    let said = |name: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
    };
    let mut index = json!({"indexed": true, "indexed_file_count": files});
    if let (Some(installation), Some(checkout)) =
        (said("installation_id"), said("checkout_locator"))
    {
        index["checkout_scope"] = json!({
            "installation_id": installation,
            "checkout_locator": checkout.replace("%3A", ":"),
            "matched": confirmed,
        });
    }
    index
}

/// What the API answers: a named project it does not find for the caller, or
/// finds in another workspace, is refused in every request that names it.
fn answer(log: &Log, asked: &Asked) -> (u16, Value) {
    if log.revoked.contains(&asked.credential) {
        return refusal(401, "UNAUTHORIZED", "Invalid or expired token");
    }
    let day = "2026-01-01T00:00:00Z";
    let named = if log.without_project.contains(account_of(&asked.credential)) {
        Named::Gone
    } else {
        log.named.unwrap_or(Named::Here)
    };
    let project = |id: &str, workspace: &str| {
        json!({
            "id": id, "name": "requests", "workspace_id": workspace,
            "created_at": day, "updated_at": day,
        })
    };
    if asked.names(PROJECT_ID) {
        let the_project_itself = asked.call == format!("GET /projects/{PROJECT_ID}");
        match named {
            Named::Here => {}
            Named::Gone => return refusal(404, "NOT_FOUND", "Project not found"),
            Named::Elsewhere if the_project_itself => {
                return (
                    200,
                    json!({"success": true, "data": project(PROJECT_ID, OTHER_WORKSPACE_ID)}),
                );
            }
            Named::Elsewhere => {
                return refusal(
                    400,
                    "VALIDATION_ERROR",
                    "Project does not belong to workspace",
                )
            }
        }
    }
    let started = || {
        log.order
            .iter()
            .any(|event| event == "answered POST /session/init")
    };
    if log.refuses_beside_a_start && ASKED_BESIDE_INIT.contains(&asked.call.as_str()) && !started()
    {
        return refusal(403, "FORBIDDEN", "This session may not ask for that");
    }
    let data = match asked.call.as_str() {
        "POST /session/init" if log.refuses_to_start => {
            return refusal(400, "VALIDATION_ERROR", "This session cannot start")
        }
        "POST /session/restore" if log.linked_by_the_start && !started() => {
            json!({"restored": false, "source": "none"})
        }
        "POST /session/restore" if log.waiting => json!({
            "restored": true, "source": "snapshot",
            "summary": format!("Restored in {}", asked.body["project_id"]),
        }),
        "GET /coordination/inbox" if log.waiting => json!({"notices": [{
            "id": RECORD_ID, "status": "pending", "urgency": "important",
            "reason": format!("A message for {}", asked.query),
        }]}),
        call if log.waiting && call.ends_with("/index/status") => match log.index {
            Some(index) => index(started(), &asked.query),
            None => {
                let files = if asked.names(PROJECT_ID) { 7 } else { 9 };
                an_index(files, &asked.query, true)
            }
        },
        "GET /auth/me" => json!({
            "id": RECORD_ID,
            "account_context": {
                "user_id": RECORD_ID,
                "account_type": account_type(&asked.credential),
                "team_name": account_of(&asked.credential),
            },
        }),
        "GET /docs" if log.found => json!([{"id": RECORD_ID, "title": "The cart"}]),
        "GET /memory/decisions" if log.found => {
            json!([{"id": RECORD_ID, "source": "event", "summary": "Rename the cart"}])
        }
        "GET /docs" | "GET /memory/decisions" | "GET /lessons" => json!([]),
        call if log.found && call.starts_with("POST /search/") => {
            let rows = FILES.map(|file| {
                json!({
                    "id": file, "file_path": file, "start_line": 1, "end_line": 1,
                    "content": "the cart and its prices", "score": 0.9,
                })
            });
            json!({"results": rows, "total": FILES.len()})
        }
        VCS_SEARCH if log.found => json!({"items": [{
            "result_type": "pull_request", "repo_full_name": "example/shop",
            "title": "PR #12 Round the prices of the cart",
        }]}),
        "POST /session/recall/evidence" => json!({
            "evidence_contract": "supplemental_primary_v1",
            "query": asked.body["query"],
            "workspace_id": asked.body["workspace_id"],
            "project_id": asked.body["project_id"],
            "degraded": false, "errors": [], "results": [],
        }),
        call if call.starts_with("GET /projects/") => {
            let id = call.trim_start_matches("GET /projects/");
            project(id.split('/').next().unwrap_or(id), WORKSPACE_ID)
        }
        call if call.starts_with("GET /workspaces/") => json!({
            "id": WORKSPACE_ID, "name": "requests", "created_at": day, "updated_at": day,
        }),
        _ => {
            // What was written comes back as stored, with an id.
            let mut data = json!({
                "id": RECORD_ID,
                "session_id": "requests-session",
                "workspace_id": WORKSPACE_ID,
                "workspace": {"id": WORKSPACE_ID, "name": "requests", "created_at": day, "updated_at": day},
                "title": "stored",
                "content": "stored",
                "event_type": "note",
                "node_type": "fact",
                "status": "active",
                "occurred_at": day,
                "created_at": day,
                "updated_at": day,
                "context": "ready",
                "items": [],
                "results": [],
            });
            let starts_in = log.starts_in.filter(|_| asked.call == "POST /session/init");
            if let Some(project) = starts_in.or(asked.body["project_id"].as_str()) {
                data["project_id"] = json!(project);
            }
            data
        }
    };
    (200, json!({"success": true, "data": data}))
}

struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Machine {
    /// A folder mapped to [`FOLDER_PROJECT_ID`].
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp");
        let home = temp.path().join("home");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(repo.join(".git")).expect("repo");
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        std::fs::create_dir_all(repo.join(".contextstream")).expect("config folder");
        std::fs::write(
            repo.join(".contextstream/config.json"),
            json!({"workspace_id": WORKSPACE_ID, "project_id": FOLDER_PROJECT_ID}).to_string(),
        )
        .expect("config");
        Self {
            _temp: temp,
            home,
            repo,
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
            .env("CLAUDE_CONFIG_DIR", self.home.join(".claude"))
            .env("CONTEXTSTREAM_API_URL", api.url())
            .env("CONTEXTSTREAM_INSTALLATION_ID", RECORD_ID)
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_DISABLE_SELF_UPDATE", "1")
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("NO_COLOR", "1")
            .current_dir(&self.repo)
            .stderr(Stdio::null());
        command
    }
}

/// How the client speaks.
#[derive(Clone, Copy, Debug)]
enum Protocol {
    /// `initialize` first, then calls in that session.
    Sessions,
    /// Everything a call needs comes with it (2026-07-28).
    Stateless,
}

/// What a 2026-07-28 client sends in each request's `_meta`.
fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "claude-code", "version": "2.1.0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

struct Answer {
    error: bool,
    text: String,
}

impl Answer {
    /// Of the message that answers a `tools/call`.
    fn of(message: &Value) -> Self {
        let text = message["result"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Self {
            error: message.get("error").is_some() || message["result"]["isError"] == json!(true),
            text: if text.is_empty() {
                message["error"].to_string()
            } else {
                text
            },
        }
    }
}

/// The binary over stdio, with the person's own key in its environment.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    protocol: Protocol,
    id: i64,
}

impl Server {
    fn start(machine: &Machine, api: &Api, protocol: Protocol) -> Self {
        Self::start_with(machine, api, protocol, &[])
    }

    fn start_with(
        machine: &Machine,
        api: &Api,
        protocol: Protocol,
        settings: &[(&str, &str)],
    ) -> Self {
        let mut child = machine
            .command(api)
            .env("CONTEXTSTREAM_API_KEY", KEY)
            .envs(settings.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("run contextstream-mcp");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take().expect("stdin");
        let mut server = Self {
            child,
            stdin,
            lines,
            protocol,
            id: 0,
        };
        match protocol {
            Protocol::Sessions => {
                server.request(
                    "initialize",
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": {"name": "claude-code", "version": "2.1.0"},
                    }),
                );
                server.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
            }
            Protocol::Stateless => {
                server.request("server/discover", json!({"_meta": meta()}));
            }
        }
        server
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write");
        self.stdin.flush().expect("flush");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let line = match self.lines.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => line,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("the server ended in {method}: {:?}", self.child.wait())
                }
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
        panic!("no answer to {method}");
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Answer {
        let mut params = json!({"name": name, "arguments": arguments});
        if matches!(self.protocol, Protocol::Stateless) {
            params["_meta"] = meta();
        }
        Answer::of(&self.request("tools/call", params))
    }

    fn ok(&mut self, name: &str, arguments: &Value) {
        let answer = self.call(name, arguments);
        assert!(!answer.error, "{name} {arguments}: {}", answer.text);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `arguments` with the workspace and the project named.
fn in_the_project(mut arguments: Value) -> Value {
    arguments["workspace_id"] = json!(WORKSPACE_ID);
    arguments["project_id"] = json!(PROJECT_ID);
    arguments
}

/// One read of every kind that looks at the project it names first.
fn reads() -> Vec<(&'static str, Value)> {
    [
        ("memory", json!({"action": "decisions"})),
        ("memory", json!({"action": "search", "query": "the cart"})),
        (
            "memory",
            json!({"action": "get_event", "event_id": RECORD_ID}),
        ),
        (
            "session",
            json!({"action": "get_lessons", "query": "the cart"}),
        ),
        ("session", json!({"action": "recall", "query": "the cart"})),
        ("search", json!({"mode": "keyword", "query": "the cart"})),
    ]
    .map(|(tool, arguments)| (tool, in_the_project(arguments)))
    .into()
}

/// A write of every kind that looks at the project it names first.
fn writes() -> Vec<(&'static str, &'static str, Value)> {
    let said = format!("{MARK}: the cart is renamed");
    [
        (
            "node",
            "memory",
            json!({"action": "create_node", "node_type": "fact", "title": said, "content": said}),
        ),
        (
            "event",
            "memory",
            json!({"action": "create_event", "event_type": "note", "title": said, "content": said}),
        ),
        (
            "events",
            "memory",
            json!({"action": "import_batch", "events": [{"event_type": "note", "title": said, "content": said}]}),
        ),
        (
            "decision",
            "memory",
            json!({"action": "create_decision", "title": said, "content": said}),
        ),
        (
            "task",
            "memory",
            json!({"action": "create_task", "title": said}),
        ),
        (
            "todo",
            "memory",
            json!({"action": "create_todo", "title": said}),
        ),
        (
            "diagram",
            "memory",
            json!({"action": "create_diagram", "title": said, "content": "graph TD; A-->B", "diagram_type": "flowchart"}),
        ),
        (
            "doc",
            "memory",
            json!({"action": "create_doc", "title": said, "content": said, "doc_type": "general"}),
        ),
        (
            "roadmap",
            "memory",
            json!({"action": "create_roadmap", "title": said, "milestones": []}),
        ),
        (
            "capture",
            "session",
            json!({"action": "capture", "event_type": "note", "title": said, "content": said}),
        ),
        (
            "lesson",
            "session",
            json!({"action": "capture_lesson", "title": said, "trigger": said, "impact": said, "prevention": said}),
        ),
        (
            "remember",
            "session",
            json!({"action": "remember", "content": said}),
        ),
        (
            "plan",
            "session",
            json!({"action": "capture_plan", "title": said, "steps": [
                {"id": "1", "title": "rename it", "order": 1, "description": "Rename the cart in the shop and check that a sale still works."}
            ]}),
        ),
        (
            "ticket",
            "entity",
            json!({"kind": "ticket", "action": "create", "body": {"title": said, "kind": "task"}}),
        ),
        (
            "handoff",
            "entity",
            json!({"kind": "handoff", "action": "create", "body": {"title": said, "summary": said}}),
        ),
    ]
    .map(|(kind, tool, arguments)| (kind, tool, in_the_project(arguments)))
    .into()
}

#[test]
fn the_project_that_calls_name_is_asked_for_once() {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        let (machine, api) = (Machine::new(), Api::start());
        let mut server = Server::start(&machine, &api, protocol);
        for (tool, arguments) in reads() {
            server.ok(tool, &arguments);
        }
        for (_, tool, arguments) in writes() {
            server.ok(tool, &arguments);
        }
        api.settle();
        let asked = api.count(&format!("GET /projects/{PROJECT_ID}"));
        assert_eq!(
            asked,
            1,
            "{protocol:?}: {:#?}",
            api.asked()
                .iter()
                .map(|asked| asked.call.clone())
                .collect::<Vec<_>>()
        );
    }
}

/// Once its results were in, a search made up to four look-ups of its own in
/// the graph for the files it had found, and each used credits. It also asked
/// the linked repositories when the question spelled a word such as "tag" or
/// "repo", if only within "stage" or "reports", and the answer waited for that.
/// A session's later search sends the search and nothing else.
#[test]
fn a_code_search_looks_nothing_up_for_the_files_it_found() {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        for (mode, route) in [
            ("auto", "explore"),
            ("hybrid", "hybrid"),
            ("semantic", "semantic"),
            ("keyword", "keyword"),
        ] {
            let (machine, api) = (Machine::new(), Api::start());
            std::fs::create_dir_all(machine.repo.join("src")).expect("src");
            for file in FILES {
                std::fs::write(machine.repo.join(file), "the cart and its prices\n").expect(file);
            }
            api.log().found = true;
            let mut server = Server::start(&machine, &api, protocol);
            let mut search = |said: &str| {
                api.log().asked.clear();
                let answer = server.call(
                    "search",
                    &in_the_project(json!({"mode": mode, "query": said})),
                );
                for file in FILES {
                    assert!(
                        !answer.error && answer.text.contains(file),
                        "{protocol:?} {mode}: {}",
                        answer.text
                    );
                }
                api.settle();
                let asked = api.asked().into_iter().map(|asked| asked.call);
                asked.collect::<Vec<_>>()
            };
            let first = search("how does the cart work out its prices?");
            assert!(
                !first.iter().any(|call| call.contains("/graph/")),
                "{protocol:?} {mode}: {first:?}"
            );
            let mut later = search("which stage of the checkout reports the prices of the cart?");
            // The answers here do not tell how fresh the index is, so that is
            // asked for.
            later.retain(|call| *call != format!("GET /projects/{PROJECT_ID}/index/status"));
            assert_eq!(
                later,
                [format!("POST /search/{route}")],
                "{protocol:?} {mode}"
            );
        }
    }
}

/// A question that names a pull request asks the linked repositories too. That
/// began once the results were in. The API here holds the results until it was
/// asked.
#[test]
fn a_question_about_a_pull_request_asks_the_repositories_beside_the_search() {
    const SEARCH: &str = "POST /search/keyword";
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        let (machine, api) = (Machine::new(), Api::start());
        {
            let mut log = api.log();
            log.found = true;
            log.hold = vec![(SEARCH, vec![VCS_SEARCH])];
        }
        let answer = Server::start(&machine, &api, protocol).call(
            "search",
            &in_the_project(json!({
                "mode": "keyword", "query": "what did PR #12 change in the prices of the cart?",
            })),
        );
        let row = "[pull_request] PR #12 Round the prices of the cart  · example/shop";
        assert!(
            !answer.error && answer.text.contains(row),
            "{protocol:?}: {}",
            answer.text
        );
        let order = api.log().order.clone();
        let at = |event: String| order.iter().position(|seen| *seen == event);
        let asked = at(format!("asked {VCS_SEARCH}"));
        let answered = at(format!("answered {SEARCH}"));
        assert!(
            asked.is_some() && answered.is_some() && asked < answered,
            "{protocol:?}: {order:#?}"
        );
        // Once, and with the project searched, whose repository comes first.
        let looks = api.asked();
        let looks = looks.iter().filter(|asked| asked.call == VCS_SEARCH);
        assert_eq!(
            looks.map(|look| look.names(PROJECT_ID)).collect::<Vec<_>>(),
            [true],
            "{protocol:?}: {order:#?}"
        );
    }
}

/// A recall's decisions and docs were looked up beside it, but their evidence
/// was asked for only once the recall had been answered, and `ground` read other
/// agents' messages and the feeds after that, one after the other. None of them
/// needs the recall. The API here holds the recall until they were asked.
#[test]
fn a_recall_reads_its_evidence_while_it_runs() {
    const RECALL: &str = "POST /session/recall";
    const EVIDENCE: &str = "POST /session/recall/evidence";
    let said = "how do we rename the cart?";
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        for (tool, arguments, beside) in [
            (
                "session",
                json!({"action": "recall", "query": said}),
                vec![EVIDENCE],
            ),
            (
                "session",
                json!({"action": "ground", "user_message": said}),
                vec![EVIDENCE, "GET /coordination/inbox", "GET /feeds/ground"],
            ),
            (
                "context",
                json!({"user_message": said, "mode": "standard"}),
                vec![EVIDENCE],
            ),
        ] {
            let (machine, api) = (Machine::new(), Api::start());
            {
                let mut log = api.log();
                log.found = true;
                log.hold = vec![(RECALL, beside.clone())];
            }
            let arguments = in_the_project(arguments);
            Server::start(&machine, &api, protocol).ok(tool, &arguments);
            let order = api.log().order.clone();
            let at = |event: String| order.iter().position(|seen| *seen == event);
            let answered = at(format!("answered {RECALL}"));
            for call in beside {
                let asked = at(format!("asked {call}"));
                assert!(
                    asked.is_some() && answered.is_some() && asked < answered,
                    "{protocol:?} {tool} {arguments}: {call}: {order:#?}"
                );
                assert_eq!(api.count(call), 1, "{protocol:?} {tool}: {order:#?}");
            }
        }
    }
}

/// The account was asked for after every other request of the call had been
/// answered. The API here holds one of those answers until it is asked.
#[test]
fn context_and_init_learn_the_account_beside_their_other_requests() {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        for (held, tool, arguments) in [
            (
                "POST /context/smart",
                "context",
                json!({"user_message": "how do we rename the cart?", "mode": "standard"}),
            ),
            (
                "POST /session/init",
                "init",
                json!({"context_hint": "how do we rename the cart?"}),
            ),
        ] {
            let (machine, api) = (Machine::new(), Api::start());
            api.log().hold = vec![(held, vec!["GET /auth/me"])];
            let mut arguments = in_the_project(arguments);
            if tool == "init" {
                arguments["folder_path"] = json!(machine.repo);
            }
            Server::start(&machine, &api, protocol).ok(tool, &arguments);
            let order = api.log().order.clone();
            let at = |event: &str| order.iter().position(|seen| seen == event);
            let (account, answered) = (at("asked GET /auth/me"), at(&format!("answered {held}")));
            assert!(
                account.is_some() && answered.is_some() && account < answered,
                "{protocol:?} {tool}: {order:#?}"
            );
        }
    }
}

/// The state of an index that only the API knows, the session before a
/// compaction and the messages that wait.
const ASKED_BESIDE_INIT: [&str; 3] = [
    "GET /projects/33333333-3333-4333-8333-333333333333/index/status",
    "POST /session/restore",
    "GET /coordination/inbox",
];

/// An `init` after a compaction, for a folder that this machine does not have.
fn init_after_a_compaction() -> Value {
    in_the_project(json!({
        "folder_path": "/home/ada/shop",
        "session_id": "the-session-before",
        "is_post_compact": true,
    }))
}

/// `run` with each kind of server: a local one that was started before, spoken
/// to in either protocol, and a gateway. It gets the server's name, its API and
/// a way to call `init`.
fn on_each_server(run: impl Fn(&str, &Api, &mut dyn FnMut(&Value) -> Answer)) {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        let (machine, api) = (Machine::new(), Api::start());
        let mut server = server_in_the_folder(&machine, &api, protocol);
        run(&format!("{protocol:?}"), &api, &mut |arguments| {
            server.call("init", arguments)
        });
    }
    let api = Api::start();
    let gateway = Gateway::start(&api);
    run("gateway", &api, &mut |arguments| {
        let answer = gateway.call("ada~1", "a-session", "init", arguments);
        let message = answer
            .lines()
            .map(|line| line.trim_start_matches("data:").trim())
            .find_map(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .filter(Value::is_object)
            });
        Answer::of(&message.unwrap_or_else(|| panic!("the gateway: {answer}")))
    });
}

/// [`init_after_a_compaction`], as each kind of server sends it on. By then the
/// API is as `set` makes it. `check` gets the answer and what the API was asked
/// for it.
fn init_through_each_server(set: impl Fn(&mut Log), check: impl Fn(&str, &Answer, &Log)) {
    on_each_server(|server, api, init| {
        api.forget();
        set(&mut api.log());
        let answer = init(&init_after_a_compaction());
        check(server, &answer, &api.log());
    });
}

/// They were asked for one after another, each after the one before had been
/// answered. The API here holds the answer to the session until it was asked for
/// all of them.
#[test]
fn init_asks_for_all_else_beside_its_session() {
    init_through_each_server(
        |log| log.hold = vec![("POST /session/init", ASKED_BESIDE_INIT.to_vec())],
        |server, answer, log| {
            assert!(!answer.error, "{server}: {}", answer.text);
            let at = |event: &str| log.order.iter().position(|seen| seen == event);
            let started = at("answered POST /session/init");
            for call in ASKED_BESIDE_INIT {
                let asked = at(&format!("asked {call}"));
                assert!(
                    asked.is_some() && started.is_some() && asked < started,
                    "{server} {call}: {:#?}",
                    log.order
                );
                let times = log.asked.iter().filter(|asked| asked.call == call).count();
                assert_eq!(times, 1, "{server} {call}: {:#?}", log.order);
            }
            for shown in [
                "Project index is ready (7 files",
                "Restored in",
                "A message for",
            ] {
                assert!(
                    answer.text.contains(shown),
                    "{server} {shown}: {}",
                    answer.text
                );
            }
        },
    );
}

/// The API can start the session in another project than the one it was sent.
/// What was asked for the first one is not shown.
#[test]
fn init_shows_only_what_it_asked_for_the_project_it_starts_in() {
    init_through_each_server(
        |log| log.starts_in = Some(FOLDER_PROJECT_ID),
        |server, answer, _| {
            assert!(!answer.error, "{server}: {}", answer.text);
            let shown: Vec<&str> = answer
                .text
                .lines()
                .filter(|line| {
                    ["index is ready", "Restored in", "A message for"]
                        .iter()
                        .any(|part| line.contains(part))
                })
                .collect();
            assert_eq!(shown.len(), 3, "{server}: {}", answer.text);
            for line in shown {
                assert!(
                    !line.contains(PROJECT_ID)
                        && (line.contains(FOLDER_PROJECT_ID) || line.contains("(9 files")),
                    "{server}: {line}"
                );
            }
        },
    );
}

/// An index can get ready while the session starts, and the sync bridge can
/// confirm the checkout. `init` then says what holds after the start, not what
/// it was told before.
#[test]
fn init_looks_again_at_an_index_that_was_not_ready_before_its_start() {
    let not_ready: fn(bool, &str) -> Value = |started, query| match started {
        true => an_index(7, query, true),
        false => json!({"indexed": false, "indexed_file_count": 0}),
    };
    let not_confirmed: fn(bool, &str) -> Value = |started, query| an_index(7, query, started);
    for index in [not_ready, not_confirmed] {
        init_through_each_server(
            |log| {
                log.index = Some(index);
                log.hold = vec![("POST /session/init", vec![ASKED_BESIDE_INIT[0]])];
            },
            |server, answer, log| {
                assert!(
                    answer.text.contains("Project index is ready (7 files")
                        && !answer.text.contains("did not confirm"),
                    "{server}: {} {:#?}",
                    answer.text,
                    log.order
                );
            },
        );
    }
}

/// One session can go from one checkout to another. What it was told of the
/// first says nothing of the second.
#[test]
fn init_shows_the_index_of_the_checkout_it_names() {
    // As many files as the letters of the checkout's name add up to.
    let files_of = |query: &str| query.bytes().map(usize::from).sum::<usize>();
    on_each_server(|server, api, init| {
        let shown = ["/home/ada/shop", "/home/ada/shop-of-another-branch"].map(|folder| {
            api.forget();
            api.log().index =
                Some(|_, query| an_index(query.bytes().map(usize::from).sum(), query, true));
            let mut arguments = init_after_a_compaction();
            arguments["folder_path"] = json!(folder);
            let answer = init(&arguments);
            let asked = api.asked();
            let of_the_index: Vec<&Asked> = asked
                .iter()
                .filter(|asked| asked.call == ASKED_BESIDE_INIT[0])
                .collect();
            assert_eq!(of_the_index.len(), 1, "{server} {folder}: {asked:#?}");
            let files = files_of(&of_the_index[0].query);
            assert!(
                answer
                    .text
                    .contains(&format!("Project index is ready ({files} files")),
                "{server} {folder}: {files} {}",
                answer.text
            );
            files
        });
        assert_ne!(shown[0], shown[1], "{server}");
    });
}

/// What was saved of a session can stand under the id its client's hooks know,
/// and the start is what links the two: a restore that came before it found
/// nothing, and is asked for again.
#[test]
fn init_restores_a_session_that_only_its_start_makes_known() {
    init_through_each_server(
        |log| {
            log.linked_by_the_start = true;
            log.hold = vec![("POST /session/init", vec!["POST /session/restore"])];
        },
        |server, answer, log| {
            assert!(
                !answer.error && answer.text.contains("Restored in"),
                "{server}: {} {:#?}",
                answer.text,
                log.order
            );
        },
    );
}

/// A refused request starts the session again as it was and is sent once more.
/// Beside a start that would put back the scope this start replaces: there it
/// waits for the start, and is then asked for again.
#[test]
fn a_refusal_beside_an_init_does_not_start_the_session_as_it_was() {
    on_each_server(|server, api, init| {
        let mut before = init_after_a_compaction();
        before["folder_path"] = json!("/home/ada/shop-of-another-branch");
        let started = init(&before);
        assert!(!started.error, "{server}: {}", started.text);
        api.forget();
        {
            let mut log = api.log();
            log.refuses_beside_a_start = true;
            log.hold = vec![("POST /session/init", ASKED_BESIDE_INIT.to_vec())];
        }
        let answer = init(&init_after_a_compaction());
        let log = api.log();
        let statuses = |call: &str| -> Vec<u16> {
            let of_the_call = log.asked.iter().filter(|asked| asked.call == call);
            of_the_call.map(|asked| asked.status).collect()
        };
        assert_eq!(
            statuses("POST /session/init"),
            [200],
            "{server}: {:#?}",
            log.order
        );
        for call in ASKED_BESIDE_INIT {
            assert_eq!(
                statuses(call),
                [403, 200],
                "{server} {call}: {:#?}",
                log.order
            );
        }
        for shown in [
            "Project index is ready (7 files",
            "Restored in",
            "A message for",
        ] {
            assert!(
                !answer.error && answer.text.contains(shown),
                "{server} {shown}: {}",
                answer.text
            );
        }
    });
}

/// A session that the API refuses to start is said to be refused at once. The
/// API here answers the restore only long after.
#[test]
fn an_init_that_is_refused_waits_for_nothing_else() {
    init_through_each_server(
        |log| {
            log.refuses_to_start = true;
            log.hold = vec![
                ("POST /session/init", ASKED_BESIDE_INIT.to_vec()),
                ("POST /session/restore", vec!["GET /never"]),
            ];
        },
        |server, answer, log| {
            assert!(
                answer.error && answer.text.contains("This session cannot start"),
                "{server}: {}",
                answer.text
            );
            assert!(
                !log.order
                    .contains(&"answered POST /session/restore".to_string()),
                "{server}: {:#?}",
                log.order
            );
        },
    );
}

/// The question about the index names its workspace in a header, and a local
/// server has none to name before its first start: that one asks after it.
#[test]
fn a_first_init_asks_for_the_index_in_the_workspace_it_starts_in() {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        let (machine, api) = (Machine::new(), Api::start());
        api.log().waiting = true;
        let answer =
            Server::start(&machine, &api, protocol).call("init", &init_after_a_compaction());
        assert!(
            answer.text.contains("Project index is ready (7 files"),
            "{protocol:?}: {}",
            answer.text
        );
        let of_the_index: Vec<Asked> = api
            .asked()
            .into_iter()
            .filter(|asked| asked.call == ASKED_BESIDE_INIT[0])
            .collect();
        assert_eq!(of_the_index.len(), 1, "{protocol:?}: {of_the_index:#?}");
        assert_eq!(
            of_the_index[0].workspace.as_deref(),
            Some(WORKSPACE_ID),
            "{protocol:?}"
        );
    }
}

/// What a local session sends beside the requests of its calls, and the row of
/// `docs/data-handling.md` that says so.
const SENT_BESIDE_THE_CALLS: [(&str, &str); 2] = [
    ("POST /activation/events", "| Usage metadata |"),
    ("POST /coordination/check-in", "| Agent check-in |"),
];

/// The requests that the calls of [`sent_by_a_session`] are made of. A new one
/// joins this list only when the call cannot do its work without it; anything
/// else is a row of the document first.
const SENT_BY_THE_CALLS: [&str; 21] = [
    "POST /context/hook",
    "POST /context/smart",
    "POST /diagrams",
    "POST /docs",
    "POST /docs/roadmap",
    "POST /handoffs",
    "POST /lessons",
    "POST /memory/decisions",
    "POST /memory/events",
    "POST /memory/events/ingest",
    "POST /memory/nodes",
    "POST /memory/search",
    "POST /plans",
    "POST /search/explore",
    "POST /search/keyword",
    "POST /session/init",
    "POST /session/recall",
    "POST /session/remember",
    "POST /tasks",
    "POST /tickets",
    "POST /todos",
];

/// Every address a local session sends something to: `init`, `context`, each
/// read and each write, all of them twice, and a call that fails.
fn sent_by_a_session(protocol: Protocol, settings: &[(&str, &str)]) -> BTreeSet<String> {
    let machine = Machine::new();
    let api = Api::start();
    let mut server = Server::start_with(&machine, &api, protocol, settings);
    let start = in_the_project(json!({"folder_path": machine.repo}));
    let turn = in_the_project(json!({"user_message": "How do we rename the cart?"}));
    let mut calls = vec![("init", start), ("context", turn)];
    calls.extend(reads());
    calls.extend(
        writes()
            .into_iter()
            .map(|(_, tool, arguments)| (tool, arguments)),
    );
    calls.push((
        "memory",
        in_the_project(json!({"action": "no_such_action"})),
    ));
    for (tool, arguments) in calls {
        for _ in 0..2 {
            server.call(tool, &arguments);
            // The same call as an operation, where the tools are listed so.
            server.call(
                "execute_operation",
                &json!({"name": tool, "arguments": arguments}),
            );
        }
    }
    for (tool, arguments) in [
        ("tool_search", json!({"query": "rename"})),
        ("operations", json!({"query": "rename"})),
        (
            "batch_operations",
            json!({"operations": [{"name": "memory", "arguments": reads()[0].1}]}),
        ),
    ] {
        server.call(tool, &arguments);
        server.call(tool, &arguments);
    }
    api.settle();
    api.asked()
        .into_iter()
        .filter(|asked| !asked.call.starts_with("GET "))
        .map(|asked| {
            asked
                .call
                .replace(PROJECT_ID, "{id}")
                .replace(RECORD_ID, "{id}")
        })
        .collect()
}

/// 1.0.214 told the API of each tool call: the tool, how long it took and
/// whether it failed. The document did not say so and no setting ended it.
#[test]
fn a_local_session_sends_only_what_its_calls_need_and_the_privacy_document_names() {
    let document = include_str!("../../../docs/data-handling.md");
    for (call, row) in SENT_BESIDE_THE_CALLS {
        assert!(
            document.lines().any(|line| line.starts_with(row)),
            "{call}: no row {row}"
        );
    }
    let known: BTreeSet<String> = SENT_BESIDE_THE_CALLS
        .iter()
        .map(|(call, _)| *call)
        .chain(SENT_BY_THE_CALLS)
        .map(str::to_string)
        .collect();
    let agentic = ("CONTEXTSTREAM_TOOL_SURFACE_PROFILE", "openai_agentic");
    let router = ("CONTEXTSTREAM_ROUTER_MODE", "true");
    let off = ("CONTEXTSTREAM_ACTIVATION_EVENTS", "off");
    let sessions: [(Protocol, &[(&str, &str)]); 5] = [
        (Protocol::Sessions, &[]),
        (Protocol::Stateless, &[]),
        (Protocol::Sessions, &[agentic]),
        (Protocol::Sessions, &[router]),
        (Protocol::Sessions, &[off]),
    ];
    let sent: Vec<_> = std::thread::scope(|scope| {
        let running = sessions.map(|(protocol, settings)| {
            scope.spawn(move || (protocol, settings, sent_by_a_session(protocol, settings)))
        });
        running
            .into_iter()
            .map(|session| session.join().expect("a session"))
            .collect()
    });
    let mut unknown: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (protocol, settings, sent) in &sent {
        for call in sent.difference(&known) {
            let session = format!("{protocol:?} {settings:?}");
            unknown.entry(call).or_default().push(session);
        }
    }
    assert!(
        unknown.is_empty(),
        "sent to an address that is on neither list: {unknown:#?}"
    );
    for (protocol, settings, sent) in sent {
        assert!(sent.contains("POST /session/init"), "{sent:?}");
        assert_eq!(
            sent.contains("POST /activation/events"),
            !settings.contains(&off),
            "{protocol:?} {settings:?}: {sent:?}"
        );
    }
}

/// A second `context` within the minute asks for no account.
#[test]
fn the_account_is_asked_for_once() {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        let (machine, api) = (Machine::new(), Api::start());
        let mut server = Server::start(&machine, &api, protocol);
        for message in ["how do we rename the cart?", "who owns the billing page?"] {
            server.ok(
                "context",
                &in_the_project(json!({"user_message": message, "mode": "standard"})),
            );
        }
        api.settle();
        assert_eq!(api.count("GET /auth/me"), 1, "{protocol:?}");
    }
}

#[test]
fn a_project_the_api_refuses_is_asked_for_again() {
    let the_project = format!("GET /projects/{PROJECT_ID}");
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        let (machine, api) = (Machine::new(), Api::start());
        let mut server = Server::start(&machine, &api, protocol);
        let decisions = in_the_project(json!({"action": "decisions"}));
        server.ok("memory", &decisions);
        api.put_the_project(Named::Gone);
        // The kept project says it is there; the API does not.
        server.call("memory", &decisions);
        assert_eq!(api.count(&the_project), 1, "{protocol:?}");
        let answer = server.call("memory", &decisions);
        assert_eq!(api.count(&the_project), 2, "{protocol:?}");
        assert!(
            answer.text.contains(PROJECT_ID) && answer.text.contains("no longer exists"),
            "{protocol:?}: {}",
            answer.text
        );
    }
}

/// One write, as the API saw it and as the caller was told.
#[derive(Debug, PartialEq)]
struct Outcome {
    /// Each write that the API accepted: the call and the project it names.
    accepted: Vec<(String, Option<String>)>,
    error: bool,
}

impl Outcome {
    fn refused_and_written_nowhere(&self) -> bool {
        self.error && self.accepted.is_empty()
    }
}

/// A server whose session knows its folder, whose project is not the one the
/// writes name.
fn server_in_the_folder(machine: &Machine, api: &Api, protocol: Protocol) -> Server {
    let mut server = Server::start(machine, api, protocol);
    server.ok(
        "init",
        &json!({"folder_path": machine.repo, "workspace_id": WORKSPACE_ID, "project_id": FOLDER_PROJECT_ID}),
    );
    server
}

fn written(api: &Api, server: &mut Server, tool: &str, arguments: &Value) -> (Outcome, String) {
    let before = api.asked().len();
    let answer = server.call(tool, arguments);
    let accepted = api.asked()[before..]
        .iter()
        .filter(|asked| asked.accepted_write())
        .map(|asked| {
            (
                asked.call.clone(),
                asked.body["project_id"].as_str().map(str::to_string),
            )
        })
        .collect();
    let outcome = Outcome {
        accepted,
        error: answer.error,
    };
    (outcome, answer.text)
}

/// Every write with the project it names where `named` says, by a process that
/// did not look at that project before.
fn without_a_kept_project(
    protocol: Protocol,
    named: Named,
) -> Vec<(&'static str, Outcome, String)> {
    let (machine, api) = (Machine::new(), Api::start());
    let mut server = server_in_the_folder(&machine, &api, protocol);
    api.put_the_project(named);
    writes()
        .into_iter()
        .map(|(kind, tool, arguments)| {
            let (outcome, text) = written(&api, &mut server, tool, &arguments);
            (kind, outcome, text)
        })
        .collect()
}

/// The same writes, each made twice by a process that looked at the project
/// just before, while it was still here.
fn with_a_kept_project(
    protocol: Protocol,
    named: Named,
) -> Vec<(&'static str, [(Outcome, String); 2])> {
    let (machine, api) = (Machine::new(), Api::start());
    let the_project = format!("GET /projects/{PROJECT_ID}");
    writes()
        .into_iter()
        .map(|(kind, tool, arguments)| {
            api.put_the_project(Named::Here);
            let mut server = server_in_the_folder(&machine, &api, protocol);
            let before = api.count(&the_project);
            server.ok("memory", &in_the_project(json!({"action": "decisions"})));
            assert_eq!(api.count(&the_project), before + 1, "{kind}: not looked at");
            api.put_the_project(named);
            let both = [(); 2].map(|()| written(&api, &mut server, tool, &arguments));
            (kind, both)
        })
        .collect()
}

/// The control of the next two: with the project here, each write is one
/// accepted request that names it.
#[test]
fn each_write_goes_to_the_project_it_names() {
    for (kind, outcome, text) in without_a_kept_project(Protocol::Sessions, Named::Here) {
        let projects: Vec<_> = outcome
            .accepted
            .iter()
            .map(|(_, project)| project.as_deref())
            .collect();
        assert_eq!(projects, [Some(PROJECT_ID)], "{kind}: {outcome:?} {text}");
        assert!(!outcome.error, "{kind}: {text}");
    }
}

/// The project was deleted, or the person lost access to it, after the process
/// looked at it: the API refuses the write, and it is written nowhere else.
#[test]
fn a_write_whose_kept_project_is_gone_is_written_nowhere() {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        for (kind, both) in with_a_kept_project(protocol, Named::Gone) {
            for (outcome, text) in both {
                assert!(
                    outcome.refused_and_written_nowhere() && text.contains("not found"),
                    "{protocol:?} {kind}: {outcome:?} {text}"
                );
            }
        }
    }
}

/// Wherever the project went after the process looked at it, no write lands
/// where a process that had not looked would not have put it. One that the API
/// refuses is written nowhere, and the refusal ends what was kept: the write
/// after it ends as in the other process.
#[test]
fn a_write_with_a_kept_project_goes_nowhere_that_one_without_would_not() {
    for named in [Named::Gone, Named::Elsewhere] {
        let kept = with_a_kept_project(Protocol::Sessions, named);
        let without = without_a_kept_project(Protocol::Sessions, named);
        for ((kind, [(first, first_text), (second, second_text)]), (_, without, without_text)) in
            kept.into_iter().zip(without)
        {
            assert!(
                first == without || first.refused_and_written_nowhere(),
                "{named:?} {kind}: {first:?} {first_text}\nwithout: {without:?} {without_text}"
            );
            assert_eq!(
                second, without,
                "{named:?} {kind}, the second time: {second_text}\nwithout: {without_text}"
            );
        }
    }
}

/// The end of a credential that is a sign-in's bearer token and no API key:
/// one in three parts, which this gateway cannot verify and the API does.
const SIGNED_IN: &str = ".signed.in";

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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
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

    /// A call in the MCP session `session`, under `credential`.
    fn call(&self, credential: &str, session: &str, tool: &str, arguments: &Value) -> String {
        let answer = self.send(credential, session, tool, arguments);
        assert!(answer.starts_with("HTTP/1.1 200"), "{credential}: {answer}");
        answer
    }

    /// [`Self::call`], whatever the gateway answers.
    fn send(&self, credential: &str, session: &str, tool: &str, arguments: &Value) -> String {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}})
        .to_string();
        let credential = if credential.ends_with(SIGNED_IN) {
            format!("Authorization: Bearer {credential}")
        } else {
            format!("X-API-Key: {credential}")
        };
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{credential}\r\nMcp-Session-Id: {session}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.port,
            body.len()
        );
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("the gateway");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("timeout");
        stream.write_all(request.as_bytes()).expect("write");
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        answer
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Two people, and one of them with a second key, call through one gateway
/// process, partly in the same MCP session. What a call asks the API for it
/// asks under its own credential, and what it says of the account is that
/// credential's. The same after a restart, and with bearer tokens.
#[test]
fn nothing_kept_for_one_credential_answers_another() {
    let api = Api::start();
    // Bo may not open the project that Ada works in.
    api.log().without_project.insert("bo".to_string());
    let the_project = format!("GET /projects/{PROJECT_ID}");
    let decisions = in_the_project(json!({"action": "decisions"}));
    // Of the workspace, which both may read: the project Bo is refused.
    let turn = json!({
        "user_message": "how do we rename the cart?", "mode": "standard",
        "workspace_id": WORKSPACE_ID,
    });
    for (run, kind) in [
        ("with keys", ""),
        ("with keys after a restart", ""),
        ("signed in", SIGNED_IN),
        ("signed in after a restart", SIGNED_IN),
    ] {
        let named = |credential: &str| format!("{credential}{kind}");
        let gateway = Gateway::start(&api);
        let start = api.asked().len();
        for (credential, session) in [
            ("ada~1", "session-of-ada"),
            ("bo~1", "session-of-bo"),
            ("ada~1", "session-of-ada"),
            // The same session under a key that replaced the first.
            ("ada~2", "session-of-ada"),
            // Another person's credential on that session.
            ("bo~1", "session-of-ada"),
            ("ada~2", "session-of-ada"),
        ] {
            let credential = named(credential);
            let before = api.asked().len();
            gateway.call(&credential, session, "memory", &decisions);
            let answer = gateway.call(&credential, session, "context", &turn);
            for kind in ["individual", "team"] {
                assert_eq!(
                    answer.contains(&format!("account_type={kind}")),
                    kind == account_type(&credential),
                    "{run}, {credential} in {session}: {answer}"
                );
            }
            api.settle();
            for asked in &api.asked()[before..] {
                assert_eq!(asked.credential, credential, "{run}: {}", asked.call);
            }
        }
        let asked = &api.asked()[start..];
        let count = |call: &str, credential: &str| {
            asked
                .iter()
                .filter(|asked| asked.call == call && asked.credential == named(credential))
                .count()
        };
        for credential in ["ada~1", "ada~2"] {
            assert_eq!(count(&the_project, credential), 1, "{run}: {credential}");
        }
        assert!(
            count(&the_project, "bo~1") >= 1,
            "{run}: Bo was answered from what is kept for Ada"
        );
        for credential in ["ada~1", "ada~2", "bo~1"] {
            assert!(
                (1..=2).contains(&count("GET /auth/me", credential)),
                "{run}: {credential}: once for its account, at most once more for whose it is"
            );
        }
    }
}

/// What is kept about a caller answers nothing itself: the call after a key or
/// a token was revoked is refused.
#[test]
fn a_revoked_credential_is_refused_by_the_very_next_call_of_the_gateway() {
    let api = Api::start();
    let gateway = Gateway::start(&api);
    let project = in_the_project(json!({"action": "decisions"}));
    for credential in ["ada~3".to_string(), format!("ada~4{SIGNED_IN}")] {
        let answer = gateway.call(&credential, "a-session", "memory", &project);
        assert!(!answer.contains("[ERROR]"), "{credential}: {answer}");
        api.log().revoked.insert(credential.clone());
        // Another question: a gateway answers the same one from what it keeps
        // for a key, for some seconds.
        let mut another = project.clone();
        another["query"] = json!("the cart");
        let answer = gateway.send(&credential, "a-session", "memory", &another);
        assert!(
            answer.starts_with("HTTP/1.1 401") || answer.contains("[ERROR]"),
            "{credential}: {answer}"
        );
        if credential.ends_with(SIGNED_IN) {
            let answer = gateway.send(&credential, "a-session", "memory", &project);
            assert!(
                answer.starts_with("HTTP/1.1 401") || answer.contains("[ERROR]"),
                "{credential}: {answer}"
            );
        }
    }
}

/// A workspace or a project is kept for minutes, so that calls about what is in
/// it need no look-up. Asked for itself, it is read from the API each time, and
/// the answer is the one the API gives this caller now.
#[test]
fn a_workspace_or_project_asked_for_itself_is_read_from_the_api() {
    let api = Api::start();
    let gateway = Gateway::start(&api);
    let workspace = json!({"action": "get", "workspace_id": WORKSPACE_ID});
    let project = in_the_project(json!({"action": "get"}));
    let refused = |answer: &str| answer.starts_with("HTTP/1.1 401") || answer.contains("[ERROR]");
    for credential in ["ada~5".to_string(), format!("ada~6{SIGNED_IN}")] {
        for (tool, arguments, id) in [
            ("workspace", &workspace, WORKSPACE_ID),
            ("project", &project, PROJECT_ID),
        ] {
            let before = api.asked().len();
            for _ in 0..2 {
                let answer = gateway.call(&credential, "a-session", tool, arguments);
                assert!(
                    !refused(&answer) && answer.contains(id),
                    "{credential}, {tool}: {answer}"
                );
            }
            let itself = format!("GET /{tool}s/{id}");
            let read = api.asked()[before..]
                .iter()
                .filter(|asked| asked.call == itself)
                .count();
            assert!(
                read >= 2,
                "{credential}, {tool}: read {read} times for 2 calls"
            );
        }
        api.log().revoked.insert(credential.clone());
        for (tool, arguments) in [("workspace", &workspace), ("project", &project)] {
            let answer = gateway.send(&credential, "a-session", tool, arguments);
            assert!(refused(&answer), "{credential}, {tool}: {answer}");
        }
    }
    // Bo loses the project, and nothing else.
    let answer = gateway.call("bo~5", "session-of-bo", "project", &project);
    assert!(!refused(&answer), "{answer}");
    api.log().without_project.insert("bo".to_string());
    let answer = gateway.send("bo~5", "session-of-bo", "project", &project);
    assert!(refused(&answer), "{answer}");
}

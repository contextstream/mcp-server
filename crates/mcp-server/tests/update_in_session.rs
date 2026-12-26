//! A release that a local server installs in the middle of a session and goes
//! on as, in its own process (`src/handover.rs`). The client knows nothing of
//! it, so for the client nothing changes:
//!
//! - Every call is answered, once, however many the client has under way, and
//!   also when it ends its session in the middle of the change.
//! - The session goes on as it was, without another `init`: its workspace and
//!   project, its id, the run it reports on, and the choice not to save the
//!   conversation.
//! - What a call started and its answer spoke of comes to its end: an index,
//!   a sign-in in the browser.
//! - A new release that is told nothing of the session (an older one started
//!   it) serves all the same, and one that cannot be started changes nothing.
//!
//! The binary under test in a home of its own, a release whose binary goes on
//! as the binary under test, and an API on this machine that keeps every
//! request.
#![cfg(unix)]

#[path = "support/release_machine.rs"]
mod release_machine;

use release_machine::{version, Machine, BINARY};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
const RECORD_ID: &str = "55555555-5555-4555-8555-555555555555";
const NEW_RELEASE: &str = "99.0.0";

/// How long a call may take on a busy machine. One without an answer by then
/// was lost.
const CALL_WAIT: Duration = Duration::from_secs(60);

/// How long the API takes to answer: longer than a client needs to send the
/// calls of one turn.
const API_TIME: Duration = Duration::from_millis(40);
const SLOW_API_TIME: Duration = Duration::from_millis(500);

#[derive(Clone, Debug)]
struct Asked {
    /// `POST /session/init`: without the API's prefix and the query.
    call: String,
    body: Value,
}

/// A stand-in for the API that keeps every request. To the first `init` it
/// says that there is a newer release.
#[derive(Clone)]
struct Api {
    url: String,
    asked: Arc<Mutex<Vec<Asked>>>,
    /// The one call that takes [`SLOW_API_TIME`].
    slow: Option<&'static str>,
}

impl Api {
    fn start() -> Self {
        Self::slow_at(None)
    }

    fn slow_at(slow: Option<&'static str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let api = Self {
            url: format!("http://{}", listener.local_addr().expect("address")),
            asked: Arc::default(),
            slow,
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

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().expect("log").clone()
    }

    /// The requests of `call`, in the order they came.
    fn requests(&self, call: &str) -> Vec<Asked> {
        self.asked()
            .into_iter()
            .filter(|asked| asked.call == call)
            .collect()
    }

    fn serve(&self, mut stream: TcpStream) {
        let Some(asked) = read_request(&mut stream) else {
            return;
        };
        let text = match asked.call.as_str() {
            "POST /auth/device/start" => json!({
                "device_code": "a-device", "user_code": "ABCD-EFGH",
                "verification_uri": "https://contextstream.io/device",
                "interval": 1, "expires_in": 900,
            }),
            "POST /auth/device/token" => json!({"status": "denied"}),
            _ => json!({"success": true, "data": answer(&asked)}),
        }
        .to_string();
        let time = if self.slow == Some(asked.call.as_str()) {
            SLOW_API_TIME
        } else {
            API_TIME
        };
        self.asked.lock().expect("log").push(asked);
        std::thread::sleep(time);
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Asked> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split(' ');
    let (method, target) = (parts.next()?.to_string(), parts.next()?.to_string());
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let path = target.split('?').next()?;
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    Some(Asked {
        call: format!("{method} {path}"),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
}

fn answer(asked: &Asked) -> Value {
    let day = "2026-01-01T00:00:00Z";
    match asked.call.as_str() {
        "GET /auth/me" => json!({
            "id": RECORD_ID,
            "account_context": {
                "user_id": RECORD_ID, "account_type": "team", "team_name": "Ada",
            },
        }),
        "POST /session/init" => json!({
            "session_id": "update-session",
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
            "workspace": {"id": WORKSPACE_ID, "name": "update", "created_at": day, "updated_at": day},
            "version_notice": {"behind": true, "upgrade_command": "contextstream-mcp update"},
        }),
        "POST /run-progress/report" => json!({
            "recorded": true,
            "run": {
                "run_id": RECORD_ID, "run_key": asked.body["run_key"], "status": "running",
            },
        }),
        call if call.starts_with("GET /projects/") => json!({
            "id": PROJECT_ID, "name": "update", "workspace_id": WORKSPACE_ID,
            "created_at": day, "updated_at": day,
        }),
        call if call.starts_with("GET /workspaces/") => json!({
            "id": WORKSPACE_ID, "name": "update", "created_at": day, "updated_at": day,
        }),
        "GET /docs" | "GET /memory/decisions" | "GET /lessons" => json!([]),
        _ => json!({
            "id": RECORD_ID, "title": "stored", "content": "stored",
            "workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID,
            "created_at": day, "updated_at": day, "context": "ready",
            "items": [], "results": [],
        }),
    }
}

/// How the client speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    /// `initialize` first, then calls in that session.
    Sessions,
    /// Everything a call needs comes with it (2026-07-28).
    Stateless,
}

/// The editor's side: the copy of the binary in `~/.contextstream/bin`, over
/// stdio.
struct Editor {
    child: Child,
    /// None once the editor ended the session.
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
    protocol: Protocol,
    last_id: u64,
}

impl Editor {
    /// The editor of a machine for which the release folder `release` holds
    /// the latest release.
    fn start(machine: &Machine, api: &Api, protocol: Protocol, release: &Path) -> Self {
        std::fs::create_dir_all(machine.project.join(".contextstream")).expect("folder");
        std::fs::write(
            machine.project.join(".contextstream/config.json"),
            json!({"workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID}).to_string(),
        )
        .expect("config");
        let mut command = machine.command(&machine.managed, release);
        for proxy in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
        ] {
            command.env(proxy, "http://127.0.0.1:9");
        }
        let mut child = command
            .env("NO_PROXY", "127.0.0.1")
            .env("CONTEXTSTREAM_API_URL", &api.url)
            .env("CONTEXTSTREAM_API_KEY", "cs_update_test_not_a_real_key")
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(server_log(machine)).expect("log"))
            .spawn()
            .expect("run contextstream-mcp");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let message = serde_json::from_str(&line)
                    .unwrap_or_else(|error| panic!("not a message ({error}): {line}"));
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        let mut editor = Self {
            child,
            stdin,
            lines,
            protocol,
            last_id: 0,
        };
        let first = match protocol {
            Protocol::Sessions => editor.ask(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "claude-code", "version": "2.1.0"},
                }),
            ),
            Protocol::Stateless => editor.ask("server/discover", json!({})),
        };
        editor.answers(&[first]);
        if protocol == Protocol::Sessions {
            editor.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        }
        editor
    }

    fn send(&mut self, message: &Value) {
        // One write a message, as an editor sends it.
        self.stdin
            .as_mut()
            .expect("the session goes on")
            .write_all(format!("{message}\n").as_bytes())
            .expect("write");
    }

    /// Sends a request and does not wait for its answer.
    fn ask(&mut self, method: &str, mut params: Value) -> u64 {
        self.last_id += 1;
        let id = self.last_id;
        if self.protocol == Protocol::Stateless {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {"name": "claude-code", "version": "2.1.0"},
                "io.modelcontextprotocol/clientCapabilities": {},
            });
        }
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn ask_tool(&mut self, name: &str, arguments: Value) -> u64 {
        self.ask("tools/call", json!({"name": name, "arguments": arguments}))
    }

    /// The answers to the requests `ids`, which are all that was asked and not
    /// answered. An answer to anything else fails the test: it was given
    /// twice, or nobody asked.
    fn answers(&mut self, ids: &[u64]) -> BTreeMap<u64, Value> {
        let mut answers = BTreeMap::new();
        let deadline = Instant::now() + CALL_WAIT;
        while answers.len() < ids.len() {
            let wait = deadline.saturating_duration_since(Instant::now());
            let message = match self.lines.recv_timeout(wait) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let lost: Vec<_> = ids.iter().filter(|id| !answers.contains_key(*id)).collect();
                    panic!("no answer to {lost:?} of {ids:?}");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("the server ended: {:?}", self.child.wait())
                }
            };
            if message.get("method").is_some() {
                continue;
            }
            let id = message["id"].as_u64().unwrap_or(0);
            assert!(ids.contains(&id), "nobody waits for {message}");
            assert!(answers.insert(id, message).is_none(), "{id} came twice");
        }
        answers
    }

    fn call(&mut self, name: &str, arguments: Value) -> String {
        let id = self.ask_tool(name, arguments.clone());
        let answer = self.answers(&[id]).remove(&id).expect("answer");
        let text: String = answer["result"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect();
        assert!(
            answer.get("error").is_none() && answer["result"]["isError"] != json!(true),
            "{name} {arguments}: {answer}"
        );
        text
    }

    /// Ends the session at once, with the requests `ids` not answered yet: the
    /// server answers them and ends too.
    fn end(mut self, ids: &[u64]) {
        drop(self.stdin.take());
        self.answers(ids);
        let deadline = Instant::now() + CALL_WAIT;
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("status") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "the server goes on without a client"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "{status}");
        let more: Vec<Value> = self.lines.iter().collect();
        assert!(
            more.iter().all(|line| line.get("method").is_some()),
            "{more:?}"
        );
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where the server under test logs.
fn server_log(machine: &Machine) -> PathBuf {
    machine.root.path().join("server.log")
}

fn log_of(machine: &Machine) -> String {
    std::fs::read_to_string(server_log(machine)).expect("log")
}

/// How often the new release was started as this session's server.
fn starts(machine: &Machine) -> usize {
    machine
        .new_binary_calls()
        .iter()
        .filter(|call| *call == "serves")
        .count()
}

/// What the client asks in one turn: several calls at once, and a request the
/// server answers beside them.
fn begin_a_turn(editor: &mut Editor) -> Vec<u64> {
    let mut ids: Vec<u64> = (0..3)
        .map(|part| {
            let query = format!("part {part} of a turn");
            editor.ask_tool("memory", json!({"action": "search", "query": query}))
        })
        .collect();
    ids.push(editor.ask("tools/list", json!({})));
    ids
}

fn one_turn(editor: &mut Editor) {
    let ids = begin_a_turn(editor);
    for (id, answer) in editor.answers(&ids) {
        assert!(
            answer.get("result").is_some() && answer["result"]["isError"] != json!(true),
            "{id}: {answer}"
        );
    }
}

/// Goes on asking until the new release was started for this session.
fn ask_until_the_update(machine: &Machine, editor: &mut Editor) {
    let deadline = Instant::now() + 2 * CALL_WAIT;
    let mut pause = 0;
    while starts(machine) == 0 {
        assert!(
            Instant::now() < deadline,
            "the installed release ({}) was not started",
            version(&machine.managed)
        );
        one_turn(editor);
        // The next turn comes sometimes at once and sometimes later.
        pause = (pause + 7) % 60;
        let next = Instant::now() + Duration::from_millis(pause);
        while starts(machine) == 0 && Instant::now() < next {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// [`ask_until_the_update`], and some turns longer.
fn ask_through_the_update(machine: &Machine, editor: &mut Editor) {
    ask_until_the_update(machine, editor);
    for _ in 0..5 {
        one_turn(editor);
    }
    assert_eq!(starts(machine), 1);
    assert_eq!(version(&machine.managed), format!("{BINARY} {NEW_RELEASE}"));
}

/// Waits until the release is installed: this process does not know it yet.
fn until_installed(machine: &Machine) {
    let deadline = Instant::now() + CALL_WAIT;
    // The release's binary is a short script.
    while std::fs::metadata(&machine.managed).map_or(true, |file| file.len() > 64 * 1024) {
        assert!(Instant::now() < deadline, "the update was not installed");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Has a release that waits be installed, while the server waits for a call:
/// it goes on as that release after the next one.
fn install_it(machine: &Machine) {
    machine.let_it_install();
    let deadline = Instant::now() + CALL_WAIT;
    while !log_of(machine).contains("Auto-update completed successfully") {
        assert!(
            Instant::now() < deadline,
            "the update did not end: {}",
            log_of(machine)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn until_started(machine: &Machine) {
    let deadline = Instant::now() + CALL_WAIT;
    while starts(machine) == 0 {
        assert!(
            Instant::now() < deadline,
            "the new release was not started: {}",
            log_of(machine)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn init(editor: &mut Editor, machine: &Machine) {
    let started = editor.call(
        "init",
        json!({
            "folder_path": machine.project, "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID, "auto_index": false,
        }),
    );
    assert!(started.contains("Auto-update started"), "{started}");
}

#[test]
fn no_call_is_lost_when_a_new_release_takes_over() {
    for protocol in [Protocol::Sessions, Protocol::Stateless] {
        let machine = Machine::new();
        let api = Api::start();
        let release = machine.release_that_serves(NEW_RELEASE, ":");
        let mut editor = Editor::start(&machine, &api, protocol, &release);
        init(&mut editor, &machine);
        ask_through_the_update(&machine, &mut editor);
    }
}

#[test]
fn the_session_goes_on_under_the_new_release() {
    let machine = Machine::new();
    let api = Api::start();
    let release = machine.release_that_serves(NEW_RELEASE, ":");
    let mut editor = Editor::start(&machine, &api, Protocol::Sessions, &release);
    init(&mut editor, &machine);
    let report = |editor: &mut Editor, step: &str| {
        let report = json!({"action": "report", "title": "The cart", "step": step});
        editor.call("progress", report);
    };
    editor.call(
        "context",
        json!({"user_message": "How does the cart round prices?", "save_exchange": false}),
    );
    report(&mut editor, "Reading the cart");

    ask_through_the_update(&machine, &mut editor);

    editor.call("context", json!({"user_message": "And the taxes?"}));
    report(&mut editor, "Rounding the prices");

    assert_eq!(
        api.requests("POST /session/init").len(),
        1,
        "the session began again"
    );
    // A run also gives signs of life by itself, which name no step.
    let said = |call: &str| -> Vec<Asked> {
        let mut requests = api.requests(call);
        requests
            .retain(|asked| call != "POST /run-progress/report" || !asked.body["step"].is_null());
        requests
    };
    // What is said of the session is the same before the change and after it.
    for (call, same) in [
        (
            "POST /context/smart",
            &[
                "session_id",
                "workspace_id",
                "project_id",
                "folder_path",
                "save_exchange",
            ][..],
        ),
        (
            "POST /run-progress/report",
            &["source_run_id", "session_id", "agent", "title"][..],
        ),
        (
            "POST /coordination/check-in",
            &["session_id", "harness", "device_id"][..],
        ),
    ] {
        let requests = said(call);
        let (before, after) = (&requests[0].body, &requests[requests.len() - 1].body);
        for field in same {
            assert!(
                before.get(field).is_some(),
                "{call}: no {field} in {before}"
            );
            assert_eq!(before[field], after[field], "{call}: {field}");
        }
    }
    let contexts = api.requests("POST /context/smart");
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[1].body["save_exchange"], false);
    assert_eq!(said("POST /run-progress/report").len(), 2);
}

/// Binds the project's folder as setup does: its files may be uploaded.
fn bind_the_folder(machine: &Machine) {
    let root = std::fs::canonicalize(&machine.project).expect("folder");
    let fingerprint = "git-common-dir-v1:22222222-2222-4222-8222-222222222222";
    let ours = root.join(".contextstream");
    std::fs::write(ours.join("folder-id"), format!("{fingerprint}\n")).expect("id");
    std::fs::write(
        ours.join("config.json"),
        json!({
            "workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID, "checkout_root": root,
            "checkout_identity_kind": "folder", "repository_fingerprint": fingerprint,
        })
        .to_string(),
    )
    .expect("config");
}

/// `init` says that it started an index, which goes on after its answer.
#[test]
fn an_index_that_was_just_started_is_uploaded_before_the_change() {
    let machine = Machine::new();
    // An index begins with a look at the project.
    let api = Api::slow_at(Some("GET /projects/33333333-3333-4333-8333-333333333333"));
    let release = machine.release_that_waits(NEW_RELEASE);
    let mut editor = Editor::start(&machine, &api, Protocol::Sessions, &release);
    init(&mut editor, &machine);
    install_it(&machine);
    bind_the_folder(&machine);
    std::fs::write(machine.project.join("cart.rs"), "pub fn total() {}\n").expect("file");

    let said = editor.call(
        "init",
        json!({
            "folder_path": machine.project, "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID, "auto_index": true, "force": true,
        }),
    );
    assert!(
        said.contains("Index update started in background"),
        "{said}"
    );
    until_started(&machine);

    let uploaded = api
        .asked()
        .iter()
        .any(|asked| asked.call.contains("ingest") && asked.body.to_string().contains("cart.rs"));
    assert!(uploaded, "{}", log_of(&machine));
}

/// Only the program that started a sign-in knows the code that ends it.
#[test]
fn a_sign_in_under_way_is_ended_before_the_change() {
    let machine = Machine::new();
    let api = Api::start();
    let release = machine.release_that_waits(NEW_RELEASE);
    let mut editor = Editor::start(&machine, &api, Protocol::Sessions, &release);
    init(&mut editor, &machine);
    install_it(&machine);

    let said = editor.call("account", json!({"action": "connect_browser"}));
    assert!(said.contains("ABCD-EFGH"), "{said}");
    // The user signs in. Without a sign-in the change came in this time.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(starts(&machine), 0, "the sign-in was given up");
    let poll = editor.ask_tool("account", json!({"action": "connect_poll"}));
    let answer = editor.answers(&[poll]).remove(&poll).expect("answer");
    assert!(answer.to_string().contains("was denied"), "{answer}");

    until_started(&machine);
    one_turn(&mut editor);
}

#[test]
fn a_client_that_ends_its_session_during_the_change_has_every_answer() {
    // While the new release starts, which here takes a while.
    let machine = Machine::new();
    let api = Api::start();
    let release = machine.release_that_serves(NEW_RELEASE, "sleep 1");
    let mut editor = Editor::start(&machine, &api, Protocol::Sessions, &release);
    init(&mut editor, &machine);
    ask_until_the_update(&machine, &mut editor);
    let ids = begin_a_turn(&mut editor);
    editor.end(&ids);

    // At any moment around the change.
    for wait in [0, 20, 60, 140, 300] {
        let machine = Machine::new();
        let release = machine.release_that_serves(NEW_RELEASE, ":");
        let mut editor = Editor::start(&machine, &api, Protocol::Sessions, &release);
        init(&mut editor, &machine);
        until_installed(&machine);
        std::thread::sleep(Duration::from_millis(wait));
        one_turn(&mut editor);
        let ids = begin_a_turn(&mut editor);
        editor.end(&ids);
    }
}

/// So a release before this one starts a later one.
#[test]
fn a_new_release_that_is_told_nothing_serves_all_the_same() {
    let machine = Machine::new();
    let api = Api::start();
    let release = machine.release_that_serves(NEW_RELEASE, "unset CONTEXTSTREAM_HANDOVER");
    let mut editor = Editor::start(&machine, &api, Protocol::Sessions, &release);
    init(&mut editor, &machine);
    ask_through_the_update(&machine, &mut editor);
    assert_eq!(api.requests("POST /session/init").len(), 2);
}

#[test]
fn a_new_release_that_cannot_be_started_changes_nothing() {
    let machine = Machine::new();
    let api = Api::start();
    let release = machine.release_that_cannot_be_started(NEW_RELEASE);
    let mut editor = Editor::start(&machine, &api, Protocol::Sessions, &release);
    init(&mut editor, &machine);
    let tried = || log_of(&machine).matches("exec() failed").count();
    let deadline = Instant::now() + 2 * CALL_WAIT;
    while tried() == 0 {
        assert!(
            Instant::now() < deadline,
            "it was not tried: {:?}",
            machine.new_binary_calls()
        );
        one_turn(&mut editor);
        std::thread::sleep(Duration::from_millis(20));
    }
    for _ in 0..5 {
        one_turn(&mut editor);
    }
    assert_eq!(tried(), 1);
    assert_eq!(api.requests("POST /session/init").len(), 1);
    let ids = begin_a_turn(&mut editor);
    editor.end(&ids);
}

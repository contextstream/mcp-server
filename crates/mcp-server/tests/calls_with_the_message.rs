//! Every request of `init`, `context` and the prompt hook that carries what
//! the person typed, found by running the built binary against a local API
//! that keeps each request.
//!
//! With transcripts off, a request the API could keep the words of says so
//! (`transcripts_off`). A search does not: the API makes nothing of the words
//! there and has no such field. The two lists below hold every call of either
//! kind, so a new one is a decision and not an oversight:
//!
//! - does the API keep anything of the words (a title, a row)? Then the call
//!   says when transcripts are off (`note_transcripts_off`) and joins `SAYS_SO`;
//! - does it only search with them? Then it joins `SEARCHES`, and
//!   `docs/data-handling.md` names it.
#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
/// A word of the message that nothing else of a request holds.
const MARK: &str = "plumtree";
const MESSAGE: &str = "plumtree: how do we rename the cart, and was that decided?";

const SAYS_SO: [&str; 4] = [
    "POST /context/hook",
    "POST /context/smart",
    "POST /coordination/check-in",
    "POST /session/init",
];
const SEARCHES: [&str; 3] = ["GET /docs", "GET /memory/decisions", "POST /session/recall"];

#[derive(Clone, Debug)]
struct Request {
    method: String,
    target: String,
    body: String,
}

impl Request {
    fn carries_the_message(&self) -> bool {
        self.target.contains(MARK) || self.body.contains(MARK)
    }

    /// `POST /session/init`: without the API's prefix and the query.
    fn call(&self) -> String {
        let path = self.target.split('?').next().unwrap_or_default();
        let path = path.strip_prefix("/api/v1").unwrap_or(path);
        format!("{} {path}", self.method)
    }

    fn says_transcripts_are_off(&self) -> bool {
        serde_json::from_str::<Value>(&self.body)
            .is_ok_and(|body| body["transcripts_off"] == Value::Bool(true))
    }
}

/// An API that keeps every request and answers it at once, as the API does
/// for an account in a team: that account is asked for the most.
fn recording_api() -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || answer(stream, &kept));
        }
    });
    (url, requests)
}

fn answer(mut stream: TcpStream, kept: &Mutex<Vec<Request>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    if stream.read_exact(&mut body).is_err() {
        return;
    }
    let mut line = head.lines().next().unwrap_or_default().split(' ');
    let request = Request {
        method: line.next().unwrap_or_default().to_string(),
        target: line.next().unwrap_or_default().to_string(),
        body: String::from_utf8_lossy(&body).to_string(),
    };
    let call = request.call();
    kept.lock().expect("requests").push(request);
    let day = "2026-01-01T00:00:00Z";
    let workspace =
        json!({"id": WORKSPACE_ID, "name": "calls", "created_at": day, "updated_at": day});
    let project = json!({"id": PROJECT_ID, "name": "calls", "workspace_id": WORKSPACE_ID});
    let team = json!({
        "account_type": "team",
        "has_team_membership": true,
        "selected_context": "team",
    });
    let data = match call.as_str() {
        "GET /auth/me" => json!({"id": WORKSPACE_ID, "account_context": team}),
        "GET /docs" | "GET /memory/decisions" => json!([]),
        call if call.starts_with("GET /projects/") => project,
        call if call.starts_with("GET /workspaces/") => workspace,
        _ => json!({
            "session_id": "calls-session",
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
            "workspace": workspace,
            "project": project,
            "context": "ready",
            "items": [],
            "results": [],
        }),
    };
    let text = json!({"success": true, "data": data}).to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

fn machine() -> Machine {
    let temp = tempfile::tempdir().expect("temp");
    let home = temp.path().join("home");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(repo.join(".git")).expect("repo");
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    std::fs::create_dir_all(repo.join(".contextstream")).expect("config folder");
    std::fs::write(
        repo.join(".contextstream/config.json"),
        json!({"workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID}).to_string(),
    )
    .expect("config");
    Machine {
        _temp: temp,
        home,
        repo,
    }
}

fn binary(machine: &Machine, api_url: &str, transcripts: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &machine.home)
        .env("USERPROFILE", &machine.home)
        .env("XDG_CONFIG_HOME", machine.home.join(".config"))
        .env("CLAUDE_CONFIG_DIR", machine.home.join(".claude"))
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", "cs_calls_test_not_a_real_key")
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_DISABLE_SELF_UPDATE", "1")
        .env("CONTEXTSTREAM_NO_BROWSER", "1")
        .env("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "4500")
        .env("CONTEXTSTREAM_TRANSCRIPTS_ENABLED", transcripts)
        .env("NO_COLOR", "1")
        .current_dir(&machine.repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    id: i64,
}

impl Server {
    fn start(machine: &Machine, api_url: &str, transcripts: &str) -> Self {
        let mut child = binary(machine, api_url, transcripts)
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
            id: 0,
        };
        server.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "claude-code", "version": "2.1.0"},
            }),
        );
        server.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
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
            let Ok(line) = self.lines.recv_timeout(Duration::from_millis(200)) else {
                continue;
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

    fn call(&mut self, name: &str, arguments: Value) {
        let answer = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        assert!(
            answer["result"]["isError"] != Value::Bool(true) && answer.get("error").is_none(),
            "{name}: {answer:#}"
        );
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_the_prompt_hook(machine: &Machine, api_url: &str, transcripts: &str, cwd: &Path) {
    let mut child = binary(machine, api_url, transcripts)
        .args([
            "hook",
            "user-prompt-submit",
            "--contextstream-managed-hook=v1",
        ])
        .spawn()
        .expect("run the hook");
    let input = json!({
        "session_id": "calls-hook-session",
        "transcript_path": cwd.join("calls.jsonl"),
        "cwd": cwd,
        "hook_event_name": "UserPromptSubmit",
        "permission_mode": "default",
        "prompt": MESSAGE,
    });
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.to_string().as_bytes())
        .expect("write");
    assert!(child.wait_with_output().expect("the hook").status.success());
}

/// What `init`, each mode of `context` and the prompt hook send.
fn requests_of_a_session(transcripts: &str) -> Vec<Request> {
    let machine = machine();
    let (api_url, requests) = recording_api();
    let mut server = Server::start(&machine, &api_url, transcripts);
    server.call(
        "init",
        json!({
            "folder_path": machine.repo,
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
            "context_hint": MESSAGE,
        }),
    );
    for mode in ["", "fast", "standard", "pack"] {
        let mut arguments = json!({
            // Another message each time: a kept answer would send nothing.
            "user_message": format!("{MESSAGE} ({mode})"),
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
        });
        if !mode.is_empty() {
            arguments["mode"] = json!(mode);
        }
        server.call("context", arguments);
    }
    run_the_prompt_hook(&machine, &api_url, transcripts, &machine.repo);
    settle(&requests);
    let requests = requests.lock().expect("requests").clone();
    requests
}

fn requests_with_the_message(transcripts: &str) -> Vec<Request> {
    requests_of_a_session(transcripts)
        .into_iter()
        .filter(Request::carries_the_message)
        .collect()
}

/// Wait until every listed call came and no request has come for a while:
/// some leave after the answer.
fn settle(requests: &Mutex<Vec<Request>>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut before = 0;
    let mut quiet_since = Instant::now();
    while Instant::now() < deadline {
        let (count, calls) = {
            let requests = requests.lock().expect("requests");
            let calls: BTreeSet<String> = requests
                .iter()
                .filter(|request| request.carries_the_message())
                .map(Request::call)
                .collect();
            (requests.len(), calls)
        };
        if count != before {
            before = count;
            quiet_since = Instant::now();
        }
        let all_came = SAYS_SO
            .iter()
            .chain(SEARCHES.iter())
            .all(|call| calls.contains(*call));
        if all_came && quiet_since.elapsed() > Duration::from_secs(2) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn every_call_that_carries_the_message_is_known_and_says_when_transcripts_are_off() {
    let requests = requests_with_the_message("false");
    let calls: BTreeSet<String> = requests.iter().map(Request::call).collect();
    let known: BTreeSet<String> = SAYS_SO
        .iter()
        .chain(SEARCHES.iter())
        .map(|call| call.to_string())
        .collect();
    assert_eq!(
        calls, known,
        "the message goes to a call that is on neither list, or no longer to one that is"
    );
    for request in &requests {
        let call = request.call();
        assert_eq!(
            request.says_transcripts_are_off(),
            SAYS_SO.contains(&call.as_str()),
            "{call}: {}",
            request.body
        );
    }
}

#[test]
fn no_call_says_that_transcripts_are_off_while_they_are_on() {
    for request in requests_with_the_message("true") {
        assert!(
            !request.says_transcripts_are_off(),
            "{}: {}",
            request.call(),
            request.body
        );
    }
}

/// `init` and `context` asked for a team's priorities and the topics of its
/// transcripts on every turn, and began with a route for the account that the
/// API does not have either: it answered 404 each time.
#[test]
fn an_account_in_a_team_asks_no_route_that_the_api_does_not_have() {
    let requests = requests_of_a_session("true");
    assert!(
        requests
            .iter()
            .map(Request::call)
            .any(|call| call == "GET /auth/me"),
        "the session never learned that the account is in a team: {:?}",
        requests.iter().map(Request::call).collect::<Vec<_>>()
    );
    let missing: Vec<String> = requests
        .iter()
        .map(Request::call)
        .filter(|call| call.contains(" /team/") || call.contains(" /account/"))
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
}

/// The document names every search the message goes into.
#[test]
fn the_privacy_document_names_the_searches() {
    let document = include_str!("../../../docs/data-handling.md");
    let row = document
        .lines()
        .find(|line| line.starts_with("| Searches with your message |"))
        .expect("a row about the searches");
    for call in SEARCHES {
        let path = call.split(' ').nth(1).expect("a path");
        assert!(row.contains(&format!("`{path}`")), "{path}: {row}");
    }
}

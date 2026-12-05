//! The hook-init prototype (`CONTEXTSTREAM_HOOK_INIT=on`, ticket f2ef22bd) against a stand-in API.
//!
//! The prompt hook has the session's own stdio server run `init` for the first message, so the
//! server's first tool call runs no `init` of its own and the session the hook's note names is the
//! server's; the hook's text opens with its note, and the API's opening line no longer tells the
//! model to call init or context first. Without a server for the session the hook steps aside: it
//! prints what it prints with the prototype off and asks the API nothing more.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "22222222-2222-4222-8222-222222222222";
const HOST_SESSION: &str = "33333333-3333-4333-8333-333333333333";
const API_SESSION: &str = "44444444-4444-4444-8444-444444444444";
const STAMP: &str = "2026-11-01T00:00:00Z";
/// The API's opening line of the prompt hook's text.
const OPENING: &str = "[CONTEXTSTREAM] Call mcp__contextstream__context(user_message=\"...\") first (a session's first message: init with context_hint instead). Code search: search(mode=\"auto\").";

type Requests = Arc<Mutex<Vec<String>>>;

/// A stand-in API that keeps each request's method and path and answers the workspace, the
/// project, `init` and the prompt hook's context; everything else is a 404.
fn api() -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Requests = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let head = loop {
                    let read = match stream.read(&mut chunk) {
                        Ok(read) if read > 0 => read,
                        _ => return,
                    };
                    buffer.extend_from_slice(&chunk[..read]);
                    let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                    let length: usize = head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.trim().eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse().ok())
                        .unwrap_or(0);
                    if buffer.len() >= end + 4 + length {
                        break head;
                    }
                };
                let line = head.lines().next().unwrap_or_default();
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts
                    .next()
                    .unwrap_or_default()
                    .split('?')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                record.lock().unwrap().push(format!("{method} {path}"));
                let workspace = json!({"id": WORKSPACE, "name": "Example Team", "created_at": STAMP, "updated_at": STAMP});
                let project = json!({"id": PROJECT, "name": "example-app", "workspace_id": WORKSPACE, "created_at": STAMP, "updated_at": STAMP});
                let body = match (method.as_str(), path.as_str()) {
                    ("GET", path) if path == format!("/api/v1/workspaces/{WORKSPACE}") => {
                        Some(json!({ "data": workspace }))
                    }
                    ("GET", path) if path == format!("/api/v1/projects/{PROJECT}") => {
                        Some(json!({ "data": project }))
                    }
                    ("POST", "/api/v1/session/init") => Some(json!({"data": {
                        "session_id": API_SESSION,
                        "workspace_id": WORKSPACE,
                        "project_id": PROJECT,
                        "workspace": {"id": WORKSPACE, "name": "Example Team"},
                        "project": {"id": PROJECT, "name": "example-app"},
                    }})),
                    ("POST", "/api/v1/context/hook") => Some(json!({
                        "data": {"context": format!("{OPENING}\n[LESSONS_WARNING] Example lesson: run the tests first")},
                        "success": true,
                    })),
                    _ => None,
                };
                let (status, body) = match body {
                    Some(body) => ("200 OK", body.to_string()),
                    None => ("404 Not Found", json!({"error": "not found"}).to_string()),
                };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            });
        }
    });
    (url, seen)
}

/// A home and a folder whose config names the workspace and the project.
fn bound_folder() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a home");
    let project = home.path().join("project");
    std::fs::create_dir_all(project.join(".contextstream")).unwrap();
    std::fs::write(
        project.join(".contextstream").join("config.json"),
        json!({ "workspace_id": WORKSPACE, "project_id": PROJECT }).to_string(),
    )
    .unwrap();
    home
}

fn base_command(home: &Path, url: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .current_dir(home.join("project"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("NO_COLOR", "1")
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", url)
        .env("CONTEXTSTREAM_API_KEY", "a-made-up-key");
    command
}

/// Run `contextstream-mcp hook <name>` in `home`'s project; its `additionalContext`.
fn hook(home: &Path, url: &str, name: &str, input: Value, hook_init: bool) -> String {
    let mut command = base_command(home, url);
    if hook_init {
        command.env("CONTEXTSTREAM_HOOK_INIT", "on");
    }
    let mut child = command
        .args(["hook", name])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the hook starts");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("the hook ends");
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    printed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .replace(home.to_string_lossy().as_ref(), "<HOME>")
}

fn session_start(home: &Path, url: &str, hook_init: bool) -> String {
    let input = json!({
        "session_id": HOST_SESSION,
        "cwd": home.join("project"),
        "hook_event_name": "SessionStart",
        "source": "startup"
    });
    hook(home, url, "session-start", input, hook_init)
}

fn prompt(home: &Path, url: &str, hook_init: bool) -> String {
    let input = json!({
        "session_id": HOST_SESSION,
        "cwd": home.join("project"),
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Where is the retry policy configured?"
    });
    hook(home, url, "user-prompt-submit", input, hook_init)
}

/// The stdio server Claude Code would start for the session, with the prototype on.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl Server {
    fn start(home: &Path, url: &str) -> Self {
        let mut child = base_command(home, url)
            .env("CONTEXTSTREAM_HOOK_INIT", "on")
            .env("CLAUDE_CODE_SESSION_ID", HOST_SESSION)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the server starts");
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take().unwrap();
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn answer(&self, id: i64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let Ok(line) = self.lines.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            if let Ok(message) = serde_json::from_str::<Value>(&line) {
                if message.get("id").and_then(Value::as_i64) == Some(id) {
                    return message;
                }
            }
        }
        panic!("no answer to request {id}");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where the server of the session listens: named by a digest of the session's id.
fn socket(home: &Path) -> PathBuf {
    let digest = hex::encode(Sha256::digest(HOST_SESSION.as_bytes()));
    home.join(".contextstream")
        .join("run")
        .join(format!("hook-init-{}.sock", &digest[..16]))
}

fn inits(seen: &Requests) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|request| request.as_str() == "POST /api/v1/session/init")
        .count()
}

#[test]
fn the_sessions_server_runs_the_hooks_init_and_its_first_search_runs_none() {
    let (url, seen) = api();
    let home = bound_folder();
    let mut server = Server::start(home.path(), &url);
    server.send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "claude-code", "version": "2.1.337"}
        }
    }));
    server.answer(1);
    server.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let socket = socket(home.path());
    let deadline = Instant::now() + Duration::from_secs(30);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "the server never listened on {socket:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let started = session_start(home.path(), &url, true);
    assert!(
        started.contains("ContextStream runs init with your first message"),
        "{started}"
    );
    let before = inits(&seen);
    let text = prompt(home.path(), &url, true);
    // The server ran init once, for the hook, and the hook's note names its session.
    assert_eq!(inits(&seen), before + 1, "{:?}", seen.lock().unwrap());
    assert!(text.starts_with("[CONTEXTSTREAM INIT]"), "{text}");
    assert!(
        text.contains(&format!("session_id={API_SESSION}")),
        "{text}"
    );
    assert!(
        text.contains("call neither init nor context for it"),
        "{text}"
    );
    // The API's opening line no longer tells the model to call init or context first.
    assert!(!text.contains(OPENING), "{text}");
    assert!(
        text.contains("[CONTEXTSTREAM] This message's grounding is the [CONTEXTSTREAM INIT] note"),
        "{text}"
    );

    // The server's first search runs no init of its own: its session is the hook's.
    server.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": "search", "arguments": {"query": "retry policy", "mode": "keyword", "output_format": "minimal"}}
    }));
    server.answer(2);
    assert_eq!(inits(&seen), before + 1, "{:?}", seen.lock().unwrap());
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|request| request.starts_with("POST /api/v1/search")),
        "the search never reached the API: {:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn without_a_server_for_the_session_the_hook_steps_aside() {
    let (url, seen) = api();
    let run = |hook_init: bool| {
        let home = bound_folder();
        session_start(home.path(), &url, hook_init);
        let from = seen.lock().unwrap().len();
        let started = Instant::now();
        let text = prompt(home.path(), &url, hook_init);
        let took = started.elapsed();
        std::thread::sleep(Duration::from_millis(300));
        let mut asked: Vec<String> = seen.lock().unwrap()[from..].to_vec();
        asked.sort();
        asked.dedup();
        (text, took, asked)
    };
    let (off, _, asked_off) = run(false);
    let (on, took, asked_on) = run(true);
    assert_eq!(on, off, "with no server the hook prints what it prints off");
    assert_eq!(
        asked_on, asked_off,
        "with no server the hook asks nothing more"
    );
    assert!(!on.contains("[CONTEXTSTREAM INIT]"), "{on}");
    assert!(took < Duration::from_secs(10), "the hook waited {took:?}");
    assert_eq!(inits(&seen), 0, "{:?}", seen.lock().unwrap());
}

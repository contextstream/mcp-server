//! The socket on which a Claude Code session's stdio server runs the prompt hook's `init`
//! (`CONTEXTSTREAM_HOOK_INIT=on`, review M1 of ticket f2ef22bd): only its user can reach it,
//! a socket nobody listens on makes the hook step aside as if the prototype were off, and an
//! `init` the API holds does not hold the hook past its budget.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "22222222-2222-4222-8222-222222222222";
const HOST_SESSION: &str = "55555555-5555-4555-8555-555555555555";

/// A request's method and path, without its query and protocol.
fn route(line: &str) -> String {
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    format!("{method} {}", path.split('?').next().unwrap_or_default())
}

/// A local API that keeps each request's route and answers 404, or, for a route in `held`, a
/// 500 after `delay`.
fn api(delay: Duration, held: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let held = Arc::new(held);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let record = Arc::clone(&record);
            let held = Arc::clone(&held);
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                let route = route(&line);
                let hold = held.contains(&route);
                record.lock().unwrap().push(route);
                if hold {
                    std::thread::sleep(delay);
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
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

fn command(home: &Path, url: &str, hook_init: bool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .current_dir(home.join("project"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", url)
        .env("CONTEXTSTREAM_API_KEY", "a-made-up-key");
    if hook_init {
        command.env("CONTEXTSTREAM_HOOK_INIT", "on");
    }
    command
}

/// Run `contextstream-mcp hook <name>`; its `additionalContext` (home path normalized) and how
/// long it took.
fn hook(home: &Path, url: &str, name: &str, input: Value, hook_init: bool) -> (String, Duration) {
    let started = Instant::now();
    let mut child = command(home, url, hook_init)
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
    let took = started.elapsed();
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let text = printed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .replace(home.to_string_lossy().as_ref(), "<HOME>");
    (text, took)
}

/// The session's start, then its first prompt: the prompt hook's text and how long it took.
fn first_prompt(home: &Path, url: &str, hook_init: bool) -> (String, Duration) {
    let cwd = home.join("project");
    let start = json!({
        "session_id": HOST_SESSION,
        "cwd": cwd,
        "hook_event_name": "SessionStart",
        "source": "startup"
    });
    hook(home, url, "session-start", start, hook_init);
    let prompt = json!({
        "session_id": HOST_SESSION,
        "cwd": cwd,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Where is the retry policy configured?"
    });
    hook(home, url, "user-prompt-submit", prompt, hook_init)
}

/// Where the session's server listens: named by a digest of the session's id.
fn socket(home: &Path) -> PathBuf {
    let digest = hex::encode(Sha256::digest(HOST_SESSION.as_bytes()));
    home.join(".contextstream")
        .join("run")
        .join(format!("hook-init-{}.sock", &digest[..16]))
}

/// The stdio server Claude Code starts for the session, with the prototype on.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Server {
    fn start(home: &Path, url: &str) -> Self {
        let mut child = command(home, url, true)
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
        let mut server = Self {
            stdin: child.stdin.take(),
            child,
            lines,
        };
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
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let Ok(line) = server.lines.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            let answered = serde_json::from_str::<Value>(&line).ok();
            if answered.is_some_and(|message| message["id"] == 1) {
                break;
            }
        }
        server.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("the server's stdin is open");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(Instant::now() < deadline, "nothing listened on {path:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_socket_and_its_folder_are_the_users_alone() {
    let (url, _) = api(Duration::ZERO, Vec::new());
    let home = bound_folder();
    let _server = Server::start(home.path(), &url);
    let socket = socket(home.path());
    wait_for(&socket);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&socket), 0o600, "{socket:?}");
    assert_eq!(mode(socket.parent().unwrap()), 0o700, "{socket:?}");
}

#[test]
fn a_socket_nobody_listens_on_makes_the_hook_step_aside() {
    let (url, seen) = api(Duration::ZERO, Vec::new());
    let (off, _) = first_prompt(bound_folder().path(), &url, false);

    // A server of the session that was killed left its socket behind.
    let home = bound_folder();
    let socket = socket(home.path());
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&socket).expect("a socket");
    drop(listener);
    assert!(socket.exists());

    let (on, took) = first_prompt(home.path(), &url, true);
    assert!(!on.contains("[CONTEXTSTREAM INIT]"), "{on}");
    assert_eq!(
        on, off,
        "with a dead socket the hook prints what it prints off"
    );
    assert!(took < Duration::from_secs(10), "the hook waited {took:?}");
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|route| route.as_str() == "POST /api/v1/session/init"),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn an_init_the_api_holds_does_not_hold_the_prompt_hook() {
    let held = vec![
        format!("GET /api/v1/workspaces/{WORKSPACE}"),
        format!("GET /api/v1/projects/{PROJECT}"),
        "POST /api/v1/session/init".to_string(),
    ];
    let (url, seen) = api(Duration::from_secs(20), held);
    let (off, _) = first_prompt(bound_folder().path(), &url, false);

    let home = bound_folder();
    let _server = Server::start(home.path(), &url);
    wait_for(&socket(home.path()));
    let (on, took) = first_prompt(home.path(), &url, true);
    assert!(!on.contains("[CONTEXTSTREAM INIT]"), "{on}");
    assert_eq!(on, off, "a hook init that did not finish prints nothing");
    assert!(
        took < Duration::from_secs(10),
        "the prompt hook waited {took:?} for a held init: {:?}",
        seen.lock().unwrap()
    );
}

/// Two servers of one session (one started again, or configured twice): the newer one binds the
/// socket, and the older one, when it ends, leaves the newer one's socket where it is.
#[test]
fn a_server_that_ends_leaves_a_newer_servers_socket() {
    let (url, _) = api(Duration::ZERO, Vec::new());
    let home = bound_folder();
    let socket = socket(home.path());
    let mut older = Server::start(home.path(), &url);
    wait_for(&socket);
    let older_socket = std::fs::metadata(&socket).unwrap().ino();
    let _newer = Server::start(home.path(), &url);
    let deadline = Instant::now() + Duration::from_secs(30);
    while std::fs::metadata(&socket).map(|meta| meta.ino()).ok() == Some(older_socket) {
        assert!(Instant::now() < deadline, "no newer server listened");
        std::thread::sleep(Duration::from_millis(50));
    }
    let newer_socket = std::fs::metadata(&socket).unwrap().ino();

    // The client closes the older server, as it does when it starts one again.
    drop(older.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(30);
    while older.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the older server did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::metadata(&socket).map(|meta| meta.ino()).ok(),
        Some(newer_socket),
        "the older server removed the newer server's socket"
    );
}

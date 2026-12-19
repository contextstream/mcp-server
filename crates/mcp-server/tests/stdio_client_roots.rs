//! Started in the home folder, the local server does not know its session's
//! folder. A client that declares roots names it: the server asks
//! `roots/list` before it lists tools, and for one root in an off folder it
//! lists none, refuses calls with one line and sends nothing to the API. A
//! client that declares no roots is served as before. The built binary,
//! spoken to as `agy` speaks to it, against a temporary home folder.
#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const REFUSAL: &str = "ContextStream is off in this folder. To turn it on, run `contextstream-mcp on` in this folder, then start a new session.";

/// An API that counts the connections it is sent and answers each request
/// with `{}`.
struct Api {
    url: String,
    connections: Arc<AtomicUsize>,
}

impl Api {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || answer_empty(stream));
            }
        });
        Self { url, connections }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// Read one request and answer `{}`, closing the connection.
fn answer_empty(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let length = String::from_utf8_lossy(&head)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    let _ = stream.read_exact(&mut body);
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
}

/// A temporary home under the setting `projects`, whose list turns one
/// folder on and one off.
struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    on: PathBuf,
    off: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(temp.path()).expect("canonical");
        let (home, on, off) = (
            base.join("home"),
            base.join("work/app"),
            base.join("work/notes"),
        );
        for folder in [&home.join(".contextstream"), &on, &off] {
            std::fs::create_dir_all(folder).expect("folder");
        }
        std::fs::write(
            home.join(".contextstream/active.json"),
            json!({"version": 1, "active": "projects", "folders": [
                {"path": on, "state": "on"}, {"path": off, "state": "off"}
            ]})
            .to_string(),
        )
        .expect("active.json");
        Self {
            _temp: temp,
            home,
            on,
            off,
        }
    }

    /// Every file under the two folders.
    fn files(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        for dir in [&self.on, &self.off] {
            walk(dir, &mut out);
        }
        out.sort();
        out
    }
}

/// The `roots/list` result naming `folders`.
fn roots_of(folders: &[&Path]) -> Value {
    let roots: Vec<Value> = folders
        .iter()
        .map(|folder| json!({"uri": format!("file://{}", folder.display()), "name": "x"}))
        .collect();
    json!({ "roots": roots })
}

/// What a stateless (2026-07-28) client sends in each request's `_meta`.
fn meta(declares_roots: bool) -> Value {
    let mut capabilities = json!({"elicitation": {"form": {}, "url": {}}});
    if declares_roots {
        capabilities["roots"] = json!({"listChanged": true});
    }
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "roots-test", "version": "1.0.0"},
        "io.modelcontextprotocol/clientCapabilities": capabilities,
    })
}

/// The server, started in the home folder, and the client's side of it.
struct Session {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    /// The client's answers to `roots/list`, in order (the last one again
    /// once used up), each with whether the client then says its roots
    /// changed.
    roots: VecDeque<(Value, bool)>,
    /// How many times the server asked for the roots.
    asked: usize,
}

impl Session {
    fn start(machine: &Machine, api: &Api, roots: Vec<(Value, bool)>) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .current_dir(&machine.home)
            .env_clear()
            .env("HOME", &machine.home)
            .env("USERPROFILE", &machine.home)
            .env("XDG_CONFIG_HOME", machine.home.join(".config"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_API_URL", &api.url)
            .env("CONTEXTSTREAM_API_KEY", "cs_roots_test_not_a_real_key")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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
        Self {
            child,
            stdin,
            lines,
            roots: roots.into(),
            asked: 0,
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write");
        self.stdin.flush().expect("flush");
    }

    fn notify(&mut self, method: &str) {
        self.send(&json!({"jsonrpc": "2.0", "method": method}));
    }

    /// Send a request and wait for its answer, answering the server's
    /// `roots/list` meanwhile.
    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let Ok(line) = self.lines.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match message.get("method").and_then(Value::as_str) {
                Some("roots/list") => {
                    self.asked += 1;
                    let (result, changes) = if self.roots.len() > 1 {
                        self.roots.pop_front().expect("a step")
                    } else {
                        self.roots.front().cloned().expect("a step")
                    };
                    let answer = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
                    self.send(&answer);
                    if changes {
                        self.notify("notifications/roots/list_changed");
                    }
                }
                Some(_) => {}
                None if message.get("id") == Some(&json!(id)) => return message,
                None => {}
            }
        }
        panic!("no answer to {method}");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn tools(listed: &Value) -> &Vec<Value> {
    listed["result"]["tools"].as_array().expect("tools")
}

fn assert_refused(called: &Value) {
    assert_eq!(called["result"]["isError"], true, "{called}");
    assert_eq!(called["result"]["content"][0]["text"], REFUSAL, "{called}");
}

/// `agy` started in the home folder with `--add-dir <folder>`: it answers
/// with no roots until its workspace is set, then says its roots changed and
/// names the home folder and the session's.
#[test]
fn a_server_started_in_the_home_folder_takes_its_clients_one_root() {
    let machine = Machine::new();
    for (folder, on) in [(&machine.off, false), (&machine.on, true)] {
        let api = Api::new();
        let before = machine.files();
        let mut session = Session::start(
            &machine,
            &api,
            vec![
                (json!({"roots": []}), true),
                (roots_of(&[&machine.home, folder]), false),
            ],
        );
        let discovered = session.request(1, "server/discover", json!({"_meta": meta(true)}));
        assert!(discovered.get("result").is_some(), "{discovered}");
        let listed = session.request(2, "tools/list", json!({"_meta": meta(true)}));
        assert!(session.asked >= 2, "asked {} times", session.asked);
        if on {
            assert!(!tools(&listed).is_empty(), "{listed}");
            continue;
        }
        assert_eq!(tools(&listed), &Vec::<Value>::new(), "{listed}");
        let called = session.request(
            3,
            "tools/call",
            json!({"name": "init", "arguments": {}, "_meta": meta(true)}),
        );
        assert_refused(&called);
        drop(session);
        assert_eq!(api.connections(), 0, "nothing is sent from an off root");
        assert_eq!(machine.files(), before, "nothing is written in the folders");
    }
}

/// A client that declares no roots (Codex) is not asked, and a server in
/// the home folder serves it as before.
#[test]
fn a_client_without_roots_is_not_asked_and_is_served_as_before() {
    let machine = Machine::new();
    let api = Api::new();
    let mut session = Session::start(&machine, &api, vec![(roots_of(&[&machine.off]), false)]);
    session.request(1, "server/discover", json!({"_meta": meta(false)}));
    let listed = session.request(2, "tools/list", json!({"_meta": meta(false)}));
    assert!(!tools(&listed).is_empty(), "{listed}");
    assert_eq!(session.asked, 0);
}

/// An initialize-era client is asked once it is initialized, before the
/// listing that follows.
#[test]
fn an_initialized_client_is_asked_for_its_roots() {
    let machine = Machine::new();
    let api = Api::new();
    let mut session = Session::start(
        &machine,
        &api,
        vec![(roots_of(&[&machine.home, &machine.off]), false)],
    );
    let initialized = session.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"roots": {"listChanged": true}},
            "clientInfo": {"name": "roots-test", "version": "1.0.0"},
        }),
    );
    assert!(initialized.get("result").is_some(), "{initialized}");
    session.notify("notifications/initialized");
    let listed = session.request(2, "tools/list", json!({}));
    assert_eq!(session.asked, 1);
    assert_eq!(tools(&listed), &Vec::<Value>::new(), "{listed}");
    let called = session.request(3, "tools/call", json!({"name": "init", "arguments": {}}));
    assert_refused(&called);
}

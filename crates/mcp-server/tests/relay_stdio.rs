//! `contextstream-mcp relay`, spoken to as Codex and `agy` speak to it. The
//! hosted server is the gateway of the same binary (`contextstream-mcp
//! http`, run as hosted: every request needs a credential) behind a proxy
//! that keeps what reaches it; the API is a listener that counts what it is
//! sent. Every process gets a temporary home.
//!
//! - Off folder: the relay answers the handshake itself, lists no tools and
//!   refuses each call with the one line. Nothing reaches the hosted server
//!   or the API, and nothing is written.
//! - On folder: the listing is the gateway's answer, byte for byte, and a
//!   call is served by the gateway, with the key, the entry's headers,
//!   `x-contextstream-active` and the 2026-07-28 routing headers. An
//!   initialize-era session keeps the session the gateway opened.
//! - A folder turned on, then off, mid-session: the client is told
//!   `notifications/tools/list_changed` and the next listing follows.
//! - Started in the home folder: the client's one root decides.
//! - A hosted server that cannot be reached holds nothing up: the handshake
//!   is answered, and each listing and call gets one line that names it.
#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const REFUSAL: &str = "ContextStream is off in this folder. To turn it on, run `contextstream-mcp on` in this folder, then start a new session.";
const KEY: &str = "cs_relay_test_not_a_real_key";
const LIST_CHANGED: &str = "notifications/tools/list_changed";

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// One HTTP/1.1 request: its head, and its body as far as Content-Length
/// says.
fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut data = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head_end = loop {
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let length = header(&head, "content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        match stream.read(&mut chunk) {
            Ok(read) if read > 0 => body.extend_from_slice(&chunk[..read]),
            _ => break,
        }
    }
    Some((head, body))
}

/// The head and the body of a whole HTTP answer, the body decoded when it
/// came in chunks.
fn split_answer(answer: &[u8]) -> (String, String) {
    let Some(end) = answer.windows(4).position(|window| window == b"\r\n\r\n") else {
        return (String::from_utf8_lossy(answer).into_owned(), String::new());
    };
    let head = String::from_utf8_lossy(&answer[..end]).into_owned();
    let raw = &answer[end + 4..];
    let chunked = header(&head, "transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
    if !chunked {
        return (head, String::from_utf8_lossy(raw).into_owned());
    }
    let mut body = Vec::new();
    let mut rest = raw;
    while let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") {
        let size = String::from_utf8_lossy(&rest[..line_end]);
        let size =
            usize::from_str_radix(size.split(';').next().unwrap_or("0").trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        let stop = (start + size).min(rest.len());
        body.extend_from_slice(&rest[start..stop]);
        rest = &rest[(stop + 2).min(rest.len())..];
    }
    (head, String::from_utf8_lossy(&body).into_owned())
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("address").port()
}

/// The API: counts the connections it is sent and answers each request
/// with an empty success.
struct Api {
    url: String,
    connections: Arc<AtomicUsize>,
}

impl Api {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    if read_request(&mut stream).is_some() {
                        let body = r#"{"success":true,"data":{}}"#;
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                });
            }
        });
        Self { url, connections }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// The gateway, run as hosted.
struct Gateway {
    port: u16,
    process: Child,
    _home: tempfile::TempDir,
}

impl Gateway {
    fn start(api: &Api) -> Self {
        // A free port is found by binding it and letting go; one gateway
        // starts at a time, and one that lost its port is started again.
        static STARTING: Mutex<()> = Mutex::new(());
        let _starting = STARTING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for _ in 0..5 {
            if let Some(gateway) = Self::try_start(api) {
                return gateway;
            }
        }
        panic!("the gateway did not start");
    }

    fn try_start(api: &Api) -> Option<Self> {
        let home = tempfile::tempdir().expect("tempdir");
        let port = free_port();
        let process = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args([
                "http",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "-q",
            ])
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_API_URL", &api.url)
            .env("MCP_HTTP_REQUIRE_AUTH", "true")
            .env("CONTEXTSTREAM_ALLOW_HEADER_AUTH", "true")
            // A debug build's gateway overflows the default worker stack on
            // some tool calls (`search`); these tests make none of them, and
            // give it room all the same.
            .env("RUST_MIN_STACK", "67108864")
            .current_dir(home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("run the gateway");
        let mut gateway = Self {
            port,
            process,
            _home: home,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if gateway.process.try_wait().expect("wait").is_some() {
                return None;
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                std::thread::sleep(Duration::from_millis(300));
                let running = gateway.process.try_wait().expect("wait").is_none();
                return running.then_some(gateway);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// One request that reached the hosted server, and the gateway's answer.
#[derive(Clone, Debug)]
struct Seen {
    head: String,
    body: Value,
    answer_head: String,
    answer: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        header(&self.head, name)
    }

    fn method(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }
}

/// The hosted server as the relay reaches it: the gateway behind a proxy
/// that keeps every request and counts every connection.
struct Hosted {
    url: String,
    connections: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Seen>>>,
    _gateway: Gateway,
}

impl Hosted {
    fn start(api: &Api) -> Self {
        let gateway = Gateway::start(api);
        let upstream = gateway.port;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/mcp", listener.local_addr().expect("address"));
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (counted, kept) = (connections.clone(), seen.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                let kept = kept.clone();
                std::thread::spawn(move || pass(stream, upstream, &kept));
            }
        });
        Self {
            url,
            connections,
            seen,
            _gateway: gateway,
        }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The last request of `method` that reached the gateway.
    fn last(&self, method: &str) -> Seen {
        self.seen()
            .into_iter()
            .rev()
            .find(|seen| seen.method() == method)
            .unwrap_or_else(|| panic!("no {method} reached the hosted server"))
    }
}

/// Carry one request to the gateway and its answer back: one exchange per
/// connection, the answer uncompressed so it can be read here.
fn pass(mut client: TcpStream, upstream: u16, kept: &Mutex<Vec<Seen>>) {
    let _ = client.set_read_timeout(Some(Duration::from_secs(30)));
    let Some((head, body)) = read_request(&mut client) else {
        return;
    };
    let mut request = String::new();
    for line in head.lines() {
        let name = line
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name == "connection" || name == "accept-encoding" {
            continue;
        }
        request.push_str(line);
        request.push_str("\r\n");
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut answer = Vec::new();
    if let Ok(mut gateway) = TcpStream::connect(("127.0.0.1", upstream)) {
        let _ = gateway.set_read_timeout(Some(Duration::from_secs(60)));
        let _ = gateway.write_all(request.as_bytes());
        let _ = gateway.write_all(&body);
        let _ = gateway.read_to_end(&mut answer);
    }
    let (answer_head, answer_body) = split_answer(&answer);
    kept.lock().unwrap().push(Seen {
        head,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        answer_head,
        answer: answer_body,
    });
    let _ = client.write_all(&answer);
}

/// A temporary home under the setting `projects`, whose list turns one
/// folder on and one off.
struct Machine {
    _temp: tempfile::TempDir,
    base: PathBuf,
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
        let machine = Self {
            _temp: temp,
            base,
            home,
            on,
            off,
        };
        machine.list("on", "off");
        machine
    }

    /// This machine's list, with `on`'s state and `off`'s.
    fn list(&self, on: &str, off: &str) {
        std::fs::write(
            self.home.join(".contextstream/active.json"),
            json!({"version": 1, "active": "projects", "folders": [
                {"path": self.on, "state": on}, {"path": self.off, "state": off}
            ]})
            .to_string(),
        )
        .expect("active.json");
    }

    /// Every file under the machine's folders, home included, with what it
    /// holds.
    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    let content = std::fs::read(&path).unwrap_or_default();
                    out.push((path, content));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.base, &mut out);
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

/// What a 2026-07-28 client sends in each request's `_meta`.
fn meta(declares_roots: bool) -> Value {
    let mut capabilities = json!({"elicitation": {"form": {}, "url": {}}});
    if declares_roots {
        capabilities["roots"] = json!({"listChanged": true});
    }
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "relay-test", "version": "1.0.0"},
        "io.modelcontextprotocol/clientCapabilities": capabilities,
    })
}

/// The relay, started in a folder, and the client's side of it.
struct Relay {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    /// The client's answers to `roots/list`, in order (the last one again
    /// once used up), each with whether the client then says its roots
    /// changed.
    roots: VecDeque<(Value, bool)>,
    /// How many times the relay asked for the roots.
    asked: usize,
    /// The notifications the relay sent, in order.
    heard: Vec<String>,
}

impl Relay {
    fn start(machine: &Machine, folder: &Path, hosted_url: &str, api: &Api) -> Self {
        Self::start_with_roots(machine, folder, hosted_url, api, Vec::new())
    }

    fn start_with_roots(
        machine: &Machine,
        folder: &Path,
        hosted_url: &str,
        api: &Api,
        roots: Vec<(Value, bool)>,
    ) -> Self {
        let headers = json!({
            "X-ContextStream-Toolset": "complete",
            "X-ContextStream-Client": "codex",
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .arg("relay")
            .current_dir(folder)
            .env_clear()
            .env("HOME", &machine.home)
            .env("USERPROFILE", &machine.home)
            .env("XDG_CONFIG_HOME", machine.home.join(".config"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_API_URL", &api.url)
            .env("CONTEXTSTREAM_MCP_HTTP_URL", hosted_url)
            .env("CONTEXTSTREAM_API_KEY", KEY)
            .env("CONTEXTSTREAM_RELAY_HEADERS", headers.to_string())
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("run contextstream-mcp relay");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        Self {
            child,
            stdin,
            lines,
            roots: roots.into(),
            asked: 0,
            heard: Vec::new(),
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("the relay's input is open");
        writeln!(stdin, "{message}").expect("write");
        stdin.flush().expect("flush");
    }

    /// Close the relay's input, as a client that ends its session does: how
    /// long the relay then takes to exit, if it does within `within`.
    fn leave(&mut self, within: Duration) -> Option<Duration> {
        drop(self.stdin.take());
        let left = Instant::now();
        while left.elapsed() < within {
            if self.child.try_wait().expect("wait").is_some() {
                return Some(left.elapsed());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn notify(&mut self, method: &str) {
        self.send(&json!({"jsonrpc": "2.0", "method": method}));
    }

    /// Take one line of the relay's: answer `roots/list`, keep a
    /// notification. The message, when it is something else.
    fn take(&mut self, line: &str) -> Option<Value> {
        let message = serde_json::from_str::<Value>(line).ok()?;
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
                None
            }
            Some(method) => {
                self.heard.push(method.to_string());
                None
            }
            None => Some(message),
        }
    }

    /// Send a request; its answer, and the line it came on.
    fn request(&mut self, id: i64, method: &str, params: Value) -> (Value, String) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let Ok(line) = self.lines.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            if let Some(message) = self.take(&line) {
                if message.get("id") == Some(&json!(id)) {
                    return (message, line);
                }
            }
        }
        panic!("no answer to {method}");
    }

    /// Wait, at most `within`, for the relay to send `method`.
    fn hears(&mut self, method: &str, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while !self.heard.iter().any(|heard| heard == method) {
            if Instant::now() >= deadline {
                return false;
            }
            if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(100)) {
                self.take(&line);
            }
        }
        self.heard.retain(|heard| heard != method);
        true
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn tools(listed: &Value) -> &Vec<Value> {
    listed["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {listed}"))
}

fn assert_refused(called: &Value) {
    assert_eq!(called["result"]["isError"], true, "{called}");
    assert_eq!(called["result"]["content"][0]["text"], REFUSAL, "{called}");
}

fn says_list_changes(answer: &Value) -> bool {
    answer["result"]["capabilities"]["tools"]["listChanged"] == json!(true)
}

#[test]
fn an_off_folder_is_answered_here_and_nothing_leaves_the_machine() {
    let machine = Machine::new();
    let api = Api::start();
    let hosted = Hosted::start(&api);
    let before = machine.files();

    // As Codex and `agy` speak (2026-07-28).
    let mut relay = Relay::start(&machine, &machine.off, &hosted.url, &api);
    let (discovered, _) = relay.request(1, "server/discover", json!({"_meta": meta(false)}));
    assert!(says_list_changes(&discovered), "{discovered}");
    assert!(
        discovered["result"].get("instructions").is_none(),
        "{discovered}"
    );
    let (listed, _) = relay.request(2, "tools/list", json!({"_meta": meta(false)}));
    assert_eq!(tools(&listed), &Vec::<Value>::new());
    assert_eq!(listed["result"]["resultType"], "complete", "{listed}");
    let (called, _) = relay.request(
        3,
        "tools/call",
        json!({"name": "init", "arguments": {}, "_meta": meta(false)}),
    );
    assert_refused(&called);
    let (called, _) = relay.request(
        4,
        "tools/call",
        json!({"name": "search", "arguments": {"query": "x"}, "_meta": meta(false)}),
    );
    assert_refused(&called);
    drop(relay);

    // As an initialize-era client speaks.
    let mut relay = Relay::start(&machine, &machine.off, &hosted.url, &api);
    let (initialized, _) = relay.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "relay-test", "version": "1.0.0"},
        }),
    );
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        initialized["result"]["serverInfo"]["name"],
        "contextstream-mcp"
    );
    assert!(says_list_changes(&initialized), "{initialized}");
    assert!(initialized["result"].get("instructions").is_none());
    relay.notify("notifications/initialized");
    let (listed, _) = relay.request(2, "tools/list", json!({}));
    assert_eq!(tools(&listed), &Vec::<Value>::new());
    let (called, _) = relay.request(3, "tools/call", json!({"name": "init", "arguments": {}}));
    assert_refused(&called);
    let (pinged, _) = relay.request(4, "ping", json!({}));
    assert_eq!(pinged["result"], json!({}));
    drop(relay);

    assert_eq!(hosted.connections(), 0, "nothing reaches the hosted server");
    assert_eq!(api.connections(), 0, "nothing reaches the API");
    assert_eq!(machine.files(), before, "nothing is written");
}

#[test]
fn an_on_folder_gets_the_hosted_servers_tools_and_answers() {
    let machine = Machine::new();
    let api = Api::start();
    let hosted = Hosted::start(&api);

    let mut relay = Relay::start(&machine, &machine.on, &hosted.url, &api);
    let (discovered, _) = relay.request(1, "server/discover", json!({"_meta": meta(false)}));
    // The hosted server's own answer, which says the tool list can change.
    let mut answer: Value =
        serde_json::from_str(&hosted.last("server/discover").answer).expect("the gateway's answer");
    answer["result"]["capabilities"]["tools"]["listChanged"] = json!(true);
    assert_eq!(discovered, answer);

    let (listed, line) = relay.request(2, "tools/list", json!({"_meta": meta(false)}));
    assert!(!tools(&listed).is_empty(), "{listed}");
    let seen = hosted.last("tools/list");
    assert_eq!(
        line,
        seen.answer.trim(),
        "the gateway's listing, as it sent it"
    );

    let (called, line) = relay.request(
        3,
        "tools/call",
        json!({"name": "help", "arguments": {"action": "version"}, "_meta": meta(false)}),
    );
    assert!(called.get("result").is_some(), "{called}");
    let seen = hosted.last("tools/call");
    assert_eq!(
        line,
        seen.answer.trim(),
        "the gateway's answer, as it sent it"
    );
    assert_eq!(
        seen.header("authorization"),
        Some(&*format!("Bearer {KEY}"))
    );
    assert_eq!(seen.header("x-contextstream-active"), Some("on"));
    assert_eq!(seen.header("x-contextstream-toolset"), Some("complete"));
    assert_eq!(seen.header("mcp-protocol-version"), Some("2026-07-28"));
    assert_eq!(seen.header("mcp-method"), Some("tools/call"));
    assert_eq!(seen.header("mcp-name"), Some("help"));
    let connection = seen
        .header("x-contextstream-client-session")
        .expect("the connection's id");
    assert_eq!(connection.len(), 32, "{connection}");
    assert!(seen.answer_head.starts_with("HTTP/1.1 200"), "{seen:?}");
    // The same connection id on every request of the session.
    for seen in hosted.seen() {
        assert_eq!(
            seen.header("x-contextstream-client-session"),
            Some(connection)
        );
    }
    drop(relay);

    // An initialize-era client: the gateway's session is kept.
    let mut relay = Relay::start(&machine, &machine.on, &hosted.url, &api);
    let (initialized, _) = relay.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "relay-test", "version": "1.0.0"},
        }),
    );
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert!(says_list_changes(&initialized), "{initialized}");
    let opened = hosted.last("initialize");
    let session = header(&opened.answer_head, "mcp-session-id")
        .expect("the gateway opens a session")
        .to_string();
    relay.notify("notifications/initialized");
    let (listed, line) = relay.request(2, "tools/list", json!({}));
    assert!(!tools(&listed).is_empty(), "{listed}");
    let seen = hosted.last("tools/list");
    assert_eq!(line, seen.answer.trim());
    assert_eq!(seen.header("mcp-session-id"), Some(session.as_str()));
    assert_eq!(seen.header("mcp-protocol-version"), Some("2025-06-18"));
    assert_eq!(
        hosted
            .last("notifications/initialized")
            .header("mcp-session-id"),
        Some(session.as_str())
    );
}

#[test]
fn a_folder_turned_on_mid_session_lists_the_tools_at_the_next_listing() {
    let machine = Machine::new();
    let api = Api::start();
    let hosted = Hosted::start(&api);
    let mut relay = Relay::start(&machine, &machine.off, &hosted.url, &api);
    relay.request(1, "server/discover", json!({"_meta": meta(false)}));
    let (listed, _) = relay.request(2, "tools/list", json!({"_meta": meta(false)}));
    assert_eq!(tools(&listed), &Vec::<Value>::new());
    assert_eq!(hosted.connections(), 0);

    // `contextstream-mcp on` in the folder.
    machine.list("on", "on");
    assert!(
        relay.hears(LIST_CHANGED, Duration::from_secs(15)),
        "the client is told the tools changed"
    );
    let (listed, _) = relay.request(3, "tools/list", json!({"_meta": meta(false)}));
    assert!(!tools(&listed).is_empty(), "{listed}");
    assert_eq!(
        hosted.last("tools/list").header("x-contextstream-active"),
        Some("on")
    );

    // And off again: the tools go, and nothing more reaches the server.
    machine.list("on", "off");
    assert!(relay.hears(LIST_CHANGED, Duration::from_secs(15)));
    let reached = hosted.connections();
    let (listed, _) = relay.request(4, "tools/list", json!({"_meta": meta(false)}));
    assert_eq!(tools(&listed), &Vec::<Value>::new());
    let (called, _) = relay.request(
        5,
        "tools/call",
        json!({"name": "init", "arguments": {}, "_meta": meta(false)}),
    );
    assert_refused(&called);
    assert_eq!(hosted.connections(), reached);
}

/// `agy` started in the home folder with `--add-dir <folder>`: no roots
/// until its workspace is set, then it says its roots changed and names the
/// home folder and the session's.
#[test]
fn started_in_the_home_folder_the_clients_root_decides() {
    let machine = Machine::new();
    for (folder, on) in [(machine.off.clone(), false), (machine.on.clone(), true)] {
        let api = Api::start();
        let hosted = Hosted::start(&api);
        let mut relay = Relay::start_with_roots(
            &machine,
            &machine.home,
            &hosted.url,
            &api,
            vec![
                (json!({"roots": []}), true),
                (roots_of(&[&machine.home, &folder]), false),
            ],
        );
        let (discovered, _) = relay.request(1, "server/discover", json!({"_meta": meta(true)}));
        assert!(says_list_changes(&discovered), "{discovered}");
        let (listed, _) = relay.request(2, "tools/list", json!({"_meta": meta(true)}));
        assert!(relay.asked >= 2, "asked {} times", relay.asked);
        if on {
            assert!(!tools(&listed).is_empty(), "{listed}");
            assert_eq!(
                hosted.last("tools/list").header("x-contextstream-active"),
                Some("on")
            );
            continue;
        }
        assert_eq!(tools(&listed), &Vec::<Value>::new(), "{listed}");
        let (called, _) = relay.request(
            3,
            "tools/call",
            json!({"name": "init", "arguments": {}, "_meta": meta(true)}),
        );
        assert_refused(&called);
        drop(relay);
        assert_eq!(hosted.connections(), 0, "nothing is sent from an off root");
        assert_eq!(api.connections(), 0);
    }
}

#[test]
fn a_hosted_server_that_cannot_be_reached_holds_nothing_up() {
    let machine = Machine::new();
    let api = Api::start();
    let port = free_port();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let place = format!("127.0.0.1:{port}");

    let started = Instant::now();
    let mut relay = Relay::start(&machine, &machine.on, &url, &api);
    let (discovered, _) = relay.request(1, "server/discover", json!({"_meta": meta(false)}));
    assert!(discovered.get("result").is_some(), "{discovered}");
    assert!(says_list_changes(&discovered), "{discovered}");
    assert!(
        started.elapsed() < Duration::from_secs(9),
        "{:?}",
        started.elapsed()
    );
    let (listed, _) = relay.request(2, "tools/list", json!({"_meta": meta(false)}));
    let message = listed["error"]["message"].as_str().expect("an error");
    assert!(message.contains(&place), "{message}");
    assert!(!message.contains('\n'), "{message}");
    let (called, _) = relay.request(
        3,
        "tools/call",
        json!({"name": "init", "arguments": {}, "_meta": meta(false)}),
    );
    assert_eq!(called["result"]["isError"], true, "{called}");
    let text = called["result"]["content"][0]["text"]
        .as_str()
        .expect("a line");
    assert!(text.contains(&place), "{text}");
    drop(relay);

    let mut relay = Relay::start(&machine, &machine.on, &url, &api);
    let (initialized, _) = relay.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "relay-test", "version": "1.0.0"},
        }),
    );
    assert_eq!(
        initialized["result"]["serverInfo"]["name"],
        "contextstream-mcp"
    );
    let (listed, _) = relay.request(2, "tools/list", json!({}));
    assert!(listed["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains(&place)));
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(api.connections(), 0);
}

#[test]
fn a_hosted_server_that_never_answers_holds_nothing_up() {
    let machine = Machine::new();
    let api = Api::start();
    // Connections to it are made (the kernel completes them) and never
    // answered.
    let silent = TcpListener::bind("127.0.0.1:0").expect("bind");
    let place = silent.local_addr().expect("address").to_string();
    let url = format!("http://{place}/mcp");

    let started = Instant::now();
    let mut relay = Relay::start(&machine, &machine.on, &url, &api);
    let (discovered, _) = relay.request(1, "server/discover", json!({"_meta": meta(false)}));
    assert!(discovered.get("result").is_some(), "{discovered}");
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    let listing = Instant::now();
    let (listed, _) = relay.request(2, "tools/list", json!({"_meta": meta(false)}));
    let message = listed["error"]["message"].as_str().expect("an error");
    assert!(message.contains(&place), "{message}");
    assert!(message.contains("did not answer"), "{message}");
    // Asked again at once, the listing does not wait again.
    assert!(
        listing.elapsed() < Duration::from_secs(2),
        "{:?}",
        listing.elapsed()
    );
    drop(relay);

    // A client that ends its session during the handshake does not wait
    // for the hosted server's answer.
    let mut relay = Relay::start(&machine, &machine.on, &url, &api);
    relay.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": {"_meta": meta(false)},
    }));
    std::thread::sleep(Duration::from_millis(500));
    let exited = relay.leave(Duration::from_secs(5));
    assert!(
        exited.is_some_and(|after| after < Duration::from_secs(2)),
        "{exited:?}"
    );
    assert_eq!(api.connections(), 0);
    drop(silent);
}

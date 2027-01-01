//! A hosted server runs in a folder of its own, which is nobody's project.
//! A call that names no folder is not about that one: its name goes neither to
//! the API nor into an answer. Every tool the server lists is called here, with
//! each of its actions, by the built program.
#![cfg(unix)]

use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
/// The folder the server runs in, by a name that is in no other text.
const OWN: &str = "folder-of-the-server-itself";

/// The requests the API was sent, each with its head and body.
type Requests = Arc<Mutex<Vec<String>>>;

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// The head and the body of one HTTP message.
fn read_message(stream: &mut TcpStream) -> Option<(String, String)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head).ok()? == 0 {
            return None;
        }
    }
    let mut body = Vec::new();
    match header(&head, "content-length") {
        Some(length) => {
            body.resize(length.parse().ok()?, 0);
            reader.read_exact(&mut body).ok()?;
        }
        None if head.starts_with("HTTP/") => {
            let _ = reader.read_to_end(&mut body);
        }
        None => {}
    }
    Some((head, String::from_utf8_lossy(&body).into_owned()))
}

/// An API that knows one workspace and one project, and finds something for
/// every call.
fn api() -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let requests = Requests::default();
    let seen = requests.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let seen = seen.clone();
            std::thread::spawn(move || {
                let Some((head, body)) = read_message(&mut stream) else {
                    return;
                };
                seen.lock().unwrap().push(format!("{head}{body}"));
                let day = "2026-01-01T00:00:00Z";
                let data = json!({"id": PROJECT, "workspace_id": WORKSPACE, "project_id": PROJECT,
                    "name": "shop", "title": "shop", "content": "ready", "context": "ready",
                    "session_id": "given", "items": [], "results": [], "total": 0,
                    "created_at": day, "updated_at": day});
                let text = json!({"success": true, "data": data}).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            });
        }
    });
    (url, requests)
}

struct Server {
    port: u16,
    child: Child,
    _temp: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// The gateway in a folder that looks like a checkout, so that a tool that
    /// took it for the caller's would find something there. `local_files`: its
    /// operator lets it read this machine, as a person does who runs it for
    /// themselves.
    fn start(api: &str, local_files: bool) -> Self {
        for _ in 0..5 {
            let free = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = free.local_addr().expect("address").port();
            drop(free);
            if let Some(server) = Self::on(port, api, local_files) {
                return server;
            }
        }
        panic!("the server did not start");
    }

    /// The same on `port`. `None` when it ended, as it does when another
    /// process took the port.
    fn on(port: u16, api: &str, local_files: bool) -> Option<Self> {
        let temp = tempfile::tempdir().expect("temp");
        let (home, own) = (temp.path().join("home"), temp.path().join(OWN));
        std::fs::create_dir_all(&home).expect("home");
        for folder in [".git", "crates", "web", ".contextstream"] {
            std::fs::create_dir_all(own.join(folder)).expect("a checkout");
        }
        let link = json!({"workspace_id": WORKSPACE, "project_id": PROJECT});
        std::fs::write(own.join(".contextstream/config.json"), link.to_string()).expect("config");
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CONTEXTSTREAM_API_URL", api)
            // It tells this one to everybody: see `answers`.
            .env("CONTEXTSTREAM_PUBLIC_WEB_ORIGIN", api)
            .env("CONTEXTSTREAM_TOOLSET", "complete")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_DISABLE_SELF_UPDATE", "1")
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("MCP_HTTP_REQUIRE_AUTH", "true")
            .env("CONTEXTSTREAM_ALLOW_HEADER_AUTH", "true")
            .env("MCP_MAX_CONCURRENT_REQUESTS", "64")
            .args(["http", "--host", "127.0.0.1", "-q", "--port"])
            .arg(port.to_string())
            .current_dir(&own)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if local_files {
            command.env("CONTEXTSTREAM_HTTP_LOCAL_FILES", "allow");
        }
        let child = command.spawn().expect("run contextstream-mcp http");
        let mut server = Self {
            port,
            child,
            _temp: temp,
        };
        let started = Instant::now();
        while server.child.try_wait().expect("the server").is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the server does not answer"
            );
            if server.answers(api) {
                return Some(server);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Whether it is this server that answers at its port: one that names the
    /// address of `api`, which no other does. A listener of another test that
    /// got the port was taken for it, and was gone at the next request.
    fn answers(&self, api: &str) -> bool {
        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", self.port)) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let asked = write!(
            stream,
            "GET /.well-known/oauth-authorization-server HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            self.port
        );
        let mut answer = String::new();
        asked.is_ok() && stream.read_to_string(&mut answer).is_ok() && answer.contains(api)
    }

    /// One request of the protocol in which each stands alone, so that no call
    /// finds a folder or a project that one before it left.
    fn request(&self, method: &str, mut params: Value) -> String {
        let version = "2026-07-28";
        let name = params["name"].as_str().unwrap_or_default().to_string();
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": {"name": "some-editor", "version": "1.0.0"},
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let body = body.to_string();
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-API-Key: cs_test_ada\r\nMCP-Protocol-Version: {version}\r\nMcp-Method: {method}\r\nMcp-Name: {name}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.port,
            body.len()
        )
        .expect("write");
        let (head, body) = read_message(&mut stream).unwrap_or_default();
        format!("{head}{body}")
    }

    /// The tools it lists, each with its input's fields.
    fn tools(&self) -> Vec<(String, Map<String, Value>)> {
        let answer = self.request("tools/list", json!({}));
        let answer = answer
            .lines()
            .map(|line| line.strip_prefix("data:").unwrap_or(line))
            .find_map(|line| serde_json::from_str::<Value>(line).ok())
            .unwrap_or_else(|| panic!("no list: {answer}"));
        let tools = answer["result"]["tools"].as_array().expect("tools");
        let of = |tool: &Value| {
            let fields = tool["inputSchema"]["properties"].as_object();
            let name = tool["name"].as_str().expect("a name").to_string();
            (name, fields.cloned().unwrap_or_default())
        };
        tools.iter().map(of).collect()
    }
}

/// Calls of a tool, one for each of its actions, that name no folder: once
/// with nothing but words, once with the workspace, once with the project too.
fn calls(name: &str, fields: &Map<String, Value>) -> Vec<Value> {
    let actions = match fields
        .get("action")
        .and_then(|action| action["enum"].as_array())
    {
        Some(actions) => actions.clone(),
        None => vec![Value::Null],
    };
    let mut calls = Vec::new();
    for action in actions {
        for scope in [
            json!({}),
            json!({"workspace_id": WORKSPACE}),
            json!({"workspace_id": WORKSPACE, "project_id": PROJECT}),
        ] {
            let mut arguments = scope;
            if !action.is_null() {
                arguments["action"] = action.clone();
            }
            for word in [
                "user_message",
                "query",
                "title",
                "content",
                "name",
                "question",
            ] {
                if fields.contains_key(word) {
                    arguments[word] = json!("how are prices rounded");
                }
            }
            calls.push(json!({"name": name, "arguments": arguments}));
        }
    }
    calls
}

/// The calls after which the server's folder was in an answer, and the
/// requests that named it.
fn told(server: &Server, requests: &Requests, calls: Vec<Value>) -> Vec<String> {
    let left = Mutex::new(calls.into_iter());
    let told = Mutex::new(Vec::new());
    std::thread::scope(|threads| {
        for _ in 0..24 {
            threads.spawn(|| loop {
                let Some(call) = left.lock().unwrap().next() else {
                    return;
                };
                let answer = server.request("tools/call", call.clone());
                if answer.contains(OWN) {
                    told.lock()
                        .unwrap()
                        .push(format!("{call} answered {answer}"));
                }
            });
        }
    });
    // Some requests leave after the answer.
    std::thread::sleep(Duration::from_secs(2));
    let mut told = told.into_inner().unwrap();
    let requests = requests.lock().unwrap();
    told.extend(requests.iter().filter(|one| one.contains(OWN)).cloned());
    told
}

#[test]
fn no_tool_of_a_hosted_server_names_the_folder_it_runs_in() {
    let (url, requests) = api();
    let server = Server::start(&url, false);
    let tools = server.tools();
    let takes_a_folder = |fields: &Map<String, Value>| {
        ["folder_path", "path", "cwd"]
            .iter()
            .any(|field| fields.contains_key(*field))
    };
    let folder_tools = tools.iter().filter(|(_, fields)| takes_a_folder(fields));
    assert!(folder_tools.count() >= 4, "{tools:?}");
    let every = tools.iter().flat_map(|(name, fields)| calls(name, fields));
    let every: Vec<Value> = every.collect();
    assert!(every.len() > 300, "{} calls", every.len());
    let told = told(&server, &requests, every);
    assert!(
        told.is_empty(),
        "{} times: {}",
        told.len(),
        told[..told.len().min(5)].join("\n\n")
    );
    let asked = requests.lock().unwrap().len();
    assert!(asked > 100, "the calls reached the API {asked} times");
}

/// Where the operator allows this machine's files, the folder still stands for
/// one that a call does not name. The test above would find it.
#[test]
fn a_server_that_may_read_this_machine_goes_by_its_folder() {
    let (url, requests) = api();
    let server = Server::start(&url, true);
    let context = json!({"name": "context", "arguments": {"user_message": "prices"}});
    assert!(!told(&server, &requests, vec![context]).is_empty());
}

/// Another listener answers at the port: the server ends, and is not taken for
/// one that runs.
#[test]
fn a_server_whose_port_is_taken_did_not_start() {
    let (url, _) = api();
    let (other, _) = api();
    let port = other.rsplit(':').next().and_then(|port| port.parse().ok());
    assert!(Server::on(port.expect("a port"), &url, false).is_none());
}

//! What a person says about saving one conversation (`save_exchange` of the
//! `context` tool), through the built program and an API that keeps the word
//! as the real one does: per person, under every session id a call names, until
//! they say otherwise.
//!
//! Over stdio one process serves every conversation of an editor, and another
//! takes over after a restart. Over HTTP one process serves many people, and
//! a client of the newer protocol sends every request on its own.
//!
//! What counts is what the API keeps of each message: its exchange, and the
//! words in any other request that does not ask it to keep none.
#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const ADA: &str = "cs_test_ada";
const BEN: &str = "cs_test_ben";

/// The calls the API makes something of the words of: a title, a row, a note.
/// `calls_with_the_message` finds a new one.
const KEEPS: [&str; 4] = [
    "POST /context/hook",
    "POST /context/smart",
    "POST /coordination/check-in",
    "POST /session/init",
];

const SAVED: &str = "saved";
const NOT_KEPT: &str = "not kept";

const FROM_NOW_ON: &str = "[SAVING] This conversation is saved from now on.";
const NOT_FROM_NOW_ON: &str = "[SAVING] This conversation is not saved from now on.";
const SAID_OF_ANOTHER: &str =
    "[SAVING] Not saved: \"do not save\" was said of another conversation in this editor.";
const SAID_BEFORE: &str = "[SAVING] Not saved: \"do not save\" was said before in this editor.";
const NOT_STORED: &str = "[SAVING] This message is not saved. The choice could not be stored";
const NO_SESSION: &str = "[SAVING] This message is not saved. With a session_id,";

#[derive(Default)]
struct Kept {
    /// What was said of a conversation, by its person's key and each id its
    /// calls name, and at which request.
    choices: HashMap<(String, String), (usize, bool)>,
    /// Every word that came to be kept: of which session, and which.
    told: Vec<(String, bool)>,
    /// The exchanges that were saved, and the other requests it was given
    /// without being asked to keep nothing of them, as they came.
    exchanges: Vec<String>,
    others: Vec<String>,
    /// It can keep no choice at the moment.
    fails: bool,
    sessions: usize,
    requests: usize,
}

impl Kept {
    fn answer(&mut self, key: &str, call: &str, body: &Value) -> Value {
        self.requests += 1;
        let named = |field: &str| body[field].as_str().unwrap_or_default().to_string();
        let mut session = named("session_id");
        if session.is_empty() && call == "POST /session/init" {
            self.sessions += 1;
            session = format!("given-{}", self.sessions);
        }
        let mut ids = vec![session.clone(), named("host_session_id")];
        ids.retain(|id| !id.is_empty());
        let of = |id: &String| (key.to_string(), id.clone());
        // A word that names no conversation is kept nowhere.
        let word = body["save_choice"].as_bool();
        let is_kept = word.is_none() || !(self.fails || ids.is_empty());
        if let Some(save) = word {
            self.told.push((session.clone(), save));
            if is_kept {
                let said = ids.iter().map(|id| (of(id), (self.requests, save)));
                self.choices.extend(said);
            }
        }
        // The later word counts, and goes with the conversation to a new id.
        // A helper is not saved when the conversation it works for is not.
        let said = |id: &String| self.choices.get(&of(id)).copied();
        let of_parent = said(&named("parent_session_id")).filter(|(_, save)| !save);
        let known = of_parent.or(ids.iter().filter_map(said).max());
        if let Some(known) = known {
            for id in &ids {
                self.choices.entry(of(id)).or_insert(known);
            }
        }
        let choice = word.or(known.map(|(_, save)| save));
        if KEEPS.contains(&call) && body["transcripts_off"] != true && choice != Some(false) {
            self.others.push(body.to_string());
        }

        let day = "2026-01-01T00:00:00Z";
        let shop = |id: &str| {
            json!({"id": id, "name": "shop", "workspace_id": WORKSPACE,
                "created_at": day, "updated_at": day})
        };
        match call {
            "GET /auth/me" => {
                let id = if key == ADA { "4" } else { "5" }.repeat(12);
                json!({"id": format!("55555555-5555-4555-8555-{id}")})
            }
            "POST /session/init" => json!({
                "session_id": session,
                "workspace_id": WORKSPACE,
                "project_id": PROJECT,
                "workspace": shop(WORKSPACE),
                "project": shop(PROJECT),
            }),
            "POST /context/hook" | "POST /context/smart" => {
                // The client's own setting gives way to what the person said.
                let asks = body["save_exchange"] == true;
                let may = asks
                    || (body["save_exchange"] == false && body["save_exchange_is_default"] == true);
                let saves = !ids.is_empty() && is_kept && may && choice.unwrap_or(asks);
                if saves {
                    self.exchanges.push(body.to_string());
                }
                let mut answer = json!({"context": "ready", "items": [],
                    "workspace_id": WORKSPACE, "project_id": PROJECT});
                if let Some(choice) = choice {
                    answer["saving"] = json!({"choice": choice, "kept": is_kept});
                }
                if call == "POST /context/hook" && asks && is_kept {
                    answer["exchange_saved"] = json!(saves);
                }
                answer
            }
            "GET /docs" | "GET /memory/decisions" => json!([]),
            call if call.starts_with("GET /projects/") => shop(PROJECT),
            call if call.starts_with("GET /workspaces/") => shop(WORKSPACE),
            _ => json!({"id": PROJECT, "items": [], "results": []}),
        }
    }
}

#[derive(Clone)]
struct Api {
    url: String,
    kept: Arc<Mutex<Kept>>,
}

impl Api {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let api = Self {
            url: format!("http://{}", listener.local_addr().expect("address")),
            kept: Arc::default(),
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

    fn serve(&self, mut stream: TcpStream) {
        let Some((head, body)) = read_message(&mut stream) else {
            return;
        };
        let mut line = head.lines().next().unwrap_or_default().split(' ');
        let method = line.next().unwrap_or_default();
        let path = line.next().unwrap_or_default();
        let path = path.split('?').next().unwrap_or_default();
        let call = format!("{method} {}", path.strip_prefix("/api/v1").unwrap_or(path));
        let key = header(&head, "x-api-key").unwrap_or_default();
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let data = self.kept.lock().unwrap().answer(key, &call, &body);
        let text = json!({"success": true, "data": data}).to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
    }

    fn fails(&self, fails: bool) {
        self.kept.lock().unwrap().fails = fails;
    }

    fn told(&self) -> Vec<(String, bool)> {
        self.kept.lock().unwrap().told.clone()
    }

    /// What was kept of each message, once no request has come for a while:
    /// some leave after the answer.
    fn kept<const N: usize>(&self, messages: [&str; N]) -> [&'static str; N] {
        let until = Instant::now() + Duration::from_secs(20);
        let mut before = usize::MAX;
        while Instant::now() < until {
            let now = self.kept.lock().unwrap().requests;
            if now == before {
                break;
            }
            before = now;
            std::thread::sleep(Duration::from_millis(800));
        }
        let kept = self.kept.lock().unwrap();
        messages.map(|message| {
            let holds = |requests: &[String]| requests.iter().any(|one| one.contains(message));
            match (holds(&kept.exchanges), holds(&kept.others)) {
                (true, true) => SAVED,
                (false, false) => NOT_KEPT,
                (true, false) => "the exchange alone",
                (false, true) => "the words elsewhere",
            }
        })
    }
}

/// The head and the body of one HTTP message.
fn read_message(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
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
            reader.read_to_end(&mut body).ok()?;
        }
        None => {}
    }
    Some((head, body))
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// A computer with a linked project, on which the program runs.
struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp");
        let (home, repo) = (temp.path().join("home"), temp.path().join("shop"));
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(repo.join(".contextstream")).expect("project");
        std::fs::write(
            repo.join(".contextstream/config.json"),
            json!({"workspace_id": WORKSPACE, "project_id": PROJECT}).to_string(),
        )
        .expect("config");
        Self {
            _temp: temp,
            home,
            repo,
        }
    }

    fn program(&self, api: &Api, saves: bool) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("CONTEXTSTREAM_API_URL", &api.url)
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_DISABLE_SELF_UPDATE", "1")
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("CONTEXTSTREAM_TRANSCRIPTS_ENABLED", saves.to_string())
            .current_dir(&self.repo)
            .stderr(Stdio::null());
        command
    }

    /// The program as an editor runs it, for Ada.
    fn editor(&self, api: &Api, saves: bool) -> Editor {
        let mut child = self
            .program(api, saves)
            .env("CONTEXTSTREAM_API_KEY", ADA)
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
        let mut editor = Editor {
            stdin: child.stdin.take().expect("stdin"),
            child,
            lines,
            id: 0,
            turn: None,
        };
        editor.request("initialize", initialize());
        editor.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        editor
    }

    /// The program as Codex runs it, which says of every call the session and
    /// the thread it comes from.
    fn codex(&self, api: &Api, session: &str, thread: &str) -> Editor {
        let source = if thread == session {
            "user"
        } else {
            "subagent"
        };
        let mut editor = self.editor(api, true);
        editor.turn =
            Some(json!({"session_id": session, "thread_id": thread, "thread_source": source}));
        editor
    }

    /// The program as a server for many people.
    fn server(&self, api: &Api) -> Server {
        for _ in 0..5 {
            let free = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = free.local_addr().expect("address").port();
            drop(free);
            let mut child = self
                .program(api, true)
                .args(["http", "--host", "127.0.0.1", "-q", "--port"])
                .arg(port.to_string())
                .env("MCP_HTTP_REQUIRE_AUTH", "true")
                .env("CONTEXTSTREAM_ALLOW_HEADER_AUTH", "true")
                .env("MCP_MAX_CONCURRENT_REQUESTS", "32")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .expect("run contextstream-mcp http");
            // It ends when another process took the port.
            while child.try_wait().expect("the server").is_none() {
                if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    return Server { port, child };
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        panic!("the server did not start");
    }
}

fn initialize() -> Value {
    json!({"protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "some-editor", "version": "1.0.0"}})
}

/// Whoever calls the program's tools.
trait Calls {
    fn request(&mut self, method: &str, params: Value) -> Value;

    fn tool(&mut self, name: &str, arguments: Value) -> String {
        let params = json!({"name": name, "arguments": arguments});
        let answer = self.request("tools/call", params);
        let text = answer["result"]["content"][0]["text"].as_str();
        assert!(
            answer["result"]["isError"] != true && text.is_some(),
            "{name}: {answer:#}"
        );
        text.unwrap_or_default().to_string()
    }

    /// `init` with a first message that begins with `hint`. The session's id.
    fn init(&mut self, mut arguments: Value, hint: &str) -> String {
        arguments["workspace_id"] = json!(WORKSPACE);
        arguments["project_id"] = json!(PROJECT);
        arguments["context_hint"] = json!(format!("{hint}: how are prices rounded?"));
        let answer = self.tool("init", arguments);
        let id = answer.split_once("Session id: ");
        let id = id.and_then(|(_, rest)| rest.split_once(". "));
        id.unwrap_or_else(|| panic!("no id: {answer}"))
            .0
            .to_string()
    }

    /// `context` with a message that begins with `message`, in the
    /// conversation `session`, and what the person says about saving it. The
    /// line about saving in the answer.
    fn says(&mut self, mode: &str, session: &str, message: &str, save: Option<bool>) -> String {
        let mut arguments = json!({"workspace_id": WORKSPACE, "project_id": PROJECT,
            "user_message": format!("{message}: how are prices rounded?"),
            "assistant_message": "To cents."});
        if !mode.is_empty() {
            arguments["mode"] = json!(mode);
        }
        if !session.is_empty() {
            arguments["session_id"] = json!(session);
        }
        if let Some(save) = save {
            arguments["save_exchange"] = json!(save);
        }
        let answer = self.tool("context", arguments);
        let mut lines = answer.lines().filter(|line| line.contains("[SAVING]"));
        let line = lines.next().unwrap_or_default().to_string();
        assert_eq!(lines.next(), None, "said twice: {answer}");
        line
    }
}

struct Editor {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    id: i64,
    /// What Codex says of the turn a call belongs to.
    turn: Option<Value>,
}

impl Editor {
    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write");
        self.stdin.flush().expect("flush");
    }
}

impl Calls for Editor {
    fn request(&mut self, method: &str, mut params: Value) -> Value {
        if let (Some(turn), "tools/call") = (&self.turn, method) {
            params["_meta"] = json!({"x-codex-turn-metadata": turn});
        }
        self.id += 1;
        let id = self.id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let until = Instant::now() + Duration::from_secs(60);
        while Instant::now() < until {
            let line = self.lines.recv_timeout(Duration::from_millis(200));
            let message = line.map(|line| serde_json::from_str::<Value>(&line).unwrap_or_default());
            match message {
                Ok(message) if message["id"] == id && message.get("method").is_none() => {
                    return message;
                }
                _ => {}
            }
        }
        panic!("no answer to {method}");
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Server {
    port: u16,
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// A client that signs in with `key`. In the older protocol it gets a
    /// session of its own; in the newer one every request stands alone.
    fn client(&self, key: &'static str, newer: bool) -> OverHttp {
        let mut client = OverHttp {
            port: self.port,
            key,
            newer,
            session: None,
        };
        if !newer {
            client.request("initialize", initialize());
            assert!(client.session.is_some(), "no session");
        }
        client
    }
}

struct OverHttp {
    port: u16,
    key: &'static str,
    newer: bool,
    session: Option<String>,
}

impl Calls for OverHttp {
    fn request(&mut self, method: &str, mut params: Value) -> Value {
        let mut headers = format!("X-API-Key: {}\r\n", self.key);
        if self.newer {
            let version = "2026-07-28";
            let name = params["name"].as_str().unwrap_or_default();
            headers.push_str(&format!(
                "MCP-Protocol-Version: {version}\r\nMcp-Method: {method}\r\nMcp-Name: {name}\r\n"
            ));
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientInfo": initialize()["clientInfo"],
                "io.modelcontextprotocol/clientCapabilities": {},
            });
        } else if let Some(session) = &self.session {
            headers.push_str(&format!("Mcp-Session-Id: {session}\r\n"));
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let body = body.to_string();
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.port,
            body.len()
        )
        .expect("write");
        let (head, body) = read_message(&mut stream).expect("an answer");
        let session = header(&head, "mcp-session-id").map(str::to_string);
        self.session = session.or(self.session.take());
        let body = String::from_utf8(body).expect("text");
        let events = body.lines().filter_map(|line| line.strip_prefix("data:"));
        let answer = events
            .chain([body.as_str()])
            .filter_map(|text| serde_json::from_str::<Value>(text).ok())
            .find(|answer| answer["id"] == 1);
        answer.unwrap_or_else(|| panic!("{method}: {head}{body}"))
    }
}

/// Each line begins as expected; an empty one is no line.
#[track_caller]
fn assert_lines<const N: usize>(lines: [String; N], expected: [&str; N]) {
    for (line, expected) in lines.iter().zip(expected) {
        assert!(
            line.starts_with(expected) && line.is_empty() == expected.is_empty(),
            "{lines:#?}"
        );
    }
}

/// Said once, it holds in this process and in the next, which knows it from
/// the API, until the person says otherwise.
#[test]
fn a_word_holds_for_its_conversation_until_the_next_one() {
    for mode in ["", "fast", "pack"] {
        let (api, machine) = (Api::start(), Machine::new());
        let talk = "talk-1";
        let mut first = machine.editor(&api, true);
        let mut second = machine.editor(&api, true);
        let mut third = machine.editor(&api, true);
        assert_lines(
            [
                first.says(mode, talk, "apple", None),
                first.says(mode, talk, "banana", Some(false)),
                first.says(mode, talk, "cherry", None),
                second.says(mode, talk, "damson", None),
                second.says(mode, talk, "elderberry", Some(true)),
                second.says(mode, talk, "fig", None),
                third.says(mode, talk, "grape", None),
            ],
            ["", NOT_FROM_NOW_ON, "", "", FROM_NOW_ON, "", ""],
        );
        let kept = api.kept([
            "apple",
            "banana",
            "cherry",
            "damson",
            "elderberry",
            "fig",
            "grape",
        ]);
        let expected = [SAVED, NOT_KEPT, NOT_KEPT, NOT_KEPT, SAVED, SAVED, SAVED];
        assert_eq!(kept, expected, "mode {mode:?}");
        // The API hears a word once.
        let told = [(talk.to_string(), false), (talk.to_string(), true)];
        assert_eq!(api.told(), told, "mode {mode:?}");
    }
}

/// An editor with two chats has one process for both. A call of the second
/// may belong to the first, so it is not saved either, and says so; but the
/// API is told nothing of the second.
#[test]
fn a_word_about_one_conversation_is_told_of_no_other() {
    for mode in ["", "fast"] {
        let (api, machine) = (Api::start(), Machine::new());
        let mut editor = machine.editor(&api, true);
        assert_lines(
            [
                editor.says(mode, "talk-1", "apple", Some(false)),
                editor.says(mode, "talk-2", "banana", None),
                editor.says(mode, "talk-2", "cherry", Some(true)),
                editor.says(mode, "talk-2", "damson", None),
                editor.says(mode, "talk-1", "elderberry", None),
            ],
            [NOT_FROM_NOW_ON, SAID_OF_ANOTHER, FROM_NOW_ON, "", ""],
        );
        // An `init` that names its session begins another conversation.
        let third = editor.init(json!({"session_id": "talk-3"}), "fig");
        assert_eq!(third, "talk-3");
        assert_lines([editor.says(mode, "talk-3", "grape", None)], [""]);
        let kept = api.kept(["apple", "banana", "cherry", "damson", "elderberry", "grape"]);
        let expected = [NOT_KEPT, NOT_KEPT, SAVED, SAVED, NOT_KEPT, SAVED];
        assert_eq!(kept, expected, "mode {mode:?}");
        let told = [("talk-1".to_string(), false), ("talk-2".to_string(), true)];
        assert_eq!(api.told(), told, "mode {mode:?}");
    }
}

/// After a compaction agents call `init` again and often name no session: the
/// conversation goes on under a new id, and the word with it.
#[test]
fn a_conversation_that_goes_on_under_a_new_id_is_still_not_saved() {
    let (api, machine) = (Api::start(), Machine::new());
    let mut editor = machine.editor(&api, true);
    let before = editor.init(json!({}), "apple");
    assert_lines(
        [editor.says("", &before, "banana", Some(false))],
        [NOT_FROM_NOW_ON],
    );
    let after = editor.init(json!({"is_post_compact": true}), "cherry");
    assert_ne!(before, after);
    let mut next = machine.editor(&api, true);
    assert_lines(
        [
            editor.says("fast", &after, "damson", None),
            editor.says("fast", &after, "elderberry", None),
            next.says("", &after, "fig", None),
        ],
        [SAID_BEFORE, "", ""],
    );
    let kept = api.kept(["banana", "cherry", "damson", "elderberry", "fig"]);
    assert_eq!(kept, [NOT_KEPT; 5]);
    assert_eq!(api.told(), [(before, false), (after, false)]);
}

/// Codex names its session with every call. When it is taken up again, in
/// another process and under a new id of ours, it is known by that from
/// `init` on, and so is a subagent that works for it.
#[test]
fn a_session_that_codex_names_is_known_under_a_new_id() {
    let (api, machine) = (Api::start(), Machine::new());
    let mut codex = machine.codex(&api, "codex-1", "codex-1");
    let before = codex.init(json!({}), "apple");
    assert_lines(
        [codex.says("", &before, "banana", Some(false))],
        [NOT_FROM_NOW_ON],
    );
    drop(codex);
    for thread in ["codex-1", "codex-2"] {
        let mut codex = machine.codex(&api, "codex-1", thread);
        let after = codex.init(json!({}), &format!("cherry of {thread}"));
        assert_ne!(before, after);
        let (damson, fig) = (format!("damson of {thread}"), format!("fig of {thread}"));
        let lines = [
            codex.says("fast", &after, &damson, None),
            codex.says("", &after, &fig, None),
        ];
        assert_lines(lines, ["", ""]);
    }
    // Another session of the same person is saved.
    let mut codex = machine.codex(&api, "codex-3", "codex-3");
    let other = codex.init(json!({}), "grape");
    assert_lines([codex.says("", &other, "elderberry", None)], [""]);

    let kept = api.kept(["banana", "cherry", "damson", "fig", "elderberry"]);
    assert_eq!(kept, [NOT_KEPT, NOT_KEPT, NOT_KEPT, NOT_KEPT, SAVED]);
    assert_eq!(api.told(), [(before, false)]);
}

/// What a person says about one conversation comes before their settings.
#[test]
fn a_conversation_is_saved_on_request_where_the_settings_save_none() {
    for mode in ["", "fast"] {
        let (api, machine) = (Api::start(), Machine::new());
        let mut first = machine.editor(&api, false);
        let mut second = machine.editor(&api, false);
        assert_lines(
            [
                first.says(mode, "talk-1", "apple", None),
                first.says(mode, "talk-1", "banana", Some(true)),
                first.says(mode, "talk-1", "cherry", None),
                first.says(mode, "talk-2", "damson", None),
                second.says(mode, "talk-1", "elderberry", None),
                second.says(mode, "talk-1", "fig", None),
            ],
            ["", FROM_NOW_ON, "", "", "", ""],
        );
        let kept = api.kept(["apple", "banana", "cherry", "damson", "fig"]);
        assert_eq!(kept, [NOT_KEPT, SAVED, SAVED, NOT_KEPT, SAVED], "{mode:?}");
        // The process learns it from the answer to its first call.
        assert_ne!(api.kept(["elderberry"]), [NOT_KEPT], "{mode:?}");
        assert_eq!(api.told(), [("talk-1".to_string(), true)], "{mode:?}");
    }
}

/// A word the API could not keep holds here, and is told again until it has.
#[test]
fn a_word_the_api_could_not_keep_is_told_again() {
    for mode in ["", "fast"] {
        let (api, machine) = (Api::start(), Machine::new());
        let mut editor = machine.editor(&api, true);
        api.fails(true);
        assert_lines(
            [
                editor.says(mode, "talk-1", "apple", Some(false)),
                editor.says(mode, "talk-1", "banana", None),
            ],
            [NOT_STORED, SAID_BEFORE],
        );
        api.fails(false);
        assert_lines(
            [
                editor.says(mode, "talk-1", "cherry", None),
                editor.says(mode, "talk-1", "damson", None),
            ],
            [SAID_BEFORE, ""],
        );
        let kept = api.kept(["apple", "banana", "cherry", "damson"]);
        assert_eq!(kept, [NOT_KEPT; 4], "{mode:?}");
        let told = vec![("talk-1".to_string(), false); 3];
        assert_eq!(api.told(), told, "{mode:?}");
    }
}

/// One server, two people: what one says decides for nobody else, also where
/// both use one session id, and holds in the next server.
#[test]
fn over_http_a_word_is_its_persons_own() {
    for newer in [false, true] {
        let (api, machine) = (Api::start(), Machine::new());
        let server = machine.server(&api);
        let (mut ada, mut ben) = (server.client(ADA, newer), server.client(BEN, newer));
        let talk = "talk-1";
        assert_lines(
            [
                ada.says("", talk, "apple", Some(false)),
                ada.says("fast", talk, "banana", None),
                ben.says("", talk, "cherry", None),
                ben.says("", talk, "damson", Some(true)),
                ada.says("", talk, "elderberry", None),
            ],
            [NOT_FROM_NOW_ON, "", "", FROM_NOW_ON, ""],
        );
        drop(server);
        let server = machine.server(&api);
        let mut ada = server.client(ADA, newer);
        assert_lines([ada.says("", talk, "fig", None)], [""]);
        let kept = api.kept(["apple", "banana", "cherry", "damson", "elderberry", "fig"]);
        let expected = [NOT_KEPT, NOT_KEPT, SAVED, SAVED, NOT_KEPT, NOT_KEPT];
        assert_eq!(kept, expected, "newer protocol: {newer}");
        if newer {
            // A request on its own that names no session has none.
            assert_lines([ada.says("", "", "grape", Some(false))], [NO_SESSION]);
            assert_eq!(api.kept(["grape"]), [NOT_KEPT]);
        }
    }
}

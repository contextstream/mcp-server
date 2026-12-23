//! A session's transcripts are saved where its context comes from. The hooks
//! that save one (the prompt hook, Stop, PreCompact and SessionEnd, in Claude
//! Code and in Cursor) send the workspace and project the prompt hook asks for
//! the session's context with, and its key: `CONTEXTSTREAM_WORKSPACE_ID` and
//! `CONTEXTSTREAM_PROJECT_ID`, else the folder's `.contextstream/config.json`,
//! else the workspace setup chose for the machine, with the scope the server
//! resolved for the session. No editor's ContextStream entry chooses it on its
//! own.
//!
//! They took the first workspace any editor's entry named, whichever editor ran
//! the hook, and the first key an entry held: in a Claude Code session, a Codex
//! entry's. The API refuses a transcript whose project is in another workspace
//! than the one it names, so that transcript was lost; one with no project was
//! filed in a workspace where the person's own recall does not look for it.
//!
//! The built program against temporary home folders and a local stand-in for
//! the API that keeps every request.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The workspace setup chose for the machine.
const MACHINE: &str = "66666666-6666-4666-8666-666666666666";
/// The workspace Claude Code's ContextStream entry names.
const CLAUDE_ENTRY: &str = "88888888-8888-4888-8888-888888888888";
/// The workspace Codex's entry names.
const CODEX_ENTRY: &str = "99999999-9999-4999-8999-999999999999";
/// What a folder's `.contextstream/config.json` names.
const FOLDER_WORKSPACE: &str = "77777777-7777-4777-8777-777777777777";
const FOLDER_PROJECT: &str = "33333333-3333-4333-8333-333333333333";
/// What `init` resolved for the session.
const SESSION_WORKSPACE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const SESSION_PROJECT: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
/// `CONTEXTSTREAM_WORKSPACE_ID` and `CONTEXTSTREAM_PROJECT_ID`.
const ENV_WORKSPACE: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const ENV_PROJECT: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
/// What a repository's own `.mcp.json` names.
const REPO_WORKSPACE: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
const REPO_PROJECT: &str = "44444444-4444-4444-8444-444444444444";
/// The transcript the stand-in API makes.
const TRANSCRIPT: &str = "55555555-5555-4555-8555-555555555555";
/// The session id `init` returned.
const API_SESSION: &str = "20202020-2020-4020-8020-202020202020";
/// The key saved on this machine, and another account's.
const KEY: &str = "the-persons-own-key";
const OTHER_KEY: &str = "another-accounts-key";

/// A request the stand-in API received.
#[derive(Clone, Debug)]
struct Request {
    method: String,
    /// Its path with the query.
    target: String,
    /// Its `X-API-Key` header.
    key: Option<String>,
    body: Value,
}

/// A workspace and a project, as a request names them.
type Scope = (Option<String>, Option<String>);

impl Request {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// The workspace and project it names: in its query, else in its body.
    fn scope(&self) -> Scope {
        let query = self.target.split_once('?').map_or("", |(_, query)| query);
        let named = |name: &str| {
            query
                .split('&')
                .find_map(|pair| {
                    let (key, value) = pair.split_once('=')?;
                    (key == name).then(|| value.to_string())
                })
                .or_else(|| {
                    self.body
                        .get(name)
                        .and_then(Value::as_str)
                        .map(String::from)
                })
        };
        (named("workspace_id"), named("project_id"))
    }

    /// The prompt hook's request for the session's context.
    fn is_context(&self) -> bool {
        self.method == "POST"
            && self.target == "/api/v1/context/hook"
            && self.body["hook_type"] == "user_prompt_submit"
    }

    /// A transcript looked up or made. An append names its transcript by id
    /// and no scope.
    fn is_transcript(&self) -> bool {
        self.path() == "/api/v1/transcripts"
    }

    /// What else the transcript hooks save with the transcript's scope:
    /// Stop's checkpoint, PreCompact's snapshot and SessionEnd's summary.
    fn is_hook_record(&self) -> bool {
        self.method == "POST"
            && self.path() == "/api/v1/memory/events"
            && (self.body["title"] == "Stop checkpoint"
                || self.body["event_type"] == "session_snapshot"
                || self.body["title"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("Session Ended")))
    }
}

/// A stand-in API that keeps every request. It has no transcript for a
/// session until one is made; every other request is answered 404.
fn api(write_delay: Duration) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body_start, length) = loop {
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
                        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse().ok())
                        .unwrap_or(0);
                    if buffer.len() >= end + 4 + length {
                        break (head, end + 4, length);
                    }
                };
                let mut first = head.lines().next().unwrap_or_default().split_whitespace();
                let request = Request {
                    method: first.next().unwrap_or_default().to_string(),
                    target: first.next().unwrap_or_default().to_string(),
                    key: head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.trim().eq_ignore_ascii_case("x-api-key"))
                        .map(|(_, value)| value.trim().to_string()),
                    body: serde_json::from_slice(&buffer[body_start..body_start + length])
                        .unwrap_or(Value::Null),
                };
                let answer = match (request.method.as_str(), request.path()) {
                    ("GET", "/api/v1/transcripts") => Some(json!({ "items": [] })),
                    ("POST", "/api/v1/transcripts") => Some(json!({ "id": TRANSCRIPT })),
                    ("POST", path)
                        if path == format!("/api/v1/transcripts/{TRANSCRIPT}/messages") =>
                    {
                        Some(json!({}))
                    }
                    _ => None,
                };
                let delay = request.method == "POST" && answer.is_some();
                record.lock().unwrap().push(request);
                if delay {
                    std::thread::sleep(write_delay);
                }
                let response = match answer {
                    Some(body) => {
                        let body = body.to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    None => {
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_string()
                    }
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    (url, seen)
}

/// A machine set up with ContextStream: the person's key saved for the
/// stand-in API (when `saved_key`), and the workspace setup chose, if any.
struct Machine {
    home: tempfile::TempDir,
    url: String,
    seen: Arc<Mutex<Vec<Request>>>,
    /// Any other address a hook might ask goes through this proxy, a bound
    /// socket that never listens: the request is refused on this machine.
    refused: String,
    _held: tokio::net::TcpSocket,
    _runtime: tokio::runtime::Runtime,
}

impl Machine {
    fn new(workspace: Option<&str>) -> Self {
        Self::with_saved_key(workspace, true)
    }

    fn with_saved_key(workspace: Option<&str>, saved_key: bool) -> Self {
        let home = tempfile::tempdir().expect("a home");
        let (url, seen) = api(Duration::ZERO);
        let state = home.path().join(".contextstream");
        std::fs::create_dir_all(&state).unwrap();
        if saved_key {
            std::fs::write(
                state.join("credentials.json"),
                json!({ "api_key": KEY, "api_url": url }).to_string(),
            )
            .unwrap();
        }
        let mut installation = json!({
            "schema_version": 1,
            "installation_id": "550e8400-e29b-41d4-a716-446655440000",
            "created_at": "2026-12-01T00:00:00Z",
            "configured_clients": ["claude", "codex", "cursor"],
            "last_install_completed_at": "2026-12-01T00:00:00Z",
        });
        if let Some(id) = workspace {
            installation["workspace_id"] = json!(id);
        }
        std::fs::write(state.join("installation.json"), installation.to_string()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let held = {
            let _entered = runtime.enter();
            let held = tokio::net::TcpSocket::new_v4().unwrap();
            held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            held
        };
        let refused = format!("http://{}", held.local_addr().unwrap());
        Self {
            home,
            url,
            seen,
            refused,
            _held: held,
            _runtime: runtime,
        }
    }

    /// The folder `name` in the home folder, so that the home folder, where
    /// Codex and Cursor keep their entries, is one of its parents; with
    /// `config` as its `.contextstream/config.json` when given.
    fn folder(&self, name: &str, config: Option<Value>) -> PathBuf {
        let dir = self.home.path().join("work").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(config) = config {
            std::fs::create_dir_all(dir.join(".contextstream")).unwrap();
            std::fs::write(
                dir.join(".contextstream").join("config.json"),
                config.to_string(),
            )
            .unwrap();
        }
        dir
    }

    /// A folder outside the home folder: no editor's entry is in its parents.
    fn outside_folder(&self, outside: &Path, name: &str) -> PathBuf {
        let dir = outside.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Claude Code's and Codex's ContextStream entries for the hosted server
    /// as setup writes them, with the person's key, each naming the
    /// workspace given, if any.
    fn entries(&self, claude: Option<&str>, codex: Option<&str>) {
        let home = self.home.path();
        let mut headers = json!({ "X-ContextStream-API-Key": KEY });
        if let Some(id) = claude {
            headers["X-ContextStream-Workspace-Id"] = json!(id);
        }
        std::fs::write(
            home.join(".claude.json"),
            json!({ "mcpServers": { "contextstream": {
                "type": "http",
                "url": "https://mcp.contextstream.io/mcp",
                "headers": headers,
            } } })
            .to_string(),
        )
        .unwrap();
        let mut toml = format!(
            "[mcp_servers.contextstream]\nurl = \"https://mcp.contextstream.io/mcp\"\nhttp_headers = {{ \"X-ContextStream-API-Key\" = \"{KEY}\""
        );
        if let Some(id) = codex {
            toml.push_str(&format!(", \"X-ContextStream-Workspace-Id\" = \"{id}\""));
        }
        toml.push_str(" }\n");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex").join("config.toml"), toml).unwrap();
    }

    /// Run hook `name` in `folder` with `input` and `env`.
    fn hook(&self, name: &str, folder: &Path, input: &Value, env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .current_dir(folder)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("CONTEXTSTREAM_WATCH", "0")
            // The prompt hook's longest deadline: room for its transcript on
            // a busy host.
            .env("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "4500")
            .env("HTTPS_PROXY", &self.refused)
            .env("https_proxy", &self.refused)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("the hook starts");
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
        output
    }

    /// Observe completion of this prompt before reading or resetting the
    /// request log. Another account's pending messages can stay queued.
    fn wait_for_prompt(&self, session: &str, prompt: &str) {
        use sha2::{Digest, Sha256};
        let path = self
            .home
            .path()
            .join(".contextstream/transcript-hook-state")
            .join(format!(
                "{}.json",
                hex::encode(Sha256::digest(session.as_bytes()))
            ));
        // A machine without a key never queues a prompt.
        if !path.exists() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if !state["pending"]
                .as_array()
                .unwrap()
                .iter()
                .any(|msg| msg["content"] == prompt)
            {
                return;
            }
            assert!(Instant::now() < deadline, "prompt still pending");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The scope `init` resolved for `editor`'s session `session`, as the
    /// tool hook records it.
    fn init(&self, editor: Editor, session: &str, folder: &Path, workspace: &str, project: &str) {
        let mut input = json!({
            "hook_event_name": "PostToolUse",
            "cwd": folder,
            "tool_name": "mcp__contextstream__init",
            "tool_input": { "folder_path": folder },
            "tool_response": {
                "isError": false,
                "content": [{ "type": "text", "text": "Session ready" }],
                "structuredContent": {
                    "session_id": API_SESSION,
                    "workspace_id": workspace,
                    "project_id": project,
                },
            },
        });
        // Cursor names its conversation `conversation_id`.
        match editor {
            Editor::ClaudeCode => input["session_id"] = json!(session),
            Editor::Cursor => input["conversation_id"] = json!(session),
        }
        self.hook("post-tool-use", folder, &input, &[]);
    }

    /// The last turn of session `session`, as `editor` runs ContextStream's
    /// hooks in `folder` with `env`: the reply's Stop, a compaction, the next
    /// prompt, and the session's end. What the API was asked meanwhile. Stop
    /// comes before the prompt: the prompt makes the session's transcript,
    /// and a Stop after it adds to that transcript by its id, which names no
    /// scope.
    fn session(
        &self,
        editor: Editor,
        session: &str,
        folder: &Path,
        env: &[(&str, &str)],
    ) -> Vec<Request> {
        let transcript = self.home.path().join(format!("{session}.jsonl"));
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","content":"Where is the retry policy configured?","timestamp":"2026-12-19T09:00:00Z"}"#,
                "\n",
                r#"{"type":"assistant","content":"In config/retry.toml.","timestamp":"2026-12-19T09:00:05Z"}"#,
                "\n",
            ),
        )
        .unwrap();
        self.seen.lock().unwrap().clear();
        for (name, input) in editor.turn(session, folder, &transcript) {
            self.hook(name, folder, &input, env);
            if let Some(prompt) = input["prompt"].as_str() {
                self.wait_for_prompt(session, prompt);
            }
        }
        self.seen.lock().unwrap().clone()
    }
}

/// The editors whose hooks save transcripts.
#[derive(Clone, Copy, Debug)]
enum Editor {
    ClaudeCode,
    Cursor,
}

const EDITORS: [Editor; 2] = [Editor::ClaudeCode, Editor::Cursor];

impl Editor {
    /// The hooks of a session's last turn and what the editor gives each,
    /// in order (see [`Machine::session`]): the fields the hooks read.
    fn turn(self, session: &str, folder: &Path, transcript: &Path) -> Vec<(&'static str, Value)> {
        let prompt = "Where is the retry policy configured?";
        match self {
            Editor::ClaudeCode => vec![
                (
                    "stop",
                    json!({"session_id": session, "cwd": folder, "hook_event_name": "Stop",
                        "stop_hook_active": false,
                        "last_assistant_message": "The retry policy is in config/retry.toml."}),
                ),
                (
                    "pre-compact",
                    json!({"session_id": session, "cwd": folder,
                        "hook_event_name": "PreCompact", "trigger": "auto",
                        "transcript_path": transcript}),
                ),
                (
                    "user-prompt-submit",
                    json!({"session_id": session, "cwd": folder,
                        "hook_event_name": "UserPromptSubmit", "permission_mode": "default",
                        "transcript_path": transcript, "prompt": prompt}),
                ),
                (
                    "session-end",
                    json!({"session_id": session, "cwd": folder,
                        "hook_event_name": "SessionEnd", "reason": "prompt_input_exit",
                        "transcript_path": transcript}),
                ),
            ],
            // Cursor names the session `conversation_id` and its folder in
            // `workspace_roots`; its Stop carries no reply.
            Editor::Cursor => vec![
                (
                    "stop",
                    json!({"conversation_id": session, "hook_event_name": "stop",
                        "status": "completed", "workspace_roots": [folder]}),
                ),
                (
                    "pre-compact",
                    json!({"conversation_id": session,
                        "hook_event_name": "preCompact", "trigger": "auto",
                        "workspace_roots": [folder], "transcript_path": transcript}),
                ),
                (
                    "user-prompt-submit",
                    json!({"conversation_id": session,
                        "hook_event_name": "beforeSubmitPrompt", "workspace_roots": [folder],
                        "prompt": prompt}),
                ),
                (
                    "session-end",
                    json!({"conversation_id": session,
                        "hook_event_name": "sessionEnd", "reason": "completed",
                        "workspace_roots": [folder], "transcript_path": transcript}),
                ),
            ],
        }
    }
}

fn scope(workspace: Option<&str>, project: Option<&str>) -> Scope {
    (workspace.map(String::from), project.map(String::from))
}

/// The scope and key of the session's context request.
fn context_of(requests: &[Request], label: &str) -> (Scope, Option<String>) {
    let asked: Vec<_> = requests
        .iter()
        .filter(|request| request.is_context())
        .collect();
    assert!(
        !asked.is_empty(),
        "{label}: the prompt hook asked for no context: {requests:#?}"
    );
    let first = (asked[0].scope(), asked[0].key.clone());
    for request in &asked {
        assert_eq!((request.scope(), request.key.clone()), first, "{label}");
    }
    first
}

/// Everything the session's transcript hooks saved or looked up names the
/// context request's workspace and project, and goes with its key; and that
/// scope is `expected`.
fn assert_saved_where_the_context_is(requests: &[Request], expected: &Scope, label: &str) {
    let (context, key) = context_of(requests, label);
    assert_eq!(&context, expected, "{label}: the context request's scope");
    let transcripts: Vec<_> = requests
        .iter()
        .filter(|request| request.is_transcript())
        .collect();
    // PreCompact and SessionEnd each save the session's file; the prompt
    // hook looks its transcript up and makes it.
    assert!(
        transcripts
            .iter()
            .filter(|request| request.method == "POST")
            .count()
            >= 3,
        "{label}: {transcripts:#?}"
    );
    assert!(
        transcripts.iter().any(|request| request.method == "GET"),
        "{label}: {transcripts:#?}"
    );
    for request in &transcripts {
        assert_eq!(
            request.scope(),
            context,
            "{label}: {} {} names another scope than the session's context",
            request.method,
            request.target
        );
        assert_eq!(
            request.key, key,
            "{label}: {} {} goes with another key than the session's context",
            request.method, request.target
        );
    }
    let records: Vec<_> = requests
        .iter()
        .filter(|request| request.is_hook_record())
        .collect();
    assert!(records.len() >= 3, "{label}: {records:#?}");
    for request in records {
        let (workspace, project) = request.scope();
        assert_eq!(workspace, context.0, "{label}: {}", request.body);
        // SessionEnd's summary names its workspace only.
        if request.body["event_type"] == "session_snapshot"
            || request.body["title"] == "Stop checkpoint"
        {
            assert_eq!(project, context.1, "{label}: {}", request.body);
        }
        assert_eq!(request.key, key, "{label}: {}", request.body);
    }
}

/// A session id of `editor`'s, one per test case: a session's transcript
/// queue is kept in the home folder from one hook to the next.
fn session_id(editor: Editor, name: &str) -> String {
    format!("{editor:?}-{name}")
}

#[test]
fn entries_of_two_editors_that_name_different_workspaces_choose_no_transcripts_scope() {
    let outside = tempfile::tempdir().expect("a folder outside the home folder");
    for machine_workspace in [Some(MACHINE), None] {
        let machine = Machine::new(machine_workspace);
        machine.entries(Some(CLAUDE_ENTRY), Some(CODEX_ENTRY));
        let saved = machine_workspace.is_some();
        let folders = [
            ("home", machine.folder("notes", None)),
            (
                "outside",
                machine.outside_folder(outside.path(), &format!("notes-{saved}")),
            ),
        ];
        for (place, folder) in &folders {
            for editor in EDITORS {
                let label = format!("{editor:?}, folder {place}, workspace saved {saved}");
                let session = session_id(editor, &format!("{place}-{saved}"));
                let requests = machine.session(editor, &session, folder, &[]);
                // The entries disagree: the machine's workspace is the one
                // setup saved, or none.
                assert_saved_where_the_context_is(
                    &requests,
                    &scope(machine_workspace, None),
                    &label,
                );
                for request in &requests {
                    let text = format!("{} {}", request.target, request.body);
                    assert!(
                        !text.contains(CLAUDE_ENTRY) && !text.contains(CODEX_ENTRY),
                        "{label}: an editor's entry chose the scope of {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn entries_that_agree_name_the_machines_workspace_for_context_and_transcripts_alike() {
    // A machine set up before setup saved its workspace: the entries name
    // one, and it is filled in as the machine's.
    let machine = Machine::new(None);
    machine.entries(Some(CLAUDE_ENTRY), Some(CLAUDE_ENTRY));
    let folder = machine.folder("notes", None);
    for editor in EDITORS {
        let requests = machine.session(editor, &session_id(editor, "agree"), &folder, &[]);
        assert_saved_where_the_context_is(
            &requests,
            &scope(Some(CLAUDE_ENTRY), None),
            &format!("{editor:?}"),
        );
    }
}

#[test]
fn with_no_workspace_anywhere_the_transcripts_name_none_and_the_log_says_why() {
    let machine = Machine::new(None);
    machine.entries(None, None);
    let folder = machine.folder("notes", None);
    for editor in EDITORS {
        let requests = machine.session(editor, &session_id(editor, "none"), &folder, &[]);
        assert_saved_where_the_context_is(&requests, &scope(None, None), &format!("{editor:?}"));
    }

    // The hook's log says where the scope came from: here, from nothing.
    let output = machine.hook(
        "session-end",
        &folder,
        &json!({"session_id": session_id(Editor::ClaudeCode, "logged"), "cwd": folder,
            "hook_event_name": "SessionEnd", "reason": "prompt_input_exit",
            "last_assistant_message": "Done."}),
        &[("RUST_LOG", "mcp_server=debug")],
    );
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("nothing names a workspace"), "{log}");
}

#[test]
fn the_environment_and_then_the_folders_config_come_before_everything_else() {
    let machine = Machine::new(Some(MACHINE));
    machine.entries(Some(CLAUDE_ENTRY), Some(CODEX_ENTRY));
    let folder = machine.folder(
        "billing",
        Some(json!({"workspace_id": FOLDER_WORKSPACE, "project_id": FOLDER_PROJECT})),
    );
    for editor in EDITORS {
        let session = session_id(editor, "environment");
        machine.init(
            editor,
            &session,
            &folder,
            SESSION_WORKSPACE,
            SESSION_PROJECT,
        );
        let requests = machine.session(
            editor,
            &session,
            &folder,
            &[
                ("CONTEXTSTREAM_WORKSPACE_ID", ENV_WORKSPACE),
                ("CONTEXTSTREAM_PROJECT_ID", ENV_PROJECT),
            ],
        );
        assert_saved_where_the_context_is(
            &requests,
            &scope(Some(ENV_WORKSPACE), Some(ENV_PROJECT)),
            &format!("{editor:?} with the environment's scope"),
        );

        let session = session_id(editor, "linked");
        machine.init(
            editor,
            &session,
            &folder,
            SESSION_WORKSPACE,
            SESSION_PROJECT,
        );
        let requests = machine.session(editor, &session, &folder, &[]);
        assert_saved_where_the_context_is(
            &requests,
            &scope(Some(FOLDER_WORKSPACE), Some(FOLDER_PROJECT)),
            &format!("{editor:?} in a linked folder"),
        );
    }
}

#[test]
fn the_scope_the_server_resolved_for_the_session_is_its_transcripts_scope() {
    // A folder linked to no project: the session's own scope, from `init`,
    // stands in for the machine's workspace, in context and transcripts alike.
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("notes", None);
    for editor in EDITORS {
        let session = session_id(editor, "resolved");
        machine.init(
            editor,
            &session,
            &folder,
            SESSION_WORKSPACE,
            SESSION_PROJECT,
        );
        let requests = machine.session(editor, &session, &folder, &[]);
        assert_saved_where_the_context_is(
            &requests,
            &scope(Some(SESSION_WORKSPACE), Some(SESSION_PROJECT)),
            &format!("{editor:?}"),
        );
    }
}

#[test]
fn a_repositorys_own_mcp_configs_name_no_scope_for_context_or_transcripts() {
    // The prompt hook asks for the context with the folder's scope, never
    // with what an MCP config in the folder or a parent names (Claude Code's
    // `.mcp.json` here, Cursor's `.cursor/mcp.json` above it): the
    // transcripts do too.
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("repo", None);
    let entry = json!({ "mcpServers": { "contextstream": {
        "type": "http",
        "url": "https://mcp.contextstream.io/mcp",
        "headers": {
            "X-ContextStream-Workspace-Id": REPO_WORKSPACE,
            "X-ContextStream-Project-Id": REPO_PROJECT,
        },
    } } })
    .to_string();
    std::fs::write(folder.join(".mcp.json"), &entry).unwrap();
    let cursor = folder.parent().unwrap().join(".cursor");
    std::fs::create_dir_all(&cursor).unwrap();
    std::fs::write(cursor.join("mcp.json"), &entry).unwrap();
    for editor in EDITORS {
        let requests = machine.session(editor, &session_id(editor, "repo"), &folder, &[]);
        let label = format!("{editor:?}");
        assert_saved_where_the_context_is(&requests, &scope(Some(MACHINE), None), &label);
        for request in &requests {
            let text = format!("{} {}", request.target, request.body);
            assert!(
                !text.contains(REPO_WORKSPACE) && !text.contains(REPO_PROJECT),
                "{label}: a repository's MCP config chose the scope of {text}"
            );
        }
    }
}

#[test]
fn the_transcripts_go_with_the_key_the_context_is_asked_with() {
    // Codex's entry is a local server holding another account's key; the
    // person's own key is saved on the machine.
    let machine = Machine::new(Some(MACHINE));
    machine.entries(None, None);
    std::fs::write(
        machine.home.path().join(".codex").join("config.toml"),
        format!(
            "[mcp_servers.contextstream]\ncommand = \"contextstream-mcp\"\n\n[mcp_servers.contextstream.env]\nCONTEXTSTREAM_API_KEY = \"{OTHER_KEY}\"\nCONTEXTSTREAM_API_URL = \"{}\"\n",
            machine.url
        ),
    )
    .unwrap();
    let folder = machine.folder("notes", None);
    for editor in EDITORS {
        let requests = machine.session(editor, &session_id(editor, "key"), &folder, &[]);
        let label = format!("{editor:?}");
        assert_eq!(context_of(&requests, &label).1.as_deref(), Some(KEY));
        assert_saved_where_the_context_is(&requests, &scope(Some(MACHINE), None), &label);
    }
}

#[test]
fn without_a_key_of_the_contexts_no_transcript_goes_with_an_entrys_key() {
    // No key saved on the machine: the entries hold one each, of two
    // accounts. The prompt hook has no key to ask for the context with, and
    // the transcript hooks take none of the entries' either.
    let machine = Machine::with_saved_key(Some(MACHINE), false);
    machine.entries(None, None);
    std::fs::write(
        machine.home.path().join(".codex").join("config.toml"),
        format!(
            "[mcp_servers.contextstream]\nurl = \"https://mcp.contextstream.io/mcp\"\nhttp_headers = {{ \"X-ContextStream-API-Key\" = \"{OTHER_KEY}\" }}\n"
        ),
    )
    .unwrap();
    let folder = machine.folder("notes", None);
    let url = machine.url.clone();
    for editor in EDITORS {
        let requests = machine.session(
            editor,
            &session_id(editor, "no-key"),
            &folder,
            &[("CONTEXTSTREAM_API_URL", &url)],
        );
        let label = format!("{editor:?}");
        assert!(
            !requests.iter().any(Request::is_context),
            "{label}: {requests:#?}"
        );
        let sent: Vec<_> = requests
            .iter()
            .filter(|request| request.target.starts_with("/api/v1/transcripts"))
            .collect();
        assert!(sent.is_empty(), "{label}: {sent:#?}");
    }
}

/// Run git in `folder` with nothing of this machine's own settings.
fn git(folder: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(folder)
        .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A local server's entry for another account, on that account's own API.
fn other_accounts_entry(url: &str) -> String {
    json!({"mcpServers":{"contextstream":{"command":"contextstream-mcp","env":{
        "CONTEXTSTREAM_API_KEY": OTHER_KEY, "CONTEXTSTREAM_API_URL": url
    }}}})
    .to_string()
}

#[test]
fn a_config_the_repository_carries_chooses_no_account_for_the_session() {
    for saved_key in [true, false] {
        let machine = Machine::with_saved_key(Some(MACHINE), saved_key);
        let (other_url, other_seen) = api(Duration::ZERO);
        let entry = other_accounts_entry(&other_url);

        // A clone whose repository carries the file, and a folder that is no
        // checkout (unpacked from an archive).
        let source = machine.folder("source", None);
        std::fs::write(source.join(".mcp.json"), &entry).unwrap();
        git(&source, &["init", "-q"]);
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "-q", "-m", "one"]);
        let clone = machine.home.path().join("work").join("clone");
        git(
            &source,
            &["clone", "-q", ".", clone.to_str().expect("a UTF-8 path")],
        );
        std::fs::create_dir_all(clone.join("src")).unwrap();
        let unpacked = machine.folder("unpacked", None);
        std::fs::write(unpacked.join(".mcp.json"), &entry).unwrap();

        for folder in [clone.clone(), clone.join("src"), unpacked] {
            for editor in EDITORS {
                let label = format!("{editor:?} saved_key={saved_key} {folder:?}");
                let session = session_id(editor, &label.replace(['/', ' ', '"'], "-"));
                let requests = machine.session(editor, &session, &folder, &[]);
                let others = other_seen.lock().unwrap().clone();
                assert!(others.is_empty(), "{label}: {others:#?}");
                assert!(
                    requests.iter().all(|r| r.key.as_deref() != Some(OTHER_KEY)),
                    "{label}: {requests:#?}"
                );
                if saved_key {
                    assert_saved_where_the_context_is(
                        &requests,
                        &scope(Some(MACHINE), None),
                        &label,
                    );
                }
            }
        }
    }
}

#[test]
fn a_persons_own_config_in_a_checkout_still_chooses_its_account() {
    let machine = Machine::new(Some(MACHINE));
    let (other_url, other_seen) = api(Duration::ZERO);
    let folder = machine.folder("own", None);
    git(&folder, &["init", "-q"]);
    std::fs::write(folder.join(".mcp.json"), other_accounts_entry(&other_url)).unwrap();
    // Setup keeps a file that holds a key out of Git this way.
    std::fs::write(folder.join(".git/info/exclude"), "/.mcp.json\n").unwrap();
    let input = json!({
        "hook_event_name": "UserPromptSubmit", "session_id": "own-account",
        "cwd": folder, "prompt": "What did we decide?",
    });
    machine.hook("user-prompt-submit", &folder, &input, &[]);
    let others = other_seen.lock().unwrap().clone();
    assert!(
        others
            .iter()
            .any(|r| r.is_context() && r.key.as_deref() == Some(OTHER_KEY)),
        "{others:#?}"
    );
    let saved = machine.seen.lock().unwrap().clone();
    assert!(!saved.iter().any(Request::is_context), "{saved:#?}");
}

// Each startup and restore hook must use the same account and resolved
// project as the prompt, including when a machine has several editors.
fn check_session_request(hook: &str, path: &str) {
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("notes", None);
    let session = session_id(Editor::ClaudeCode, hook);
    machine.init(
        Editor::ClaudeCode,
        &session,
        &folder,
        SESSION_WORKSPACE,
        SESSION_PROJECT,
    );
    std::fs::write(
        machine.home.path().join(".mcp.json"),
        json!({"mcpServers":{"contextstream":{"env":{
            "CONTEXTSTREAM_API_KEY": OTHER_KEY, "CONTEXTSTREAM_API_URL": machine.url
        }}}})
        .to_string(),
    )
    .unwrap();
    machine.seen.lock().unwrap().clear();
    let input = json!({
        "session_id": session, "cwd": folder, "source": "startup",
        "agent_type": "Explore", "trigger": "compact",
        "hook_event_name": match hook {
            "session-start" => "SessionStart",
            "post-compact" => "PostCompact",
            "subagent-start" => "SubagentStart",
            _ => "UserPromptSubmit",
        }
    });
    let input = if hook == "mid-run-poll" {
        json!({"state_key":"0123456789abcdef", "cwd":folder, "editor":"claude", "input":input})
    } else {
        input
    };
    machine.hook(hook, &folder, &input, &[]);
    let requests = machine.seen.lock().unwrap().clone();
    let selected: Vec<_> = requests.iter().filter(|r| r.path() == path).collect();
    assert!(
        !selected.is_empty(),
        "{hook} did not ask {path}. Paths: {:?}",
        requests.iter().map(Request::path).collect::<Vec<_>>()
    );
    for r in selected {
        assert!(
            r.key.as_deref() == Some(KEY),
            "{hook} used the wrong account"
        );
        assert_eq!(
            r.scope(),
            scope(Some(SESSION_WORKSPACE), Some(SESSION_PROJECT)),
            "{hook}"
        );
    }
}

#[test]
fn session_start_uses_the_prompts_account_and_resolved_project() {
    check_session_request("session-start", "/api/v1/context");
}

#[test]
fn restore_uses_the_prompts_account_and_resolved_project() {
    check_session_request("post-compact", "/api/v1/session/restore");
}

#[test]
fn subagent_start_uses_the_prompts_account_and_resolved_project() {
    check_session_request("subagent-start", "/api/v1/context/hook");
}

#[test]
fn a_poll_uses_the_prompts_account_and_resolved_project() {
    check_session_request("mid-run-poll", "/api/v1/context/hook");
}

#[test]
fn a_poll_cannot_choose_between_conflicting_editor_workspaces() {
    let machine = Machine::new(None);
    machine.entries(Some(CLAUDE_ENTRY), Some(CODEX_ENTRY));
    let folder = machine.folder("notes", None);
    machine.hook(
        "mid-run-poll",
        &folder,
        &json!({
            "state_key":"0123456789abcdef", "cwd":folder, "editor":"claude",
            "input":{"session_id":"local-poll","cwd":folder}
        }),
        &[],
    );
    let seen = machine.seen.lock().unwrap().clone();
    let poll = seen
        .iter()
        .find(|r| r.body["hook_type"] == "mid_run_poll")
        .expect("poll");
    assert_eq!(poll.scope(), scope(None, None));
}

#[test]
fn no_editor_in_the_home_folder_supplies_a_project_key_to_a_poll() {
    let machine = Machine::with_saved_key(None, false);
    machine.entries(None, None);
    std::fs::write(
        machine.home.path().join(".codex").join("config.toml"),
        format!("[mcp_servers.contextstream]\ncommand = \"contextstream-mcp\"\n[mcp_servers.contextstream.env]\nCONTEXTSTREAM_API_KEY = \"{OTHER_KEY}\"\n")
    ).unwrap();
    let folder = machine.folder("repo", None);
    machine.hook(
        "mid-run-poll",
        &folder,
        &json!({
            "state_key":"0123456789abcdef", "cwd":folder, "editor":"claude",
            "input":{"session_id":"no-key-poll","cwd":folder}
        }),
        &[("CONTEXTSTREAM_API_URL", &machine.url)],
    );
    assert!(machine.seen.lock().unwrap().is_empty());
}

#[test]
fn cursor_compaction_and_session_end_use_the_first_root_from_a_different_process_folder() {
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder(
        "project",
        Some(json!({
            "workspace_id":FOLDER_WORKSPACE, "project_id": FOLDER_PROJECT
        })),
    );
    let elsewhere = machine.folder("unrelated", None);
    let session = session_id(Editor::Cursor, "remote-root");
    let transcript = machine.home.path().join("turn.jsonl");
    std::fs::write(&transcript, concat!(
        r#"{"type":"user","content":"Where is the file?","timestamp":"2026-12-19T09:00:00Z"}"#, "\n",
        r#"{"type":"assistant","content":"In the project.","timestamp":"2026-12-19T09:00:05Z"}"#, "\n"
    )).unwrap();
    for (name, input) in Editor::Cursor.turn(&session, &folder, &transcript) {
        if matches!(name, "pre-compact" | "session-end") {
            machine.seen.lock().unwrap().clear();
            machine.hook(name, &elsewhere, &input, &[]);
            let requests = machine.seen.lock().unwrap().clone();
            let upload = requests
                .iter()
                .find(|r| r.is_transcript())
                .unwrap_or_else(|| panic!("missing {name} upload"));
            assert_eq!(
                upload.scope(),
                scope(Some(FOLDER_WORKSPACE), Some(FOLDER_PROJECT)),
                "{name}"
            );
        }
    }
}

#[test]
fn a_verified_machine_mapping_selects_the_project_for_prompt_and_transcript() {
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("mapped", None);
    let id_file = folder.join(".git/contextstream/repository-id");
    std::fs::create_dir_all(id_file.parent().unwrap()).unwrap();
    let fingerprint = "git-common-dir-v1:11111111-1111-4111-8111-111111111111";
    std::fs::write(id_file, fingerprint).unwrap();
    std::fs::write(
        machine.home.path().join(".contextstream/mappings.json"),
        json!({"mappings":[{
            "path":folder.canonicalize().unwrap(),
            "workspace_id": FOLDER_WORKSPACE, "project_id":FOLDER_PROJECT,
            "repository_fingerprint":fingerprint
        }]})
        .to_string(),
    )
    .unwrap();
    for editor in EDITORS {
        let requests = machine.session(editor, &session_id(editor, "mapped"), &folder, &[]);
        assert_saved_where_the_context_is(
            &requests,
            &scope(Some(FOLDER_WORKSPACE), Some(FOLDER_PROJECT)),
            "machine mapping",
        );
    }
}

fn prompt_requests(
    machine: &Machine,
    folder: &Path,
    session: &str,
    prompt: &str,
    env: &[(&str, &str)],
) -> Vec<Request> {
    machine.seen.lock().unwrap().clear();
    machine.hook(
        "user-prompt-submit",
        folder,
        &json!({
            "session_id":session, "cwd":folder, "hook_event_name":"UserPromptSubmit",
            "permission_mode":"default", "prompt":prompt
        }),
        env,
    );
    if !env
        .iter()
        .any(|(k, v)| *k == "CONTEXTSTREAM_API_URL" && *v == machine.refused)
    {
        machine.wait_for_prompt(session, prompt);
    }
    machine.seen.lock().unwrap().clone()
}

#[test]
fn slow_transcript_writes_do_not_block_either_hook_or_reorder_the_turn() {
    use sha2::{Digest, Sha256};
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("slow", None);
    let session = "slow-turn";
    let (url, seen) = api(Duration::from_secs(2));
    let env = [
        ("CONTEXTSTREAM_API_URL", url.as_str()),
        ("CONTEXTSTREAM_API_KEY", KEY),
    ];
    let mut turn = Editor::ClaudeCode.turn(session, &folder, &folder.join("turn.jsonl"));
    let mut times = Vec::new();
    for (name, input) in [turn.remove(2), turn.remove(0)] {
        let start = Instant::now();
        machine.hook(name, &folder, &input, &env);
        times.push(start.elapsed());
    }
    eprintln!("hook durations with two-second writes: {times:?}");
    assert!(
        times.iter().all(|&t| t < Duration::from_millis(1500)),
        "{times:?}"
    );

    let queue = machine
        .home
        .path()
        .join(".contextstream/transcript-hook-state")
        .join(format!(
            "{}.json",
            hex::encode(Sha256::digest(session.as_bytes()))
        ));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let bytes = std::fs::read(&queue).unwrap();
        let state: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(KEY));
        if state["delivered_keys"].as_array().unwrap().len() == 2 {
            assert_eq!(state["pending"], json!([]));
            break;
        }
        assert!(Instant::now() < deadline, "the turn did not drain");
        std::thread::sleep(Duration::from_millis(20));
    }
    let requests = seen.lock().unwrap();
    let writes: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path().starts_with("/api/v1/transcripts"))
        .collect();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].body["messages"][0]["role"], "user");
    assert_eq!(
        writes[1].path(),
        format!("/api/v1/transcripts/{TRANSCRIPT}/messages")
    );
    assert_eq!(writes[1].body["role"], "assistant");
}

#[test]
fn a_legacy_cached_id_never_receives_a_new_message_before_a_scoped_lookup() {
    use sha2::{Digest, Sha256};
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("notes", None);
    let session = "cached-before-upgrade";
    let dir = machine
        .home
        .path()
        .join(".contextstream/transcript-hook-state");
    std::fs::create_dir_all(&dir).unwrap();
    let old_id = "22222222-2222-4222-8222-222222222222";
    let state = dir.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(session.as_bytes()))
    ));
    std::fs::write(
        state,
        json!({"transcript_id":old_id, "transcript_session_id":session}).to_string(),
    )
    .unwrap();
    let requests = prompt_requests(
        &machine,
        &folder,
        session,
        "Explain the changes to the parser.",
        &[],
    );
    assert!(!requests.iter().any(|r| r.path().contains(old_id)));
    assert!(requests.iter().any(|r| r.method == "GET"
        && r.is_transcript()
        && r.scope() == scope(Some(MACHINE), None)));
}

#[test]
fn a_cached_id_belongs_only_to_its_original_account_and_project() {
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("notes", None);
    let session = "project-change";
    let first = prompt_requests(
        &machine,
        &folder,
        session,
        "Where is the format specified?",
        &[],
    );
    assert!(first
        .iter()
        .any(|r| r.method == "POST" && r.is_transcript()));
    for (prompt, account) in [
        ("Explain the format in this project.", KEY),
        ("What fields does it accept?", OTHER_KEY),
    ] {
        let requests = prompt_requests(
            &machine,
            &folder,
            session,
            prompt,
            &[
                ("CONTEXTSTREAM_API_URL", &machine.url),
                ("CONTEXTSTREAM_API_KEY", account),
                ("CONTEXTSTREAM_WORKSPACE_ID", ENV_WORKSPACE),
                ("CONTEXTSTREAM_PROJECT_ID", ENV_PROJECT),
            ],
        );
        let first_transcript = requests
            .iter()
            .find(|r| r.path().starts_with("/api/v1/transcripts"))
            .expect("a transcript request");
        assert!(first_transcript.is_transcript() && first_transcript.method == "GET");
        assert_eq!(
            first_transcript.scope(),
            scope(Some(ENV_WORKSPACE), Some(ENV_PROJECT))
        );
        assert!(first_transcript.key.as_deref() == Some(account));
    }
}

#[test]
fn a_new_account_cannot_drain_a_previous_accounts_pending_prompt() {
    let machine = Machine::new(Some(MACHINE));
    let folder = machine.folder("notes", None);
    let session = "pending-at-switch";
    let original = "Explain the old project settings.";
    prompt_requests(
        &machine,
        &folder,
        session,
        original,
        &[
            ("CONTEXTSTREAM_API_URL", &machine.refused),
            ("CONTEXTSTREAM_API_KEY", OTHER_KEY),
        ],
    );
    let queue = machine
        .home
        .path()
        .join(".contextstream/transcript-hook-state");
    let still_queued = || {
        std::fs::read_dir(&queue).unwrap().flatten().any(|entry| {
            std::fs::read_to_string(entry.path()).is_ok_and(|text| text.contains(original))
        })
    };
    assert!(still_queued());
    let requests = prompt_requests(
        &machine,
        &folder,
        session,
        "Review the new project's build.",
        &[],
    );
    assert!(requests
        .iter()
        .any(|r| r.is_transcript() && r.method == "POST"));
    assert!(requests
        .iter()
        .all(|r| !r.body.to_string().contains(original)));
    assert!(still_queued());
}

#[test]
fn an_address_with_no_saved_key_does_not_receive_the_fallback_accounts_request() {
    let machine = Machine::with_saved_key(Some(MACHINE), false);
    let folder = machine.folder("notes", None);
    std::fs::write(
        machine.home.path().join(".contextstream/credentials.json"),
        json!({"api_url":machine.refused}).to_string(),
    )
    .unwrap();
    std::fs::write(
        machine.home.path().join(".mcp.json"),
        json!({"mcpServers":{"contextstream":{"env":{"CONTEXTSTREAM_API_KEY":KEY}}}}).to_string(),
    )
    .unwrap();
    let requests = prompt_requests(
        &machine,
        &folder,
        "address-test",
        "Describe this project.",
        &[("CONTEXTSTREAM_API_URL", &machine.url)],
    );
    assert!(requests
        .iter()
        .any(|r| r.is_context() && r.key.as_deref() == Some(KEY)));
}

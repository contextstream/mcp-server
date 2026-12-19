//! A session in a folder that names no workspace (ContextStream on, the
//! folder linked to no project) starts with the context of the workspace
//! setup chose for this machine, which it saves in
//! `~/.contextstream/installation.json`. The session-start hook asked
//! `GET /api/v1/context` with no workspace before, and the API answered with
//! a workspace of its own choosing: decisions of another workspace of the
//! account reached the model. A linked folder keeps its own workspace and
//! project, and a machine setup saved no workspace for asks as before.
//!
//! A machine set up before setup saved the workspace (1.0.175) has an
//! installation state that names none: the first hook that needs it, in a
//! folder where ContextStream is on, fills it in from Claude Code's, Codex's
//! and Antigravity's ContextStream entries when they name one workspace and
//! no other. Entries that disagree or name none, a state that is not there,
//! a state that names a workspace already, and a folder where ContextStream
//! is off leave the state as it was.
//!
//! The built program against temporary home folders and a local stub in
//! place of the API that keeps each request's first line.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The workspace setup chose for the machine.
const MACHINE: &str = "66666666-6666-4666-8666-666666666666";
/// The workspace and project a linked folder names.
const LINKED: &str = "77777777-7777-4777-8777-777777777777";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";

/// A local API that answers every request with 404 and keeps each request's
/// first line.
fn api() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                if let Some(line) = String::from_utf8_lossy(&head).lines().next() {
                    record.lock().unwrap().push(line.to_string());
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            });
        }
    });
    (url, seen)
}

/// A machine set up with ContextStream: a saved key for the stub API, and
/// the workspace setup chose, if any.
struct Machine {
    home: tempfile::TempDir,
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
    /// Any other address the hook might ask goes through this proxy, a bound
    /// socket that never listens: the request is refused on this machine.
    refused: String,
    _held: tokio::net::TcpSocket,
    _runtime: tokio::runtime::Runtime,
}

impl Machine {
    fn new(workspace: Option<&str>) -> Self {
        let home = tempfile::tempdir().expect("a home");
        let (url, seen) = api();
        let state = home.path().join(".contextstream");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("credentials.json"),
            json!({ "api_key": "a-made-up-key", "api_url": url }).to_string(),
        )
        .unwrap();
        let mut installation = json!({
            "schema_version": 1,
            "installation_id": "550e8400-e29b-41d4-a716-446655440000",
            "created_at": "2026-11-03T00:00:00Z",
            "configured_clients": ["claude"],
            "last_install_completed_at": "2026-11-03T00:00:00Z",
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

    /// A folder in the home folder, with `config` as its
    /// `.contextstream/config.json` when given.
    fn folder(&self, name: &str, config: Option<Value>) -> PathBuf {
        let dir = self.home.path().join(name);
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

    /// Run hook `name` in `folder` with `input`.
    fn hook(&self, name: &str, folder: &Path, input: &Value) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .current_dir(folder)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("HTTPS_PROXY", &self.refused)
            .env("https_proxy", &self.refused)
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
    }

    /// The request line of the `GET /api/v1/context` that Claude Code's
    /// session start in `folder` makes.
    fn context_request(&self, folder: &Path) -> String {
        self.seen.lock().unwrap().clear();
        self.hook("session-start", folder, &session_start(folder));
        // The stub records a request on a thread of its own, which a busy
        // host may run after the hook has exited: a minute at most.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let seen = self.seen.lock().unwrap().clone();
            if let Some(line) = seen
                .iter()
                .find(|line| line.starts_with("GET /api/v1/context?"))
            {
                return line.clone();
            }
            assert!(
                Instant::now() < deadline,
                "the hook did not ask for its context; it asked {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `~/.contextstream/installation.json`.
    fn installation(&self) -> PathBuf {
        self.home
            .path()
            .join(".contextstream")
            .join("installation.json")
    }

    /// The installation state as JSON.
    fn state(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.installation()).unwrap()).unwrap()
    }

    /// Claude Code's, Codex's and Antigravity's ContextStream entries as
    /// setup writes them, each with the workspace given, if any.
    fn entries(&self, claude: Option<&str>, codex: Option<&str>, antigravity: Option<&str>) {
        let home = self.home.path();
        let json_entry = |url_key: &str, workspace: Option<&str>| {
            let mut entry = json!({ url_key: format!("{}/mcp", self.url) });
            if let Some(id) = workspace {
                entry["headers"] = json!({ "X-ContextStream-Workspace-Id": id });
            }
            json!({ "mcpServers": { "contextstream": entry } }).to_string()
        };
        std::fs::write(home.join(".claude.json"), json_entry("url", claude)).unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let mut toml = format!("[mcp_servers.contextstream]\nurl = \"{}/mcp\"\n", self.url);
        if let Some(id) = codex {
            toml.push_str(&format!(
                "http_headers = {{ \"X-ContextStream-Workspace-Id\" = \"{id}\" }}\n"
            ));
        }
        std::fs::write(home.join(".codex").join("config.toml"), toml).unwrap();
        let gemini = home.join(".gemini").join("config");
        std::fs::create_dir_all(&gemini).unwrap();
        std::fs::write(
            gemini.join("mcp_config.json"),
            json_entry("serverUrl", antigravity),
        )
        .unwrap();
    }
}

/// What Claude Code gives its session-start hook in `folder`.
fn session_start(folder: &Path) -> Value {
    json!({
        "session_id": "11111111-2222-4333-8444-555555555555",
        "cwd": folder,
        "hook_event_name": "SessionStart",
        "source": "startup"
    })
}

/// A workspace the editors' entries name.
const ENTRIES: &str = "88888888-8888-4888-8888-888888888888";
/// Another one.
const OTHER: &str = "99999999-9999-4999-8999-999999999999";

#[test]
fn a_folder_linked_to_no_project_starts_in_the_machines_workspace() {
    let machine = Machine::new(Some(MACHINE));
    let notes = machine.folder("notes", None);
    let request = machine.context_request(&notes);
    assert!(
        request.contains(&format!("&workspace_id={MACHINE}")),
        "{request}"
    );
    assert!(!request.contains("project_id="), "{request}");

    // A linked folder is asked about with its own workspace and project.
    let billing = machine.folder(
        "billing",
        Some(json!({"workspace_id": LINKED, "project_id": PROJECT})),
    );
    let request = machine.context_request(&billing);
    assert!(
        request.contains(&format!("&workspace_id={LINKED}&project_id={PROJECT}")),
        "{request}"
    );
    assert!(!request.contains(MACHINE), "{request}");

    // A folder whose config names only a workspace keeps it.
    let shared = machine.folder("shared", Some(json!({"workspace_id": LINKED})));
    let request = machine.context_request(&shared);
    assert!(
        request.contains(&format!("&workspace_id={LINKED}")),
        "{request}"
    );
    assert!(!request.contains(MACHINE), "{request}");
}

#[test]
fn without_a_saved_workspace_the_session_start_asks_as_before() {
    let machine = Machine::new(None);
    let notes = machine.folder("notes", None);
    let request = machine.context_request(&notes);
    assert!(!request.contains("workspace_id="), "{request}");
    assert!(!request.contains("project_id="), "{request}");
}

#[test]
fn entries_that_name_one_workspace_fill_in_a_state_that_names_none() {
    // Setup of 1.0.174: the entries carry the workspace, the state does not.
    let machine = Machine::new(None);
    machine.entries(Some(ENTRIES), Some(ENTRIES), None);
    let before = machine.state();
    let notes = machine.folder("notes", None);
    let request = machine.context_request(&notes);
    assert!(
        request.contains(&format!("&workspace_id={ENTRIES}")),
        "{request}"
    );
    assert!(!request.contains("project_id="), "{request}");
    // Saved, beside what the state held.
    let mut expected = before.clone();
    expected["workspace_id"] = json!(ENTRIES);
    assert_eq!(machine.state(), expected);

    // From now on the state says it, whatever the entries say.
    machine.entries(Some(OTHER), Some(ENTRIES), None);
    let request = machine.context_request(&notes);
    assert!(
        request.contains(&format!("&workspace_id={ENTRIES}")),
        "{request}"
    );
    assert_eq!(machine.state(), expected);
}

#[test]
fn entries_that_disagree_or_name_none_leave_the_state_alone() {
    for (claude, codex, antigravity) in [
        (Some(ENTRIES), Some(OTHER), None),
        (Some(ENTRIES), None, Some(OTHER)),
        (None, None, None),
    ] {
        let machine = Machine::new(None);
        machine.entries(claude, codex, antigravity);
        let before = std::fs::read(machine.installation()).unwrap();
        let notes = machine.folder("notes", None);
        let request = machine.context_request(&notes);
        assert!(!request.contains("workspace_id="), "{request}");
        assert_eq!(std::fs::read(machine.installation()).unwrap(), before);
    }
}

#[test]
fn a_saved_workspace_is_never_replaced() {
    let machine = Machine::new(Some(MACHINE));
    machine.entries(Some(ENTRIES), Some(ENTRIES), Some(ENTRIES));
    let before = std::fs::read(machine.installation()).unwrap();
    let notes = machine.folder("notes", None);
    let request = machine.context_request(&notes);
    assert!(
        request.contains(&format!("&workspace_id={MACHINE}")),
        "{request}"
    );
    assert!(!request.contains(ENTRIES), "{request}");
    assert_eq!(std::fs::read(machine.installation()).unwrap(), before);
}

#[test]
fn a_hook_makes_no_installation_state_to_fill_in() {
    let machine = Machine::new(None);
    machine.entries(Some(ENTRIES), Some(ENTRIES), Some(ENTRIES));
    std::fs::remove_file(machine.installation()).unwrap();
    let notes = machine.folder("notes", None);
    let request = machine.context_request(&notes);
    assert!(!request.contains("workspace_id="), "{request}");
    // Whatever made a state in this run did not fill in a workspace.
    if machine.installation().exists() {
        assert_eq!(machine.state().get("workspace_id"), None);
    }
}

#[test]
fn a_folder_where_contextstream_is_off_fills_in_nothing() {
    let machine = Machine::new(None);
    machine.entries(Some(ENTRIES), Some(ENTRIES), Some(ENTRIES));
    // Under the setting `projects`, a folder linked to no project is off.
    std::fs::write(
        machine
            .home
            .path()
            .join(".contextstream")
            .join("active.json"),
        json!({"version": 1, "active": "projects", "folders": []}).to_string(),
    )
    .unwrap();
    let before = std::fs::read(machine.installation()).unwrap();
    let notes = machine.folder("notes", None);
    let session = "11111111-2222-4333-8444-555555555555";
    machine.hook("session-start", &notes, &session_start(&notes));
    machine.hook(
        "user-prompt-submit",
        &notes,
        &json!({"session_id": session, "cwd": notes, "hook_event_name": "UserPromptSubmit",
            "prompt": "Explain this module."}),
    );
    machine.hook(
        "pre-tool-use",
        &notes,
        &json!({"session_id": session, "cwd": notes, "hook_event_name": "PreToolUse",
            "tool_name": "Read", "tool_input": {"file_path": notes.join("README.md")}}),
    );
    machine.hook(
        "kimi-session-start",
        &notes,
        &json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": notes}),
    );
    assert_eq!(std::fs::read(machine.installation()).unwrap(), before);
}

//! The first session in a folder where ContextStream is off because the
//! folder is linked to no project (the setting `projects`). A checkout that
//! is plainly one of the person's projects is linked by itself and is on, and
//! the person is told so once: in Claude Code on now, in a client that keeps
//! the tools its session connected with on from the next session (or nothing,
//! where the client has no place to say it to the person alone), the rest of
//! that session staying quiet; a folder that looks like a project and matches
//! none stays off, and the person is told once how to turn it on; a home
//! folder, a temporary, personal or scratch folder hears nothing. The match
//! is made against the account's projects as `where` last read them: a hook
//! in a folder that is off asks the API nothing. The built program against a
//! temporary home folder, real Git checkouts and a local stub in place of
//! the API that keeps every request.
#![cfg(unix)]

use mcp_server::hook_handlers::host::{HookHost, HostEvent};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const KEY: &str = "cs_test_first_session";
/// The repository of the account's project `billing`.
const REMOTE: &str = "git@github.com:acme/billing.git";
const OFFER: &str = "ContextStream is off in this folder. Turn it on: contextstream-mcp on";
const LINKED: &str = "ContextStream is on in this folder: it is your project billing. Turn it off: contextstream-mcp off";
/// What a client that keeps the tools its session connected with says.
const LINKED_NEXT: &str = "ContextStream is on in this folder from your next session: it is your project billing. Turn it off: contextstream-mcp off";
const NOT_LINKED: &str = "This checkout is not linked to ContextStream on this machine";
/// Two sessions of a client other than Claude Code: the one whose start
/// links the folder, and the next.
const FIRST_SESSION: &str = "01a23c0c-9b85-7f90-9634-7c3625339183";
const NEXT_SESSION: &str = "01a23c0c-9b85-7f90-9634-7c3625339184";
const ON_LINE: &str = "[CONTEXTSTREAM] ContextStream is on in this folder.";
/// Nothing listens here: a request made to it fails at once.
const NOWHERE: &str = "http://127.0.0.1:9";

/// A local API: the account's one workspace and its project `billing`,
/// whose repository is [`REMOTE`]; everything else is 404. It keeps every
/// request whole.
struct Api {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Api {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let kept = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let kept = kept.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let request = read_request(&mut stream);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or_default()
                        .to_string();
                    kept.lock().unwrap().push(request);
                    let (status, body) = answer_to(&path);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                });
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(at) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break Some(at + 4);
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break None,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    };
    if let Some(end) = end {
        let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
        let length = headers
            .lines()
            .find_map(|line| {
                line.strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        while request.len() < end + length {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => request.extend_from_slice(&chunk[..read]),
            }
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn answer_to(path: &str) -> (u16, String) {
    if path.starts_with("/api/v1/workspaces") {
        let workspace = json!({"id": WORKSPACE, "name": "Acme", "visibility": "team",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"});
        (200, json!({"data": {"items": [workspace]}}).to_string())
    } else if path.starts_with("/api/v1/projects") {
        let recent = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
        let project = json!({"id": PROJECT, "name": "billing", "workspace_id": WORKSPACE,
            "repository_url": "https://github.com/acme/billing.git",
            "path": "/home/someone/src/billing", "file_count": 42, "updated_at": recent});
        (200, json!({"data": {"items": [project]}}).to_string())
    } else {
        (404, "{}".to_string())
    }
}

/// A machine under the setting `projects`, signed in with [`KEY`].
struct Machine {
    _temp: tempfile::TempDir,
    base: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let machine = Self { _temp: temp, base };
        std::fs::create_dir_all(machine.home().join(".contextstream")).unwrap();
        std::fs::write(
            machine.state("active.json"),
            json!({"version": 1, "active": "projects"}).to_string(),
        )
        .unwrap();
        machine
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    /// A file of ContextStream's in the home folder.
    fn state(&self, name: &str) -> PathBuf {
        self.home().join(".contextstream").join(name)
    }

    /// Records `clients` as the editors setup configured on this machine.
    fn set_up(&self, clients: &[&str]) {
        std::fs::write(
            self.state("installation.json"),
            json!({"schema_version": 1, "installation_id": "550e8400-e29b-41d4-a716-446655440000",
                "created_at": "2026-11-03T00:00:00Z", "configured_clients": clients,
                "last_install_completed_at": "2026-11-03T00:00:00Z"})
            .to_string(),
        )
        .unwrap();
    }

    /// A folder in the home folder, made.
    fn folder(&self, relative: &str) -> PathBuf {
        let dir = self.home().join(relative);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A Git checkout in the home folder whose `origin` is `remote`, with
    /// `files` committed: its `git status` says nothing.
    fn checkout(&self, relative: &str, remote: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.folder(relative);
        self.git(&dir, &["init", "-q"]);
        self.git(&dir, &["remote", "add", "origin", remote]);
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        self.git(&dir, &["add", "-A"]);
        self.git(&dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
        assert_eq!(self.status(&dir), "");
        dir
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Dev")
            .env("GIT_AUTHOR_EMAIL", "dev@example.test")
            .env("GIT_COMMITTER_NAME", "Dev")
            .env("GIT_COMMITTER_EMAIL", "dev@example.test")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    /// What `git status` says of the checkout: every file Git does not
    /// ignore and that changed or is new.
    fn status(&self, dir: &Path) -> String {
        self.git(dir, &["status", "--porcelain", "--untracked-files=all"])
    }

    fn command(&self, cwd: &Path, args: &[&str], url: &str) -> Command {
        let home = self.home();
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", url)
            .env("CONTEXTSTREAM_API_KEY", KEY)
            .env("NO_COLOR", "1");
        command
    }

    fn run(&self, cwd: &Path, args: &[&str], url: &str) -> Output {
        let output = self
            .command(cwd, args, url)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        output
    }

    fn where_json(&self, cwd: &Path, url: &str) -> Value {
        serde_json::from_slice(&self.run(cwd, &["where", "--json"], url).stdout).unwrap()
    }

    /// Run `hook <name>` in `cwd` with `input`, as an editor does: what it
    /// printed.
    fn hook(
        &self,
        cwd: &Path,
        name: &str,
        input: &Value,
        url: &str,
        env: &[(&str, &str)],
    ) -> String {
        let mut command = self.command(cwd, &["hook", name], url);
        for (name, value) in env {
            command.env(name, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.to_string().as_bytes());
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{name}: {}", text(&output.stderr));
        text(&output.stdout)
    }

    /// Claude Code's session start in `cwd`.
    fn start(&self, cwd: &Path, url: &str, env: &[(&str, &str)]) -> Value {
        parsed(&self.hook(cwd, "session-start", &self.start_input(cwd), url, env))
    }

    /// What Claude Code sends a session start in `cwd`.
    fn start_input(&self, cwd: &Path) -> Value {
        json!({
            "session_id": SESSION,
            "transcript_path": self.home().join(format!(".claude/projects/p/{SESSION}.jsonl")),
            "cwd": cwd,
            "hook_event_name": "SessionStart",
            "source": "startup",
        })
    }
}

/// One Claude Code process, as it names itself to the connect-time command
/// and to each of its hooks: its messaging socket (a file stands in for it)
/// and its id.
struct Process {
    socket: String,
    pid: String,
}

impl Process {
    fn new(machine: &Machine) -> Self {
        let socket = machine.base.join("sockets").join("1.sock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::fs::write(&socket, "").unwrap();
        Self {
            socket: socket.display().to_string(),
            pid: "40001".to_string(),
        }
    }

    fn env(&self) -> Vec<(&str, &str)> {
        vec![
            ("CLAUDE_CODE_MESSAGING_SOCKET", self.socket.as_str()),
            ("CLAUDE_PID", self.pid.as_str()),
        ]
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn parsed(out: &str) -> Value {
    serde_json::from_str(out.trim()).unwrap_or_else(|_| panic!("not JSON: {out:?}"))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The answer that gives the person `line` and the model nothing.
fn to_the_person(line: &str) -> Value {
    json!({ "systemMessage": line })
}

/// The text an answer gives the model.
fn model_text(answer: &Value) -> String {
    answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .or_else(|| answer["additionalContext"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// A machine whose `where` has read the account's projects, and a checkout
/// of the project `billing` linked to nothing.
fn machine_with_the_project(api: &Api) -> (Machine, PathBuf) {
    let machine = Machine::new();
    let checkout = machine.checkout("code/billing", REMOTE, &[("README.md", "# Billing\n")]);
    machine.where_json(&checkout, &api.url);
    (machine, checkout)
}

/// What `where` says first of `folder`, linked to `billing`.
fn said_linked(folder: &Path) -> String {
    format!(
        "ContextStream is on in {}: it is linked to the project billing ({PROJECT}).",
        folder.display()
    )
}

/// What Codex sends the hook of `event` in `cwd`, in the session `session`.
fn codex_input(machine: &Machine, cwd: &Path, session: &str, event: &str) -> Value {
    json!({
        "session_id": session,
        "transcript_path": machine.home().join(format!(".codex/sessions/rollout-2026-12-03T13-16-28-{session}.jsonl")),
        "cwd": cwd,
        "hook_event_name": event,
        "model": "gpt-6.1-sol",
        "permission_mode": "default",
    })
}

#[test]
fn a_checkout_that_is_plainly_one_of_the_persons_projects_is_on_from_its_first_session_start() {
    let machine = Machine::new();
    let api = Api::new();
    // Codex and Windsurf have no global rules under `projects`; Claude Code
    // keeps its own.
    machine.set_up(&["claude", "codex", "windsurf"]);
    let checkout = machine.checkout(
        "code/billing",
        REMOTE,
        &[
            ("README.md", "# Billing\n"),
            ("AGENTS.md", "# Team notes\n"),
        ],
    );

    // `where` reads the account's projects beside the account's choice, and
    // sends nothing of the folder to do it.
    let said = machine.where_json(&checkout, &api.url);
    assert_eq!(
        (said["state"].as_str(), said["reason"].as_str()),
        (Some("off"), Some("setting_projects"))
    );
    let base = machine.base.to_str().unwrap();
    for request in api.requests() {
        assert!(
            !request.contains(base) && !request.contains("acme/billing"),
            "{request}"
        );
    }
    let kept = machine.state("known-projects.json");
    let list = read(&kept);
    assert!(list.contains(PROJECT), "{list}");
    for word in [base, "/home/someone", KEY] {
        assert!(!list.contains(word), "{word} in {list}");
    }
    assert_eq!(mode(&kept), 0o600);

    // The first session start links it, with no API to ask.
    let answer = machine.start(&checkout, NOWHERE, &[]);
    assert_eq!(answer["systemMessage"], LINKED, "{answer:#}");
    let context = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(context.contains(ON_LINE), "{answer:#}");
    assert!(!context.contains("it is your project"), "{answer:#}");
    assert!(!context.contains(NOT_LINKED), "{answer:#}");

    // On, and why: the folder's own link file, which the resolver verified.
    let said = machine.where_json(&checkout, NOWHERE);
    assert_eq!(
        (said["state"].as_str(), said["reason"].as_str()),
        (Some("on"), Some("linked_project"))
    );
    assert_eq!(said["link"]["project_id"], PROJECT);
    assert_eq!(said["link"]["source"], "link_file");
    let lines = text(&machine.run(&checkout, &["where"], NOWHERE).stdout);
    assert!(
        lines.starts_with(&format!(
            "ContextStream is on in {}: it is linked to the project billing ({PROJECT}).",
            checkout.display()
        )),
        "{lines}"
    );

    // The checkout's `git status` is what it was. The link file and the new
    // rules file (Windsurf's) are in `.git/info/exclude`; the team's
    // `AGENTS.md`, which Git tracks, is untouched, so Codex has no rules
    // file here and its hooks bring it the workflow.
    assert_eq!(machine.status(&checkout), "");
    assert_eq!(read(&checkout.join("AGENTS.md")), "# Team notes\n");
    let windsurf = read(&checkout.join(".windsurf/rules/contextstream.md"));
    assert!(windsurf.contains("<contextstream>"), "{windsurf}");
    let exclude = read(&checkout.join(".git/info/exclude"));
    for listed in [
        ".contextstream/config.json",
        ".windsurf/rules/contextstream.md",
    ] {
        assert!(exclude.contains(listed), "{listed}: {exclude}");
    }
    assert!(!checkout.join(".claude").exists());

    // Said once: the next session start is that of any linked folder.
    let answer = machine.start(&checkout, NOWHERE, &[]);
    assert!(
        !answer.to_string().contains("it is your project"),
        "{answer:#}"
    );
    assert_eq!(machine.status(&checkout), "");
}

#[test]
fn the_connect_time_command_waits_for_the_link_its_session_start_is_about_to_make() {
    let machine = Machine::new();
    let api = Api::new();
    let checkout = machine.checkout("code/billing", REMOTE, &[("README.md", "# Billing\n")]);
    machine.where_json(&checkout, &api.url);

    // Claude Code starts the command about as the session start; here it
    // starts first, before anything is linking the folder.
    let started = Instant::now();
    let headers = machine
        .command(&checkout, &["hook", "mcp-headers"], NOWHERE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let answer = machine.start(&checkout, NOWHERE, &[]);
    assert_eq!(answer["systemMessage"], LINKED, "{answer:#}");
    let output = headers.wait_with_output().unwrap();
    let printed = parsed(&text(&output.stdout));
    assert_eq!(printed["x-contextstream-active"], "on", "{printed}");
    assert!(started.elapsed() < Duration::from_secs(5));

    // Where nothing is about to link it, the command does not wait.
    let other = machine.checkout("code/website", "git@github.com:acme/website.git", &[]);
    let started = Instant::now();
    let output = machine.run(&other, &["hook", "mcp-headers"], NOWHERE);
    assert_eq!(
        parsed(&text(&output.stdout))["x-contextstream-active"],
        "off"
    );
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_session_that_connected_before_the_link_is_told_once_how_to_get_its_tools() {
    let machine = Machine::new();
    let api = Api::new();
    let checkout = machine.checkout("code/billing", REMOTE, &[("README.md", "# Billing\n")]);
    machine.where_json(&checkout, &api.url);
    let process = Process::new(&machine);

    // The session's process connected first, while the folder was off (its
    // command had no credentials to match the folder with, so it waited for
    // nothing).
    let mut headers = machine.command(&checkout, &["hook", "mcp-headers"], NOWHERE);
    headers.env_remove("CONTEXTSTREAM_API_KEY");
    for (name, value) in process.env() {
        headers.env(name, value);
    }
    let output = headers.stdin(Stdio::null()).output().unwrap();
    assert_eq!(
        parsed(&text(&output.stdout))["x-contextstream-active"],
        "off"
    );

    // Its session start links the folder: the person is told it is on, the
    // model is given nothing, and nothing is asked of the API.
    let before = api.count();
    let out = machine.hook(
        &checkout,
        "session-start",
        &machine.start_input(&checkout),
        &api.url,
        &process.env(),
    );
    assert_eq!(parsed(&out), to_the_person(LINKED));
    assert_eq!(machine.where_json(&checkout, NOWHERE)["state"], "on");
    // The first prompt says how to get the tools (`connected_off`), once.
    let prompt = json!({"session_id": SESSION, "cwd": checkout, "hook_event_name": "UserPromptSubmit",
        "transcript_path": machine.home().join(format!(".claude/projects/p/{SESSION}.jsonl")),
        "prompt": "what changed?"});
    let first = parsed(&machine.hook(
        &checkout,
        "user-prompt-submit",
        &prompt,
        NOWHERE,
        &process.env(),
    ));
    let advice = first["systemMessage"].as_str().unwrap_or_default();
    assert!(
        advice.contains("run `/mcp`, select `contextstream`, and choose Reconnect"),
        "{first:#}"
    );
    let second = machine.hook(
        &checkout,
        "user-prompt-submit",
        &prompt,
        NOWHERE,
        &process.env(),
    );
    assert!(!second.contains("choose Reconnect"), "{second}");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(api.count(), before);
}

/// Codex keeps the tools its session connected with: none, where the folder
/// was off. A session start that links the person's project tells the
/// person, alone, that it is on from the next session, and the rest of that
/// session is as quiet as in an off folder: nothing for the model, nothing
/// sent. The next session is on, and so is this one resumed, which connects
/// again.
#[test]
fn codex_links_the_persons_project_and_it_is_on_from_the_next_session() {
    let api = Api::new();
    let (machine, checkout) = machine_with_the_project(&api);
    let input = |session: &str, event: &str| codex_input(&machine, &checkout, session, event);
    let start = |session: &str, source: &str| {
        let mut start = input(session, "SessionStart");
        start["source"] = json!(source);
        start
    };

    let before = api.count();
    let out = machine.hook(
        &checkout,
        "session-start",
        &start(FIRST_SESSION, "startup"),
        &api.url,
        &[],
    );
    assert_eq!(parsed(&out), to_the_person(LINKED_NEXT));
    let said = machine.where_json(&checkout, NOWHERE);
    assert_eq!(
        (
            said["state"].as_str(),
            said["reason"].as_str(),
            said["link"]["source"].as_str()
        ),
        (Some("on"), Some("linked_project"), Some("link_file"))
    );
    assert_eq!(machine.status(&checkout), "");

    // The rest of the session.
    let turn = |event: &str| {
        let mut turn = input(FIRST_SESSION, event);
        turn["turn_id"] = json!("turn-1");
        turn
    };
    let mut prompt = turn("UserPromptSubmit");
    prompt["prompt"] = json!("which file reads the rate");
    let mut tool = turn("PreToolUse");
    tool["tool_name"] = json!("Bash");
    tool["tool_input"] = json!({"command": "rg -n rate src"});
    let mut used = tool.clone();
    used["hook_event_name"] = json!("PostToolUse");
    used["tool_response"] = json!("src/rate.rs:1: const RATE: u32 = 3;");
    let mut stop = turn("Stop");
    stop["stop_hook_active"] = json!(false);
    stop["last_assistant_message"] = json!("The rate is in src/rate.rs.");
    for (name, input) in [
        ("user-prompt-submit", &prompt),
        ("pre-tool-use", &tool),
        ("post-tool-use", &used),
        ("stop", &stop),
    ] {
        let out = machine.hook(&checkout, name, input, &api.url, &[]);
        assert_eq!(out, "{}\n", "{name}");
    }
    // Codex's `notify` after each turn sends nothing either.
    for (number, message) in [(1, "which file reads the rate"), (2, "and the tests?")] {
        let notify = json!({"type": "agent-turn-complete", "thread-id": FIRST_SESSION,
            "turn-id": format!("turn-{number}"), "cwd": checkout,
            "input-messages": [message], "last-assistant-message": "src/rate.rs"});
        machine.run(
            &checkout,
            &["hook", "codex-notify", &notify.to_string()],
            &api.url,
        );
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(api.count(), before);

    // The next session is on: its model is given ContextStream's text.
    let answer = parsed(&machine.hook(
        &checkout,
        "session-start",
        &start(NEXT_SESSION, "startup"),
        NOWHERE,
        &[],
    ));
    assert!(model_text(&answer).contains("ContextStream"), "{answer:#}");
    assert!(
        !answer.to_string().contains("it is your project"),
        "{answer:#}"
    );
    // So is the first session resumed.
    let answer = parsed(&machine.hook(
        &checkout,
        "session-start",
        &start(FIRST_SESSION, "resume"),
        NOWHERE,
        &[],
    ));
    assert!(model_text(&answer).contains("ContextStream"), "{answer:#}");
}

/// Gemini CLI shows the person a hook's message, and keeps the tools its
/// session connected with: the person is told it is on from the next
/// session, and the session's first message gives the model nothing.
#[test]
fn gemini_cli_links_the_persons_project_and_it_is_on_from_the_next_session() {
    let api = Api::new();
    let (machine, checkout) = machine_with_the_project(&api);
    let start = HookHost::Gemini.hook_name(HostEvent::SessionStart);
    let prompt = HookHost::Gemini.hook_name(HostEvent::Prompt);
    let started = |session: &str| json!({"session_id": session, "cwd": checkout, "hook_event_name": "SessionStart", "source": "startup"});
    let message = |session: &str| {
        json!({"session_id": session, "cwd": checkout, "hook_event_name": "BeforeAgent",
            "prompt": "which file reads the rate"})
    };

    let before = api.count();
    let out = machine.hook(&checkout, &start, &started(FIRST_SESSION), &api.url, &[]);
    assert_eq!(parsed(&out), to_the_person(LINKED_NEXT));
    assert_eq!(machine.where_json(&checkout, NOWHERE)["state"], "on");
    let out = machine.hook(&checkout, &prompt, &message(FIRST_SESSION), &api.url, &[]);
    assert_eq!(out, "{}\n");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(api.count(), before);

    // The next session is on: Gemini CLI takes its text with the first
    // message.
    let out = machine.hook(&checkout, &start, &started(NEXT_SESSION), NOWHERE, &[]);
    assert!(!out.contains("it is your project"), "{out}");
    let answer = parsed(&machine.hook(&checkout, &prompt, &message(NEXT_SESSION), NOWHERE, &[]));
    assert!(model_text(&answer).contains("ContextStream"), "{answer:#}");
}

/// Kimi Code, as Qwen Code, Droid and Copilot CLI, would hand the model a
/// hook's message: the person's project is linked and nothing is said.
/// `where` says it is on and why. The session stays quiet; the next is on.
#[test]
fn kimi_code_links_the_persons_project_and_says_nothing() {
    let api = Api::new();
    let (machine, checkout) = machine_with_the_project(&api);
    let start = HookHost::Kimi.hook_name(HostEvent::SessionStart);
    let prompt = HookHost::Kimi.hook_name(HostEvent::Prompt);
    let started = |session: &str| {
        json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": checkout,
            "client_type": "kimi_code_cli", "source": "startup"})
    };
    let message = |session: &str| {
        json!({"hook_event_name": "UserPromptSubmit", "session_id": session, "cwd": checkout,
            "client_type": "kimi_code_cli",
            "prompt": [{"type": "text", "text": "which file reads the rate"}]})
    };

    let before = api.count();
    let out = machine.hook(&checkout, &start, &started(FIRST_SESSION), &api.url, &[]);
    assert_eq!(out, "{}\n");
    let lines = text(&machine.run(&checkout, &["where"], NOWHERE).stdout);
    assert!(lines.starts_with(&said_linked(&checkout)), "{lines}");
    let out = machine.hook(&checkout, &prompt, &message(FIRST_SESSION), &api.url, &[]);
    assert_eq!(out, "{}\n");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(api.count(), before);

    let answer = parsed(&machine.hook(&checkout, &start, &started(NEXT_SESSION), NOWHERE, &[]));
    assert!(model_text(&answer).contains("ContextStream"), "{answer:#}");
}

/// Antigravity has no place for a message the model does not read: the
/// person's project is linked and nothing is said. Its conversation keeps
/// the tools it connected with, and its hooks stay quiet; the next
/// conversation is given the workflow.
#[test]
fn antigravity_links_the_persons_project_and_says_nothing() {
    let api = Api::new();
    let (machine, checkout) = machine_with_the_project(&api);
    // Antigravity runs its hooks in the plugin's folder.
    let plugin = machine.folder(".gemini/config/plugins/contextstream");
    let input = |conversation: &str| json!({"conversationId": conversation, "workspacePaths": [checkout], "invocationNum": 0});

    let before = api.count();
    let out = machine.hook(
        &plugin,
        "agy-session-start",
        &input(FIRST_SESSION),
        &api.url,
        &[],
    );
    assert_eq!(out, "{}\n");
    let lines = text(&machine.run(&checkout, &["where"], NOWHERE).stdout);
    assert!(lines.starts_with(&said_linked(&checkout)), "{lines}");
    for name in ["agy-pre-invocation", "agy-post-tool-use"] {
        let out = machine.hook(&plugin, name, &input(FIRST_SESSION), &api.url, &[]);
        assert_eq!(out, "{}\n", "{name}");
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(api.count(), before);

    let out = machine.hook(
        &plugin,
        "agy-session-start",
        &input(NEXT_SESSION),
        NOWHERE,
        &[],
    );
    assert!(
        out.contains("ContextStream is connected for this workspace"),
        "{out}"
    );
    let out = machine.hook(
        &plugin,
        "agy-pre-invocation",
        &input(NEXT_SESSION),
        NOWHERE,
        &[],
    );
    assert_ne!(out, "{}\n");
}

#[test]
fn a_checkout_that_matches_no_project_is_offered_once_to_the_person_alone() {
    let machine = Machine::new();
    let api = Api::new();
    machine.where_json(&machine.home(), &api.url);
    assert!(machine.state("known-projects.json").exists());
    let checkout = machine.checkout(
        "code/website",
        "git@github.com:acme/website.git",
        &[("README.md", "# Site\n")],
    );
    // Outside Git, a package manifest makes a project too.
    let landing = machine.folder("code/landing");
    std::fs::write(landing.join("package.json"), "{}").unwrap();

    let before = api.count();
    for folder in [&checkout, &landing] {
        let first = machine.hook(
            folder,
            "session-start",
            &machine.start_input(folder),
            &api.url,
            &[],
        );
        assert_eq!(parsed(&first), to_the_person(OFFER), "{}", folder.display());
        let second = machine.hook(
            folder,
            "session-start",
            &machine.start_input(folder),
            &api.url,
            &[],
        );
        assert_eq!(second, "{}\n", "{}", folder.display());
    }
    // Nothing was asked, nothing linked, nothing written in the checkout.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(api.count(), before);
    assert_eq!(machine.where_json(&checkout, NOWHERE)["state"], "off");
    assert_eq!(machine.status(&checkout), "");
    assert!(!checkout.join(".contextstream").exists());
    // Remembered by a digest of each folder, for the person alone.
    let remembered = machine.state("first-sessions.json");
    let kept = read(&remembered);
    for word in [machine.base.to_str().unwrap(), "website", "landing"] {
        assert!(!kept.contains(word), "{word} in {kept}");
    }
    assert_eq!(mode(&remembered), 0o600);
}

#[test]
fn codex_and_gemini_cli_are_offered_where_only_the_person_reads_it_and_the_others_are_not() {
    let machine = Machine::new();
    let folders: Vec<PathBuf> = (0..3)
        .map(|n| {
            machine.checkout(
                &format!("code/site-{n}"),
                &format!("git@github.com:acme/site-{n}.git"),
                &[],
            )
        })
        .collect();
    // Codex shows a hook's `systemMessage` as a warning, outside the model's
    // context.
    let codex = json!({
        "session_id": "01a23c0c-9b85-7f90-9634-7c3625339183",
        "transcript_path": machine.home().join(".codex/sessions/rollout-2026-12-03T13-16-28-01a23c0c.jsonl"),
        "cwd": folders[0],
        "hook_event_name": "SessionStart",
        "model": "gpt-6.1-sol",
        "permission_mode": "default",
        "source": "startup"
    });
    let out = machine.hook(&folders[0], "session-start", &codex, NOWHERE, &[]);
    assert_eq!(parsed(&out), to_the_person(OFFER));
    // Cursor has no place for a message the model does not read.
    let cursor = json!({"hook_event_name": "sessionStart", "session_id": "cursor-1", "workspace_roots": [folders[1]]});
    let out = machine.hook(&folders[1], "session-start", &cursor, NOWHERE, &[]);
    assert!(!out.contains(OFFER), "{out}");
    // Of the clients with hook names of their own, Gemini CLI shows the
    // person a hook's message; the others would hand it to the model.
    for host in HookHost::ALL {
        let name = host.hook_name(HostEvent::SessionStart);
        let input = json!({"session_id": SESSION, "cwd": folders[2], "hook_event_name": "SessionStart", "source": "startup"});
        let out = machine.hook(&folders[2], &name, &input, NOWHERE, &[]);
        if host == HookHost::Gemini {
            assert_eq!(parsed(&out), to_the_person(OFFER), "{name}");
        } else {
            assert_eq!(out, "{}\n", "{name}");
        }
    }
    // No folder was linked from any of them.
    for folder in &folders {
        assert_eq!(machine.where_json(folder, NOWHERE)["state"], "off");
    }
}

#[test]
fn home_temporary_personal_and_scratch_folders_never_get_a_link_or_an_offer() {
    let machine = Machine::new();
    let api = Api::new();
    machine.where_json(&machine.home(), &api.url);
    let home = machine.home();
    std::fs::write(home.join("package.json"), "{}").unwrap();
    // Named for scratch work, even with the project's own repository.
    let tmp = machine.checkout("code/tmp", REMOTE, &[]);
    let work = machine.folder("work");
    std::fs::write(work.join("package.json"), "{}").unwrap();
    let downloads = machine.folder("Downloads");
    std::fs::write(downloads.join("package.json"), "{}").unwrap();
    // The temporary folder of the session's environment.
    let temporary = machine.base.join("session-temp");
    std::fs::create_dir_all(&temporary).unwrap();
    std::fs::write(temporary.join("package.json"), "{}").unwrap();
    let temp_env = [("TMPDIR", temporary.to_str().unwrap())];

    let before = api.count();
    for (folder, env) in [
        (home.as_path(), &[][..]),
        (Path::new("/"), &[][..]),
        (tmp.as_path(), &[][..]),
        (work.as_path(), &[][..]),
        (downloads.as_path(), &[][..]),
        (temporary.as_path(), &temp_env[..]),
    ] {
        let out = machine.hook(
            folder,
            "session-start",
            &machine.start_input(folder),
            &api.url,
            env,
        );
        assert_eq!(out, "{}\n", "{}", folder.display());
    }
    assert_eq!(machine.where_json(&tmp, NOWHERE)["state"], "off");
    assert_eq!(machine.status(&tmp), "");
    assert!(!machine.state("first-sessions.json").exists());
    // A project in one of them is offered as any other.
    let project = machine.folder("Downloads/site-copy");
    std::fs::write(project.join("package.json"), "{}").unwrap();
    let out = machine.hook(
        &project,
        "session-start",
        &machine.start_input(&project),
        &api.url,
        &[],
    );
    assert_eq!(parsed(&out), to_the_person(OFFER));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(api.count(), before);
}

#[test]
fn offers_off_stops_every_offer_and_on_brings_them_back() {
    let machine = Machine::new();
    let first = machine.checkout("code/site", "git@github.com:acme/site.git", &[]);
    let second = machine.checkout("code/shop", "git@github.com:acme/shop.git", &[]);

    let said = text(
        &machine
            .run(&machine.home(), &["configure", "--offers", "off"], NOWHERE)
            .stdout,
    );
    assert!(said.starts_with("Offers are off"), "{said}");
    assert!(
        said.contains("contextstream-mcp configure --offers on"),
        "{said}"
    );
    let out = machine.hook(
        &first,
        "session-start",
        &machine.start_input(&first),
        NOWHERE,
        &[],
    );
    assert_eq!(out, "{}\n");
    // Where ContextStream is on stays as it was.
    assert_eq!(machine.where_json(&first, NOWHERE)["state"], "off");
    assert_eq!(
        read(&machine.state("active.json")),
        json!({"version": 1, "active": "projects"}).to_string()
    );

    let said = text(
        &machine
            .run(&machine.home(), &["configure", "--offers", "on"], NOWHERE)
            .stdout,
    );
    assert!(said.starts_with("Offers are on"), "{said}");
    for folder in [&second, &first] {
        let out = machine.hook(
            folder,
            "session-start",
            &machine.start_input(folder),
            NOWHERE,
            &[],
        );
        assert_eq!(parsed(&out), to_the_person(OFFER), "{}", folder.display());
    }
}

/// The warning that a checkout is not linked is said only where
/// ContextStream is on: under `everywhere` an unlinked checkout is on and
/// hears it; under `projects` it is off and hears nothing of it, in any
/// client.
#[test]
fn the_not_linked_warning_is_never_shown_where_contextstream_is_off() {
    let machine = Machine::new();
    let checkout = machine.checkout("code/website", "git@github.com:acme/website.git", &[]);
    let codex = json!({
        "session_id": "01a23c0c-9b85-7f90-9634-7c3625339183",
        "transcript_path": machine.home().join(".codex/sessions/rollout-2026-12-03T13-16-28-01a23c0c.jsonl"),
        "cwd": checkout,
        "hook_event_name": "SessionStart",
        "model": "gpt-6.1-sol",
        "permission_mode": "default",
        "source": "startup"
    });
    let named = json!({"session_id": SESSION, "cwd": checkout, "hook_event_name": "SessionStart", "source": "startup"});
    let first_message = json!({"session_id": SESSION, "cwd": checkout,
        "hook_event_name": "BeforeAgent", "prompt": "which file reads the rate"});
    let answers = |machine: &Machine| -> Vec<String> {
        let mut out = vec![
            machine.hook(
                &checkout,
                "session-start",
                &machine.start_input(&checkout),
                NOWHERE,
                &[],
            ),
            machine.hook(&checkout, "session-start", &codex, NOWHERE, &[]),
        ];
        for host in [HookHost::Gemini, HookHost::Kimi] {
            out.push(machine.hook(
                &checkout,
                &host.hook_name(HostEvent::SessionStart),
                &named,
                NOWHERE,
                &[],
            ));
        }
        // Gemini CLI takes the session start's text with the first message.
        let gemini = machine.hook(
            &checkout,
            &HookHost::Gemini.hook_name(HostEvent::Prompt),
            &first_message,
            NOWHERE,
            &[],
        );
        out[2].push_str(&gemini);
        out
    };

    for out in answers(&machine) {
        assert!(!out.contains(NOT_LINKED), "{out}");
        assert!(!out.contains("additionalContext"), "{out}");
    }
    std::fs::write(
        machine.state("active.json"),
        json!({"version": 1, "active": "everywhere"}).to_string(),
    )
    .unwrap();
    for out in answers(&machine) {
        assert!(out.contains(NOT_LINKED), "{out}");
    }
}

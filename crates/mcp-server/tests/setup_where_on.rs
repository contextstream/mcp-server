//! Where ContextStream is on, from the first setup: the one question setup
//! asks a new machine (in the wizard, and answered by `--active` or its
//! default in a scripted setup), a machine set up before that keeps its
//! setting and is told once that it can switch, `doctor`'s section, and an
//! Antigravity project's own entry. The built program against temporary
//! home folders and a local stub in place of the API.
#![cfg(unix)]

use axum::{
    extract::{Path as AxumPath, Query},
    http::{HeaderMap, Method, StatusCode},
    routing::{any, get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
const KEY: &str = "cs_test_where_on_key";
const QUESTION: &str = "Where should ContextStream be on?";
const OFFER: &str = "you can now have ContextStream on only in your projects";
const WORKSPACE_ARG: &str = "--workspace-id=11111111-1111-4111-8111-111111111111";

/// The stub API: what setup asks during a run, the account's choice of
/// where ContextStream is on (`None`: the route answers 404), and every
/// request to that route that is not a read.
struct Api {
    url: String,
    account_writes: Arc<Mutex<Vec<String>>>,
    choice_reads: Arc<Mutex<usize>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Api {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn spawn_api(account: Option<&'static str>) -> Api {
    spawn_api_with_projects(account, Vec::new()).await
}

/// [`spawn_api`] with the account's projects `projects` to begin with.
async fn spawn_api_with_projects(account: Option<&'static str>, projects: Vec<Value>) -> Api {
    spawn_api_with_workspaces(account, projects, vec![("Testing", WORKSPACE_ID)]).await
}

/// [`spawn_api_with_projects`] for an account with `workspaces`, each a name
/// and an id.
async fn spawn_api_with_workspaces(
    account: Option<&'static str>,
    projects: Vec<Value>,
    workspaces: Vec<(&'static str, &'static str)>,
) -> Api {
    let workspaces: Vec<Value> = workspaces
        .into_iter()
        .map(|(name, id)| {
            json!({
                "id": id,
                "name": name,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            })
        })
        .collect();
    let (listed, named) = (workspaces.clone(), workspaces);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let projects: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(projects));
    let account_writes = Arc::new(Mutex::new(Vec::new()));
    let choice_reads = Arc::new(Mutex::new(0usize));
    let authorized =
        |headers: &HeaderMap| headers.get("x-api-key").and_then(|v| v.to_str().ok()) == Some(KEY);
    let unauthorized = || {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid api key"})),
        )
    };
    let (list, create, find) = (projects.clone(), projects.clone(), projects.clone());
    let (writes, reads) = (account_writes.clone(), choice_reads.clone());

    let app = Router::new()
        .route(
            "/api/v1/auth/me",
            get(move |headers: HeaderMap| async move {
                if !authorized(&headers) {
                    return unauthorized();
                }
                (
                    StatusCode::OK,
                    Json(json!({"data": {
                        "id": "22222222-2222-4222-8222-222222222222",
                        "email": "where-on@example.test",
                        "created_at": "2026-01-01T00:00:00Z"
                    }})),
                )
            }),
        )
        .route(
            "/api/v1/users/me/active",
            any(move |method: Method, headers: HeaderMap| {
                let (writes, reads) = (writes.clone(), reads.clone());
                async move {
                    if method != Method::GET {
                        writes.lock().unwrap().push(method.to_string());
                        return (StatusCode::METHOD_NOT_ALLOWED, Json(json!({})));
                    }
                    *reads.lock().unwrap() += 1;
                    if !authorized(&headers) {
                        return unauthorized();
                    }
                    match account {
                        Some(active) => (
                            StatusCode::OK,
                            Json(json!({"success": true, "data": {"active": active}})),
                        ),
                        None => (StatusCode::NOT_FOUND, Json(json!({}))),
                    }
                }
            }),
        )
        .route(
            "/api/v1/users/me/learning-consent",
            get(move |headers: HeaderMap| async move {
                if !authorized(&headers) {
                    return unauthorized();
                }
                (StatusCode::OK, Json(json!({"data": {"enabled": true}})))
            }),
        )
        .route(
            "/api/v1/workspaces",
            get(move |headers: HeaderMap| {
                let listed = listed.clone();
                async move {
                    if !authorized(&headers) {
                        return unauthorized();
                    }
                    (StatusCode::OK, Json(json!({"data": {"items": listed}})))
                }
            }),
        )
        .route(
            "/api/v1/workspaces/{id}",
            get(move |headers: HeaderMap, AxumPath(id): AxumPath<String>| {
                let named = named.clone();
                async move {
                    if !authorized(&headers) {
                        return unauthorized();
                    }
                    // Any other id is answered as `Testing`, as the stub
                    // always did.
                    let found = named
                        .into_iter()
                        .find(|workspace| workspace["id"] == id)
                        .unwrap_or_else(|| {
                            json!({
                                "id": id,
                                "name": "Testing",
                                "created_at": "2026-01-01T00:00:00Z",
                                "updated_at": "2026-01-01T00:00:00Z"
                            })
                        });
                    (StatusCode::OK, Json(json!({ "data": found })))
                }
            }),
        )
        .route(
            "/api/v1/projects",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let list = list.clone();
                    async move {
                        if !authorized(&headers) {
                            return unauthorized();
                        }
                        let page = params
                            .get("page")
                            .and_then(|raw| raw.parse::<u32>().ok())
                            .unwrap_or(1);
                        let stored = list.lock().unwrap().clone();
                        let total = stored.len();
                        let items = if page == 1 { stored } else { Vec::new() };
                        (
                            StatusCode::OK,
                            Json(json!({"data": {
                                "items": items,
                                "total": total,
                                "page": page,
                                "page_size": 50,
                                "total_pages": 1
                            }})),
                        )
                    }
                },
            )
            .post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let create = create.clone();
                async move {
                    if !authorized(&headers) {
                        return unauthorized();
                    }
                    let name = body
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("demo")
                        .to_string();
                    let created = json!({
                        "id": PROJECT_ID,
                        "name": name,
                        "workspace_id": WORKSPACE_ID
                    });
                    create.lock().unwrap().push(created.clone());
                    (StatusCode::OK, Json(json!({ "data": created })))
                }
            }),
        )
        .route(
            "/api/v1/projects/{id}",
            get(move |headers: HeaderMap, AxumPath(id): AxumPath<String>| {
                let find = find.clone();
                async move {
                    if !authorized(&headers) {
                        return unauthorized();
                    }
                    let stored = find.lock().unwrap().clone();
                    match stored
                        .into_iter()
                        .find(|project| project["id"].as_str() == Some(id.as_str()))
                    {
                        Some(found) => (StatusCode::OK, Json(json!({ "data": found }))),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": "project not found"})),
                        ),
                    }
                }
            }),
        )
        .route(
            "/api/v1/harness-readiness/status",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    if !authorized(&headers) {
                        return unauthorized();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"success": true, "data": {
                            "event_schema_version": 1,
                            "installation_id": params.get("installation_id").cloned().unwrap_or_default(),
                            "harness_id": params.get("harness_id").cloned().unwrap_or_default(),
                            "evidence": []
                        }})),
                    )
                },
            ),
        )
        .route(
            "/api/v1/harness-readiness/events",
            post(|| async {
                (
                    StatusCode::OK,
                    Json(json!({"success": true, "data": {"accepted": true}})),
                )
            }),
        );
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Api {
        url,
        account_writes,
        choice_reads,
        server,
    }
}

/// A temporary machine: its home folder, and folders beside it.
struct Machine {
    _temp: tempfile::TempDir,
    base: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(base.join("home/.claude")).unwrap();
        Self { _temp: temp, base }
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.home().join(".contextstream").join(name)
    }

    fn json(&self, name: &str) -> Value {
        std::fs::read_to_string(self.file(name))
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap_or(Value::Null)
    }

    /// A Git checkout with one commit, under `code/`.
    fn checkout(&self, name: &str) -> PathBuf {
        let path = self.base.join("code").join(name);
        std::fs::create_dir_all(&path).unwrap();
        init_git_repo(&path);
        path
    }

    /// Credentials for `api` (else an address nothing answers on), as a
    /// setup of an earlier version left them, with `installation.json` as
    /// such a setup leaves it: finished, the question never put.
    fn set_up_before(&self, api_url: &str) {
        std::fs::create_dir_all(self.home().join(".contextstream")).unwrap();
        std::fs::write(
            self.file("credentials.json"),
            json!({"api_key": KEY, "api_url": api_url}).to_string(),
        )
        .unwrap();
        std::fs::write(
            self.file("installation.json"),
            json!({
                "schema_version": 1,
                "installation_id": "55555555-5555-4555-8555-555555555555",
                "created_at": "2026-06-01T00:00:00Z",
                "configured_clients": ["claude"],
                "last_install_completed_at": "2026-06-01T00:00:00Z"
            })
            .to_string(),
        )
        .unwrap();
    }

    fn command(&self, cwd: &Path, args: &[&str], api_url: &str, key: bool) -> Command {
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
            .env("CONTEXTSTREAM_API_URL", api_url)
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        if key {
            command.env("CONTEXTSTREAM_API_KEY", KEY);
        }
        command
    }

    async fn run(&self, cwd: &Path, args: &[&str], api_url: &str, key: bool) -> Output {
        let mut command = self.command(cwd, args, api_url, key);
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }

    async fn where_json(&self, folder: &Path, api_url: &str) -> Value {
        let output = self.run(folder, &["where", "--json"], api_url, true).await;
        assert!(output.status.success(), "{}", said(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// What a session start in `cwd` tells the person only, if anything.
    fn session_start_message(&self, cwd: &Path) -> Option<String> {
        let input = json!({
            "session_id": "11111111-2222-4333-8444-555555555555",
            "transcript_path": cwd.join("transcript.jsonl"),
            "cwd": cwd,
            "hook_event_name": "SessionStart",
            "source": "startup",
        })
        .to_string();
        let mut child = self
            .command(cwd, &["hook", "session-start"], "http://127.0.0.1:9", false)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let out = String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).to_string();
        let answer: Value = serde_json::from_str(out.trim()).unwrap_or(Value::Null);
        answer["systemMessage"].as_str().map(str::to_string)
    }

    fn stop_watch_helper(&self) {
        for rel in [
            ".contextstream/watch.heartbeat.json",
            ".contextstream/watch/heartbeat.json",
        ] {
            if let Ok(raw) = std::fs::read_to_string(self.home().join(rel)) {
                if let Some(pid) = serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|parsed| parsed["pid"].as_u64())
                {
                    let _ = Command::new("kill")
                        .args(["-TERM", &pid.to_string()])
                        .status();
                }
            }
        }
    }
}

/// `doctor --json` for four editors, from `cwd`, with no API to reach.
async fn doctor_json(machine: &Machine, cwd: &Path) -> Value {
    let args = [
        "doctor",
        "--json",
        "--scope",
        "global",
        "--editors",
        "claude,codex,copilot,cursor",
    ];
    let output = machine.run(cwd, &args, "http://127.0.0.1:9", false).await;
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("doctor --json:\n{}", said(&output)))
}

fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn git(path: &Path, args: &[&str]) {
    assert!(Command::new("git")
        .args(args)
        .current_dir(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success());
}

fn init_git_repo(path: &Path) {
    git(path, &["init", "-q"]);
    git(path, &["config", "user.email", "qa@example.test"]);
    git(path, &["config", "user.name", "QA"]);
    std::fs::write(path.join(".gitkeep"), "").unwrap();
    git(path, &["add", ".gitkeep"]);
    git(path, &["commit", "-qm", "init"]);
}

/// Drive `contextstream-mcp <args>` (the wizard) in a real Unix PTY.
/// `steps`: `["select", prompt, item]` moves to `item` and takes it;
/// `["select_default", prompt, item]` takes the item highlighted first,
/// which must be `item`.
async fn run_wizard_in_pty(
    machine: &Machine,
    cwd: &Path,
    api_url: &str,
    args: &[&str],
    steps: Value,
) -> (i32, String) {
    let bin = env!("CARGO_BIN_EXE_contextstream-mcp").to_string();
    let home = machine.home();
    let cwd = cwd.to_path_buf();
    let api_url = api_url.to_string();
    let args_json = serde_json::to_string(args).unwrap();
    let steps_json = serde_json::to_string(&steps).unwrap();

    let driver = r#"
import json, os, pty, re, select, sys, time

ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
def strip_ansi(s):
    return ANSI_RE.sub("", s)

bin_path = sys.argv[1]
cwd = sys.argv[2]
args = json.loads(sys.argv[3])
steps = json.loads(sys.argv[4])

pid, fd = pty.fork()
if pid == 0:
    os.chdir(cwd)
    os.execv(bin_path, [bin_path] + args)

transcript = ""
cursor = 0
ITEM_RE = re.compile(r"[›>]\s+([^\r\n]+)")

def drain_quiet(quiet_secs=0.05, max_secs=1.0):
    global transcript
    end = time.monotonic() + max_secs
    while time.monotonic() < end:
        r, _, _ = select.select([fd], [], [], quiet_secs)
        if not r:
            return
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            return
        if not chunk:
            return
        transcript += chunk.decode("utf-8", "replace")

def active_item(raw_slice):
    matches = ITEM_RE.findall(strip_ansi(raw_slice))
    return matches[-1].strip() if matches else None

def read_until(substr, require_menu=False, timeout=60.0):
    global transcript
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        clean = strip_ansi(transcript[cursor:])
        if substr in clean:
            tail = clean[clean.index(substr):]
            if not require_menu or ITEM_RE.search(tail):
                drain_quiet(0.05, 0.5)
                return strip_ansi(transcript[cursor:])
        rem = max(0.05, min(0.25, deadline - time.monotonic()))
        r, _, _ = select.select([fd], [], [], rem)
        if r:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            transcript += chunk.decode("utf-8", "replace")
    raise RuntimeError(f"Timed out waiting for {substr!r} in:\n{strip_ansi(transcript)}")

for kind, prompt_sub, target in steps:
    if kind == "select_default":
        read_until(prompt_sub, require_menu=True)
        current = active_item(transcript[cursor:])
        if not current or target not in current:
            raise RuntimeError(f"{target!r} is not offered first ({current!r}) in:\n{strip_ansi(transcript)}")
    elif kind == "select":
        read_until(prompt_sub, require_menu=True)
        for _ in range(12):
            current = active_item(transcript[cursor:])
            if current and target in current:
                break
            step_pos = len(transcript)
            os.write(fd, b"\x1b[B")
            deadline = time.monotonic() + 30.0
            while time.monotonic() < deadline:
                r, _, _ = select.select([fd], [], [], 0.05)
                if r:
                    try:
                        chunk = os.read(fd, 4096)
                    except OSError:
                        break
                    if chunk:
                        transcript += chunk.decode("utf-8", "replace")
                        if active_item(transcript[step_pos:]) is not None:
                            drain_quiet(0.04, 0.3)
                            break
        else:
            raise RuntimeError(f"Could not highlight {target!r} in:\n{strip_ansi(transcript)}")
    cursor = len(transcript)
    os.write(fd, b"\r")

deadline = time.monotonic() + 90.0
pty_open = True
while time.monotonic() < deadline:
    if pty_open:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                chunk = os.read(fd, 4096)
                if chunk:
                    transcript += chunk.decode("utf-8", "replace")
                else:
                    pty_open = False
            except OSError:
                pty_open = False
    else:
        time.sleep(0.02)
    wpid, status = os.waitpid(pid, os.WNOHANG)
    if wpid == pid:
        if pty_open:
            while True:
                r, _, _ = select.select([fd], [], [], 0.01)
                if not r:
                    break
                try:
                    chunk = os.read(fd, 4096)
                    if not chunk:
                        break
                    transcript += chunk.decode("utf-8", "replace")
                except OSError:
                    break
        os.close(fd)
        code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else 128
        sys.stdout.write(strip_ansi(transcript))
        sys.exit(code)

os.kill(pid, 9)
sys.stdout.write(strip_ansi(transcript))
sys.exit(124)
"#;

    tokio::task::spawn_blocking(move || {
        let out = Command::new("python3")
            .args([
                "-c",
                driver,
                &bin,
                cwd.to_str().unwrap(),
                &args_json,
                &steps_json,
            ])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("CONTEXTSTREAM_API_URL", &api_url)
            .env("CONTEXTSTREAM_API_KEY", KEY)
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("TERM", "xterm-256color")
            .output()
            .expect("python3 available for PTY test");
        (
            out.status.code().unwrap_or(1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    })
    .await
    .unwrap()
}

/// The words of a transcript with its line breaks and frame characters
/// taken out, so a sentence wrapped across lines is found whole.
fn flat(text: &str) -> String {
    text.split_whitespace()
        .filter(|word| !word.chars().all(|c| "│┃|╭╮╰╯─".contains(c)))
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_person_who_accepts_the_defaults_in_a_project_has_it_on_there_and_off_elsewhere() {
    let api = spawn_api(None).await;
    let machine = Machine::new();
    let project = machine.checkout("billing-api");
    let elsewhere = machine.checkout("notes");

    let (code, transcript) = run_wizard_in_pty(
        &machine,
        &project,
        &api.url,
        &["setup", "--editors=claude"],
        json!([
            ["select_default", QUESTION, "Only in my projects"],
            [
                "select",
                "Ready to set up ContextStream?",
                "Save and finish"
            ]
        ]),
    )
    .await;
    machine.stop_watch_helper();
    assert_eq!(code, 0, "setup failed:\n{transcript}");
    let words = flat(&transcript);
    // The question, each answer with its one line.
    assert!(
        words.contains(
            "Only in my projects · on in folders you link or turn on, off in every other folder"
        ),
        "{transcript}"
    );
    assert!(
        words.contains("Everywhere · on in every folder you open, except folders you turn off"),
        "{transcript}"
    );
    // The closing summary: where it is on, and the command for another folder.
    assert!(
        words.contains(&format!(
            "ContextStream is on in {} and in your other projects, and off in other folders.",
            project.display()
        )),
        "{transcript}"
    );
    assert!(
        words.contains("Turn it on in another folder: run `contextstream-mcp on` in that folder."),
        "{transcript}"
    );

    // This machine's own setting, and the record that setup asked.
    assert_eq!(machine.json("active.json")["active"], "projects");
    assert!(machine.json("installation.json")["active_question_at"].is_string());

    let here = machine.where_json(&project, &api.url).await;
    assert_eq!(here["state"], "on", "{here}");
    assert_eq!(here["reason"], "linked_project", "{here}");
    let there = machine.where_json(&elsewhere, &api.url).await;
    assert_eq!(there["state"], "off", "{there}");
    assert_eq!(there["reason"], "setting_projects", "{there}");
    assert_eq!(there["setting_source"], "machine");

    // The account's choice was read; never written.
    assert!(*api.choice_reads.lock().unwrap() >= 1);
    assert!(api.account_writes.lock().unwrap().is_empty());
    println!("{transcript}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wizard_offers_the_accounts_choice_and_a_machine_that_takes_it_follows_the_account() {
    let api = spawn_api(Some("everywhere")).await;
    let machine = Machine::new();
    let project = machine.checkout("ledger");

    let (code, transcript) = run_wizard_in_pty(
        &machine,
        &project,
        &api.url,
        &["setup", "--editors=claude"],
        json!([
            ["select_default", QUESTION, "Everywhere"],
            [
                "select",
                "Ready to set up ContextStream?",
                "Save and finish"
            ]
        ]),
    )
    .await;
    machine.stop_watch_helper();
    assert_eq!(code, 0, "setup failed:\n{transcript}");
    assert!(
        flat(&transcript).contains("your account's choice, which this machine follows"),
        "{transcript}"
    );
    // Nothing of this machine's own: it follows the account.
    assert!(machine.json("active.json")["active"].is_null());
    let elsewhere = machine.checkout("scratchpad-notes");
    let there = machine.where_json(&elsewhere, &api.url).await;
    assert_eq!(there["state"], "on", "{there}");
    assert_eq!(there["setting_source"], "account", "{there}");
    assert!(api.account_writes.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answering_everywhere_in_the_wizard_saves_it_for_this_machine() {
    let api = spawn_api(None).await;
    let machine = Machine::new();
    let project = machine.checkout("payments");

    let (code, transcript) = run_wizard_in_pty(
        &machine,
        &project,
        &api.url,
        &["setup", "--editors=claude"],
        json!([
            ["select", QUESTION, "Everywhere"],
            [
                "select",
                "Ready to set up ContextStream?",
                "Save and finish"
            ]
        ]),
    )
    .await;
    machine.stop_watch_helper();
    assert_eq!(code, 0, "setup failed:\n{transcript}");
    assert_eq!(machine.json("active.json")["active"], "everywhere");
    assert!(
        flat(&transcript).contains("ContextStream is on in every folder on this machine."),
        "{transcript}"
    );
    let elsewhere = machine.checkout("loose-notes");
    assert_eq!(
        machine.where_json(&elsewhere, &api.url).await["state"],
        "on"
    );
}

/// From a folder too broad to be a project (the home folder, Downloads),
/// the wizard asks which workspace this machine uses when the account has
/// several, after the person chose to set up editors only: the editors'
/// entries carry it, and it is saved for the hooks and `on`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn from_a_folder_too_broad_to_be_a_project_the_wizard_asks_for_the_machines_workspace() {
    const TEAM: &str = "77777777-7777-4777-8777-777777777777";
    let api = spawn_api_with_workspaces(
        None,
        Vec::new(),
        vec![("Testing", WORKSPACE_ID), ("Team", TEAM)],
    )
    .await;
    for folder in ["", "Downloads"] {
        let machine = Machine::new();
        let cwd = machine.home().join(folder);
        std::fs::create_dir_all(&cwd).unwrap();
        let (code, transcript) = run_wizard_in_pty(
            &machine,
            &cwd,
            &api.url,
            &["setup", "--editors=claude"],
            json!([
                ["select", QUESTION, "Only in my projects"],
                [
                    "select",
                    "Which project should ContextStream learn?",
                    "None yet"
                ],
                ["select", "Which workspace should this machine use?", "Team"],
                [
                    "select",
                    "Ready to set up ContextStream?",
                    "Save and finish"
                ]
            ]),
        )
        .await;
        machine.stop_watch_helper();
        assert_eq!(code, 0, "{folder:?}: setup failed:\n{transcript}");
        assert!(
            flat(&transcript).contains("is too broad to link as a project"),
            "{folder:?}: {transcript}"
        );
        assert_eq!(
            machine.json("installation.json")["workspace_id"],
            TEAM,
            "{folder:?}: {transcript}"
        );
        let claude = std::fs::read_to_string(machine.home().join(".claude.json")).unwrap();
        assert!(claude.contains(TEAM), "{folder:?}: {claude}");
        // No folder was linked.
        assert!(!cwd.join(".contextstream/config.json").exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wizard_on_a_machine_set_up_before_does_not_ask() {
    let api = spawn_api(None).await;
    let machine = Machine::new();
    machine.set_up_before(&api.url);
    let project = machine.checkout("inventory");

    let (code, transcript) = run_wizard_in_pty(
        &machine,
        &project,
        &api.url,
        &["setup", "--editors=claude"],
        json!([[
            "select",
            "Ready to set up ContextStream?",
            "Exit without saving"
        ]]),
    )
    .await;
    assert_eq!(code, 0, "{transcript}");
    assert!(!transcript.contains(QUESTION), "{transcript}");
    assert!(
        !transcript.contains("Change where ContextStream is on"),
        "{transcript}"
    );
    assert!(
        flat(&transcript).contains("Everywhere · as before"),
        "{transcript}"
    );
    assert!(!machine.file("active.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scripted_setup_answers_with_active_or_takes_the_default() {
    let api = spawn_api(None).await;

    // No answer given: only in my projects, saved for this machine.
    let machine = Machine::new();
    let project = machine.checkout("orders");
    let output = machine
        .run(
            &project,
            &["setup", "--yes", "--editors=claude", WORKSPACE_ARG],
            &api.url,
            true,
        )
        .await;
    machine.stop_watch_helper();
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(machine.json("active.json")["active"], "projects");
    assert!(machine.json("installation.json")["active_question_at"].is_string());
    let words = flat(&said(&output));
    assert!(
        words.contains("Where ContextStream is on · only in my projects · saved for this machine"),
        "{words}"
    );
    assert!(words.contains("`contextstream-mcp on`"), "{words}");
    assert_eq!(machine.where_json(&project, &api.url).await["state"], "on");

    // `--active everywhere`.
    let machine = Machine::new();
    let project = machine.checkout("shipping");
    let output = machine
        .run(
            &project,
            &[
                "setup",
                "--yes",
                "--editors=claude",
                WORKSPACE_ARG,
                "--active",
                "everywhere",
            ],
            &api.url,
            true,
        )
        .await;
    machine.stop_watch_helper();
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(machine.json("active.json")["active"], "everywhere");

    // A value it does not know is refused before anything is done.
    let machine = Machine::new();
    let project = machine.checkout("returns");
    let output = machine
        .run(
            &project,
            &["setup", "--yes", "--active", "sometimes"],
            &api.url,
            true,
        )
        .await;
    assert!(!output.status.success());
    assert!(!machine.file("credentials.json").exists());
    assert!(api.account_writes.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scripted_setup_that_takes_the_accounts_choice_follows_the_account() {
    let api = spawn_api(Some("projects")).await;
    let machine = Machine::new();
    let project = machine.checkout("catalog");
    let output = machine
        .run(
            &project,
            &["setup", "--yes", "--editors=claude", WORKSPACE_ARG],
            &api.url,
            true,
        )
        .await;
    machine.stop_watch_helper();
    assert!(output.status.success(), "{}", said(&output));
    // The account's choice is `projects`, the answer too: nothing of the
    // machine's own is written.
    assert!(machine.json("active.json")["active"].is_null());
    assert_eq!(machine.json("active-account.json")["active"], "projects");
    let here = machine.where_json(&project, &api.url).await;
    assert_eq!(here["state"], "on", "{here}");
    assert_eq!(here["setting_source"], "account", "{here}");
    assert!(api.account_writes.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_set_up_before_keeps_its_setting_and_is_told_once_that_it_can_switch() {
    let api = spawn_api(None).await;
    let machine = Machine::new();
    machine.set_up_before(&api.url);
    let project = machine.checkout("warehouse");

    // Re-running setup, and what `update` runs once it has installed a
    // release (its download is not run here): no question, no setting.
    let output = machine
        .run(
            &project,
            &["setup", "--yes", "--editors=claude", WORKSPACE_ARG],
            &api.url,
            true,
        )
        .await;
    machine.stop_watch_helper();
    assert!(output.status.success(), "{}", said(&output));
    assert!(
        !said(&output).contains("saved for this machine"),
        "{}",
        said(&output)
    );
    for refresh in [
        &["update-hooks", "--scope=global", "--only-configured"][..],
        &["update-rules", "--scope=global", "--only-configured"][..],
    ] {
        let output = machine.run(&project, refresh, &api.url, true).await;
        assert!(output.status.success(), "{}", said(&output));
    }
    assert!(machine.json("active.json")["active"].is_null());
    assert!(machine.json("installation.json")["active_question_at"].is_null());
    let here = machine.where_json(&project, &api.url).await;
    assert_eq!(here["setting"], "everywhere");
    assert_eq!(here["setting_source"], "default");

    // The next session start says it once, in an on folder ...
    let message = machine.session_start_message(&project).expect("the offer");
    assert!(message.contains(OFFER), "{message}");
    assert!(
        message.contains("To switch: contextstream-mcp configure --active projects"),
        "{message}"
    );
    let again = machine.session_start_message(&project).unwrap_or_default();
    assert!(!again.contains(OFFER), "{again}");

    // ... or in a folder turned off, where it is the one line a session
    // start says.
    let other = Machine::new();
    other.set_up_before("http://127.0.0.1:9");
    let off = other.checkout("archive");
    let output = other.run(&off, &["off"], "http://127.0.0.1:9", false).await;
    assert!(output.status.success(), "{}", said(&output));
    let message = other.session_start_message(&off).expect("the offer");
    assert!(message.contains(OFFER), "{message}");
    let again = other.session_start_message(&off).unwrap_or_default();
    assert!(!again.contains(OFFER), "{again}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_machine_or_one_that_chose_is_not_offered_the_switch() {
    // Asked by this version's setup.
    let machine = Machine::new();
    machine.set_up_before("http://127.0.0.1:9");
    let mut install = machine.json("installation.json");
    install["active_question_at"] = json!("2026-12-18T00:00:00Z");
    std::fs::write(machine.file("installation.json"), install.to_string()).unwrap();
    let folder = machine.checkout("svc");
    let message = machine.session_start_message(&folder);
    assert!(!message.unwrap_or_default().contains(OFFER));

    // Chose for itself.
    let machine = Machine::new();
    machine.set_up_before("http://127.0.0.1:9");
    std::fs::write(
        machine.file("active.json"),
        json!({"version": 1, "active": "everywhere"}).to_string(),
    )
    .unwrap();
    let folder = machine.checkout("svc");
    let message = machine.session_start_message(&folder);
    assert!(!message.unwrap_or_default().contains(OFFER));

    // Never set up.
    let machine = Machine::new();
    let folder = machine.checkout("svc");
    let message = machine.session_start_message(&folder);
    assert!(!message.unwrap_or_default().contains(OFFER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_says_where_it_is_on_and_what_off_means_in_each_editor() {
    let nowhere = "http://127.0.0.1:9";
    let machine = Machine::new();
    machine.set_up_before(nowhere);
    let project = machine.checkout("doctor-demo");
    // Codex's entry as an update writes it while ContextStream is on
    // everywhere: hosted.
    let output = machine
        .run(
            &project,
            &["update-configs", "--scope", "global", "--editors", "codex"],
            nowhere,
            false,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    // Then only in projects, with a folder turned off, written by hand: the
    // entry was not brought along.
    let client = machine.base.join("code/client-x");
    std::fs::write(
        machine.file("active.json"),
        json!({"version": 1, "active": "projects", "folders": [
            {"path": client.to_string_lossy(), "state": "off"}
        ]})
        .to_string(),
    )
    .unwrap();
    let report = doctor_json(&machine, &project).await;
    let active = &report["active"];
    assert_eq!(active["setting"], "projects", "{active}");
    assert_eq!(active["setting_source"], "machine");
    let home = machine.home();
    let expected_off = client
        .strip_prefix(&home)
        .map(|rest| format!("~/{}", rest.display()))
        .unwrap_or_else(|_| client.display().to_string());
    assert_eq!(active["turned_off"], json!([expected_off]));
    let editor = |id: &str| {
        active["off_folder"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["editor"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} in {active}"))
    };
    assert_eq!(editor("claude")["grade"], "Absent");
    assert_eq!(editor("cursor")["grade"], "Silent");
    assert_eq!(editor("copilot")["grade"], "Tools listed and usable");
    assert!(editor("copilot")["short"].is_string());
    let codex = editor("codex");
    assert_eq!(codex["grade"], "Tools listed and usable", "{codex}");
    assert!(
        codex["short"]
            .as_str()
            .unwrap()
            .contains("still the hosted one"),
        "{codex}"
    );
    assert_eq!(
        codex["fix"],
        "contextstream-mcp update-configs --scope global --editors codex"
    );

    // The fix: the relay, labelled as such, and off holds.
    let output = machine
        .run(
            &project,
            &["update-configs", "--scope", "global", "--editors", "codex"],
            nowhere,
            false,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let report = doctor_json(&machine, &project).await;
    let codex = report["active"]["off_folder"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["editor"] == "codex")
        .cloned()
        .unwrap();
    assert_eq!(codex["grade"], "Absent", "{codex}");
    assert!(codex.get("short").is_none(), "{codex}");
    let codex_checks = report["editors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|editor| editor["editor"] == "codex")
        .cloned()
        .unwrap();
    assert!(
        codex_checks
            .to_string()
            .contains("relay entry (`contextstream-mcp relay`)"),
        "{codex_checks}"
    );

    // As printed.
    let output = machine
        .run(
            &project,
            &[
                "doctor",
                "--scope",
                "global",
                "--editors",
                "claude,codex,copilot",
            ],
            nowhere,
            false,
        )
        .await;
    let text = said(&output);
    assert!(text.contains("WHERE CONTEXTSTREAM IS ON"), "{text}");
    assert!(
        text.contains("Setting: on only in your projects, chosen on this machine."),
        "{text}"
    );
    assert!(
        text.contains(&format!("Turned off: {expected_off}")),
        "{text}"
    );
    assert!(text.contains("In a folder where it is off:"), "{text}");
    assert!(
        text.contains("Claude Code · Absent · connect header"),
        "{text}"
    );
    println!("{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn off_makes_an_antigravity_project_entry_the_relay_and_leaves_a_tracked_one() {
    let nowhere = "http://127.0.0.1:9";
    let machine = Machine::new();
    machine.set_up_before(nowhere);
    let hosted = json!({"mcpServers": {"contextstream": {
        "serverUrl": "https://mcp.contextstream.io/mcp?default_context_mode=fast",
        "headers": {
            "X-ContextStream-API-Key": KEY,
            "X-ContextStream-Client": "antigravity",
            "X-ContextStream-Managed-Config-Version": "2"
        }
    }}});
    let write_entry = |root: &Path| {
        let path = root.join(".agents/mcp_config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&hosted).unwrap()).unwrap();
        path
    };

    // This person's own file: the relay, with no key in it.
    let own = machine.checkout("mobile-app");
    let own_entry = write_entry(&own);
    let output = machine.run(&own, &["off"], nowhere, false).await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(
        said(&output).contains("now starts `contextstream-mcp relay`"),
        "{}",
        said(&output)
    );
    let text = std::fs::read_to_string(&own_entry).unwrap();
    assert!(!text.contains(KEY), "{text}");
    let entry: Value = serde_json::from_str(&text).unwrap();
    let server = &entry["mcpServers"]["contextstream"];
    assert_eq!(server["args"].as_array().unwrap().last().unwrap(), "relay");
    assert!(
        server["env"].get("CONTEXTSTREAM_API_KEY").is_none(),
        "{server}"
    );
    assert!(server.get("serverUrl").is_none(), "{server}");

    // The team's file, tracked by Git: left exactly as it is.
    let shared = machine.checkout("shared-service");
    let shared_entry = write_entry(&shared);
    git(&shared, &["add", "-f", ".agents/mcp_config.json"]);
    git(&shared, &["commit", "-qm", "team mcp config"]);
    let before = std::fs::read(&shared_entry).unwrap();
    let output = machine.run(&shared, &["off"], nowhere, false).await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(
        said(&output).contains("Git tracks it, so it is the whole team's"),
        "{}",
        said(&output)
    );
    assert_eq!(std::fs::read(&shared_entry).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configure_active_account_hands_the_choice_back_to_the_account() {
    let api = spawn_api(Some("projects")).await;
    let machine = Machine::new();
    let project = machine.checkout("ledger");
    let turned_off = machine.checkout("clients-acme");
    let elsewhere = machine.checkout("loose-notes");
    // This machine chose everywhere, turned a folder off, and keeps a key of
    // another program.
    std::fs::create_dir_all(machine.home().join(".contextstream")).unwrap();
    std::fs::write(
        machine.file("active.json"),
        json!({
            "version": 1,
            "active": "everywhere",
            "folders": [{"path": turned_off, "state": "off", "note": "client"}],
            "synced_at": "2026-12-17T10:00:00Z"
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        machine.where_json(&elsewhere, &api.url).await["setting_source"],
        "machine"
    );

    let output = machine
        .run(
            &project,
            &["configure", "--active", "account"],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let text = said(&output);
    assert!(
        text.contains(
            "This machine now follows your account's choice: ContextStream is on only in your projects."
        ),
        "{text}"
    );
    assert!(
        text.contains("Undo: contextstream-mcp configure --active everywhere"),
        "{text}"
    );
    // The machine's own setting is gone; the rest of the file stays.
    let list = machine.json("active.json");
    assert!(list.get("active").is_none(), "{list}");
    assert_eq!(list["synced_at"], "2026-12-17T10:00:00Z");
    assert_eq!(list["folders"][0]["state"], "off");
    assert_eq!(list["folders"][0]["note"], "client");
    let audit = machine.json("active-audit.json");
    let last = audit.as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["target"], "account");
    assert_eq!(last["previous"]["active"], "everywhere");
    // `where` says the account's choice decided.
    let there = machine.where_json(&elsewhere, &api.url).await;
    assert_eq!(there["setting"], "projects", "{there}");
    assert_eq!(there["setting_source"], "account", "{there}");
    assert_eq!(there["setting_explicit"], false, "{there}");
    assert_eq!(there["state"], "off", "{there}");
    let output = machine.run(&elsewhere, &["where"], &api.url, true).await;
    assert!(
        said(&output).contains("your account's choice (last read "),
        "{}",
        said(&output)
    );
    assert_eq!(
        machine.where_json(&turned_off, &api.url).await["reason"],
        "machine_list"
    );

    // Again: nothing to take away.
    let output = machine
        .run(
            &project,
            &["configure", "--active", "account"],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(
        said(&output).contains(
            "Already set: this machine follows your account's choice, so ContextStream is on only in your projects."
        ),
        "{}",
        said(&output)
    );
    assert_eq!(machine.json("active-audit.json"), audit);
    assert!(api.account_writes.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scripted_setup_with_active_account_follows_the_account() {
    let api = spawn_api(Some("everywhere")).await;
    let machine = Machine::new();
    let project = machine.checkout("invoices");
    std::fs::create_dir_all(machine.home().join(".contextstream")).unwrap();
    std::fs::write(
        machine.file("active.json"),
        json!({"version": 1, "active": "projects", "folders": []}).to_string(),
    )
    .unwrap();
    let output = machine
        .run(
            &project,
            &[
                "setup",
                "--yes",
                "--editors=claude",
                WORKSPACE_ARG,
                "--active",
                "account",
            ],
            &api.url,
            true,
        )
        .await;
    machine.stop_watch_helper();
    assert!(output.status.success(), "{}", said(&output));
    assert!(
        flat(&said(&output)).contains("your account's choice, which this machine follows"),
        "{}",
        said(&output)
    );
    assert!(machine.json("active.json")["active"].is_null());
    let elsewhere = machine.checkout("loose-notes");
    let there = machine.where_json(&elsewhere, &api.url).await;
    assert_eq!(there["state"], "on", "{there}");
    assert_eq!(there["setting_source"], "account", "{there}");
    assert!(api.account_writes.lock().unwrap().is_empty());
}

/// The account's projects for the tests of a project named by hand: one
/// for `billing`, one for `website`, and one whose repository nothing says.
const NOTES_ID: &str = "44444444-4444-4444-8444-444444444444";
const WEBSITE_ID: &str = "55555555-5555-4555-8555-555555555555";

fn named_projects() -> Vec<Value> {
    vec![
        json!({
            "id": PROJECT_ID,
            "name": "billing",
            "workspace_id": WORKSPACE_ID,
            "repository_url": "https://github.com/acme/billing.git"
        }),
        json!({
            "id": WEBSITE_ID,
            "name": "website-app",
            "workspace_id": WORKSPACE_ID,
            "repository_url": "git@github.com:acme/website.git",
            "file_count": 12
        }),
        // A project whose repository nothing says.
        json!({"id": NOTES_ID, "name": "notes", "workspace_id": WORKSPACE_ID}),
    ]
}

impl Machine {
    /// A Git checkout under `code/` whose remote is `remote`.
    fn checkout_of(&self, name: &str, remote: &str) -> PathBuf {
        let path = self.checkout(name);
        git(&path, &["remote", "add", "origin", remote]);
        path
    }

    fn linked_project(&self, folder: &Path) -> Value {
        let raw = std::fs::read_to_string(folder.join(".contextstream/config.json")).unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()["project_id"].clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_with_a_project_of_another_repository_links_it_and_says_so() {
    let api = spawn_api_with_projects(None, named_projects()).await;
    let machine = Machine::new();
    let warning = "Warning: this folder's Git repository is";
    let kept = "The background link check leaves this link as you chose it.";

    // Another repository, which a project of the person's tracks: linked as
    // asked and pinned, with one line that names both repositories and that
    // project, with the command that links the folder to it.
    let website = machine.checkout_of("website", "https://github.com/acme/website.git");
    let output = machine
        .run(
            &website,
            &["on", "--project-id", PROJECT_ID],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let text = said(&output);
    assert!(
        text.contains(&format!(
            "Linked {} to the project billing",
            website.display()
        )),
        "{text}"
    );
    assert_eq!(text.matches(warning).count(), 1, "{text}");
    assert!(
        text.lines().any(|line| line
            == format!("Warning: this folder's Git repository is github.com/acme/website, and the project billing tracks github.com/acme/billing. It is linked as you asked. Your project website-app tracks this folder's repository: contextstream-mcp on {} --project-id {WEBSITE_ID}", website.display())),
        "{text}"
    );
    assert!(text.lines().any(|line| line == kept), "{text}");
    assert!(!text.contains("contextstream-mcp link"), "{text}");
    assert!(!text.contains(KEY), "{text}");
    let here = machine.where_json(&website, &api.url).await;
    assert_eq!(here["reason"], "linked_project", "{here}");
    assert_eq!(here["link"]["project_id"], PROJECT_ID, "{here}");
    assert_eq!(
        machine.json("link-pins.json")["folders"][website.to_str().unwrap()],
        PROJECT_ID
    );
    // `link` says whose choice it is; `link --fix` leaves it.
    let output = machine.run(&website, &["link"], &api.url, true).await;
    assert!(output.status.success(), "{}", said(&output));
    let text = said(&output);
    assert!(
        text.lines()
            .any(|line| line == "    status      linked as you chose"),
        "{text}"
    );
    assert!(text.contains("    pinned      "), "{text}");
    let output = machine
        .run(&website, &["link", "--fix"], &api.url, true)
        .await;
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(machine.linked_project(&website), PROJECT_ID);

    // Another repository that no project of the person's tracks: the
    // warning ends with the link as asked.
    let docs = machine.checkout_of("docs", "https://github.com/acme/docs.git");
    let output = machine
        .run(&docs, &["on", "--project-id", PROJECT_ID], &api.url, true)
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let text = said(&output);
    assert!(
        text.lines().any(|line| line
            == "Warning: this folder's Git repository is github.com/acme/docs, and the project billing tracks github.com/acme/billing. It is linked as you asked."),
        "{text}"
    );
    assert!(!text.contains("contextstream-mcp link"), "{text}");

    // The project's own repository: nothing to warn of, and pinned all the
    // same.
    let billing = machine.checkout_of("billing-service", "git@github.com:acme/billing.git");
    let output = machine
        .run(
            &billing,
            &["on", "--project-id", PROJECT_ID],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(said(&output).contains("Linked "), "{}", said(&output));
    assert!(!said(&output).contains(warning), "{}", said(&output));
    assert!(
        said(&output).lines().any(|line| line == kept),
        "{}",
        said(&output)
    );

    // The project's repository is unknown: nothing to warn of.
    let scratch = machine.checkout_of("scratch-notes", "https://github.com/acme/scratch.git");
    let output = machine
        .run(&scratch, &["on", "--project-id", NOTES_ID], &api.url, true)
        .await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(said(&output).contains("Linked "), "{}", said(&output));
    assert!(!said(&output).contains(warning), "{}", said(&output));

    // `on --project-id` with another project moves the link and the pin.
    let output = machine
        .run(
            &website,
            &["on", "--project-id", WEBSITE_ID],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(!said(&output).contains(warning), "{}", said(&output));
    assert_eq!(machine.linked_project(&website), WEBSITE_ID);
    assert_eq!(
        machine.json("link-pins.json")["folders"][website.to_str().unwrap()],
        WEBSITE_ID
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_with_a_project_of_another_repository_links_it_and_says_so() {
    let api = spawn_api_with_projects(None, named_projects()).await;
    let machine = Machine::new();
    let add_pin = "Add --pin to keep the background link check from changing it.";

    // Not pinned: the warning, and how to keep the link.
    let docs = machine.checkout_of("docs", "https://github.com/acme/docs.git");
    let output = machine
        .run(&docs, &["link", "--project-id", PROJECT_ID], &api.url, true)
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let text = said(&output);
    assert!(
        text.lines().any(|line| line
            == "Warning: this folder's Git repository is github.com/acme/docs, and the project billing tracks github.com/acme/billing. It is linked as you asked."),
        "{text}"
    );
    assert!(text.lines().any(|line| line == add_pin), "{text}");
    assert!(
        text.lines()
            .any(|line| line == "    status      linked as you chose"),
        "{text}"
    );
    assert_eq!(machine.linked_project(&docs), PROJECT_ID);
    assert!(machine.json("link-pins.json")["folders"][docs.to_str().unwrap()].is_null());

    // Pinned: the warning names the person's project that tracks the
    // folder's repository, with the command as they ran it.
    let website = machine.checkout_of("website", "https://github.com/acme/website.git");
    let output = machine
        .run(
            &website,
            &["link", "--project-id", PROJECT_ID, "--pin"],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let text = said(&output);
    assert!(
        text.lines().any(|line| line
            == format!("Warning: this folder's Git repository is github.com/acme/website, and the project billing tracks github.com/acme/billing. It is linked as you asked. Your project website-app tracks this folder's repository: contextstream-mcp link --path {} --project-id {WEBSITE_ID} --pin", website.display())),
        "{text}"
    );
    assert!(!text.contains(add_pin), "{text}");
    assert_eq!(
        machine.json("link-pins.json")["folders"][website.to_str().unwrap()],
        PROJECT_ID
    );

    // The project's own repository: nothing to warn of; still not kept
    // without --pin.
    let billing = machine.checkout_of("billing-service", "git@github.com:acme/billing.git");
    let output = machine
        .run(
            &billing,
            &["link", "--project-id", PROJECT_ID],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let text = said(&output);
    assert!(!text.contains("Warning:"), "{text}");
    assert!(text.lines().any(|line| line == add_pin), "{text}");
    assert!(
        text.lines()
            .any(|line| line == "    status      linked correctly"),
        "{text}"
    );

    // With --json the output stays JSON alone.
    let output = machine
        .run(
            &docs,
            &["link", "--project-id", PROJECT_ID, "--json"],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json[0]["assessment"]["current"]["project_id"], PROJECT_ID);
}

impl Machine {
    /// A Git checkout in the home folder, under `code/`, whose remote is
    /// `remote`: one a session start may link by itself (a checkout beside
    /// the home folder is in the temporary folder, a throwaway clone).
    fn checkout_in_home(&self, name: &str, remote: &str) -> PathBuf {
        let path = self.home().join("code").join(name);
        std::fs::create_dir_all(&path).unwrap();
        init_git_repo(&path);
        git(&path, &["remote", "add", "origin", remote]);
        path
    }

    /// The first session start in a checkout of the project `website-app`
    /// links it, with no other step.
    async fn first_session_links_website(&self, api_url: &str) {
        let website = self.checkout_in_home("website", "https://github.com/acme/website.git");
        let message = self.session_start_message(&website).unwrap_or_default();
        assert!(
            message.contains("it is your project website-app"),
            "{message}"
        );
        assert_eq!(self.linked_project(&website), WEBSITE_ID);
        let here = self.where_json(&website, api_url).await;
        assert_eq!(here["reason"], "linked_project", "{here}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_machine_set_up_for_its_projects_links_one_at_its_first_session() {
    // No choice of the account's: the route answers 404.
    let api = spawn_api_with_projects(None, named_projects()).await;
    for wizard in [false, true] {
        let machine = Machine::new();
        let project = machine.checkout_of("billing-api", "https://github.com/acme/billing.git");
        let transcript = if wizard {
            let (code, transcript) = run_wizard_in_pty(
                &machine,
                &project,
                &api.url,
                &["setup", "--editors=claude"],
                json!([
                    ["select_default", QUESTION, "Only in my projects"],
                    [
                        "select",
                        "Ready to set up ContextStream?",
                        "Save and finish"
                    ]
                ]),
            )
            .await;
            assert_eq!(code, 0, "setup failed:\n{transcript}");
            transcript
        } else {
            let output = machine
                .run(
                    &project,
                    &["setup", "--yes", "--editors=claude", WORKSPACE_ARG],
                    &api.url,
                    true,
                )
                .await;
            assert!(output.status.success(), "{}", said(&output));
            said(&output)
        };
        machine.stop_watch_helper();
        assert_eq!(
            machine.json("active.json")["active"],
            "projects",
            "{transcript}"
        );
        // The account's projects, read when the answer was saved.
        let kept = machine.json("known-projects.json");
        assert!(kept.to_string().contains(WEBSITE_ID), "{kept}");
        machine.first_session_links_website(&api.url).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configure_active_reads_the_projects_when_the_setting_becomes_projects() {
    // `configure --active projects` on a machine that never read them.
    let api = spawn_api_with_projects(None, named_projects()).await;
    let machine = Machine::new();
    machine.set_up_before(&api.url);
    let output = machine
        .run(
            &machine.home(),
            &["configure", "--active", "projects"],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(machine
        .json("known-projects.json")
        .to_string()
        .contains(WEBSITE_ID));
    machine.first_session_links_website(&api.url).await;

    // `configure --active account`, when the account says projects.
    let api = spawn_api_with_projects(Some("projects"), named_projects()).await;
    let machine = Machine::new();
    machine.set_up_before(&api.url);
    std::fs::write(
        machine.file("active.json"),
        json!({"version": 1, "active": "everywhere"}).to_string(),
    )
    .unwrap();
    let output = machine
        .run(
            &machine.home(),
            &["configure", "--active", "account"],
            &api.url,
            true,
        )
        .await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(machine
        .json("known-projects.json")
        .to_string()
        .contains(WEBSITE_ID));
    machine.first_session_links_website(&api.url).await;
}

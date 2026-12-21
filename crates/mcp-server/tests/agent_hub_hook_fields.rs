//! What the prompt hook sends the Agent Hub about a session (2457ccfb): the
//! branch of the checkout the session works in, and nothing a person turned
//! off.
//!
//! Each test runs the hook binary the way Claude Code or Codex does, in a
//! home of its own, against a local API that keeps every request's body.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";

/// An API that answers every request at once and keeps each body.
fn recording_api() -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bodies);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut buffer = [0u8; 8192];
                let body_at = loop {
                    let Ok(read) = stream.read(&mut buffer) else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break end + 4;
                        }
                    }
                };
                if let Ok(body) = serde_json::from_slice::<Value>(&request[body_at..]) {
                    kept.lock().unwrap().push(body);
                }
                let answer = json!({ "data": { "context": "[HUB_PROBE] context" } }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            });
        }
    });
    (url, bodies)
}

/// A checkout on `main` bound to a project, with a worktree of it on
/// `agent/feature` where Claude Code puts one (`.claude/worktrees/<name>`).
struct Checkout {
    _temp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    worktree: PathBuf,
}

fn checkout() -> Checkout {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(repo.join(".git/worktrees/feature")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        repo.join(".git/worktrees/feature/HEAD"),
        "ref: refs/heads/agent/feature\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
    std::fs::write(
        repo.join(".contextstream/config.json"),
        json!({"workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID}).to_string(),
    )
    .unwrap();
    let worktree = repo.join(".claude/worktrees/feature");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!(
            "gitdir: {}\n",
            repo.join(".git/worktrees/feature").display()
        ),
    )
    .unwrap();
    Checkout {
        _temp: temp,
        home,
        repo,
        worktree,
    }
}

/// Run the prompt hook with `input` from `cwd`, and give it at most
/// `limit`: `None` when it ran past it (it is killed then).
fn run_prompt_hook(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    input: &Value,
    env: &[(&str, &str)],
    limit: Duration,
) -> Option<std::process::Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args([
            "hook",
            "user-prompt-submit",
            "--contextstream-managed-hook=v1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CONTEXTSTREAM_API_URL", api_url)
        // The prompt hook's longest deadline: these tests read what it sends,
        // and on a host as busy as the release gate's (six builds beside the
        // tests) the default deadline can pass before the request goes out.
        .env("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "4500")
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return Some(child.wait_with_output().unwrap());
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn claude_prompt(cwd: &Path, prompt: &str) -> Value {
    json!({
        "session_id": "hub-session",
        "transcript_path": cwd.join("hub-session.jsonl"),
        "cwd": cwd,
        "hook_event_name": "UserPromptSubmit",
        "permission_mode": "default",
        "prompt": prompt,
    })
}

/// The prompt hook's request to `/context/hook`. The bodies are locked once:
/// a second lock in the panic message, taken while the first guard still
/// lives, waited on itself for ever and turned a failure into a hang.
fn prompt_body(bodies: &Arc<Mutex<Vec<Value>>>) -> Value {
    let bodies = bodies.lock().unwrap();
    bodies
        .iter()
        .find(|body| body["hook_type"] == "user_prompt_submit")
        .cloned()
        .unwrap_or_else(|| panic!("no prompt hook request in {:?}", *bodies))
}

/// Cold look at 2457ccfb: a session in a worktree is on the worktree's
/// branch. The prompt hook read the branch at the folder it scopes the
/// session to, and for a session in a scratch or temporary folder (Claude
/// Code's `.claude/worktrees/`, `/tmp/...`) that is the repository its prompt
/// or brief names: the Hub showed it on `main` while the tool-call poll, which
/// reads the working folder, said `agent/feature`.
#[test]
fn the_prompt_hook_names_the_branch_of_the_folder_the_session_works_in() {
    let checkout = checkout();
    let (api_url, bodies) = recording_api();
    let prompt = format!(
        "Fix the parser the way {} does it on main",
        checkout.repo.display()
    );
    let output = run_prompt_hook(
        &checkout.home,
        &checkout.worktree,
        &api_url,
        &claude_prompt(&checkout.worktree, &prompt),
        &[],
        Duration::from_secs(10),
    )
    .expect("the prompt hook ends");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = prompt_body(&bodies);
    assert_eq!(body["git_branch"], "agent/feature", "{body:#}");
}

/// What the prompt hook's request holds, key by key: nothing else leaves
/// with it.
#[test]
fn the_prompt_hook_body_holds_these_keys_and_no_others() {
    let checkout = checkout();
    let (api_url, bodies) = recording_api();
    let output = run_prompt_hook(
        &checkout.home,
        &checkout.worktree,
        &api_url,
        &claude_prompt(&checkout.worktree, "Explain this module."),
        &[],
        Duration::from_secs(10),
    )
    .expect("the prompt hook ends");
    assert!(output.status.success());
    let body = prompt_body(&bodies);
    let mut keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "consume_notices",
            "device_id",
            "device_name",
            "device_os",
            "editor",
            "folder_path",
            "git_branch",
            "harness",
            "hook_type",
            "host_session_id",
            "project_id",
            "repo_name",
            "session_id",
            "task_summary",
            "transport",
            "workspace_id",
        ],
        "{body:#}"
    );
    // The machine is its random ID and a neutral name made of it: the
    // hostname does not leave.
    let device_id = body["device_id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(device_id).is_ok(), "{body:#}");
    let device_name = body["device_name"].as_str().unwrap();
    let (system, start) = device_name.rsplit_once(' ').unwrap();
    assert!(
        ["Linux", "Mac", "Windows"].contains(&system),
        "{device_name}"
    );
    assert_eq!(start, &device_id[..4], "{device_name}");
}

/// Git capture off is the switch docs/data-handling.md gives for branch
/// names leaving the machine (`CONTEXTSTREAM_GIT_CAPTURE=off`, or
/// `git_capture.enabled: false` in the checkout's `.contextstream/config.json`).
/// The prompt hook sent the branch anyway.
#[test]
fn the_prompt_hook_sends_no_branch_where_git_capture_is_off() {
    let switched = checkout();
    let (api_url, bodies) = recording_api();
    run_prompt_hook(
        &switched.home,
        &switched.worktree,
        &api_url,
        &claude_prompt(&switched.worktree, "Explain this module."),
        &[("CONTEXTSTREAM_GIT_CAPTURE", "off")],
        Duration::from_secs(10),
    )
    .expect("the prompt hook ends");
    let body = prompt_body(&bodies);
    assert!(body.get("git_branch").is_none(), "{body:#}");

    let checkout = checkout();
    std::fs::write(
        checkout.repo.join(".contextstream/config.json"),
        json!({
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
            "git_capture": {"enabled": false},
        })
        .to_string(),
    )
    .unwrap();
    let (api_url, bodies) = recording_api();
    run_prompt_hook(
        &checkout.home,
        &checkout.worktree,
        &api_url,
        &claude_prompt(&checkout.worktree, "Explain this module."),
        &[],
        Duration::from_secs(10),
    )
    .expect("the prompt hook ends");
    let body = prompt_body(&bodies);
    assert!(body.get("git_branch").is_none(), "{body:#}");
}

/// Codex's prompt hook has no deadline of its own (4b4cba82 keeps the waits
/// it was released with). In a checkout whose `HEAD` is a FIFO, reading the
/// branch waited for a writer for ever, and so did the hook.
#[test]
fn a_codex_prompt_hook_ends_in_a_checkout_whose_head_is_a_fifo() {
    let checkout = checkout();
    std::fs::remove_file(checkout.repo.join(".git/HEAD")).unwrap();
    let made = Command::new("mkfifo")
        .arg(checkout.repo.join(".git/HEAD"))
        .status()
        .expect("mkfifo");
    assert!(made.success());
    let (api_url, bodies) = recording_api();
    let input = json!({
        "session_id": "019a0000-0000-7000-8000-000000000001",
        "turn_id": "turn-1",
        "transcript_path": null,
        "cwd": checkout.repo,
        "hook_event_name": "UserPromptSubmit",
        "model": "gpt-5-codex",
        "permission_mode": "default",
        "prompt": "Explain this module.",
    });
    let output = run_prompt_hook(
        &checkout.home,
        &checkout.repo,
        &api_url,
        &input,
        &[],
        Duration::from_secs(8),
    );
    let output = output.expect("the Codex prompt hook ends with a FIFO for HEAD");
    assert!(output.status.success());
    let body = prompt_body(&bodies);
    assert!(body.get("git_branch").is_none(), "{body:#}");
}

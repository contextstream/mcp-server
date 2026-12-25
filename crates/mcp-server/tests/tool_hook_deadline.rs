//! The tool-call hook (`PreToolUse`) answers within its own deadline,
//! whatever it is waiting for.
//!
//! Claude Code and Cursor stop a hook that runs ahead of a tool call at 5 s
//! (the limit setup writes), and Claude Code shows the person an error with
//! that call. The hook waits for other hooks' locks, for the disk and for
//! the API; a call on the disk is bounded by nothing. Past its deadline
//! (`CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS`, 3 s unless set) the hook
//! answers with what it had (the editor's plain allow when it had nothing
//! more), exits 0, and ends. Clients that give the hook no time limit
//! (Windsurf, Cline, Roo, Kilo) and Codex keep the hook as released.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BUDGET_ENV: &str = "CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS";

/// An API that answers every request at once with an empty success.
fn quick_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let body = json!({ "data": {} }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// What one run of the hook left: what it printed on each stream, its exit
/// code (`None`: it was still running when the test gave up and killed it),
/// and how long it ran until it ended and let go of its output.
struct Ran {
    stdout: String,
    stderr: String,
    exit: Option<i32>,
    took: Duration,
}

impl Ran {
    /// What the hook printed, as the one JSON value the editor reads.
    fn answer(&self) -> Value {
        serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|error| panic!("not one JSON answer ({error}): {:?}", self.stdout))
    }
}

/// Run `contextstream-mcp hook pre-tool-use` with `input` in the folder
/// `cwd`, under `home`. A hook still running after `give_up` is killed.
fn tool_hook(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    input: &Value,
    give_up: Duration,
) -> Ran {
    tool_hook_with_args(
        &["hook", "pre-tool-use"],
        home,
        cwd,
        api_url,
        env,
        input,
        give_up,
    )
}

/// [`tool_hook`] with the command's arguments `args`.
fn tool_hook_with_args(
    args: &[&str],
    home: &Path,
    cwd: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    input: &Value,
    give_up: Duration,
) -> Ran {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let exit = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        if started.elapsed() > give_up {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = stdout.join().unwrap();
    let stderr = stderr.join().unwrap();
    Ran {
        stdout,
        stderr,
        exit,
        took: started.elapsed(),
    }
}

/// A folder to work in under `home`, with one source file.
fn work_folder(home: &Path) -> PathBuf {
    let cwd = home.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("lib.rs"), "pub fn ready() {}\n").unwrap();
    cwd
}

/// Make `path` a FIFO no one writes: opening it blocks in a call no timeout
/// cuts, as a state file on a stalled disk does.
fn stalled_file(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let fifo = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
}

/// Claude Code about to read `lib.rs` in `cwd`.
fn claude_read(cwd: &Path, session: &str) -> Value {
    json!({
        "session_id": session,
        "hook_event_name": "PreToolUse",
        "cwd": cwd,
        "tool_name": "Read",
        "tool_input": { "file_path": cwd.join("lib.rs") },
    })
}

/// Cursor about to read `lib.rs` in `cwd`.
fn cursor_read(cwd: &Path, session: &str) -> Value {
    json!({
        "hook_event_name": "preToolUse",
        "conversation_id": session,
        "workspace_roots": [cwd],
        "tool_name": "Read",
        "tool_input": { "file_path": cwd.join("lib.rs") },
    })
}

/// The disk does not answer: the hook's own thread is inside a call no
/// timeout of its runtime can cut (here the open of the prompt state, a FIFO
/// no one writes). Before its deadline the hook waited until the client
/// killed it at 5 s. Now the deadline answers with the editor's plain allow,
/// and the process ends and lets go of its output.
#[test]
fn a_tool_hook_stuck_on_the_disk_answers_and_ends_by_its_deadline() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    stalled_file(&home.path().join(".contextstream/prompt-state.json"));
    let api_url = quick_api();
    for (client, input, allow) in [
        ("Claude Code", claude_read(&cwd, "stuck-session"), json!({})),
        (
            "Cursor",
            cursor_read(&cwd, "stuck-session"),
            json!({ "permission": "allow" }),
        ),
    ] {
        let ran = tool_hook(
            home.path(),
            &cwd,
            &api_url,
            &[(BUDGET_ENV, "800")],
            &input,
            Duration::from_secs(8),
        );
        assert_eq!(
            ran.exit,
            Some(0),
            "{client}'s tool hook had not ended after {:?}",
            ran.took
        );
        assert!(
            ran.took < Duration::from_millis(1_800),
            "{client}'s tool hook took {:?}",
            ran.took
        );
        assert_eq!(ran.answer(), allow, "{client}");
        assert_eq!(ran.stderr, "", "{client}");
    }
}

/// Unless the variable is set, the deadline is 3 s: past the hook's usual
/// time, and short of the 5 s Claude Code and Cursor give it, with time left
/// for the records of what it printed.
#[test]
fn a_tool_hook_without_its_variable_keeps_a_deadline_of_three_seconds() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    stalled_file(&home.path().join(".contextstream/prompt-state.json"));
    let api_url = quick_api();
    let ran = tool_hook(
        home.path(),
        &cwd,
        &api_url,
        &[],
        &claude_read(&cwd, "default-session"),
        Duration::from_secs(8),
    );
    assert_eq!(ran.exit, Some(0), "not ended after {:?}", ran.took);
    assert!(
        ran.took >= Duration::from_millis(2_950) && ran.took < Duration::from_millis(4_500),
        "took {:?}",
        ran.took
    );
    assert_eq!(ran.answer(), json!({}));
}

/// Setup gives the tool-call hook no time limit in Windsurf, Cline, Roo and
/// Kilo, and Codex runs the hook its own way: a deadline there would only
/// cost a slow call its answer. Stuck on the disk, they wait as released.
#[test]
fn only_the_clients_that_stop_the_tool_hook_get_its_deadline() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    stalled_file(&home.path().join(".contextstream/prompt-state.json"));
    let api_url = quick_api();
    let cline = json!({
        "hookName": "PreToolUse",
        "workspaceRoots": [cwd],
        "taskId": "cline-task",
        "toolName": "read_file",
        "toolParameters": { "path": "lib.rs" },
    });
    let windsurf = json!({
        "agent_action_name": "pre_mcp_tool_use",
        "trajectory_id": "windsurf-trajectory",
        "tool_info": {
            "mcp_server_name": "github",
            "mcp_tool_name": "list_issues",
            "mcp_tool_arguments": {},
        },
    });
    let mut codex = claude_read(&cwd, "codex-session");
    codex["turn_id"] = json!("turn-1");
    codex["model"] = json!("gpt-5-codex");
    for (client, input) in [("Cline", cline), ("Windsurf", windsurf), ("Codex", codex)] {
        let ran = tool_hook(
            home.path(),
            &cwd,
            &api_url,
            &[(BUDGET_ENV, "500")],
            &input,
            Duration::from_millis(2_000),
        );
        assert_eq!(
            ran.exit, None,
            "{client}'s tool hook ended by a deadline it has no use for: {:?} {:?}",
            ran.stdout, ran.stderr
        );
    }
}

// ----------------------------------------------------------------------------
// Verification gates: a block is never turned into an allow.
// ----------------------------------------------------------------------------

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";

/// How the fake API answers the gate's receipt check.
#[derive(Clone, Copy)]
enum Receipts {
    /// The tree has no passing receipt; the answer comes after this long.
    MissingAfter(Duration),
    /// Neither the policy nor the receipt check is ever answered.
    Silent,
    /// The receipt check fails at once (a server error).
    Failing,
}

/// An API whose workspace requires a verified tree before a push, and whose
/// receipt check answers as `receipts` says. Everything else is answered at
/// once with an empty success.
fn gate_api(receipts: Receipts) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or_default();
                let gate_call = path.contains("/gate-policy") || path.contains("/receipts/check");
                let body = match receipts {
                    Receipts::Silent if gate_call => {
                        std::thread::sleep(Duration::from_secs(60));
                        return;
                    }
                    _ if path.contains("/gate-policy") => json!({"success": true, "data": {
                        "workspace_id": WORKSPACE_ID,
                        "project_id": PROJECT_ID,
                        "inherited": false,
                        "policy": {
                            "require_verified_tree_before_push": true,
                            "require_verified_tree_before_pr": true,
                            "require_verified_tree_before_complete": false,
                            "required_command_families": ["cargo test"],
                            "receipt_ttl_secs": 3600,
                        },
                    }}),
                    Receipts::MissingAfter(delay) if path.contains("/receipts/check") => {
                        std::thread::sleep(delay);
                        json!({"success": true, "data": {
                            "allowed": false,
                            "gate": "push",
                            "gate_enabled": true,
                            "workspace_id": WORKSPACE_ID,
                            "project_id": PROJECT_ID,
                            "target_tree": "0123456789abcdef0123456789abcdef01234567",
                            "ttl_secs": 3600,
                            "missing_command_families": ["cargo test"],
                            "required_command_families": ["cargo test"],
                        }})
                    }
                    Receipts::Failing if path.contains("/receipts/check") => {
                        let body = json!({ "success": false }).to_string();
                        let _ = write!(
                            stream,
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        return;
                    }
                    _ => json!({ "data": {} }),
                }
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// Run git in `repo` with no user or system configuration.
fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// A committed checkout under `home` bound to the workspace's project, as
/// `connect` leaves one. Its canonical root.
fn bound_checkout(home: &Path) -> PathBuf {
    let repo = home.join("repo");
    std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("lib.rs"), "pub fn ready() {}\n").unwrap();
    git(&repo, &["add", "lib.rs"]);
    git(&repo, &["commit", "-qm", "init"]);
    let marker = repo.join(".git").join("contextstream");
    std::fs::create_dir_all(&marker).unwrap();
    let fingerprint = "git-common-dir-v1:55555555-5555-4555-8555-555555555555";
    std::fs::write(marker.join("repository-id"), fingerprint).unwrap();
    let root = std::fs::canonicalize(&repo).unwrap();
    std::fs::write(
        repo.join(".contextstream/config.json"),
        json!({
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
            "checkout_root": root,
            "repository_fingerprint": fingerprint,
        })
        .to_string(),
    )
    .unwrap();
    root
}

/// Claude Code about to push from `cwd`.
fn claude_push(cwd: &Path) -> Value {
    json!({
        "session_id": "gate-session",
        "hook_event_name": "PreToolUse",
        "cwd": cwd,
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin main" },
    })
}

/// Cursor about to push from `cwd`.
fn cursor_push(cwd: &Path) -> Value {
    json!({
        "hook_event_name": "beforeShellExecution",
        "conversation_id": "gate-session",
        "workspace_roots": [cwd],
        "cwd": cwd,
        "command": "git push origin main",
    })
}

/// Whether the answer `ran` printed is the editor's deny with the gate's
/// message.
fn denied_by_the_gate(client: &str, ran: &Ran) -> bool {
    let answer = ran.answer();
    let (decision, message) = match client {
        "Cursor" => (&answer["permission"], &answer["agent_message"]),
        _ => (
            &answer["hookSpecificOutput"]["permissionDecision"],
            &answer["hookSpecificOutput"]["permissionDecisionReason"],
        ),
    };
    decision == "deny"
        && message
            .as_str()
            .is_some_and(|message| message.contains("Verification gate blocked (push)"))
}

/// The verification gate decides to block a push just before the hook's
/// deadline, and after it: either way the hook prints the gate's block. A
/// call that names a gate gets its deadline only once the gate has let it
/// through, so the deadline never answers allow for a call the gate blocks.
#[test]
fn a_block_the_gate_decides_near_or_past_the_deadline_is_the_answer() {
    for (when, delay) in [
        ("just before", Duration::from_millis(600)),
        ("past", Duration::from_millis(1_400)),
    ] {
        let home = tempfile::tempdir().unwrap();
        let repo = bound_checkout(home.path());
        let api_url = gate_api(Receipts::MissingAfter(delay));
        for (client, input) in [
            ("Claude Code", claude_push(&repo)),
            ("Cursor", cursor_push(&repo)),
        ] {
            let ran = tool_hook(
                home.path(),
                &repo,
                &api_url,
                &[(BUDGET_ENV, "800")],
                &input,
                Duration::from_secs(8),
            );
            assert_eq!(ran.exit, Some(0), "{client}: {:?}", ran.stderr);
            assert!(
                denied_by_the_gate(client, &ran),
                "{client}: the gate decided its block {when} the deadline, and the hook answered {:?} after {:?}",
                ran.stdout,
                ran.took
            );
        }
    }
}

/// The gate's API never answers. The hook does not answer for the gate at
/// its deadline: the gate gives up at its own limit (2.5 s) and lets the
/// call through, as it does whenever it cannot reach the API, and the hook
/// then answers allow at once, well inside the client's 5 s.
#[test]
fn a_gate_that_cannot_decide_lets_the_call_through_at_its_own_limit() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    let api_url = gate_api(Receipts::Silent);
    for (client, input, allow) in [
        ("Claude Code", claude_push(&repo), json!({})),
        (
            "Cursor",
            cursor_push(&repo),
            json!({ "permission": "allow" }),
        ),
    ] {
        let ran = tool_hook(
            home.path(),
            &repo,
            &api_url,
            &[(BUDGET_ENV, "800")],
            &input,
            Duration::from_secs(8),
        );
        assert_eq!(ran.exit, Some(0), "{client}: {:?}", ran.stderr);
        assert_eq!(ran.answer(), allow, "{client}");
        assert!(
            ran.took >= Duration::from_millis(2_400) && ran.took < Duration::from_millis(4_000),
            "{client}: took {:?}",
            ran.took
        );
    }
}

/// Make `git status` take `delay` in the hook's processes: a `git` first on
/// the `PATH` the hook gets (in `dir`) that waits that long before it runs
/// the real one, as on a slow disk. Every other git command runs at once.
/// The `PATH` to give the hook.
fn slow_git_status(dir: &Path, delay: Duration) -> String {
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
    assert!(!real.is_empty(), "no git on PATH");
    std::fs::create_dir_all(dir).unwrap();
    let wrapper = dir.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" status \"*) sleep {:.3} ;; esac\nexec '{real}' \"$@\"\n",
            delay.as_secs_f64()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// The verification gate decides a push from the checkout's tree, which it
/// reads with git on this machine, and asks the API about it. Here the API
/// answers at once (no passing receipt: the gate blocks), and the disk is
/// slow: `git status` takes 2.1 s, and the gate runs it twice in a row (the
/// checkout has an untracked file, its `.contextstream/config.json`), so the
/// gate's block is decided about 4.3 s after the hook started, inside the
/// client's 5 s. 1.0.166 prints that block. The hook must not let the push
/// through: the gate's own block, or, if it cannot wait that long, the block
/// that says the gate could not be checked (as for any rule whose reads on
/// this machine do not answer). 04b2478c's limit on the gate's API wait cut
/// the git reads as well, and the hook answered the plain allow.
#[test]
fn review5_a_push_whose_gate_reads_the_checkout_slowly_is_never_let_through() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    let api_url = gate_api(Receipts::MissingAfter(Duration::ZERO));
    let path = slow_git_status(&home.path().join("slow-git"), Duration::from_millis(2_100));
    let mut failures = Vec::new();
    for (client, input) in [
        ("Claude Code", claude_push(&repo)),
        ("Cursor", cursor_push(&repo)),
    ] {
        let ran = tool_hook(
            home.path(),
            &repo,
            &api_url,
            &[("PATH", path.as_str())],
            &input,
            Duration::from_secs(8),
        );
        let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap_or(Value::Null);
        let denied = match client {
            "Cursor" => answer["permission"] == "deny",
            _ => answer["hookSpecificOutput"]["permissionDecision"] == "deny",
        };
        if ran.exit != Some(0) || ran.took >= Duration::from_secs(5) || !denied {
            failures.push(format!(
                "{client}: the gate blocks this push, and the hook answered {:?} (exit {:?}) after {:?}",
                ran.stdout.trim(),
                ran.exit,
                ran.took
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The gate's reads of the checkout end in time to ask the API about the
/// tree (`git status` takes 1.5 s, twice: about 3 s), but the API answers
/// the receipt check only 1.5 s later, past the latest the hook can wait
/// (4 s after its start on Linux). 1.0.166 prints the gate's block then, at
/// about 4.5 s. The hook cannot wait for it, and must not guess that the
/// answer would have let the push through: it blocks with "could not check
/// this call against your workspace's verification gate", before the
/// client's 5 s. An API that does not answer within the gate's own limit
/// (2.5 s), or fails, still lets the push through, as released
/// (`a_gate_that_cannot_decide_lets_the_call_through_at_its_own_limit`,
/// `a_push_whose_receipt_check_fails_after_slow_reads_is_let_through`).
#[test]
fn a_push_whose_receipt_check_is_still_open_at_the_hooks_limit_is_not_let_through() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    let api_url = gate_api(Receipts::MissingAfter(Duration::from_millis(1_500)));
    let path = slow_git_status(&home.path().join("slow-git"), Duration::from_millis(1_500));
    let mut failures = Vec::new();
    for (client, input) in [
        ("Claude Code", claude_push(&repo)),
        ("Cursor", cursor_push(&repo)),
    ] {
        let ran = tool_hook(
            home.path(),
            &repo,
            &api_url,
            &[("PATH", path.as_str())],
            &input,
            Duration::from_secs(8),
        );
        let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap_or(Value::Null);
        let (decision, message) = match client {
            "Cursor" => (&answer["permission"], &answer["agent_message"]),
            _ => (
                &answer["hookSpecificOutput"]["permissionDecision"],
                &answer["hookSpecificOutput"]["permissionDecisionReason"],
            ),
        };
        let says_why = message.as_str().is_some_and(|message| {
            message.contains("Verification gate blocked (push)")
                || message.contains(
                    "could not check this call against your workspace's verification gate",
                )
        });
        if ran.exit != Some(0)
            || ran.took >= Duration::from_secs(5)
            || decision != "deny"
            || !says_why
        {
            failures.push(format!(
                "{client}: the gate blocks this push once its API answers, and the hook answered {:?} (exit {:?}) after {:?}",
                ran.stdout.trim(),
                ran.exit,
                ran.took
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The gate's reads of the checkout are slow (`git status` takes 1.2 s,
/// twice), and its API then fails the receipt check (a server error): the
/// gate lets the push through, as it does whenever its API fails, and as
/// 1.0.166 does. Only the hook's own limit passing before the API answers
/// is a block.
#[test]
fn a_push_whose_receipt_check_fails_after_slow_reads_is_let_through() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    let api_url = gate_api(Receipts::Failing);
    let path = slow_git_status(&home.path().join("slow-git"), Duration::from_millis(1_200));
    for (client, input, allow) in [
        ("Claude Code", claude_push(&repo), json!({})),
        (
            "Cursor",
            cursor_push(&repo),
            json!({ "permission": "allow" }),
        ),
    ] {
        let ran = tool_hook(
            home.path(),
            &repo,
            &api_url,
            &[("PATH", path.as_str())],
            &input,
            Duration::from_secs(8),
        );
        assert_eq!(ran.exit, Some(0), "{client}: {:?}", ran.stderr);
        assert_eq!(ran.answer(), allow, "{client} after {:?}", ran.took);
        assert!(
            ran.took < Duration::from_secs(5),
            "{client}: took {:?}",
            ran.took
        );
    }
}

/// The tool hook's command as setup writes it where remote checks are set
/// up (`--remote-checks` before the ownership marker).
const MARKED_FOR_REMOTE_CHECKS: [&str; 4] = [
    "hook",
    "pre-tool-use",
    "--remote-checks",
    "--contextstream-managed-hook=v1",
];

/// A push from an install marked for remote checks, whose gate's API does
/// not answer: the gate gives up at its own limit (2.5 s) and lets the push
/// through, as on an unmarked install
/// (`a_gate_that_cannot_decide_lets_the_call_through_at_its_own_limit`).
/// The routing then decides in a moment on a healthy disk (no tool takes the
/// line), and the hook answers the allow, as 1.0.165 and 1.0.166 do. The
/// deadline's hold for the routing is counted from the hook's start (twice
/// the budget: 1.6 s here), not from when the routing starts to read: it is
/// over when the gate lets the line through, and the deadline at once
/// prints "could not check whether this command goes to one of your remote
/// checks" for a disk that answers in milliseconds.
#[test]
fn review5_a_marked_push_whose_gate_api_is_slow_is_not_blocked_for_the_routing() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    let api_url = gate_api(Receipts::Silent);
    let ran = tool_hook_with_args(
        &MARKED_FOR_REMOTE_CHECKS,
        home.path(),
        &repo,
        &api_url,
        &[(BUDGET_ENV, "800")],
        &claude_push(&repo),
        Duration::from_secs(8),
    );
    assert_eq!(ran.exit, Some(0), "{:?}", ran.stderr);
    assert_eq!(
        ran.answer(),
        json!({}),
        "the routing had no time to read after the gate let the push through ({:?})",
        ran.took
    );
    assert!(
        ran.took < Duration::from_millis(4_000),
        "took {:?}",
        ran.took
    );
}

/// An API whose account has no team, said after `delay`.
fn personal_account_api(delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or_default();
                let body = if path.contains("/auth/me") {
                    std::thread::sleep(delay);
                    let account = json!({
                        "id": "44444444-4444-4444-8444-444444444444",
                        "account_context": {
                            "user_id": "44444444-4444-4444-8444-444444444444",
                            "account_type": "personal",
                            "has_team_membership": false,
                        },
                    });
                    let mut body = account.clone();
                    body["success"] = json!(true);
                    body["data"] = account;
                    body
                } else {
                    json!({ "data": {} })
                }
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// The team memory guard learns past the hook's deadline that the account
/// has no team: the hook prints its block, not the deadline's allow.
#[test]
fn a_team_memory_block_decided_past_the_deadline_is_the_answer() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    let api_url = personal_account_api(Duration::from_millis(1_400));
    let input = json!({
        "session_id": "team-session",
        "hook_event_name": "PreToolUse",
        "cwd": repo,
        "tool_name": "mcp__contextstream__memory",
        "tool_input": { "action": "team_decisions" },
    });
    let ran = tool_hook(
        home.path(),
        &repo,
        &api_url,
        &[(BUDGET_ENV, "800")],
        &input,
        Duration::from_secs(8),
    );
    assert_eq!(ran.exit, Some(0), "{:?}", ran.stderr);
    let answer = ran.answer();
    assert_eq!(
        answer["hookSpecificOutput"]["permissionDecision"], "deny",
        "after {:?}: {answer}",
        ran.took
    );
    assert!(
        answer["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .is_some_and(|reason| reason.contains("Team memory action blocked")),
        "{answer}"
    );
}

/// The team memory guard asks the API whether the account has a team, and
/// the API says it has none only 4.7 s after it was asked: past the latest
/// the hook can wait for it (4.4 s after its start on Linux), inside the
/// client's 5 s. 1.0.166 prints the guard's block then (measured with
/// 1.0.166 on Linux: "Team memory action blocked" after 4.71 s). As for the
/// verification gate
/// (`a_push_whose_receipt_check_is_still_open_at_the_hooks_limit_is_not_let_through`),
/// the hook cannot wait for the answer and must not guess that it would
/// have let the action through: the guard's block, or "could not check
/// whether this account may use team memory", before the client's 5 s.
#[test]
fn a_team_memory_action_whose_api_is_still_open_at_the_hooks_limit_is_not_let_through() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    let api_url = personal_account_api(Duration::from_millis(4_700));
    let input = json!({
        "session_id": "team-session",
        "hook_event_name": "PreToolUse",
        "cwd": repo,
        "tool_name": "mcp__contextstream__memory",
        "tool_input": { "action": "team_decisions" },
    });
    let ran = tool_hook(
        home.path(),
        &repo,
        &api_url,
        &[],
        &input,
        Duration::from_secs(8),
    );
    let answer: Value = serde_json::from_str(ran.stdout.trim()).unwrap_or(Value::Null);
    let says_why = answer["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .is_some_and(|reason| {
            reason.contains("Team memory action blocked")
                || reason.contains("could not check whether this account may use team memory")
        });
    assert!(
        ran.exit == Some(0)
            && ran.took < Duration::from_secs(5)
            && answer["hookSpecificOutput"]["permissionDecision"] == "deny"
            && says_why,
        "the guard blocks this action once its API answers, and the hook answered {:?} (exit {:?}) after {:?}",
        ran.stdout.trim(),
        ran.exit,
        ran.took
    );
}

// ----------------------------------------------------------------------------
// Nothing is recorded as shown, told, claimed or consumed before it is
// printed.
// ----------------------------------------------------------------------------

/// A pipe that is full and that nobody reads: a write to it blocks until
/// the reader takes something, which here it never does. Its read end, kept
/// open so that the write blocks rather than fails, and its write end.
fn full_pipe() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors pipe() writes.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: pipe() just opened both, and nothing else owns them.
    let (read, write) = unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    };
    // SAFETY: plain fcntl/write calls on a descriptor this function owns.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
        let chunk = [b'x'; 4096];
        while libc::write(fds[1], chunk.as_ptr().cast(), chunk.len()) > 0 {}
        while libc::write(fds[1], chunk.as_ptr().cast(), 1) > 0 {}
        libc::fcntl(fds[1], libc::F_SETFL, flags);
    }
    (read, write)
}

/// Run the hook as [`tool_hook`] does, with a stdout it can never finish
/// writing to (a [`full_pipe`]): its answer is not printed, as when the
/// client stops the hook, or it crashes, between its decision and its
/// answer. Whatever the hook records before its print is recorded; nothing
/// after it is. A hook still running after 4 s is killed.
fn cut_before_print(home: &Path, cwd: &Path, api_url: &str, input: &Value) {
    cut_before_print_with(home, cwd, api_url, &[], input);
}

/// [`cut_before_print`] with more of the hook's settings.
fn cut_before_print_with(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    input: &Value,
) {
    let (read_end, write_end) = full_pipe();
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(["hook", "pre-tool-use"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .env(BUDGET_ENV, "800")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(write_end))
        .stderr(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(4) {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(read_end);
}

/// The hook run as [`tool_hook`] does, with a budget of 0.8 s.
fn answered(home: &Path, cwd: &Path, api_url: &str, input: &Value) -> Ran {
    answered_with(home, cwd, api_url, &[(BUDGET_ENV, "800")], input)
}

fn answered_with(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    input: &Value,
) -> Ran {
    let ran = tool_hook(home, cwd, api_url, env, input, Duration::from_secs(8));
    assert_eq!(ran.exit, Some(0), "{:?}", ran.stderr);
    ran
}

fn write_json(path: &Path, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

/// Claude Code about to call `tool` with `tool_input` in `cwd`.
fn claude_call(cwd: &Path, session: &str, tool: &str, tool_input: Value) -> Value {
    json!({
        "session_id": session,
        "hook_event_name": "PreToolUse",
        "cwd": cwd,
        "tool_name": tool,
        "tool_input": tool_input,
    })
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// `~/.contextstream/prompt-state.json` with the folder `cwd`'s entry.
fn prompt_state(home: &Path, cwd: &Path, entry: Value) {
    let mut entry = entry;
    entry["updated_at"] = json!(chrono::Utc::now().to_rfc3339());
    if entry.get("require_context").is_none() {
        entry["require_context"] = json!(false);
    }
    write_json(
        &home.join(".contextstream/prompt-state.json"),
        &json!({ "workspaces": { cwd.to_str().unwrap(): entry } }),
    );
}

/// The folder `cwd` recorded as indexed on this machine.
fn indexed(home: &Path, cwd: &Path) {
    write_json(
        &home.join(".contextstream/indexed-projects.json"),
        &json!({ "projects": { cwd.to_str().unwrap(): {
            "indexed_at": chrono::Utc::now().to_rfc3339(),
        } } }),
    );
}

/// The session state file the mid-run notices keep for the host session
/// `session` under `home`.
fn mid_run_state(home: &Path, session: &str) -> PathBuf {
    use sha2::Digest;
    let key = hex::encode(sha2::Sha256::digest(
        format!("session:{session}").as_bytes(),
    ));
    home.join(".contextstream")
        .join("mid-run-notices")
        .join(format!("{key}.json"))
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// A coordination notice a background poll left for the session's next
/// hook. The hook took it out of the session's state before it printed its
/// answer: an answer that is never printed (the client stops the hook, it
/// crashes) lost the notice for good. A notice the hook takes is now only
/// lent to it until its answer is printed; one whose hook ended without
/// printing goes to a later call.
#[test]
fn a_notice_the_hook_did_not_print_is_shown_with_a_later_call() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    let notice = "[COORDINATION] (high) from cc-qa: Rebase onto main before you push.";
    write_json(
        &mid_run_state(home.path(), "notice-session"),
        &json!({
            "last_poll_unix_ms": now_unix_ms(),
            "checked_in_summary": true,
            "pending": [notice],
            "updated_at": chrono::Utc::now().to_rfc3339(),
        }),
    );
    let api_url = quick_api();
    let call = claude_read(&cwd, "notice-session");
    cut_before_print(home.path(), &cwd, &api_url, &call);
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert!(
        ran.stdout.contains("Rebase onto main before you push."),
        "the notice the first hook never printed is gone: {:?}",
        ran.stdout
    );
    // Shown once: the call after that one has nothing to show.
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(ran.answer(), json!({}));
}

/// The disk stalls after the hook took a notice to show: the deadline's
/// answer carries the notice, and counts it as shown once printed.
#[test]
fn a_notice_the_deadline_answers_with_is_shown_once() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    let notice = "[COORDINATION] (high) from cc-qa: Rebase onto main before you push.";
    write_json(
        &mid_run_state(home.path(), "stalled-notice-session"),
        &json!({
            "last_poll_unix_ms": now_unix_ms(),
            "checked_in_summary": true,
            "pending": [notice],
            "updated_at": chrono::Utc::now().to_rfc3339(),
        }),
    );
    stalled_file(&home.path().join(".contextstream/prompt-state.json"));
    let api_url = quick_api();
    let call = claude_read(&cwd, "stalled-notice-session");
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert!(
        ran.stdout.contains("Rebase onto main before you push."),
        "the deadline answered {:?} after {:?}",
        ran.stdout,
        ran.took
    );
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(ran.answer(), json!({}), "shown twice");
}

/// Make `path` a file on a disk that is slow once: its first read waits
/// until `answers_after` has passed and then reads `content`; every read
/// after it finds `content` at once. (A FIFO, with a plain file put in its
/// place just before the first read is answered.)
fn slow_once(path: &Path, answers_after: Duration, content: Vec<u8>) {
    use std::os::unix::fs::OpenOptionsExt;
    stalled_file(path);
    let plain = path.with_file_name(format!(
        "{}.slow-once",
        path.file_name().unwrap().to_string_lossy()
    ));
    std::fs::write(&plain, &content).unwrap();
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        std::thread::sleep(answers_after);
        let until = Instant::now() + Duration::from_secs(6);
        while Instant::now() < until {
            if let Ok(mut writer) = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
            {
                let _ = std::fs::rename(&plain, &path);
                let _ = writer.write_all(&content);
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

/// Review 3's S1: the deadline printed its answer (a notice), and its
/// record of that print waits for the notice state's lock (another hook
/// holds it until 1.15 s). The hook's own thread gets past the disk at
/// 0.9 s, finds the answer taken, and returned: the process ended from
/// `main`, cutting the deadline's record, and the notice, printed once, was
/// shown again with the next call. The hook's thread now waits for the
/// deadline to end the process, by its end (1.3 s) at the latest.
#[test]
fn a_hook_that_finds_its_answer_taken_by_the_deadline_lets_the_deadline_finish() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    let notice = "[COORDINATION] (high) from cc-qa: Rebase onto main before you push.";
    let state = mid_run_state(home.path(), "cut-record-session");
    write_json(
        &state,
        &json!({
            "last_poll_unix_ms": now_unix_ms(),
            "checked_in_summary": true,
            "pending": [notice],
            "updated_at": chrono::Utc::now().to_rfc3339(),
        }),
    );
    let started = Instant::now();
    // The disk, read after the notice is taken, answers past the deadline.
    slow_once(
        &home.path().join(".contextstream/prompt-state.json"),
        Duration::from_millis(900),
        json!({ "workspaces": {} }).to_string().into_bytes(),
    );
    // Another hook takes the notice state's lock once the notice is lent
    // to this one, and keeps it until 1.15 s.
    let holder = {
        let state = state.clone();
        std::thread::spawn(move || {
            use std::os::fd::AsRawFd;
            while Instant::now() < started + Duration::from_secs(3) {
                let lent = std::fs::read(&state)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .is_some_and(|state| {
                        state["lent"]
                            .as_array()
                            .is_some_and(|lent| !lent.is_empty())
                    });
                if lent {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(state.with_extension("lock"))
                .unwrap();
            // SAFETY: flock on a descriptor this thread owns.
            assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
            std::thread::sleep(
                (started + Duration::from_millis(1_150)).saturating_duration_since(Instant::now()),
            );
            drop(lock);
        })
    };
    let api_url = quick_api();
    let call = claude_read(&cwd, "cut-record-session");
    let ran = answered(home.path(), &cwd, &api_url, &call);
    holder.join().unwrap();
    assert!(
        ran.stdout.contains("Rebase onto main before you push."),
        "the deadline answered {:?} after {:?}",
        ran.stdout,
        ran.took
    );
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(
        ran.answer(),
        json!({}),
        "shown twice: the deadline's record of its print was cut when the hook's own thread ended the process"
    );
}

/// Review 3's nit: the deadline's allow records that a call which changes
/// state went on, as the hook's own allow does (the prompt state's
/// `last_state_change_at`, which tells later hooks that the context is no
/// longer fresh), and that record had no test. The disk stalls after the
/// hook has started (the active subagents, a FIFO no one writes) on an
/// edit, in both clients: the deadline's allow records the change.
#[test]
fn the_deadlines_allow_records_that_a_call_changed_state() {
    for (client, cursor) in [("Claude Code", false), ("Cursor", true)] {
        let home = tempfile::tempdir().unwrap();
        let cwd = work_folder(home.path());
        stalled_file(&home.path().join(".contextstream/active-subagents.json"));
        let api_url = quick_api();
        let edit = json!({
            "file_path": cwd.join("lib.rs"),
            "old_string": "pub fn ready() {}",
            "new_string": "pub fn ready() -> bool { true }",
        });
        let call = if cursor {
            cursor_call(&cwd, "changed-session", "Edit", edit)
        } else {
            claude_call(&cwd, "changed-session", "Edit", edit)
        };
        let ran = answered(home.path(), &cwd, &api_url, &call);
        let allow = if cursor {
            json!({ "permission": "allow" })
        } else {
            json!({})
        };
        assert_eq!(ran.answer(), allow, "{client} after {:?}", ran.took);
        // No prompt state at all is no record either.
        let state: Value = std::fs::read(home.path().join(".contextstream/prompt-state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        assert!(
            state["workspaces"][cwd.to_str().unwrap()]["last_state_change_at"].is_string(),
            "{client}: the deadline's allow of an edit did not record the change: {state}"
        );
    }
}

/// The prompt asked for a `context(...)` call first. A call of another MCP
/// tool goes on with a one-time tip, and clears the requirement. Both were
/// recorded before the answer was printed: an answer never printed left the
/// tip told and the requirement gone, so the agent never heard it.
#[test]
fn a_context_tip_the_hook_did_not_print_is_still_owed() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    prompt_state(home.path(), &cwd, json!({ "require_context": true }));
    let api_url = quick_api();
    let call = claude_call(
        &cwd,
        "tip-session",
        "mcp__github__list_issues",
        json!({ "repo": "acme/api" }),
    );
    cut_before_print(home.path(), &cwd, &api_url, &call);
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert!(
        ran.stdout.contains("Tip: call"),
        "the tip the first hook never printed is not told: {:?}",
        ran.stdout
    );
    let state = read_json(&home.path().join(".contextstream/prompt-state.json"));
    assert_eq!(
        state["workspaces"][cwd.to_str().unwrap()]["require_context"],
        json!(false),
        "the call that told the tip left the requirement up"
    );
    // The next prompt asks for context(...) again: the tip, told once this
    // session, is not told again.
    prompt_state(home.path(), &cwd, json!({ "require_context": true }));
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(ran.answer(), json!({}), "the tip was told twice");
}

/// The `context(...)` call itself clears the requirement, once the answer
/// that lets it go on is printed.
#[test]
fn the_context_requirement_is_cleared_once_the_context_call_is_let_through() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    prompt_state(home.path(), &cwd, json!({ "require_context": true }));
    let api_url = quick_api();
    let state = home.path().join(".contextstream/prompt-state.json");
    let required =
        || read_json(&state)["workspaces"][cwd.to_str().unwrap()]["require_context"].clone();
    let call = claude_call(
        &cwd,
        "context-session",
        "mcp__contextstream__context",
        json!({ "user_message": "Explain this module.", "session_id": "s-1" }),
    );
    cut_before_print(home.path(), &cwd, &api_url, &call);
    assert_eq!(
        required(),
        json!(true),
        "cleared by an answer never printed"
    );
    answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(required(), json!(false));
}

/// The disk stalls after the hook let the `context(...)` call through (here
/// the working sets, read for the call's scope, are a FIFO no one writes):
/// the deadline's allow clears the requirement as the hook's own would.
#[test]
fn the_deadlines_allow_of_the_context_call_clears_the_requirement() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    prompt_state(home.path(), &repo, json!({ "require_context": true }));
    stalled_file(&home.path().join(".contextstream/working-sets.json"));
    let api_url = quick_api();
    let call = claude_call(
        &repo,
        "stalled-context-session",
        "mcp__contextstream__context",
        json!({
            "user_message": "Explain this module.",
            "session_id": "s-1",
            "project_id": PROJECT_ID,
        }),
    );
    let ran = answered(home.path(), &repo, &api_url, &call);
    assert_eq!(ran.answer(), json!({}));
    // The deadline (0.8 s) counts from the process's start, a little before
    // the hook's `spawn` returns here; an answer that did not stall comes in
    // tens of milliseconds.
    assert!(
        ran.took >= Duration::from_millis(700),
        "the hook did not stall: {:?}",
        ran.took
    );
    let state = read_json(&home.path().join(".contextstream/prompt-state.json"));
    assert_eq!(
        state["workspaces"][repo.to_str().unwrap()]["require_context"],
        json!(false)
    );
}

/// A reminder shown at most once per session (before a skill is shared)
/// was claimed before the answer was printed: an answer never printed used
/// it up unseen.
#[test]
fn a_once_per_session_reminder_the_hook_did_not_print_is_shown_with_a_later_call() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    let api_url = quick_api();
    let call = claude_call(
        &cwd,
        "share-session",
        "mcp__contextstream__skill",
        json!({ "action": "share", "skill_id": "deploy-checklist", "scope": "team" }),
    );
    cut_before_print(home.path(), &cwd, &api_url, &call);
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert!(
        ran.stdout.contains("Team skill sharing reminder"),
        "the reminder the first hook never printed is used up: {:?}",
        ran.stdout
    );
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(ran.answer(), json!({}), "shown twice in a session");
}

/// An edit of `lib.rs` in `repo`, in the session `session`.
fn edit_of_lib(repo: &Path, session: &str) -> Value {
    claude_call(
        repo,
        session,
        "Edit",
        json!({
            "file_path": repo.join("lib.rs"),
            "old_string": "pub fn ready() {}",
            "new_string": "pub fn ready() -> bool { true }",
        }),
    )
}

const LOOK_UP_LIMIT_ENV: &str = "CONTEXTSTREAM_EDIT_SAFETY_CARD_WAIT_MS";

/// The longest limits the hook and its look-up take: a run with them answers
/// with what it finds, also on a machine that is slow to start it.
const UNHURRIED: [(&str, &str); 2] = [(BUDGET_ENV, "4500"), (LOOK_UP_LIMIT_ENV, "3000")];

/// What an impact analysis answers: an edit of the file affects three modules.
fn three_modules() -> Value {
    json!({ "data": {
        "directly_affected": 3,
        "affected_modules": ["billing", "orders", "api"],
        "risk_level": "High",
    } })
}

/// An API whose impact analysis finds three modules a change to any file
/// affects.
fn impact_api() -> String {
    impact_api_answering(|_| Some(("200 OK", three_modules())))
}

/// An API that answers an impact analysis with the status and body `answer`
/// gives for what it asks, or leaves it without an answer; everything else is
/// answered at once with an empty success.
fn impact_api_answering(
    answer: impl Fn(&Value) -> Option<(&'static str, Value)> + Send + Sync + 'static,
) -> String {
    let answer = Arc::new(answer);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|length| length.trim().parse().ok())
                    .unwrap_or(0);
                let mut asked = vec![0u8; length];
                let _ = stream.read_exact(&mut asked);
                let path = head.split_whitespace().nth(1).unwrap_or_default();
                let answer = if path.contains("/graph/impact-analysis") {
                    answer(&serde_json::from_slice(&asked).unwrap_or_default())
                } else {
                    Some(("200 OK", json!({ "data": {} })))
                };
                let Some((status, body)) = answer else {
                    // Until the hook hangs up.
                    while stream.read(&mut byte).unwrap_or(0) == 1 {}
                    return;
                };
                let body = body.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// The edit safety card for a file is shown once per session; it was
/// claimed before the answer was printed.
#[test]
fn an_edit_safety_card_the_hook_did_not_print_is_shown_with_a_later_edit() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    indexed(home.path(), &repo);
    let api_url = impact_api();
    let call = edit_of_lib(&repo, "card-session");
    let look_up = [(LOOK_UP_LIMIT_ENV, "3000")];
    cut_before_print_with(home.path(), &repo, &api_url, &look_up, &call);
    let ran = answered_with(home.path(), &repo, &api_url, &UNHURRIED, &call);
    assert!(
        ran.stdout.contains("[EDIT_SAFETY_CARD] lib.rs"),
        "the card the first hook never printed is used up: {:?}",
        ran.stdout
    );
    let ran = answered_with(home.path(), &repo, &api_url, &UNHURRIED, &call);
    assert!(
        !ran.stdout.contains("[EDIT_SAFETY_CARD]"),
        "shown twice in a session: {:?}",
        ran.stdout
    );
}

/// The API did not answer the look-up in time. The file counted as shown all
/// the same, so its card never came: against the hosted API that was nearly
/// every file. Such a file now keeps its turn. For a minute no edit asks
/// again, so an API that is slow or away does not hold up every edit.
#[test]
fn an_edit_safety_card_the_api_did_not_answer_in_time_comes_with_a_later_edit() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    indexed(home.path(), &repo);
    let silent = Arc::new(AtomicBool::new(true));
    let quiet = silent.clone();
    let api_url = impact_api_answering(move |_| {
        (!quiet.load(Ordering::SeqCst)).then(|| ("200 OK", three_modules()))
    });
    let call = edit_of_lib(&repo, "slow-api-session");
    let hurried = [(BUDGET_ENV, "4500"), (LOOK_UP_LIMIT_ENV, "200")];
    let ran = answered_with(home.path(), &repo, &api_url, &hurried, &call);
    assert_eq!(ran.answer(), json!({}), "the edit goes on without a card");
    silent.store(false, Ordering::SeqCst);
    let ran = answered_with(home.path(), &repo, &api_url, &UNHURRIED, &call);
    assert_eq!(ran.answer(), json!({}), "asked again at once");

    // A minute later.
    let cache = home.path().join(".contextstream/edit-safety-cache.json");
    let mut state = read_json(&cache);
    let until = state["quiet_until_epoch"].as_i64().unwrap();
    assert!(until > 0, "{state}");
    state["quiet_until_epoch"] = json!(until - 60);
    write_json(&cache, &state);
    let ran = answered_with(home.path(), &repo, &api_url, &UNHURRIED, &call);
    assert!(
        ran.stdout.contains("[EDIT_SAFETY_CARD] lib.rs"),
        "the look-up without an answer used the file's turn up: {:?}",
        ran.stdout
    );
    let ran = answered_with(home.path(), &repo, &api_url, &UNHURRIED, &call);
    assert_eq!(ran.answer(), json!({}), "shown twice in a session");
}

/// The graph names a file from the project's folder. A session in a folder of
/// the project asked for `app.rs`, which the graph does not have, and never
/// got a card. The file is named once: the API refuses a workspace key whose
/// request names it in `target_id` too.
#[test]
fn a_session_in_a_folder_of_the_project_gets_the_card_of_the_file_it_edits() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    indexed(home.path(), &repo);
    let web = repo.join("web");
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("app.rs"), "pub fn app() {}\n").unwrap();
    let api_url = impact_api_answering(|asked| {
        Some(if asked.get("target_id").is_some() {
            (
                "400 Bad Request",
                json!({ "error": { "code": "BAD_REQUEST" } }),
            )
        } else if asked["target"]["id"] == "web/app.rs" && asked["purpose"] == "edit_card" {
            ("200 OK", three_modules())
        } else {
            ("404 Not Found", json!({ "error": { "code": "NOT_FOUND" } }))
        })
    });
    let call = claude_call(
        &web,
        "folder-session",
        "Edit",
        json!({
            "file_path": web.join("app.rs"),
            "old_string": "pub fn app() {}",
            "new_string": "pub fn app() -> bool { true }",
        }),
    );
    let ran = answered_with(home.path(), &web, &api_url, &UNHURRIED, &call);
    assert!(
        ran.stdout.contains("[EDIT_SAFETY_CARD] web/app.rs"),
        "{:?}",
        ran.stdout
    );
}

/// In a checkout with no index recorded, a shell code search is told once
/// per cooldown that search has nothing yet. The cooldown was started
/// before the answer was printed: an answer never printed held the nudge
/// back unseen for ten minutes.
#[test]
fn a_shell_search_nudge_the_hook_did_not_print_is_shown_with_the_next_search() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    let api_url = quick_api();
    let call = claude_call(
        &cwd,
        "shell-session",
        "Bash",
        json!({ "command": "grep -rn ready ." }),
    );
    cut_before_print(home.path(), &cwd, &api_url, &call);
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert!(
        ran.stdout.contains("no index recorded for this checkout"),
        "the nudge the first hook never printed is held back: {:?}",
        ran.stdout
    );
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(ran.answer(), json!({}), "nudged twice in its cooldown");
}

/// In a checkout with no index recorded, the first local discovery call of
/// the index's warm-up window is stopped and pointed at search; later ones
/// go on with a word. The window was started before the answer was printed:
/// an answer never printed spent the stop unseen.
#[test]
fn an_index_warm_up_stop_the_hook_did_not_print_is_the_next_calls_answer() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    let api_url = quick_api();
    let call = claude_call(
        &cwd,
        "warm-up-session",
        "Glob",
        json!({ "pattern": "**/*.rs" }),
    );
    let decision = |ran: &Ran| ran.answer()["hookSpecificOutput"]["permissionDecision"].clone();
    cut_before_print(home.path(), &cwd, &api_url, &call);
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(
        decision(&ran),
        json!("deny"),
        "the stop the first hook never printed is spent: {:?}",
        ran.stdout
    );
    assert!(ran.stdout.contains("Project index is warming up"));
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_ne!(decision(&ran), json!("deny"), "stopped twice in one window");
    assert!(ran.stdout.contains("still warming up"), "{:?}", ran.stdout);
}

/// `context()` left grounding hits unread: a code discovery call is
/// reminded of them, and each reminder counts toward the three after which
/// they are dropped. The count was made before the answer was printed: an
/// answer never printed spent a reminder unseen (here the last one).
#[test]
fn a_grounding_reminder_the_hook_did_not_print_is_not_counted() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    indexed(home.path(), &cwd);
    write_json(
        &home.path().join(".contextstream/grounding-state.json"),
        &json!({ "workspaces": { cwd.to_str().unwrap(): {
            "unread_hits": 4,
            "skip_counter": 2,
            "summary": { "hit_count": 4, "decision_count": 1 },
            "updated_at": chrono::Utc::now().to_rfc3339(),
        } } }),
    );
    let api_url = quick_api();
    let call = claude_read(&cwd, "grounding-session");
    cut_before_print(home.path(), &cwd, &api_url, &call);
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert!(
        ran.stdout.contains("[GROUNDING_AVAILABLE]"),
        "the reminder the first hook never printed was counted: {:?}",
        ran.stdout
    );
    let ran = answered(home.path(), &cwd, &api_url, &call);
    assert_eq!(ran.answer(), json!({}), "reminded past the third time");
}

/// An API whose workspace runs agents automatically and grants the
/// Dependency Upgrader; everything else is answered at once with an empty
/// success.
fn api_with_agents() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&head).to_string();
                let length = text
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
                let path = text.split_whitespace().nth(1).unwrap_or_default();
                let body = if path.contains("/tasks/agents/auto") {
                    json!({"success": true, "data": {
                        "auto_run": {"mcp": true, "contextcode": "off", "per_run_credit_limit": 2500},
                        "blocked": null,
                        "agents": [{
                            "id": "dependency-upgrader",
                            "name": "Dependency Upgrader",
                            "job": "Upgrades a public GitHub repo within its semver ranges and runs its tests; when the upgrade breaks them, fixes the project's code.",
                            "enabled": true,
                            "scopes_ok": true,
                            "inputs_required": ["repo_url"],
                        }],
                    }})
                } else {
                    json!({ "data": {} })
                }
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    url
}

/// The agents the shared ledger (`~/.contextstream/agents-auto/ledger.json`,
/// one per person and machine) holds as suggested.
fn agents_suggested(home: &Path) -> Vec<String> {
    std::fs::read(home.join(".contextstream/agents-auto/ledger.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|ledger| ledger.get("suggested").and_then(Value::as_object).cloned())
        .map(|suggested| suggested.keys().cloned().collect())
        .unwrap_or_default()
}

/// A dependency command gets the ContextAgents call that runs it for the
/// repo, and the suggestion is recorded in the ledger every client of the
/// person on the machine shares (not suggested again for 30 minutes). The
/// record was made before the answer was printed: an answer never printed
/// used the suggestion up unseen, in every client.
#[test]
fn a_contextagents_suggestion_the_hook_did_not_print_is_not_used_up() {
    let home = tempfile::tempdir().unwrap();
    let repo = bound_checkout(home.path());
    git(
        &repo,
        &["remote", "add", "origin", "https://github.com/acme/api.git"],
    );
    let api_url = api_with_agents();
    let call = claude_call(
        &repo,
        "agents-session",
        "Bash",
        json!({ "command": "npm outdated" }),
    );
    cut_before_print(home.path(), &repo, &api_url, &call);
    assert!(
        agents_suggested(home.path()).is_empty(),
        "an answer never printed recorded {:?} as suggested",
        agents_suggested(home.path())
    );
    let ran = answered(home.path(), &repo, &api_url, &call);
    let context = ran.answer()["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        context.contains("agent=\"dependency-upgrader\""),
        "the suggestion was not made: {:?}",
        ran.stdout
    );
    assert_eq!(agents_suggested(home.path()).len(), 1);
}

/// Run the hook `name` the way a client whose machine was slow to start it
/// does: the process begins, and only 1.5 s later is the hook's program
/// running (here a shell that sleeps, then becomes the hook; on a busy
/// machine, exec and the binary's page-in). The time until stdout closes
/// (the answer is out), and what was printed.
#[cfg(target_os = "linux")]
fn late_hook(
    home: &Path,
    cwd: &Path,
    api_url: &str,
    env: &[(&str, &str)],
    name: &str,
    input: &Value,
) -> (String, Duration) {
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "sleep 1.5; exec \"$0\" \"$@\"",
            env!("CARGO_BIN_EXE_contextstream-mcp"),
            "hook",
            name,
            "--contextstream-managed-hook=v1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let mut text = String::new();
    let _ = child.stdout.take().unwrap().read_to_string(&mut text);
    let took = started.elapsed();
    let _ = child.kill();
    let _ = child.wait();
    (text, took)
}

/// Review 2's nit, for the tool hook: its deadline counts from the
/// process's start, not from `handle()` (after exec, the binary's page-in,
/// the command line and the runtime, seconds on a stalled disk). Here the
/// disk does not answer either: the deadline answers with the plain allow.
#[cfg(target_os = "linux")]
#[test]
fn the_tool_hooks_deadline_counts_from_its_process_start() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    stalled_file(&home.path().join(".contextstream/prompt-state.json"));
    let api_url = quick_api();
    let (printed, took) = late_hook(
        home.path(),
        &cwd,
        &api_url,
        &[("CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS", "2000")],
        "pre-tool-use",
        &claude_read(&cwd, "late-session"),
    );
    assert!(!printed.trim().is_empty(), "the hook printed nothing");
    assert!(
        took < Duration::from_millis(2_500),
        "the answer came {took:?} after the process began, past its 2 s deadline"
    );
}

/// Cursor calling `tool` with `tool_input` from `cwd`.
fn cursor_call(cwd: &Path, session: &str, tool: &str, tool_input: Value) -> Value {
    json!({
        "hook_event_name": "preToolUse",
        "conversation_id": session,
        "workspace_roots": [cwd],
        "tool_name": tool,
        "tool_input": tool_input,
    })
}

/// Cursor's answer to a call it lets go on is `{"permission": "allow"}`
/// alone: it cannot carry text (`cursor_pre_tool_output`). The tool hook
/// still recorded the text it would have told as told: a grounding
/// reminder counted toward the three, a shell search nudge's cooldown
/// started (both kept by folder, so a Claude Code session in the same
/// folder lost them too), an edit safety card and a once-per-session
/// reminder claimed for the session. Nobody had read any of it.
#[test]
fn a_cursor_answer_that_carries_no_text_records_none_of_it_as_told() {
    let home = tempfile::tempdir().unwrap();
    let api_url = impact_api();
    let allow = json!({ "permission": "allow" });

    // A grounding reminder: Cursor's discovery call is not counted.
    let grounded = home.path().join("grounded");
    std::fs::create_dir_all(&grounded).unwrap();
    std::fs::write(grounded.join("lib.rs"), "pub fn ready() {}\n").unwrap();
    indexed(home.path(), &grounded);
    write_json(
        &home.path().join(".contextstream/grounding-state.json"),
        &json!({ "workspaces": { grounded.to_str().unwrap(): {
            "unread_hits": 4,
            "skip_counter": 2,
            "summary": { "hit_count": 4, "decision_count": 1 },
            "updated_at": chrono::Utc::now().to_rfc3339(),
        } } }),
    );
    let ran = answered(
        home.path(),
        &grounded,
        &api_url,
        &cursor_read(&grounded, "cursor-session"),
    );
    assert_eq!(ran.answer(), allow);
    let ran = answered(
        home.path(),
        &grounded,
        &api_url,
        &claude_read(&grounded, "claude-session"),
    );
    assert!(
        ran.stdout.contains("[GROUNDING_AVAILABLE]"),
        "Cursor's call, which showed nothing, used up the reminder: {:?}",
        ran.stdout
    );

    // A shell search nudge in a checkout with no index: Cursor's search
    // does not start its cooldown.
    let unindexed = work_folder(home.path());
    let search = json!({ "command": "grep -rn ready ." });
    let ran = answered(
        home.path(),
        &unindexed,
        &api_url,
        &cursor_call(&unindexed, "cursor-session", "Bash", search.clone()),
    );
    assert_eq!(ran.answer(), allow);
    let ran = answered(
        home.path(),
        &unindexed,
        &api_url,
        &claude_call(&unindexed, "claude-session", "Bash", search),
    );
    assert!(
        ran.stdout.contains("no index recorded for this checkout"),
        "Cursor's search, which showed nothing, started the nudge's cooldown: {:?}",
        ran.stdout
    );

    // An edit safety card and a once-per-session reminder: not claimed for
    // Cursor's session.
    let repo = bound_checkout(home.path());
    indexed(home.path(), &repo);
    let ran = answered(
        home.path(),
        &repo,
        &api_url,
        &cursor_call(
            &repo,
            "cursor-session",
            "Write",
            json!({ "file_path": repo.join("lib.rs"), "contents": "pub fn ready() -> bool { true }\n" }),
        ),
    );
    assert_eq!(ran.answer(), allow);
    let ran = answered(
        home.path(),
        &repo,
        &api_url,
        &cursor_call(
            &repo,
            "cursor-session",
            "mcp__contextstream__skill",
            json!({ "action": "share", "skill_id": "deploy-checklist", "scope": "team" }),
        ),
    );
    assert_eq!(ran.answer(), allow);
    let state = std::fs::read(mid_run_state(home.path(), "cursor-session"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default();
    assert_eq!(
        state["shown_once"].as_array().cloned().unwrap_or_default(),
        Vec::<Value>::new(),
        "claimed as shown in Cursor's session, which was shown nothing"
    );
}

/// `grounding-state.json` holds every folder's unread grounding and was
/// written in place. The tool hook rewrites it after its answer, in a record
/// its deadline may cut, so a hook ended mid-write left it cut and every
/// folder's reminders were gone. Here the hook may not write a file past
/// 8 KiB (`RLIMIT_FSIZE`; a kill or a full disk cuts a write the same way):
/// its rewrite of a larger state ends it, and the state must still be whole.
#[test]
fn a_tool_hook_ended_while_writing_the_grounding_state_leaves_it_whole() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    indexed(home.path(), &cwd);
    let now = chrono::Utc::now().to_rfc3339();
    let mut workspaces: serde_json::Map<String, Value> = (0..200)
        .map(|index| {
            (
                format!("/work/other-{index:03}"),
                json!({
                    "unread_hits": 4,
                    "skip_counter": 0,
                    "summary": { "hit_count": 4, "decision_count": 1 },
                    "updated_at": now,
                }),
            )
        })
        .collect();
    workspaces.insert(
        cwd.to_str().unwrap().to_string(),
        json!({
            "unread_hits": 4,
            "skip_counter": 0,
            "summary": { "hit_count": 4, "decision_count": 1 },
            "updated_at": now,
        }),
    );
    let grounding = home.path().join(".contextstream/grounding-state.json");
    write_json(&grounding, &json!({ "workspaces": workspaces }));
    assert!(std::fs::metadata(&grounding).unwrap().len() > 16 * 1024);

    let api_url = quick_api();
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(["hook", "pre-tool-use"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", home.path().join(".claude"))
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", &api_url)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only signal and setrlimit, async-signal-safe, between fork
    // and exec. A write past the limit ends the process (the default for
    // SIGXFSZ, which the runner may have set to be ignored).
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            let limit = libc::rlimit {
                rlim_cur: 8 * 1024,
                rlim_max: 8 * 1024,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            claude_read(&cwd, "grounding-write-session")
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("[GROUNDING_AVAILABLE]"),
        "the hook did not remind of the grounding (the setup no longer reaches its count): {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGXFSZ),
        "the hook did not end on a write past the limit (the setup no longer reaches it): {:?}",
        output.status
    );

    let after = std::fs::read(&grounding).unwrap();
    let after: Value = serde_json::from_slice(&after).unwrap_or_else(|error| {
        panic!(
            "the grounding state is cut ({error}), {} bytes left",
            after.len()
        )
    });
    let kept = after["workspaces"].as_object().cloned().unwrap_or_default();
    for index in 0..200 {
        let other = format!("/work/other-{index:03}");
        assert_eq!(
            kept.get(&other).map(|entry| entry["unread_hits"].clone()),
            Some(json!(4)),
            "the unread grounding of {other} is gone"
        );
    }
}

/// The grounding state is written to a copy and renamed over itself; a
/// hook ended between the two leaves the copy behind. Copies older than an
/// hour go when the state is next written; a fresh one stays, its writer
/// may be at work.
#[test]
fn the_grounding_state_sweeps_its_own_old_leftover_copies() {
    let home = tempfile::tempdir().unwrap();
    let cwd = work_folder(home.path());
    indexed(home.path(), &cwd);
    let grounding = home.path().join(".contextstream/grounding-state.json");
    write_json(
        &grounding,
        &json!({ "workspaces": { cwd.to_str().unwrap(): {
            "unread_hits": 4,
            "skip_counter": 0,
            "summary": { "hit_count": 4, "decision_count": 1 },
            "updated_at": chrono::Utc::now().to_rfc3339(),
        } } }),
    );
    let copy = |age: Duration| {
        let path = PathBuf::from(format!(
            "{}.{}.tmp",
            grounding.display(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, b"{\"cut").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
        path
    };
    let old = copy(Duration::from_secs(2 * 60 * 60));
    let fresh = copy(Duration::ZERO);
    let api_url = quick_api();
    let ran = answered(
        home.path(),
        &cwd,
        &api_url,
        &claude_read(&cwd, "grounding-sweep-session"),
    );
    assert!(
        ran.stdout.contains("[GROUNDING_AVAILABLE]"),
        "{:?}",
        ran.stdout
    );
    assert_eq!(
        read_json(&grounding)["workspaces"][cwd.to_str().unwrap()]["skip_counter"],
        json!(1),
        "the grounding state was not written"
    );
    assert!(!old.exists(), "an old leftover copy stayed");
    assert!(fresh.exists(), "a fresh copy was removed");
}

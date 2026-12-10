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
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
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
        (
            "Claude Code",
            claude_read(&cwd, "stuck-session"),
            json!({}),
        ),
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

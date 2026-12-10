//! The tool-call hook's deadline never drops the remote-check routing's
//! rewrite of a command.
//!
//! In Claude Code the hook hands a shell line that a tool of the account
//! takes to `contextstream-mcp run` (its answer's `updatedInput`). To decide
//! it reads the disk: the configuration, the tools' hints, the check timings.
//! The released hook waited for that read; a hook that answers at its own
//! deadline must not answer the plain allow first, or the line runs as typed
//! on this machine (the heavy build the routing exists to send away).
//! Self-contained, so that it runs on the released code too, where it passes.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BUDGET_ENV: &str = "CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS";
const API_KEY: &str = "loopback-test-key";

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

struct Ran {
    stdout: String,
    stderr: String,
    exit: Option<i32>,
    took: Duration,
}

impl Ran {
    fn answer(&self) -> Value {
        serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|error| panic!("not one JSON answer ({error}): {:?}", self.stdout))
    }
}

/// Run `contextstream-mcp hook pre-tool-use` with `input` in `cwd`, under
/// `home`, with a tool-call budget of 0.8 s. A hook still running after 8 s
/// is killed.
fn tool_hook(home: &Path, cwd: &Path, api_url: &str, input: &Value) -> Ran {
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
        .env("CONTEXTSTREAM_API_KEY", API_KEY)
        .env(BUDGET_ENV, "800")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
        if started.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ran {
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
        exit,
        took: started.elapsed(),
    }
}

/// The account has a tool that takes `slowcheck` lines, as the API's
/// catalogue leaves its hints under `home`. `slowcheck` is on no `PATH`, so
/// the routing sends every such line to the tool.
fn a_tool_takes_slowcheck(home: &Path, api_url: &str) {
    use mcp_client::command_hints::{local_identity, write_to, Cache, CachedTool, Hints};
    let identity = local_identity(API_KEY);
    let mut cache = Cache::new(
        &identity,
        api_url,
        vec![CachedTool {
            name: "runner".to_string(),
            transport: "api".to_string(),
            attachments: Vec::new(),
            hints: Hints {
                argument: "command".to_string(),
                cwd_argument: None,
                patterns: vec!["^slowcheck( |$)".to_string()],
            },
        }],
    );
    cache.settings_changed = None;
    let digest: String = identity
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(32)
        .collect();
    let path = home
        .join(".contextstream")
        .join(format!("hosted-command-hints-{digest}.json"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    assert!(write_to(&path, &cache).unwrap());
}

/// Make `path` a file on a slow disk: a FIFO whose read waits until
/// `answers_after` has passed, and then reads `content`.
fn slow_file(path: &Path, answers_after: Duration, content: Vec<u8>) {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let fifo = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        std::thread::sleep(answers_after);
        // Write once a reader waits on it; give up once no hook will.
        let until = Instant::now() + Duration::from_secs(6);
        while Instant::now() < until {
            if let Ok(mut writer) = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
            {
                let _ = writer.write_all(&content);
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

/// Make `path` a FIFO no one writes: its read never returns, as on a
/// stalled disk.
fn stalled_file(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let fifo = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
}

/// Claude Code about to run `command` in `cwd`.
fn claude_bash(cwd: &Path, command: &str) -> Value {
    json!({
        "session_id": "routing-session",
        "hook_event_name": "PreToolUse",
        "cwd": cwd,
        "tool_name": "Bash",
        "tool_input": { "command": command, "description": "Run the checks" },
    })
}

/// The routing's read of the check timings answers just before the hook's
/// deadline, and past it. Either way the hook's answer is the rewrite that
/// hands the line to `run`: the deadline never answers the plain allow for
/// a line the routing hands away, or that line runs on this machine.
#[test]
fn a_rewrite_the_routing_decides_near_or_past_the_deadline_is_the_answer() {
    for (when, delay) in [
        ("just before", Duration::from_millis(600)),
        ("past", Duration::from_millis(1_500)),
    ] {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let api_url = quick_api();
        a_tool_takes_slowcheck(home.path(), &api_url);
        slow_file(
            &home.path().join(".contextstream/check-times.json"),
            delay,
            b"{}".to_vec(),
        );
        let ran = tool_hook(
            home.path(),
            &cwd,
            &api_url,
            &claude_bash(&cwd, "slowcheck --all"),
        );
        assert_eq!(ran.exit, Some(0), "{when}: {:?}", ran.stderr);
        let answer = ran.answer();
        let command = answer["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap_or_default();
        assert!(
            command.contains(" run --tool 'runner' -- ") && command.contains("slowcheck --all"),
            "the routing decided its rewrite {when} the deadline, and the hook answered {answer} after {:?}",
            ran.took
        );
    }
}

/// A shell line no tool takes still gets the deadline: the hook stuck on
/// the disk after the routing let the line be answers the plain allow by
/// its deadline, as any other call does.
#[test]
fn a_line_no_tool_takes_still_answers_by_the_deadline() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let api_url = quick_api();
    a_tool_takes_slowcheck(home.path(), &api_url);
    stalled_file(&home.path().join(".contextstream/prompt-state.json"));
    let ran = tool_hook(home.path(), &cwd, &api_url, &claude_bash(&cwd, "ls -la"));
    assert_eq!(ran.exit, Some(0), "not ended after {:?}", ran.took);
    assert!(
        ran.took < Duration::from_millis(1_800),
        "took {:?}",
        ran.took
    );
    assert_eq!(ran.answer(), json!({}));
}

// ----------------------------------------------------------------------------
// Review 3, must-fix M2 (left to the author): the hook's own policy blocks
// (the init gate, the plan checks, the handoff and memory write guards, the
// index warm-up stop) are decided after the deadline has started. One
// decided between the deadline (3 s) and the client's limit (5 s) was the
// answer in the released hook; now the deadline's allow is.
// ----------------------------------------------------------------------------

/// The init gate: the session started and has not called `init`, so the
/// released hook denies another MCP tool. The gate's state answers from a
/// slow disk past the deadline: the hook answers the deadline's allow, and
/// the call goes on. (Past the client's own 5 s the released hook was cut
/// too, and the call went on as well.)
#[test]
#[ignore = "review 3 must-fix M2: a policy block decided past the tool hook's deadline is answered with an allow"]
fn review3_an_init_gate_block_decided_past_the_deadline_is_the_answer() {
    use sha2::Digest;
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let api_url = quick_api();
    let key = hex::encode(sha2::Sha256::digest(b"routing-session"));
    let state = json!({ "sessions": { key: {
        "require_init": true,
        "context_tip_shown": false,
        "updated_at": chrono::Utc::now().to_rfc3339(),
    } } });
    slow_file(
        &home.path().join(".contextstream/session-init-state.json"),
        Duration::from_millis(1_500),
        state.to_string().into_bytes(),
    );
    let input = json!({
        "session_id": "routing-session",
        "hook_event_name": "PreToolUse",
        "cwd": cwd,
        "tool_name": "mcp__github__list_issues",
        "tool_input": { "repo": "acme/api" },
    });
    let ran = tool_hook(home.path(), &cwd, &api_url, &input);
    assert_eq!(ran.exit, Some(0), "{:?}", ran.stderr);
    let answer = ran.answer();
    assert_eq!(
        answer["hookSpecificOutput"]["permissionDecision"], "deny",
        "the init gate decided its block past the deadline, and the hook answered {answer} after {:?}",
        ran.took
    );
}

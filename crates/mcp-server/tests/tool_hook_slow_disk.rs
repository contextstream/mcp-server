//! What a slow disk, one that answers late but answers, costs the tool hook's
//! ordinary calls.
//!
//! A measurement, not a check: run it with `--ignored --nocapture` on a
//! build, and again on the build before it, and compare the lines it prints
//! (`SLOW|<model>|<call>|<delay>|<what the editor gets>|<ms to the answer>|<ms
//! to the end>`). Each call is one an ordinary Claude Code session makes
//! (and an MCP call from Cursor), in a home where the session called `init`,
//! the folder is indexed and the right answer is the plain allow; one more
//! call, an MCP call with the init gate up, should be blocked. The hook runs
//! with its default budget, and an answer not printed by 5 s is the editor's
//! own end of the hook: the call runs.
//!
//! Two ways of making the disk slow:
//! - `open`: every file opened under the test's home takes the delay before
//!   it opens (a preloaded library delays `open`, `open64`, `openat` and
//!   `openat64`), so a hook that reads more files waits longer, as on a busy
//!   or failing disk. Needs a C compiler; without one the model is skipped.
//! - `late`: the one file the call's rule reads first answers only after the
//!   delay, counted from the hook's start, and at once after that (a FIFO
//!   served from then on).
#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SESSION: &str = "slow-disk-session";
const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
/// The editor ends a tool-call hook at 5 s and runs the call.
const EDITOR_LIMIT: Duration = Duration::from_secs(5);

const SHIM: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <time.h>
static void slow(const char *path) {
  const char *prefix = getenv("SLOW_OPEN_PREFIX");
  const char *ms = getenv("SLOW_OPEN_MS");
  if (!prefix || !ms || !path || strncmp(path, prefix, strlen(prefix)) != 0) return;
  long d = atol(ms);
  if (d <= 0) return;
  int saved = errno;
  struct timespec t = { d / 1000, (d % 1000) * 1000000L };
  while (nanosleep(&t, &t) != 0 && errno == EINTR) {}
  errno = saved;
}
#define WRAP(name) \
int name(const char *path, int flags, ...) { \
  static int (*real)(const char *, int, ...) = 0; \
  if (!real) real = (int (*)(const char *, int, ...))dlsym(RTLD_NEXT, #name); \
  mode_t mode = 0; \
  if (flags & (O_CREAT | O_TMPFILE)) { va_list ap; va_start(ap, flags); mode = va_arg(ap, int); va_end(ap); } \
  slow(path); \
  return real(path, flags, mode); \
}
#define WRAPAT(name) \
int name(int dirfd, const char *path, int flags, ...) { \
  static int (*real)(int, const char *, int, ...) = 0; \
  if (!real) real = (int (*)(int, const char *, int, ...))dlsym(RTLD_NEXT, #name); \
  mode_t mode = 0; \
  if (flags & (O_CREAT | O_TMPFILE)) { va_list ap; va_start(ap, flags); mode = va_arg(ap, int); va_end(ap); } \
  slow(path); \
  return real(dirfd, path, flags, mode); \
}
WRAP(open)
WRAP(open64)
WRAPAT(openat)
WRAPAT(openat64)
"#;

/// The preloaded library that slows `open` (`None` without a C compiler).
fn shim(dir: &Path) -> Option<PathBuf> {
    let source = dir.join("slow_open.c");
    let library = dir.join("slow_open.so");
    std::fs::write(&source, SHIM).ok()?;
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-O1", "-U_FORTIFY_SOURCE", "-o"])
        .arg(&library)
        .arg(&source)
        .arg("-ldl")
        .status()
        .ok()?
        .success();
    built.then_some(library)
}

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

/// One ordinary session's home: the session called `init`, the folder is
/// bound to a project and indexed, Claude's settings are there.
struct Home {
    _temp: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
}

fn session_key() -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(SESSION.as_bytes()))
}

fn init_state(require_init: bool) -> String {
    json!({ "sessions": { session_key(): {
        "require_init": require_init,
        "context_tip_shown": true,
        "updated_at": chrono::Utc::now().to_rfc3339(),
    } } })
    .to_string()
}

impl Home {
    fn new(require_init: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let cwd = home.join("work");
        std::fs::create_dir_all(cwd.join(".contextstream")).unwrap();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".contextstream")).unwrap();
        std::fs::write(cwd.join("src/lib.rs"), "pub fn ready() {}\n").unwrap();
        std::fs::write(
            cwd.join(".contextstream/config.json"),
            json!({ "workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID }).to_string(),
        )
        .unwrap();
        std::fs::write(home.join(".claude/settings.json"), "{}").unwrap();
        std::fs::write(
            home.join(".contextstream/session-init-state.json"),
            init_state(require_init),
        )
        .unwrap();
        std::fs::write(
            home.join(".contextstream/indexed-projects.json"),
            json!({ "projects": { cwd.to_string_lossy(): {
                "project_id": PROJECT_ID,
                "indexed_at": chrono::Utc::now().to_rfc3339(),
            } } })
            .to_string(),
        )
        .unwrap();
        Self {
            _temp: temp,
            home,
            cwd,
        }
    }
}

#[derive(Clone, Copy)]
struct Call {
    name: &'static str,
    cursor: bool,
    tool: &'static str,
    marked: bool,
    /// The session's init gate is up: the right answer is a block.
    gate_up: bool,
    /// The file (under the home, or the folder with `work/`) the call's
    /// rule reads first, for the `late` model.
    late_file: Option<&'static str>,
}

const CALLS: [Call; 11] = [
    Call {
        name: "Read",
        cursor: false,
        tool: "Read",
        marked: false,
        gate_up: false,
        late_file: None,
    },
    Call {
        name: "Edit",
        cursor: false,
        tool: "Edit",
        marked: false,
        gate_up: false,
        late_file: Some(".claude/settings.json"),
    },
    Call {
        name: "Write",
        cursor: false,
        tool: "Write",
        marked: false,
        gate_up: false,
        late_file: Some(".claude/settings.json"),
    },
    Call {
        name: "Grep",
        cursor: false,
        tool: "Grep",
        marked: false,
        gate_up: false,
        late_file: None,
    },
    Call {
        name: "Glob",
        cursor: false,
        tool: "Glob",
        marked: false,
        gate_up: false,
        late_file: Some(".contextstream/indexed-projects.json"),
    },
    Call {
        name: "Bash(unmarked)",
        cursor: false,
        tool: "Bash",
        marked: false,
        gate_up: false,
        late_file: Some("work/.contextstream/config.json"),
    },
    Call {
        name: "Bash(marked)",
        cursor: false,
        tool: "Bash",
        marked: true,
        gate_up: false,
        late_file: Some("work/.contextstream/config.json"),
    },
    Call {
        name: "MCP(github)",
        cursor: false,
        tool: "mcp__github__list_issues",
        marked: false,
        gate_up: false,
        late_file: Some(".contextstream/session-init-state.json"),
    },
    Call {
        name: "MCP(contextstream search)",
        cursor: false,
        tool: "mcp__contextstream__search",
        marked: false,
        gate_up: false,
        late_file: Some(".contextstream/session-init-state.json"),
    },
    Call {
        name: "Cursor MCP(github)",
        cursor: true,
        tool: "mcp__github__list_issues",
        marked: false,
        gate_up: false,
        late_file: Some(".contextstream/prompt-state.json"),
    },
    Call {
        name: "MCP(github), init gate up",
        cursor: false,
        tool: "mcp__github__list_issues",
        marked: false,
        gate_up: true,
        late_file: Some(".contextstream/session-init-state.json"),
    },
];

impl Call {
    fn input(&self, cwd: &Path) -> Value {
        let tool_input = match self.tool {
            "Read" => json!({ "file_path": cwd.join("src/lib.rs") }),
            "Edit" => json!({
                "file_path": cwd.join("src/lib.rs"),
                "old_string": "ready",
                "new_string": "set",
            }),
            "Write" => json!({
                "file_path": cwd.join("src/notes.rs"),
                "content": "pub fn notes() {}\n",
            }),
            "Grep" => json!({ "pattern": "fn ready", "path": cwd.join("src") }),
            "Glob" => json!({ "pattern": "src/*.rs" }),
            "Bash" => json!({ "command": "git status", "description": "Show the status" }),
            "mcp__contextstream__search" => json!({ "mode": "hybrid", "query": "ready" }),
            _ => json!({ "repo": "acme/api" }),
        };
        if self.cursor {
            json!({
                "hook_event_name": "preToolUse",
                "conversation_id": SESSION,
                "workspace_roots": [cwd],
                "tool_name": self.tool,
                "tool_input": tool_input,
            })
        } else {
            json!({
                "session_id": SESSION,
                "hook_event_name": "PreToolUse",
                "cwd": cwd,
                "tool_name": self.tool,
                "tool_input": tool_input,
            })
        }
    }
}

/// What the editor gets from one run, and when.
struct Outcome {
    what: String,
    answer_ms: Option<u128>,
    end_ms: u128,
}

fn classify(line: &str) -> String {
    let Ok(answer) = serde_json::from_str::<Value>(line.trim()) else {
        return format!("unreadable {:?}", line.trim());
    };
    let (decision, reason) = if answer.get("permission").is_some() {
        (
            answer["permission"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            answer["agent_message"].as_str().unwrap_or_default(),
        )
    } else {
        (
            answer["hookSpecificOutput"]["permissionDecision"]
                .as_str()
                .unwrap_or("allow")
                .to_string(),
            answer["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap_or_default(),
        )
    };
    if decision == "deny" {
        if reason.contains("could not check") {
            "deny:could-not-check".to_string()
        } else {
            let short: String = reason.chars().take(40).collect();
            format!("deny:{short}")
        }
    } else if answer["hookSpecificOutput"]["updatedInput"].is_object() {
        "rewrite".to_string()
    } else {
        "allow".to_string()
    }
}

/// Run the tool hook for `call` in `home`, with `env` besides, as the editor
/// does: an answer not printed by its 5 s is its own end of the hook.
fn run(home: &Home, call: &Call, api: &str, env: &[(&str, String)]) -> Outcome {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command.args(["hook", "pre-tool-use"]);
    if call.marked {
        command.arg("--remote-checks");
    }
    command
        .arg("--contextstream-managed-hook=v1")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home.home)
        .env("CLAUDE_CONFIG_DIR", home.home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api)
        .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
        .current_dir(&home.cwd)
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
        .write_all(call.input(&home.cwd).to_string().as_bytes())
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let first_line = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => return (bytes, None),
                Ok(n) => {
                    bytes.extend_from_slice(&chunk[..n]);
                    if bytes.contains(&b'\n') {
                        return (bytes, Some(started.elapsed()));
                    }
                }
            }
        }
    });
    let end = loop {
        if child.try_wait().unwrap().is_some() {
            break started.elapsed();
        }
        if started.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            break started.elapsed();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let (bytes, at) = first_line.join().unwrap();
    let line = String::from_utf8_lossy(&bytes).into_owned();
    let what = match at {
        Some(at) if at <= EDITOR_LIMIT => classify(&line),
        Some(_) => "answer after 5 s: the editor ran the call".to_string(),
        None if end <= EDITOR_LIMIT => "nothing printed (allow)".to_string(),
        None => "no answer by 5 s: the editor ran the call".to_string(),
    };
    Outcome {
        what,
        answer_ms: at.map(|at| at.as_millis()),
        end_ms: end.as_millis(),
    }
}

/// Serve `path` (a FIFO) with `content` from `from` on, to every reader,
/// until `stop`.
fn serve_late(path: PathBuf, content: String, from: Instant, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        std::thread::sleep(from.saturating_duration_since(Instant::now()));
        let c_path = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
        while !stop.load(Ordering::SeqCst) {
            // SAFETY: a valid NUL-terminated path; a writer that finds no
            // reader gets ENXIO at once.
            let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK) };
            if fd < 0 {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            // SAFETY: fd is open for writing; the bytes are valid.
            unsafe {
                libc::write(fd, content.as_ptr().cast(), content.len());
                libc::close(fd);
            }
        }
    });
}

fn report(model: &str, call: &Call, delay: &str, outcome: &Outcome) -> String {
    format!(
        "SLOW|{model}|{}|{delay}|{}|{}|{}",
        call.name,
        outcome.what,
        outcome
            .answer_ms
            .map_or("-".to_string(), |ms| ms.to_string()),
        outcome.end_ms
    )
}

#[test]
#[ignore = "a measurement: run with --ignored --nocapture"]
fn zz_measure_ordinary_calls_on_a_slow_disk() {
    let version = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .arg("--version")
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .unwrap_or_default();
    let tools = tempfile::tempdir().unwrap();
    let library = shim(tools.path());
    println!(
        "SLOW|binary|{version}|shim {}",
        if library.is_some() {
            "built"
        } else {
            "MISSING"
        }
    );
    let api = quick_api();
    let open_delays_ms: [u64; 9] = [0, 50, 100, 200, 300, 400, 600, 900, 1_500];
    let late_ms: [u64; 10] = [
        2_500, 3_500, 3_900, 4_200, 4_400, 4_500, 4_600, 4_800, 5_500, 9_000,
    ];
    let mut threads = Vec::new();
    for call in CALLS {
        let api = api.clone();
        let library = library.clone();
        threads.push(std::thread::spawn(move || {
            let mut lines = Vec::new();
            if let Some(library) = &library {
                for delay in open_delays_ms {
                    let home = Home::new(call.gate_up);
                    let env = [
                        ("LD_PRELOAD", library.to_string_lossy().into_owned()),
                        ("SLOW_OPEN_PREFIX", home.home.to_string_lossy().into_owned()),
                        ("SLOW_OPEN_MS", delay.to_string()),
                    ];
                    let outcome = run(&home, &call, &api, &env);
                    lines.push((
                        outcome.end_ms,
                        report("open", &call, &format!("{delay}ms/open"), &outcome),
                    ));
                }
            }
            if let Some(file) = call.late_file {
                for late in late_ms {
                    let home = Home::new(call.gate_up);
                    let path = home.home.join(file);
                    let content = std::fs::read_to_string(&path).unwrap_or_else(|_| {
                        if file.ends_with("prompt-state.json") {
                            json!({ "workspaces": {} }).to_string()
                        } else {
                            "{}".to_string()
                        }
                    });
                    let _ = std::fs::remove_file(&path);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    let fifo = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
                    // SAFETY: a valid NUL-terminated path.
                    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
                    let stop = Arc::new(AtomicBool::new(false));
                    serve_late(
                        path,
                        content,
                        Instant::now() + Duration::from_millis(late),
                        stop.clone(),
                    );
                    let outcome = run(&home, &call, &api, &[]);
                    stop.store(true, Ordering::SeqCst);
                    lines.push((
                        outcome.end_ms,
                        report("late", &call, &format!("{late}ms"), &outcome),
                    ));
                }
            }
            lines
        }));
    }
    let mut runs = 0;
    let mut worst: Option<(u128, String)> = None;
    for thread in threads {
        for (end_ms, line) in thread.join().unwrap() {
            println!("{line}");
            runs += 1;
            if worst.as_ref().is_none_or(|(worst, _)| end_ms > *worst) {
                worst = Some((end_ms, line));
            }
        }
    }
    if let Some((end_ms, line)) = worst {
        println!("SLOW|worst end|{end_ms}ms over {runs} runs|{line}");
    }
}

/// An API that keeps each request's first line, and answers a compliance
/// event after `delay` (anything else at once).
fn recording_api(delay: Duration) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = seen.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let kept = kept.clone();
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let first = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                let compliance = first.contains("/compliance/");
                kept.lock().unwrap().push(first);
                if compliance {
                    std::thread::sleep(delay);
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
    (url, seen)
}

/// How long the tool hook's process lives after its answer when it sends a
/// compliance event, with an API that answers the event at once or late,
/// and whether the event reached the API.
#[test]
#[ignore = "a measurement: run with --ignored --nocapture"]
fn zz_measure_compliance_delivery() {
    let grep = CALLS[3];
    let gate_up = CALLS[10];
    for delay_ms in [0u64, 150, 2_000] {
        for call in [grep, gate_up] {
            let home = Home::new(call.gate_up);
            let (api, seen) = recording_api(Duration::from_millis(delay_ms));
            let outcome = run(&home, &call, &api, &[]);
            std::thread::sleep(Duration::from_millis(500));
            let events = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.contains("/compliance/"))
                .count();
            println!(
                "COMPLIANCE|{}|api answers the event after {delay_ms}ms|{}|answer {}ms|end {}ms|events seen {events}",
                call.name,
                outcome.what,
                outcome
                    .answer_ms
                    .map_or("-".to_string(), |ms| ms.to_string()),
                outcome.end_ms
            );
        }
    }
}

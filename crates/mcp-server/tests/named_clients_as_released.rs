//! Factory Droid, Qwen Code, Gemini CLI, GitHub Copilot CLI and Kimi Code
//! behave as release 1.0.142 made them: what their session-start and prompt
//! hooks write, how long they wait for a session's state another process
//! holds, and what they leave behind when they stop waiting.
//!
//! The pinned values below are what 1.0.142's hooks give for the same input;
//! the comment above each test says how to recompute them from that release.

use std::io::{Read, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[path = "support/context_hook_clients.rs"]
mod clients;
#[path = "support/codex_home.rs"]
mod test_home;

use clients::run_hook;
use test_home::Home;

const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const WORKSPACE: &str = "17ab6543-59d3-4a97-a57e-6add460d98ae";
const PROJECT: &str = "fe106dc3-6903-4d62-b0b3-c33d33f19f71";

/// The hooks of one client: its session-start hook and input, its prompt
/// hook and input.
struct Client {
    name: &'static str,
    session_start: &'static str,
    prompt: &'static str,
    start_input: fn(&Home) -> Value,
    prompt_input: fn(&Home) -> Value,
}

/// The five clients, with the inputs each one sends (as their own tests
/// record them).
fn clients() -> Vec<Client> {
    vec![
        Client {
            name: "droid",
            session_start: "droid-session-start",
            prompt: "droid-user-prompt-submit",
            start_input: |home| {
                json!({"session_id": SESSION, "cwd": home.project, "permission_mode": "auto-low",
                    "hook_event_name": "SessionStart", "source": "startup"})
            },
            prompt_input: |home| {
                json!({"session_id": SESSION, "cwd": home.project, "permission_mode": "auto-low",
                    "hook_event_name": "UserPromptSubmit", "prompt": "Explain this module.", "has_images": false})
            },
        },
        Client {
            name: "qwen",
            session_start: "qwen-session-start",
            prompt: "qwen-user-prompt-submit",
            start_input: |home| {
                json!({"session_id": SESSION, "cwd": home.project, "hook_event_name": "SessionStart",
                    "permission_mode": "auto", "source": "startup", "model": "qwen3-coder-plus"})
            },
            prompt_input: |home| {
                json!({"session_id": SESSION, "cwd": home.project, "hook_event_name": "UserPromptSubmit",
                    "permission_mode": "auto", "prompt": "Explain this module.", "submitted_prompt": "Explain this module."})
            },
        },
        Client {
            name: "gemini",
            session_start: "gemini-session-start",
            prompt: "gemini-user-prompt-submit",
            start_input: |home| {
                json!({"session_id": SESSION, "cwd": home.project, "hook_event_name": "SessionStart",
                    "source": "startup"})
            },
            prompt_input: |home| {
                json!({"session_id": SESSION, "cwd": home.project, "hook_event_name": "BeforeAgent",
                    "prompt": "Explain this module."})
            },
        },
        Client {
            name: "copilot",
            session_start: "copilot-session-start",
            prompt: "copilot-user-prompt-submit",
            start_input: |home| {
                json!({"sessionId": SESSION, "timestamp": 1796310728142u64, "cwd": home.project,
                    "source": "new", "initialPrompt": "say hi"})
            },
            prompt_input: |home| {
                json!({"sessionId": SESSION, "timestamp": 1796310728146u64, "cwd": home.project,
                    "prompt": "Explain this module."})
            },
        },
        Client {
            name: "kimi",
            session_start: "kimi-session-start",
            prompt: "kimi-user-prompt-submit",
            start_input: |home| {
                json!({"hook_event_name": "SessionStart", "session_id": format!("session_{SESSION}"),
                    "cwd": home.project, "client_type": "kimi_code_cli", "source": "startup"})
            },
            prompt_input: |home| {
                json!({"hook_event_name": "UserPromptSubmit", "session_id": format!("session_{SESSION}"),
                    "cwd": home.project, "client_type": "kimi_code_cli",
                    "prompt": [{"type": "text", "text": "Explain this module."}], "is_steer": false})
            },
        },
    ]
}

/// The session state files under `home` (one per session).
fn state_files(home: &Home) -> Vec<PathBuf> {
    let dir = home.home.join(".contextstream").join("mid-run-notices");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn read_state(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// Hold `state`'s lock, as another hook of the same session would, for
/// `hold`; returns once the lock is taken.
fn hold_lock(state: &Path, hold: Duration) -> std::thread::JoinHandle<()> {
    use fs2::FileExt;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state.with_extension("lock"))
        .unwrap();
    lock.lock_exclusive().unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(hold);
        lock.unlock().unwrap();
    })
}

/// While another process holds a session's state, each client's session
/// start and prompt wait for it as 1.0.142's did (without a limit of their
/// own): session start then forgets the session's standing window, and
/// neither leaves the `.reset` marker that a hook which stopped waiting would
/// leave.
///
/// To check it against the release, from the repository root:
///
///   git checkout b8d14fcfa50819a338a2971966f2f9277c4d3cb4 -- crates
///   git checkout HEAD -- crates/mcp-server/tests/named_clients_as_released.rs
///   cargo test --locked -p mcp-server --test named_clients_as_released -- --nocapture
///   git checkout HEAD -- crates
#[test]
fn each_named_client_waits_for_a_held_session_state_as_released() {
    const HOLD: Duration = Duration::from_millis(1_800);
    // An API that answers, so that the prompt also records what it delivered.
    let url = api();
    let env = [("CONTEXTSTREAM_API_URL", url.as_str())];
    for client in clients() {
        let home = Home::new();
        // A window that is open: the prompt hook delivered its text once.
        run_hook(&home, client.prompt, &(client.prompt_input)(&home), &env);
        let files = state_files(&home);
        assert_eq!(files.len(), 1, "{}: {files:?}", client.name);
        let state = files[0].clone();
        assert_ne!(
            read_state(&state)["standing_window_started_unix_ms"],
            json!(0),
            "{}",
            client.name
        );

        let holder = hold_lock(&state, HOLD);
        let begun = Instant::now();
        run_hook(
            &home,
            client.session_start,
            &(client.start_input)(&home),
            &env,
        );
        let waited = begun.elapsed();
        holder.join().unwrap();
        println!("{} session start waited {waited:?}", client.name);
        assert!(
            waited >= HOLD - Duration::from_millis(100),
            "{}: session start gave up after {waited:?}",
            client.name
        );
        assert!(
            !state.with_extension("reset").exists(),
            "{}: session start left a reset marker",
            client.name
        );
        assert_eq!(
            read_state(&state)["standing_window_started_unix_ms"]
                .as_u64()
                .unwrap_or(0),
            0,
            "{}: the window was not forgotten",
            client.name
        );

        let holder = hold_lock(&state, HOLD);
        let begun = Instant::now();
        run_hook(&home, client.prompt, &(client.prompt_input)(&home), &env);
        let waited = begun.elapsed();
        holder.join().unwrap();
        println!("{} prompt waited {waited:?}", client.name);
        assert!(
            waited >= HOLD - Duration::from_millis(100),
            "{}: the prompt gave up after {waited:?}",
            client.name
        );
        assert!(
            !state.with_extension("reset").exists(),
            "{}: the prompt left a reset marker",
            client.name
        );
    }
}

// ----------------------------------------------------------------------------
// What Droid is sent, with its rules loaded
// ----------------------------------------------------------------------------

/// The hook context the loopback API answers with: synthetic, in the order
/// and with the tags of a real answer.
fn hook_context() -> String {
    let mut lines = vec![
        "[CONTEXTSTREAM] Default: call context(user_message=\"...\") first. For quick read-only turns, direct read-only calls are allowed.".to_string(),
    ];
    lines.extend(
        (1..=5).map(|n| format!("[PREFERENCE] style: rule_{n}: {{\"value\":\"choice {n}\"}}")),
    );
    lines.extend(
        (1..=5).map(|n| format!("[LESSONS_WARNING] Lesson {n} — check it before you ship")),
    );
    lines.extend((1..=3).map(|n| format!("[DECISION] (today old) Decision number {n}")));
    lines.push(
        "[HOOK CONTEXT] Reuse the same session_id across turns so hook guidance stays coherent."
            .to_string(),
    );
    lines.push(
        "[COACHING] You have corrected the agent on these before — do NOT repeat them:".to_string(),
    );
    lines.extend((1..=5).map(|n| format!("- Coached rule {n}")));
    lines.join("\n")
}

/// A loopback API: `GET /api/v1/context?...` (the session-start hook's
/// startup context) answers three recent decisions; every other request the
/// hook context.
fn api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let context = Arc::new(Mutex::new(hook_context()));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let context = context.clone();
            std::thread::spawn(move || answer(stream, &context));
        }
    });
    url
}

fn answer(mut stream: TcpStream, context: &Mutex<String>) {
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    let header_end = loop {
        let Ok(count) = stream.read(&mut chunk) else {
            return;
        };
        if count == 0 {
            return;
        }
        request.extend_from_slice(&chunk[..count]);
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let headers = String::from_utf8_lossy(&request[..header_end]).to_string();
    let length = headers
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while request.len() < header_end + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => request.extend_from_slice(&chunk[..count]),
        }
    }
    let path = headers.split_whitespace().nth(1).unwrap_or_default();
    let body = if path.starts_with("/api/v1/context?") {
        json!({"recent_decisions": [
            {"title": "Decision number 1"},
            {"title": "Decision number 2"},
            {"title": "Decision number 3"},
        ]})
        .to_string()
    } else {
        json!({ "data": { "context": *context.lock().unwrap() } }).to_string()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// The text Droid hands the model from an answer.
fn droid_text(answer: &Value) -> String {
    answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Droid with ContextStream's rules in its global rules file, in a folder
/// linked to a project whose index is built, with an API that answers the
/// standing rules, three decisions and the coached rules: the session-start
/// text and the first prompt's text are what 1.0.142 sent, byte for byte
/// (the test's folders replaced by `<root>`). Printed with `--nocapture`.
///
/// The two values are those of release 1.0.142
/// (b8d14fcfa50819a338a2971966f2f9277c4d3cb4). To recompute them, run that
/// release's crates with this file, as for the test above.
#[test]
fn droid_with_its_rules_loaded_is_sent_what_1_0_142_sent() {
    use sha2::{Digest, Sha256};
    const SESSION_START: (usize, &str) = (
        1889,
        "b890b10868290a6baaa5446346cf24e8771a4aff12bf2abab820ddd6236f2b19",
    );
    const FIRST_PROMPT: (usize, &str) = (
        1080,
        "28fd9bd9576f5604456dbc4a57e5a29d4b2bd445fe2aff68617bb4e40575853c",
    );
    let home = Home::new();
    let output = home.run(
        &[
            "update-rules",
            "--scope=global",
            "--editors=droid",
            &format!("--workspace-id={WORKSPACE}"),
            "--workspace-name=Example Team",
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::create_dir_all(home.project.join(".contextstream")).unwrap();
    std::fs::write(
        home.project.join(".contextstream").join("config.json"),
        json!({"workspace_id": WORKSPACE, "project_id": PROJECT}).to_string(),
    )
    .unwrap();
    let mut projects = serde_json::Map::new();
    projects.insert(
        home.project.to_string_lossy().to_string(),
        json!({"indexed_at": "2099-01-01T00:00:00Z"}),
    );
    std::fs::write(
        home.home
            .join(".contextstream")
            .join("indexed-projects.json"),
        json!({ "projects": projects }).to_string(),
    )
    .unwrap();

    let url = api();
    let env = [("CONTEXTSTREAM_API_URL", url.as_str())];
    let client = &clients()[0];
    let started = droid_text(&run_hook(
        &home,
        client.session_start,
        &(client.start_input)(&home),
        &env,
    ));
    let prompt = droid_text(&run_hook(
        &home,
        client.prompt,
        &(client.prompt_input)(&home),
        &env,
    ));
    let root = home.home.parent().unwrap().to_string_lossy().to_string();
    let sent: Vec<(&str, String, usize, &str)> = [
        ("session start", started, SESSION_START),
        ("first prompt", prompt, FIRST_PROMPT),
    ]
    .into_iter()
    .map(|(name, text, (bytes, digest))| {
        let text = text.replace(&root, "<root>");
        let found = hex::encode(Sha256::digest(text.as_bytes()));
        println!("droid {name}: {} bytes, sha256 {found}\n{text}", text.len());
        assert!(!text.is_empty(), "droid {name} printed no context");
        (name, format!("{} {found}", text.len()), bytes, digest)
    })
    .collect();
    for (name, found, bytes, digest) in sent {
        assert_eq!(
            found,
            format!("{bytes} {digest}"),
            "what Droid is sent at {name} changed"
        );
    }
}

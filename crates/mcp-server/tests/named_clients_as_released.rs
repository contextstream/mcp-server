//! Factory Droid, Qwen Code, Gemini CLI, GitHub Copilot CLI and Kimi Code
//! behave as release 1.0.142 made them: what their session-start and prompt
//! hooks write, how long they wait for a session's state another process
//! holds, and what they leave behind when they stop waiting. Codex's answer
//! to a prompt with nothing to add is pinned beside Droid's.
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

        // Timed from before the lock is taken: the lock is let go no sooner
        // than `HOLD` after that, so a hook that waited for it took at least
        // that long, however late a busy host runs this thread after it took
        // the lock.
        let begun = Instant::now();
        let holder = hold_lock(&state, HOLD);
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

        let begun = Instant::now();
        let holder = hold_lock(&state, HOLD);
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
    api_answering(hook_context())
}

/// [`api`], with `context` as the hook context.
fn api_answering(context: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let context = Arc::new(Mutex::new(context));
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
    let started = without_the_on_line(&droid_text(&run_hook(
        &home,
        client.session_start,
        &(client.start_input)(&home),
        &env,
    )));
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

/// A session-start text without the line that says ContextStream is on in
/// the folder, which must be there, once, as the text's first line.
///
/// On or off by folder added that line for the clients whose global rules
/// apply only where a ContextStream hook has spoken (Droid is one; Codex is
/// not, and its text is compared whole). Everything else Droid is sent is
/// still what 1.0.142 sent, byte for byte.
fn without_the_on_line(text: &str) -> String {
    const ON_LINE: &str = "[CONTEXTSTREAM] ContextStream is on in this folder.\n";
    assert_eq!(text.matches(ON_LINE).count(), 1, "{text}");
    assert!(
        text.starts_with(ON_LINE) || text.starts_with(&format!("<system-reminder>\n{ON_LINE}")),
        "{text}"
    );
    text.replacen(ON_LINE, "", 1)
}

/// Put ContextStream's rules in `editor`'s global rules file, as setup does.
fn install_rules(home: &Home, editor: &str) {
    let output = home.run(
        &[
            "update-rules",
            "--scope=global",
            &format!("--editors={editor}"),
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
}

/// `text` with the test's folders replaced by `<root>`, printed, and its
/// size and SHA-256 digest as `"<bytes> <digest>"`.
fn size_and_digest(home: &Home, name: &str, text: &str) -> String {
    use sha2::{Digest, Sha256};
    let root = home.home.parent().unwrap();
    let mut text = text.to_string();
    for form in [root.canonicalize().unwrap(), root.to_path_buf()] {
        text = text.replace(&*form.to_string_lossy(), "<root>");
    }
    let found = hex::encode(Sha256::digest(text.as_bytes()));
    println!("{name}: {} bytes, sha256 {found}\n{text}", text.len());
    format!("{} {found}", text.len())
}

/// Droid with its rules loaded, in a Git checkout that is linked here (its
/// own config names the checkout, the project and its repository's id) and
/// has no `indexed-projects.json` entry, while the sync bridge runs (it holds
/// its lock and its heartbeat is fresh): the session-start text says that
/// the bridge uploads the checkout's changes, and is what 1.0.142 sent, byte
/// for byte (the test's folders replaced by `<root>`). Printed with
/// `--nocapture`.
///
/// The value is that of release 1.0.142; to recompute it, run that release's
/// crates with this file, as for the first test.
#[test]
fn droid_in_a_checkout_the_sync_bridge_uploads_is_sent_what_1_0_142_sent() {
    const SESSION_START: (usize, &str) = (
        1905,
        "1c4036cc1895a9c7f251cb6dedfeb360a8eb53666427b820e731b6a363a0c79c",
    );
    const FINGERPRINT: &str = "git-common-dir-v1:01234567-89ab-4cde-8fab-0123456789ab";
    let home = Home::new();
    install_rules(&home, "droid");
    // A Git checkout whose repository carries its id...
    let git = home.project.join(".git");
    std::fs::create_dir_all(git.join("contextstream")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        git.join("contextstream").join("repository-id"),
        format!("{FINGERPRINT}\n"),
    )
    .unwrap();
    // ...linked to the project by its own config.
    std::fs::create_dir_all(home.project.join(".contextstream")).unwrap();
    std::fs::write(
        home.project.join(".contextstream").join("config.json"),
        json!({
            "checkout_root": home.project.canonicalize().unwrap(),
            "workspace_id": WORKSPACE,
            "project_id": PROJECT,
            "repository_fingerprint": FINGERPRINT,
        })
        .to_string(),
    )
    .unwrap();
    // A sync bridge that runs: its lock is held and its heartbeat is fresh.
    let state = home.home.join(".contextstream");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state.join("watch.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    std::fs::write(
        state.join("watch.heartbeat.json"),
        json!({
            "schema_version": 1,
            "role": "hosted_sync_bridge",
            "version": "1.0.142",
            "pid": std::process::id(),
            "owner_id": "01234567-89ab-4cde-8fab-0123456789ab",
            "target_count": 1,
            "refreshed_at": chrono::Utc::now().to_rfc3339(),
        })
        .to_string(),
    )
    .unwrap();

    let url = api();
    let env = [
        ("CONTEXTSTREAM_API_URL", url.as_str()),
        ("CONTEXTSTREAM_WATCH", "1"),
    ];
    let client = &clients()[0];
    let started = without_the_on_line(&droid_text(&run_hook(
        &home,
        client.session_start,
        &(client.start_input)(&home),
        &env,
    )));
    fs2::FileExt::unlock(&lock).unwrap();
    assert!(
        started.contains("the sync bridge uploads its changes as you edit"),
        "{started}"
    );
    assert_eq!(
        size_and_digest(&home, "droid session start, synced", &started),
        format!("{} {}", SESSION_START.0, SESSION_START.1),
        "what Droid is sent at session start in a synced checkout changed"
    );
}

/// What Codex 0.173.0 sends a `SessionStart` hook and a `UserPromptSubmit`
/// hook (recorded; ids changed), as `tests/codex_session_hooks.rs` has them.
fn codex_inputs(home: &Home) -> (Value, Value) {
    let session = "01a23c0c-9b85-7f90-9634-7c3625339183";
    let transcript = home.home.join(format!(
        ".codex/sessions/2026/12/03/rollout-2026-12-03T13-16-28-{session}.jsonl"
    ));
    (
        json!({"session_id": session, "transcript_path": transcript, "cwd": home.project,
            "hook_event_name": "SessionStart", "model": "gpt-6.1-sol",
            "permission_mode": "default", "source": "startup"}),
        json!({"session_id": session, "turn_id": "01a23c0c-9bb2-7eb2-8f60-9c80aad2fb90",
            "transcript_path": transcript, "cwd": home.project,
            "hook_event_name": "UserPromptSubmit", "model": "gpt-6.1-sol",
            "permission_mode": "default", "prompt": "Explain this module."}),
    )
}

/// A session's first prompt whose hook has nothing to add (the rules are
/// loaded and the API's hook context is empty) is answered as 1.0.142
/// answered it: Droid with `{}`, as a client with hook names of its own is
/// answered whenever the text is empty, and Codex with an empty
/// `additionalContext`. Only Claude Code's prompt hook leaves an empty text
/// out (`may_be_empty` in the prompt hook).
///
/// The answers are those of release 1.0.142; to check them, run that
/// release's crates with this file, as for the first test.
#[test]
fn a_first_prompt_with_nothing_to_add_is_answered_as_1_0_142_answered_it() {
    let url = api_answering(String::new());
    let env = [("CONTEXTSTREAM_API_URL", url.as_str())];

    let home = Home::new();
    install_rules(&home, "droid");
    let droid = &clients()[0];
    run_hook(
        &home,
        droid.session_start,
        &(droid.start_input)(&home),
        &env,
    );
    let answer = run_hook(&home, droid.prompt, &(droid.prompt_input)(&home), &env);
    println!("droid first prompt with nothing to add: {answer}");
    assert_eq!(answer, json!({}), "droid");

    let home = Home::new();
    install_rules(&home, "codex");
    let (start, prompt) = codex_inputs(&home);
    run_hook(&home, "session-start", &start, &env);
    let answer = run_hook(&home, "user-prompt-submit", &prompt, &env);
    println!("codex first prompt with nothing to add: {answer}");
    assert_eq!(
        answer,
        json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": ""}}),
        "codex"
    );
}

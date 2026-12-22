//! The agent-overhead opt-ins (`CONTEXTSTREAM_EXHAUSTIVE_RULE`, `CONTEXTSTREAM_HOOK_INIT`,
//! `CONTEXTSTREAM_TOOLSET=lean`) change nothing a session is given while they are off: the
//! session-start text is byte for byte what it is with no setting at all, and the prompt hook makes
//! no `init` call of its own. Turned on, each adds what it says, and the prompt hook's `init` keeps
//! to its budget when the API is slow. The session-start sections are asked for the folder's
//! project.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT: &str = "22222222-2222-4222-8222-222222222222";
const SESSION: &str = "33333333-3333-4333-8333-333333333333";

/// A request's method and path, without its query and protocol.
fn route(line: &str) -> String {
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    format!("{method} {}", path.split('?').next().unwrap_or_default())
}

/// A local API that keeps each request's first line and answers 404, or, for a request whose
/// route is in `slow`, a 500 after `delay`.
fn api(delay: Duration, slow: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let slow = Arc::new(slow);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let record = Arc::clone(&record);
            let slow = Arc::clone(&slow);
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                let held = slow.contains(&route(&line));
                record.lock().unwrap().push(line);
                if held {
                    std::thread::sleep(delay);
                    let _ = stream.write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                    return;
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            });
        }
    });
    (url, seen)
}

/// A home and a folder whose config names the workspace and the project.
fn bound_folder() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a home");
    let project = home.path().join("project");
    std::fs::create_dir_all(project.join(".contextstream")).unwrap();
    std::fs::write(
        project.join(".contextstream").join("config.json"),
        serde_json::json!({ "workspace_id": WORKSPACE, "project_id": PROJECT }).to_string(),
    )
    .unwrap();
    home
}

/// Run `contextstream-mcp hook <name>` in `home`'s project with `input` and the settings in `env`;
/// its `additionalContext` and how long it took.
fn hook(
    home: &Path,
    url: &str,
    name: &str,
    input: serde_json::Value,
    env: &[(&str, &str)],
) -> (String, Duration) {
    let project = home.join("project");
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    command
        .args(["hook", name])
        .current_dir(&project)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", url)
        .env("CONTEXTSTREAM_API_KEY", "a-made-up-key");
    for (key, value) in env {
        command.env(key, value);
    }
    let started = Instant::now();
    let mut child = command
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
    let took = started.elapsed();
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    // Each run has a home of its own; its path is the one difference allowed.
    let context = printed["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .replace(home.to_string_lossy().as_ref(), "<HOME>");
    (context, took)
}

/// How many requests the API has seen, once no new one has come for a while. A hook hands part of
/// its work to a process of its own, and on a busy machine that process asks after the hook has
/// ended: counted right away, its request would belong to whatever runs next.
fn settled(seen: &Mutex<Vec<String>>) -> usize {
    const QUIET: Duration = Duration::from_millis(1500);
    let limit = Instant::now() + Duration::from_secs(60);
    let mut count = seen.lock().unwrap().len();
    let mut since = Instant::now();
    while since.elapsed() < QUIET && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(50));
        let now = seen.lock().unwrap().len();
        if now != count {
            count = now;
            since = Instant::now();
        }
    }
    count
}

fn session_start(home: &Path, url: &str, env: &[(&str, &str)]) -> String {
    let input = serde_json::json!({
        "session_id": SESSION,
        "cwd": home.join("project"),
        "hook_event_name": "SessionStart",
        "source": "startup"
    });
    hook(home, url, "session-start", input, env).0
}

fn prompt(home: &Path, url: &str, env: &[(&str, &str)]) -> (String, Duration) {
    let input = serde_json::json!({
        "session_id": SESSION,
        "cwd": home.join("project"),
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Where is the retry policy configured?"
    });
    hook(home, url, "user-prompt-submit", input, env)
}

/// The exhaustive rule's sentence and the hook-init line, as the session-start text carries them.
const EXHAUSTIVE_RULE: &str = "is final for that text";
const HOOK_INIT_LINE: &str = "ContextStream runs init with your first message";

#[test]
fn the_session_start_opt_ins_change_nothing_while_off_and_add_their_text_when_on() {
    let (url, seen) = api(Duration::ZERO, Vec::new());
    let text = |env: &[(&str, &str)]| session_start(bound_folder().path(), &url, env);

    let default = text(&[]);
    assert!(
        default.contains(&format!("project_id=\"{PROJECT}\"")),
        "the folder's init call: {default}"
    );
    assert!(!default.contains(EXHAUSTIVE_RULE), "{default}");
    assert!(!default.contains(HOOK_INIT_LINE), "{default}");
    // Off, or another toolset, is the text with no setting, byte for byte.
    for off in [
        &[("CONTEXTSTREAM_EXHAUSTIVE_RULE", "off")][..],
        &[("CONTEXTSTREAM_HOOK_INIT", "off")][..],
        &[("CONTEXTSTREAM_HOOK_INIT", "0")][..],
        &[("CONTEXTSTREAM_TOOLSET", "complete")][..],
        &[("CONTEXTSTREAM_TOOLSET", "standard")][..],
    ] {
        assert_eq!(text(off), default, "{off:?}");
    }
    for on in [
        &[("CONTEXTSTREAM_EXHAUSTIVE_RULE", "on")][..],
        &[("CONTEXTSTREAM_TOOLSET", "lean")][..],
    ] {
        let with = text(on);
        assert!(with.contains(EXHAUSTIVE_RULE), "{on:?}: {with}");
        assert!(!with.contains(HOOK_INIT_LINE), "{on:?}: {with}");
    }
    let with = text(&[("CONTEXTSTREAM_HOOK_INIT", "on")]);
    assert!(with.contains(HOOK_INIT_LINE), "{with}");
    assert!(
        with.contains("mcp__contextstream__init("),
        "the call stays named: {with}"
    );
    assert!(!with.contains(EXHAUSTIVE_RULE), "{with}");

    // Every session-start above asked for the folder's project's sections.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let asked: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("GET /api/v1/context?"))
            .cloned()
            .collect();
        if asked.len() >= 9 || Instant::now() >= deadline {
            assert!(!asked.is_empty(), "no GET /api/v1/context was made");
            for line in &asked {
                assert!(
                    line.contains(&format!("workspace_id={WORKSPACE}"))
                        && line.contains(&format!("project_id={PROJECT}")),
                    "{line}"
                );
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_prompt_hook_calls_no_init_of_its_own_unless_turned_on_and_keeps_to_its_budget() {
    // What the prompt hook asked, by route, after its session's start.
    let routes = |seen: &Arc<Mutex<Vec<String>>>, from: usize| -> Vec<String> {
        let mut routes: Vec<String> = seen.lock().unwrap()[from..]
            .iter()
            .map(|line| route(line.as_str()))
            .collect();
        routes.sort();
        routes.dedup();
        routes
    };
    let on = [("CONTEXTSTREAM_HOOK_INIT", "on")];
    let run = |url: &str, seen: &Arc<Mutex<Vec<String>>>, env: &[(&str, &str)]| {
        let home = bound_folder();
        session_start(home.path(), url, env);
        let from = settled(seen);
        let (text, took) = prompt(home.path(), url, env);
        settled(seen);
        (text, took, routes(seen, from))
    };

    // Off, and on with no server for the session (the server runs the hook's init since review M1
    // of ticket f2ef22bd): the hook steps aside, asks the API nothing more, prints what it prints
    // off, and does not wait.
    let (url, seen) = api(Duration::ZERO, Vec::new());
    let (off, _, asked_off) = run(&url, &seen, &[]);
    let (stepped_aside, took, asked_on) = run(&url, &seen, &on);
    assert!(
        asked_off
            .iter()
            .all(|asked| !asked.contains("/session/init")),
        "off, the prompt hook ran init: {asked_off:?}"
    );
    assert_eq!(
        asked_on, asked_off,
        "with no server the hook asks nothing more"
    );
    assert!(
        !stepped_aside.contains("[CONTEXTSTREAM INIT]"),
        "{stepped_aside}"
    );
    assert_eq!(
        stepped_aside, off,
        "with no server the hook prints what it prints off"
    );
    assert!(
        took < Duration::from_secs(15),
        "the prompt hook waited {took:?} with no server"
    );
}

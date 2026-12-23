//! Drive the real prompt hook over several prompts of one session: the
//! standing text (workflow block, preferences, lessons, decisions, coaching)
//! goes out once per window, a coordination notice is printed once and then
//! counted, and what belongs to a single prompt is never left out.
//!
//! Every run gets its own HOME and a loopback API that answers with synthetic
//! hook context of the shape the real API sends, so nothing touches the
//! developer's configuration or the network.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const COACHING_HEADER: &str =
    "[COACHING] You have corrected the agent on these before — do NOT repeat them:";
const ITEM_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const NOTICE_A1: &str = "10101010-1010-4010-8010-101010101010";
const NOTICE_A2: &str = "20202020-2020-4020-8020-202020202020";
const ITEM_B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const NOTICE_B1: &str = "30303030-3030-4030-8030-303030303030";

/// The text `POST /api/v1/context/hook` answers with: synthetic, in the order
/// and with the tags of a real answer.
#[derive(Clone)]
struct HookText {
    preferences: Vec<String>,
    decisions: Vec<String>,
    coaching: Vec<String>,
    notices: Vec<String>,
    instruct: Vec<String>,
}

impl HookText {
    fn new() -> Self {
        Self {
            preferences: (1..=5)
                .map(|n| format!("[PREFERENCE] style: rule_{n}: {{\"value\":\"choice {n}\"}}"))
                .collect(),
            decisions: (1..=3)
                .map(|n| format!("[DECISION] (today old) Decision number {n}"))
                .collect(),
            coaching: (1..=5).map(|n| format!("- Coached rule {n}")).collect(),
            notices: Vec::new(),
            instruct: Vec::new(),
        }
    }

    fn render(&self) -> String {
        let mut lines: Vec<String> = vec![
            "[CONTEXTSTREAM] Default: call context(user_message=\"...\") first. For quick read-only turns, direct read-only calls are allowed.".to_string(),
        ];
        lines.extend(self.preferences.iter().cloned());
        lines.extend(
            (1..=5).map(|n| format!("[LESSONS_WARNING] Lesson {n} — check it before you ship")),
        );
        lines.extend(self.decisions.iter().cloned());
        lines.push(
            "[HOOK CONTEXT] Reuse the same session_id across turns so hook guidance stays coherent."
                .to_string(),
        );
        if !self.coaching.is_empty() {
            lines.push(COACHING_HEADER.to_string());
            lines.extend(self.coaching.iter().cloned());
        }
        lines.extend(self.notices.iter().cloned());
        lines.extend(self.instruct.iter().cloned());
        lines.join("\n")
    }
}

fn notice(item: &str, notice_id: &str, text: &str) -> String {
    format!(
        "[COORDINATION] (info) from Acme/widgets: item={item} {text} — ack via coordination(action=\"ack\", notice_id=\"{notice_id}\") or reply via coordination(action=\"reply\", notice_id=\"{notice_id}\", message=\"...\")"
    )
}

fn note(lines: usize, ago: &str) -> String {
    format!("[CONTEXTSTREAM] Standing guidance ({lines} lines) was shown {ago} and still applies.")
}

fn line_count(text: &str) -> usize {
    text.lines().filter(|line| !line.trim().is_empty()).count()
}

/// A loopback API: answers every request with the hook context it holds now,
/// and keeps the path and body of each request.
struct Api {
    url: String,
    context: Arc<Mutex<String>>,
    /// What `GET /api/v1/context` (the session-start hook's startup context)
    /// is answered with.
    startup: Arc<Mutex<Value>>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl Api {
    fn start(text: &HookText) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let context = Arc::new(Mutex::new(text.render()));
        let startup = Arc::new(Mutex::new(json!({
            "recent_decisions": [
                {"title": "Decision number 1"},
                {"title": "Decision number 2"},
                {"title": "Decision number 3"},
            ]
        })));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (serving, seen, starting) = (context.clone(), requests.clone(), startup.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (serving, seen, starting) = (serving.clone(), seen.clone(), starting.clone());
                std::thread::spawn(move || answer(stream, &serving, &seen, &starting));
            }
        });
        Self {
            url,
            context,
            startup,
            requests,
        }
    }

    fn serve(&self, text: &HookText) {
        *self.context.lock().unwrap() = text.render();
    }

    /// The bodies of the prompt hook's own requests, in order.
    fn hook_requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/api/v1/context/hook")
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect()
    }
}

fn answer(
    mut stream: TcpStream,
    context: &Mutex<String>,
    requests: &Mutex<Vec<(String, String)>>,
    startup: &Mutex<Value>,
) {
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
    let path = headers
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string();
    let sent = String::from_utf8_lossy(&request[header_end..]).to_string();
    requests.lock().unwrap().push((path.clone(), sent));
    let body = if path.starts_with("/api/v1/context?") {
        startup.lock().unwrap().to_string()
    } else {
        json!({ "data": { "context": *context.lock().unwrap() } }).to_string()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

struct Sandbox {
    home: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
        }
    }

    /// Runs one hook and returns its standard output. `api`: the loopback API
    /// and a key for it; without, no key and an address nothing listens on.
    fn hook(&self, hook: &str, input: Value, api: Option<&Api>, env: &[(&str, &str)]) -> String {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(["hook", hook, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("HOME", self.home.path())
            .env("CLAUDE_CONFIG_DIR", self.home.path().join(".claude"))
            .env(
                "CONTEXTSTREAM_API_URL",
                api.map_or("http://127.0.0.1:9", |api| api.url.as_str()),
            )
            .current_dir(self.home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if api.is_some() {
            command.env("CONTEXTSTREAM_API_KEY", "loopback-test-key");
        }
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
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{hook}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// One prompt the way Claude Code sends it; returns the `additionalContext`
    /// after checking the output is one line of the JSON both hosts accept.
    fn prompt_with(
        &self,
        api: Option<&Api>,
        session: Option<&str>,
        prompt: &str,
        env: &[(&str, &str)],
    ) -> String {
        let mut input = json!({
            "hook_event_name": "UserPromptSubmit",
            "cwd": self.home.path(),
            "prompt": prompt,
        });
        if let Some(session) = session {
            input["session_id"] = json!(session);
        }
        additional_context(&self.hook("user-prompt-submit", input, api, env))
    }

    fn prompt(&self, api: &Api, session: &str) -> String {
        self.prompt_with(Some(api), Some(session), "Explain this module.", &[])
    }

    fn state_dir(&self) -> PathBuf {
        self.home.path().join(".contextstream/mid-run-notices")
    }

    /// The state files of the sessions that ran in this HOME.
    fn state_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.state_dir())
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

    fn only_state(&self) -> (PathBuf, Value) {
        let files = self.state_files();
        assert_eq!(files.len(), 1, "one session, one state file: {files:?}");
        let state = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        (files[0].clone(), state)
    }

    /// Lets `secs` pass for the session: its window start and the full
    /// copies of its notices move that far into the past.
    fn age(&self, secs: u64) {
        self.change_state(|state| {
            let mut state: Value = serde_json::from_slice(&state).unwrap();
            let started = state["standing_window_started_unix_ms"].as_u64().unwrap();
            state["standing_window_started_unix_ms"] = json!(started - secs * 1_000);
            if let Some(copies) = state
                .get_mut("standing_notice_copies")
                .and_then(Value::as_array_mut)
            {
                for copy in copies {
                    let at = copy["at_unix_ms"].as_u64().unwrap();
                    copy["at_unix_ms"] = json!(at - secs * 1_000);
                }
            }
            state.to_string().into_bytes()
        });
    }

    /// Changes the session's state file under its lock, as every hook does. A
    /// prompt that printed a coordination notice leaves a process behind
    /// (`hook mid-run-confirm`) that reads the state, changes it and writes it
    /// back: a change made between the two without the lock is undone.
    fn change_state(&self, change: impl FnOnce(Vec<u8>) -> Vec<u8>) {
        use fs2::FileExt;
        let (path, _) = self.only_state();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .unwrap();
        lock.lock_exclusive().unwrap();
        let state = std::fs::read(&path).unwrap();
        std::fs::write(&path, change(state)).unwrap();
    }
}

/// The one line that stands for notices printed in full earlier.
fn counted(ids: &[&str]) -> String {
    let (noun, verb) = if ids.len() == 1 {
        ("notice", "is")
    } else {
        ("notices", "are")
    };
    let rest: String = ids[1..].iter().map(|id| format!(" / \"{id}\"")).collect();
    format!(
        "[COORDINATION] {} {noun} shown earlier {verb} still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{}\"){rest}, or read coordination(action=\"inbox\").",
        ids.len(),
        ids[0]
    )
}

/// The context of a Claude Code or Codex prompt hook output. The output is
/// one line of compact JSON with only the fields both hosts accept.
fn additional_context(stdout: &str) -> String {
    let line = stdout.strip_suffix('\n').expect("the output ends its line");
    assert!(!line.contains('\n'), "one line of JSON: {stdout}");
    let output: Value = serde_json::from_str(line).expect("one complete JSON object");
    assert_eq!(output.as_object().unwrap().len(), 1, "{output}");
    let specific = output["hookSpecificOutput"].as_object().unwrap();
    assert_eq!(specific.len(), 2);
    assert_eq!(specific["hookEventName"], "UserPromptSubmit");
    let context = specific["additionalContext"].as_str().unwrap();
    assert!(!context.trim().is_empty(), "never an empty context");
    context.to_string()
}

#[test]
fn the_first_prompt_is_full_and_the_second_carries_one_line() {
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();

    let first = sandbox.prompt_with(Some(&api), Some("s1"), "First question.", &[]);
    let (workflow, rest) = first.split_once("\n\n").unwrap();
    assert!(workflow.starts_with("[CONTEXTSTREAM WORKFLOW "), "{first}");
    assert_eq!(line_count(workflow), 7, "header and six numbered steps");
    assert_eq!(rest, text.render());

    let second = sandbox.prompt_with(Some(&api), Some("s1"), "Second question.", &[]);
    assert_eq!(second, note(line_count(&first), "under a minute ago"));

    // What the hook does besides printing still happens with every prompt:
    // the API call that checks the session in for coordination, and the
    // record the mid-run poll reads. Nothing asks the API to acknowledge.
    let requests = api.hook_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["task_summary"], "First question.");
    assert_eq!(requests[1]["task_summary"], "Second question.");
    for request in &requests {
        assert_eq!(request["hook_type"], "user_prompt_submit");
        assert_eq!(request["session_id"], "s1");
        assert_eq!(
            request["consume_notices"],
            serde_json::json!(false),
            "{request}"
        );
    }
    let (_, state) = sandbox.only_state();
    assert_eq!(state["seen_preference_lines"].as_array().unwrap().len(), 5);
    assert_eq!(state["seen_lesson_lines"].as_array().unwrap().len(), 5);
}

#[test]
fn what_is_new_inside_the_window_is_delivered_with_the_note() {
    let mut text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let first = sandbox.prompt(&api, "s1");

    // A new decision takes the place of the oldest.
    text.decisions.remove(2);
    text.decisions
        .insert(0, "[DECISION] (today old) A decision made just now".into());
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!(
            "{}\n[DECISION] (today old) A decision made just now",
            note(line_count(&first) - 1, "under a minute ago")
        )
    );

    // A preference set that changed: the preference that is new, alone.
    text.preferences[4] = "[PREFERENCE] style: rule_5: {\"value\":\"changed\"}".into();
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!(
            "{}\n[PREFERENCE] style: rule_5: {{\"value\":\"changed\"}}",
            note(line_count(&first) - 1, "under a minute ago")
        )
    );
}

#[test]
fn a_coaching_block_comes_with_its_header_and_so_does_a_new_bullet() {
    let mut text = HookText::new();
    let bullets = std::mem::take(&mut text.coaching);
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let first = sandbox.prompt(&api, "s1");
    assert!(!first.contains("[COACHING]"));

    text.coaching = bullets.clone();
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!(
            "{}\n{COACHING_HEADER}\n{}",
            note(line_count(&first), "under a minute ago"),
            bullets.join("\n")
        )
    );

    text.coaching.push("- A rule learned a moment ago".into());
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!(
            "{}\n{COACHING_HEADER}\n- A rule learned a moment ago",
            note(line_count(&first) + bullets.len(), "under a minute ago")
        )
    );
}

#[test]
fn a_coordination_notice_is_printed_once_then_counted_until_it_is_gone() {
    let mut text = HookText::new();
    let notice_a = notice(
        ITEM_A,
        NOTICE_A1,
        "Migration 12 is claimed by another session.",
    );
    text.notices.push(notice_a.clone());
    let api = Api::start(&text);
    let sandbox = Sandbox::new();

    let first = sandbox.prompt(&api, "s1");
    assert!(first.ends_with(&notice_a), "{first}");
    let standing = line_count(&first) - 1;

    let counted_a1 = format!(
        "[COORDINATION] 1 notice shown earlier is still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{NOTICE_A1}\"), or read coordination(action=\"inbox\")."
    );
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!("{}\n{counted_a1}", note(standing, "under a minute ago"))
    );

    // A second notice is printed in full while the first is counted.
    let notice_b = notice(ITEM_B, NOTICE_B1, "Both sessions edit the importer.");
    text.notices.push(notice_b.clone());
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!(
            "{}\n{notice_b}\n{counted_a1}",
            note(standing, "under a minute ago")
        )
    );

    // The same item under a new notice id is not printed again.
    text.notices[0] = notice(
        ITEM_A,
        NOTICE_A2,
        "Migration 12 is claimed by another session.",
    );
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!(
            "{}\n[COORDINATION] 2 notices shown earlier are still unacknowledged: ack via coordination(action=\"ack\", notice_id=\"{NOTICE_A2}\") / \"{NOTICE_B1}\", or read coordination(action=\"inbox\").",
            note(standing, "under a minute ago")
        )
    );

    // Acknowledged: the API sends them no more, and the count goes.
    text.notices.clear();
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        note(standing, "under a minute ago")
    );

    // The prompt hook never asked the API to acknowledge a notice.
    for request in api.hook_requests() {
        assert_eq!(
            request["consume_notices"],
            serde_json::json!(false),
            "{request}"
        );
    }
}

#[test]
fn when_the_window_has_passed_the_prompt_is_full_again() {
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let first = sandbox.prompt(&api, "s1");

    // Nine minutes in, the default window of 600 s still holds.
    sandbox.age(540);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        note(line_count(&first), "9 min ago")
    );

    sandbox.age(61);
    assert_eq!(sandbox.prompt(&api, "s1"), first);
    // That delivery started a new window.
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        note(line_count(&first), "under a minute ago")
    );

    // A shorter window from the environment.
    let short = [("CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS", "120")];
    sandbox.age(121);
    assert_eq!(
        sandbox.prompt_with(Some(&api), Some("s1"), "Explain this module.", &short),
        first
    );
}

#[test]
fn a_notice_is_in_full_once_per_session_and_again_after_thirty_minutes() {
    let mut text = HookText::new();
    let notice_a = notice(
        ITEM_A,
        NOTICE_A1,
        "Migration 12 is claimed by another session.",
    );
    text.notices.push(notice_a.clone());
    let api = Api::start(&text);
    let sandbox = Sandbox::new();

    let first = sandbox.prompt(&api, "s1");
    let standing = first
        .strip_suffix(&format!("\n{notice_a}"))
        .expect("the notice ends the first prompt")
        .to_string();
    let one_line = note(line_count(&standing), "under a minute ago");

    // Ten minutes and twenty minutes in, the standing text is due in full.
    // The notice was shown at the start: it is counted, not printed again.
    for minutes in [10, 20] {
        sandbox.age(601);
        assert_eq!(
            sandbox.prompt(&api, "s1"),
            format!("{standing}\n{}", counted(&[NOTICE_A1])),
            "{minutes} min"
        );
    }

    // A different notice arrives meanwhile: in full once, then counted too.
    let notice_b = notice(ITEM_B, NOTICE_B1, "Both sessions edit the importer.");
    text.notices.push(notice_b.clone());
    api.serve(&text);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!("{one_line}\n{notice_b}\n{}", counted(&[NOTICE_A1]))
    );
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!("{one_line}\n{}", counted(&[NOTICE_A1, NOTICE_B1]))
    );

    // Thirty minutes after its full copy and still pending: the first notice
    // is in full again. The second, ten minutes old, stays counted.
    sandbox.age(601);
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!("{standing}\n{notice_a}\n{}", counted(&[NOTICE_B1]))
    );
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!("{one_line}\n{}", counted(&[NOTICE_A1, NOTICE_B1]))
    );

    // After a compaction the model no longer sees either: both in full.
    sandbox.hook(
        "post-compact",
        json!({"hook_event_name": "PostCompact", "session_id": "s1", "cwd": sandbox.home.path(), "trigger": "auto"}),
        None,
        &[],
    );
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!("{standing}\n{notice_a}\n{notice_b}")
    );
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        format!("{one_line}\n{}", counted(&[NOTICE_A1, NOTICE_B1]))
    );

    // A shorter notice window from the environment.
    let short = [("CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS", "120")];
    sandbox.age(121);
    assert_eq!(
        sandbox.prompt_with(Some(&api), Some("s1"), "Explain this module.", &short),
        format!(
            "{}\n{notice_a}\n{notice_b}",
            note(line_count(&standing), "2 min ago")
        )
    );
}

#[test]
fn a_notice_window_of_zero_prints_pending_notices_with_every_prompt() {
    let mut text = HookText::new();
    let notice_a = notice(
        ITEM_A,
        NOTICE_A1,
        "Migration 12 is claimed by another session.",
    );
    text.notices.push(notice_a.clone());
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let every_prompt = [("CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS", "0")];
    let prompt = || {
        sandbox.prompt_with(
            Some(&api),
            Some("s1"),
            "Explain this module.",
            &every_prompt,
        )
    };

    let first = prompt();
    assert!(first.ends_with(&notice_a), "{first}");
    // The standing lines are still left out; the notice is there every time.
    for _ in 0..2 {
        assert_eq!(
            prompt(),
            format!(
                "{}\n{notice_a}",
                note(line_count(&first) - 1, "under a minute ago")
            )
        );
    }
}

#[test]
fn a_window_of_zero_repeats_everything_with_every_prompt() {
    let mut text = HookText::new();
    text.notices
        .push(notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed."));
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let off = [("CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS", "0")];

    let first = sandbox.prompt_with(Some(&api), Some("s1"), "Explain this module.", &off);
    assert!(first.ends_with(&text.render()));
    for _ in 0..2 {
        assert_eq!(
            sandbox.prompt_with(Some(&api), Some("s1"), "Explain this module.", &off),
            first
        );
    }
    // Nothing of the throttle is kept for a session that has it off.
    let (_, state) = sandbox.only_state();
    assert!(state.get("standing_window_started_unix_ms").is_none());
    assert!(state.get("standing_line_hashes").is_none());
}

#[test]
fn a_prompt_without_a_session_id_gets_everything_every_time() {
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();

    let first = sandbox.prompt_with(Some(&api), None, "Explain this module.", &[]);
    assert!(first.ends_with(&text.render()));
    for _ in 0..2 {
        assert_eq!(
            sandbox.prompt_with(Some(&api), None, "Explain this module.", &[]),
            first
        );
    }
    let (_, state) = sandbox.only_state();
    assert!(state.get("standing_window_started_unix_ms").is_none());
}

#[test]
fn session_start_and_post_compact_make_the_next_prompt_full() {
    let mut text = HookText::new();
    text.notices
        .push(notice(ITEM_A, NOTICE_A1, "Migration 12 is claimed."));
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let cwd = sandbox.home.path();

    let first = sandbox.prompt(&api, "s1");
    let resets = [
        (
            "session-start",
            json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": cwd, "source": "startup"}),
        ),
        (
            "session-start",
            json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": cwd, "source": "resume"}),
        ),
        (
            "session-start",
            json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": cwd, "source": "compact"}),
        ),
        (
            "post-compact",
            json!({"hook_event_name": "PostCompact", "session_id": "s1", "cwd": cwd, "trigger": "auto"}),
        ),
        // Codex takes no context from PostCompact; the reset still happens.
        (
            "post-compact",
            json!({"hook_event_name": "PostCompact", "session_id": "s1", "cwd": cwd, "trigger": "auto", "turn_id": "t1", "model": "gpt-5"}),
        ),
    ];
    for (hook, input) in resets {
        let throttled = sandbox.prompt(&api, "s1");
        assert_ne!(throttled, first, "inside the window before {hook}");
        assert!(throttled.len() < first.len() / 4);

        // Another session's lifecycle event changes nothing for this one.
        let mut other = input.clone();
        other["session_id"] = json!("s2");
        sandbox.hook(hook, other, None, &[]);
        assert_eq!(sandbox.prompt(&api, "s1"), throttled);

        sandbox.hook(hook, input.clone(), None, &[]);
        assert_eq!(
            sandbox.prompt(&api, "s1"),
            first,
            "full after {hook}: {input}"
        );
    }
}

#[test]
fn a_state_file_that_cannot_be_used_costs_no_guidance() {
    let text = HookText::new();
    let api = Api::start(&text);

    // Corrupt state: the prompt is full, and the state is rebuilt from it.
    let sandbox = Sandbox::new();
    let first = sandbox.prompt(&api, "s1");
    let throttled = sandbox.prompt(&api, "s1");
    assert_ne!(throttled, first);
    sandbox.change_state(|_| b"{\"standing_window_started_unix_ms\": \"not a number".to_vec());
    assert_eq!(sandbox.prompt(&api, "s1"), first);
    assert_eq!(sandbox.prompt(&api, "s1"), throttled);

    // Valid JSON of the wrong shape is no state either.
    sandbox.change_state(|_| b"[1, 2, 3]".to_vec());
    assert_eq!(sandbox.prompt(&api, "s1"), first);

    // No place to keep state at all: every prompt is full.
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.home.path().join(".contextstream")).unwrap();
    std::fs::write(sandbox.state_dir(), b"a file where the folder would be").unwrap();
    let first = sandbox.prompt(&api, "s1");
    assert!(first.ends_with(&text.render()));
    for _ in 0..2 {
        assert_eq!(sandbox.prompt(&api, "s1"), first);
    }
}

#[test]
fn guidance_chosen_from_the_prompt_is_delivered_with_every_prompt() {
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let first = sandbox.prompt(&api, "s1");
    let one_line = note(line_count(&first), "under a minute ago");

    for (prompt, marker) in [
        (
            "Please save this decision for future reference.",
            "CONTEXTSTREAM DOCUMENT STORAGE",
        ),
        (
            "Please save this decision for future reference.",
            "CONTEXTSTREAM DOCUMENT STORAGE",
        ),
        ("Prepare a handoff for the next agent.", "CANONICAL HANDOFF"),
        ("Pick up where we left off.", "[CONTEXTSTREAM RESUME]"),
        ("Pick up where we left off.", "[CONTEXTSTREAM RESUME]"),
    ] {
        let context = sandbox.prompt_with(Some(&api), Some("s1"), prompt, &[]);
        let (standing, guidance) = context.split_once("\n\n").expect("two parts");
        assert_eq!(standing, one_line, "{prompt}");
        assert!(guidance.contains(marker), "{prompt}: {context}");
    }
}

#[test]
fn instruct_entries_are_delivered_with_every_prompt() {
    let mut text = HookText::new();
    text.instruct
        .push("[INSTRUCT] Answer in French until told otherwise.".into());
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let first = sandbox.prompt(&api, "s1");
    assert!(first.ends_with("[INSTRUCT] Answer in French until told otherwise."));
    for _ in 0..2 {
        assert_eq!(
            sandbox.prompt(&api, "s1"),
            format!(
                "{}\n[INSTRUCT] Answer in French until told otherwise.",
                note(line_count(&first) - 1, "under a minute ago")
            )
        );
    }
}

#[test]
fn two_sessions_do_not_affect_each_other() {
    let mut text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();

    let first = sandbox.prompt(&api, "s1");
    assert_eq!(
        sandbox.prompt(&api, "s2"),
        first,
        "the other session's first"
    );
    let one_line = note(line_count(&first), "under a minute ago");
    assert_eq!(sandbox.prompt(&api, "s1"), one_line);
    assert_eq!(sandbox.prompt(&api, "s2"), one_line);
    assert_eq!(sandbox.state_files().len(), 2);

    // What is new is new to each of them.
    text.decisions[0] = "[DECISION] (today old) A decision made just now".into();
    api.serve(&text);
    for session in ["s1", "s2", "s3"] {
        let context = sandbox.prompt(&api, session);
        assert!(
            context.contains("A decision made just now"),
            "{session}: {context}"
        );
    }
}

#[test]
fn the_throttle_does_not_depend_on_mid_run_notices() {
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let off = [("CONTEXTSTREAM_MID_RUN_NOTICES", "0")];

    let first = sandbox.prompt_with(Some(&api), Some("s1"), "Explain this module.", &off);
    assert!(first.ends_with(&text.render()));
    assert_eq!(
        sandbox.prompt_with(Some(&api), Some("s1"), "Explain this module.", &off),
        note(line_count(&first), "under a minute ago")
    );
    // The mid-run record itself stays off.
    let (_, state) = sandbox.only_state();
    assert!(state["seen_preference_lines"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn the_static_reminder_is_whole_the_first_time_and_then_left_out() {
    // No credentials: the static reminder from the first prompt on.
    let sandbox = Sandbox::new();
    let first = sandbox.prompt_with(None, Some("s1"), "Explain this module.", &[]);
    assert!(first.contains("[CONTEXTSTREAM EXTENDED GUIDANCE]"));
    assert!(first.ends_with("[END]"));
    assert_eq!(
        sandbox.prompt_with(None, Some("s1"), "Explain this module.", &[]),
        note(line_count(&first), "under a minute ago")
    );

    // The API answers the first prompt and is unreachable for the second:
    // the reminder is new to the session and goes out whole, once.
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    let online = sandbox.prompt(&api, "s1");
    let key = [("CONTEXTSTREAM_API_KEY", "loopback-test-key")];
    let offline = sandbox.prompt_with(None, Some("s1"), "Explain this module.", &key);
    let reminder = &first[first.find("[CONTEXTSTREAM EXTENDED GUIDANCE]").unwrap()..];
    assert_eq!(
        offline,
        format!("{}\n{reminder}", note(7, "under a minute ago"))
    );
    assert_eq!(
        sandbox.prompt_with(None, Some("s1"), "Explain this module.", &key),
        note(7 + line_count(reminder), "under a minute ago")
    );
    // Back online inside the window: the hook context was shown already.
    assert_eq!(
        sandbox.prompt(&api, "s1"),
        note(line_count(&online), "under a minute ago")
    );
}

#[test]
fn codex_is_throttled_like_claude_code_and_other_formats_are_not() {
    let text = HookText::new();
    let api = Api::start(&text);

    // Codex sends the same event with a turn id and a model.
    let sandbox = Sandbox::new();
    let codex = |prompt: &str| {
        additional_context(&sandbox.hook(
            "user-prompt-submit",
            json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "codex-1",
                "turn_id": "turn-1",
                "model": "gpt-5",
                "cwd": sandbox.home.path(),
                "prompt": prompt,
            }),
            Some(&api),
            &[],
        ))
    };
    let first = codex("Explain this module.");
    assert!(first.ends_with(&text.render()));
    assert_eq!(
        codex("And this one."),
        note(line_count(&first), "under a minute ago")
    );

    // A Cline-format editor has no session-start hook to make the next prompt
    // full after a compaction, so it keeps getting everything.
    let sandbox = Sandbox::new();
    let cline = || {
        let stdout = sandbox.hook(
            "user-prompt-submit",
            json!({
                "hookName": "UserPromptSubmit",
                "sessionId": "cline-1",
                "workspaceRoots": [sandbox.home.path()],
                "prompt": "Explain this module.",
            }),
            Some(&api),
            &[],
        );
        let output: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(output["cancel"], false);
        output["contextModification"].as_str().unwrap().to_string()
    };
    let first = cline();
    assert!(first.contains(&text.render()));
    assert_eq!(cline(), first);
    assert_eq!(cline(), first);
}

const WORKSPACE: &str = "17ab6543-59d3-4a97-a57e-6add460d98ae";
const PROJECT: &str = "fe106dc3-6903-4d62-b0b3-c33d33f19f71";

impl Sandbox {
    /// A machine as setup leaves it for Claude Code: the rules block in the
    /// global rules file, the folder linked to a project, its index built.
    fn set_up_for_claude_code(&self) {
        let home = self.home.path();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude/CLAUDE.md"),
            "<contextstream>\n<!-- contextstream-rules-hash: 0123456789abcdef -->\n# ContextStream Rules\n</contextstream>\n",
        )
        .unwrap();
        std::fs::create_dir_all(home.join(".contextstream")).unwrap();
        std::fs::write(
            home.join(".contextstream/config.json"),
            json!({"workspace_id": WORKSPACE, "project_id": PROJECT}).to_string(),
        )
        .unwrap();
        let mut projects = serde_json::Map::new();
        projects.insert(
            home.to_string_lossy().to_string(),
            json!({"indexed_at": "2099-01-01T00:00:00Z"}),
        );
        std::fs::write(
            home.join(".contextstream/indexed-projects.json"),
            json!({ "projects": projects }).to_string(),
        )
        .unwrap();
    }

    /// The session-start hook's context for `session`.
    fn session_start(&self, api: &Api, session: &str) -> String {
        let input = json!({
            "hook_event_name": "SessionStart",
            "session_id": session,
            "source": "startup",
            "cwd": self.home.path(),
        });
        let stdout = self.hook("session-start", input, Some(api), &[]);
        let output: Value = serde_json::from_str(stdout.trim()).expect("session-start JSON");
        output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_else(|| panic!("no session-start context: {output}"))
            .to_string()
    }

    /// A prompt hook's context, which may be none at all.
    fn prompt_context(&self, api: &Api, session: &str) -> String {
        let input = json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": session,
            "cwd": self.home.path(),
            "prompt": "Explain this module.",
        });
        let stdout = self.hook("user-prompt-submit", input, Some(api), &[]);
        if stdout.trim().is_empty() {
            return String::new();
        }
        let output: Value = serde_json::from_str(stdout.trim()).expect("prompt hook JSON");
        output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

/// The session-start text is read again by every model call of the session.
/// For a linked folder with its index built and three recent decisions, in a
/// Claude Code that loads the rules block, 1.0.140 wrote 881 bytes: a
/// title, the `init` call with a sentence before and after it, a sentence on
/// the index, the decisions and the start-of-session paragraph the rules
/// already carry. It now writes the call, one line on the index and the
/// decisions, which stay because the prompt hook's answer may not carry
/// them: at most half of that. Printed with `--nocapture`.
///
/// The text names the test's folder, a temporary one as long as the machine
/// makes it, so the budget counts it written as `<home>`, as the digests below
/// do: under a lane host's longer temporary folder the same text was 446
/// bytes, and the test failed on every gate run there (2026-12-04).
#[test]
fn the_session_start_text_is_at_most_half_of_what_1_0_140_wrote() {
    const BYTES_1_0_140: usize = 881;
    let api = Api::start(&HookText::new());
    // A workspace with no preferences, lessons or coached rules yet.
    *api.context.lock().unwrap() =
        "[CONTEXTSTREAM] Default: call context(user_message=\"...\") first. For quick read-only turns, direct read-only calls are allowed.\n[DECISION] (today old) Decision number 1\n[DECISION] (today old) Decision number 2\n[DECISION] (today old) Decision number 3".to_string();
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let started = sandbox.session_start(&api, "budget-session");
    println!("session-start text: {} bytes\n{started}", started.len());
    // What an agent starts from is there: the call, with this folder's ids.
    assert!(
        started.contains(&format!(
            "workspace_id=\"{WORKSPACE}\", project_id=\"{PROJECT}\", context_hint=\"<the user's message>\")"
        )),
        "{started}"
    );
    assert!(
        started.contains("mcp__contextstream__init(folder_path=\""),
        "{started}"
    );
    for number in 1..=3 {
        assert!(
            started.contains(&format!("Decision number {number}")),
            "{started}"
        );
    }
    // On or off by folder: the text opens with the line that says
    // ContextStream is on here, which the global rules depend on. It is
    // counted apart: the budget is for what the text said before.
    const ON_LINE: &str = "[CONTEXTSTREAM] ContextStream is on in this folder.\n";
    assert!(started.starts_with(ON_LINE), "{started}");
    assert!(ON_LINE.len() <= 60);
    let home = sandbox.home.path().to_string_lossy().to_string();
    let measured = started[ON_LINE.len()..].replace(&home, "<home>");
    assert!(
        measured.len() * 2 <= BYTES_1_0_140,
        "the session-start text is {} bytes with the folder written as <home>",
        measured.len()
    );
}

/// The standing rules the session-start hook printed are in the session: the
/// first prompt's hook text does not print them again, and it announces no
/// "shown earlier" count for text that is right above it. What session start
/// did not print (the API's reminder of the default workflow, the note about
/// the session id) is delivered, and so are the API's `[DECISION]` lines,
/// which are the prompt's own and are not matched against the decision
/// titles session start names.
#[test]
fn the_first_prompt_after_session_start_repeats_nothing_the_session_holds() {
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();

    let started = sandbox.session_start(&api, "held-session");
    let mut standing: Vec<String> = text.preferences.clone();
    standing.extend(
        (1..=5).map(|n| format!("[LESSONS_WARNING] Lesson {n} — check it before you ship")),
    );
    standing.push(COACHING_HEADER.to_string());
    standing.extend(text.coaching.iter().cloned());
    for line in &standing {
        assert!(
            started.contains(line.as_str()),
            "session start lacks {line}\n{started}"
        );
    }
    // The recent decisions are named at session start too: the prompt
    // hook's own answer may carry none of them.
    assert!(started.contains("Decision number 1"), "{started}");

    let first = sandbox.prompt_context(&api, "held-session");
    println!(
        "first prompt after session start: {} bytes\n{first}",
        first.len()
    );
    for line in &standing {
        assert!(
            !first.contains(line.as_str()),
            "the prompt repeats {line}\n{first}"
        );
    }
    // The API's own reminder was not printed at session start, so it is here.
    assert_eq!(
        first.matches("[CONTEXTSTREAM] Default:").count(),
        1,
        "{first}"
    );
    assert!(!first.contains("Standing guidance"), "{first}");
    for decision in &text.decisions {
        assert!(first.contains(decision.as_str()), "{first}");
    }
    assert!(
        first.contains("[HOOK CONTEXT] Reuse the same session_id"),
        "{first}"
    );

    // From the second prompt on, the usual one line stands for all of it.
    let second = sandbox.prompt_context(&api, "held-session");
    assert!(
        second.starts_with("[CONTEXTSTREAM] Standing guidance (") && line_count(&second) == 1,
        "{second}"
    );

    // A session that never ran the session-start hook still gets everything.
    let other = sandbox.prompt_context(&api, "other-session");
    for line in &standing {
        assert!(other.contains(line.as_str()), "{other}");
    }
}

/// Session start marks as delivered only what it printed. A line of the API's
/// hook context that it does not print reaches the agent with the first
/// prompt, once, whatever it says.
#[test]
fn unrecognized_default_instruction_is_delivered_once() {
    let api = Api::start(&HookText::new());
    let line = "[CONTEXTSTREAM] Default: call context(user_message=\"...\") first. Confirm the project with the user before any write.";
    *api.context.lock().unwrap() =
        format!("{line}\n[PREFERENCE] style: rule_1: {{\"value\":\"choice 1\"}}");
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let started = sandbox.session_start(&api, "default-line");
    let first = sandbox.prompt_context(&api, "default-line");
    let second = sandbox.prompt_context(&api, "default-line");
    let shown = [&started, &first, &second]
        .iter()
        .map(|text| {
            text.matches("Confirm the project with the user before any write.")
                .count()
        })
        .sum::<usize>();
    assert_eq!(
        shown, 1,
        "session start:\n{started}\nfirst prompt:\n{first}\nsecond:\n{second}"
    );
    assert!(first.contains(line), "{first}");
    // The preference session start printed is not printed again.
    assert!(started.contains("[PREFERENCE] style: rule_1"), "{started}");
    assert!(!first.contains("[PREFERENCE] style: rule_1"), "{first}");
}

/// A decision the API flags as conflicting with another is named at session
/// start, with the decision it conflicts with, also when the prompt hook's
/// own answer carries no decision at all.
#[test]
fn startup_conflict_survives_missing_prompt_decision() {
    let api = Api::start(&HookText::new());
    *api.context.lock().unwrap() =
        "[CONTEXTSTREAM] Default: call context(user_message=\"...\") first.".to_string();
    *api.startup.lock().unwrap() = json!({
        "recent_decisions": [
            {"title": "Decision number 1"},
            {"title": "Retry a failed job three times", "possible_conflicts": [
                {"summary": "Never retry a payment job", "relation": "contradicts"}
            ]},
        ]
    });
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let started = sandbox.session_start(&api, "conflict");
    assert!(
        started.contains("Retry a failed job three times"),
        "{started}"
    );
    assert!(started.contains("Never retry a payment job"), "{started}");
    // A decision without a conflict is named too: the prompt may not carry it.
    assert!(started.contains("Decision number 1"), "{started}");
    let first = sandbox.prompt_context(&api, "conflict");
    assert!(!first.contains("Retry a failed job"), "{first}");
}

/// A session-start hook that cannot record what it printed still prints it,
/// and the next prompt then delivers everything: a failed record never costs
/// the session its rules.
#[test]
fn startup_delivers_standing_rules_when_the_record_cannot_be_written() {
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    // The state folder's place is taken by a file: nothing can be recorded.
    std::fs::write(sandbox.state_dir(), "not a folder").unwrap();
    let started = sandbox.session_start(&api, "unrecorded");
    assert!(started.contains(text.preferences[0].as_str()), "{started}");
    assert!(started.contains(COACHING_HEADER), "{started}");
    let first = sandbox.prompt_context(&api, "unrecorded");
    assert!(first.contains(text.preferences[0].as_str()), "{first}");
}

/// How long these tests let a hook run before they stop it. The tests that
/// use it hold a lock the hook would otherwise wait for until the test lets
/// it go, after the hook: a hook that waited would wait for ever, while one
/// that keeps its one-second budget is done in moments, which a busy host
/// may stretch to seconds. The limit only catches that hang; how long the
/// hook took is checked on its own where it matters.
const HOOK_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The bound on how long a hook took while a lock was held: well between
/// the hook's one-second budget, plus the start of the binary on a busy
/// host, and the hook that waits for ever.
const HELD_HOOK_TOOK: std::time::Duration = std::time::Duration::from_secs(30);

impl Sandbox {
    /// Runs one hook and returns its standard output, or `None` when it has
    /// not finished within `limit` (it is then stopped).
    fn hook_within(
        &self,
        hook: &str,
        input: Value,
        api: &Api,
        limit: std::time::Duration,
    ) -> Option<String> {
        self.hook_within_at(hook, input, &api.url, &[], limit)
    }

    /// [`Sandbox::hook_within`] against the API at `url`, with `env` added.
    fn hook_within_at(
        &self,
        hook: &str,
        input: Value,
        url: &str,
        env: &[(&str, &str)],
        limit: std::time::Duration,
    ) -> Option<String> {
        let mut child = self.spawn_hook(hook, input, url, env);
        let deadline = std::time::Instant::now() + limit;
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{hook}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Some(String::from_utf8(output.stdout).unwrap())
    }

    /// One hook process, its input written, its output not read yet.
    fn spawn_hook(
        &self,
        hook: &str,
        input: Value,
        url: &str,
        env: &[(&str, &str)],
    ) -> std::process::Child {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(["hook", hook, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("HOME", self.home.path())
            .env("CLAUDE_CONFIG_DIR", self.home.path().join(".claude"))
            .env("CONTEXTSTREAM_API_URL", url)
            .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
            .current_dir(self.home.path())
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
        child
    }
}

/// The `additionalContext` of a hook's output; empty when it printed none.
fn context_of(stdout: &str) -> String {
    if stdout.trim().is_empty() {
        return String::new();
    }
    let output: Value = serde_json::from_str(stdout.trim()).expect("hook JSON");
    output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A session that resumes while another of its hooks holds the session's
/// state still gets its startup text, and in time: the hook prints first and
/// gives up on the record. Nothing then counts as delivered, so the prompts
/// that follow carry their guidance in full, with the state still held and
/// after it is let go.
#[test]
fn resume_with_existing_locked_window_writes_before_deadline() {
    use fs2::FileExt;
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let session = "resumed";
    // A window that is really open: session start, then a prompt.
    sandbox.session_start(&api, session);
    sandbox.prompt_context(&api, session);
    let (state, before) = sandbox.only_state();
    assert_ne!(
        before["standing_window_started_unix_ms"],
        json!(0),
        "{before}"
    );
    // What the API says from now on has a line the session has not seen.
    let mut changed = HookText::new();
    changed
        .preferences
        .push("[PREFERENCE] review: two reviewers".to_string());
    api.serve(&changed);

    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state.with_extension("lock"))
        .unwrap();
    lock.lock_exclusive().unwrap();
    let resume = json!({
        "hook_event_name": "SessionStart",
        "session_id": session,
        "source": "resume",
        "cwd": sandbox.home.path(),
    });
    let prompt = json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": session,
        "cwd": sandbox.home.path(),
        "prompt": "Explain this module.",
    });
    let started = sandbox.hook_within("session-start", resume, &api, HOOK_LIMIT);
    let held_prompt = started
        .is_some()
        .then(|| sandbox.hook_within("user-prompt-submit", prompt, &api, HOOK_LIMIT));
    lock.unlock().unwrap();

    let started = context_of(&started.unwrap_or_else(|| {
        panic!("the resumed session start printed nothing within {HOOK_LIMIT:?}")
    }));
    for line in changed
        .preferences
        .iter()
        .chain([&COACHING_HEADER.to_string()])
    {
        assert!(started.contains(line.as_str()), "{line}: {started}");
    }
    let held_prompt = context_of(&held_prompt.flatten().unwrap_or_else(|| {
        panic!("the prompt printed nothing within {HOOK_LIMIT:?} while the state was held")
    }));
    for line in &changed.preferences {
        assert!(held_prompt.contains(line.as_str()), "{line}: {held_prompt}");
    }
    // The state is free again. Session start recorded nothing, so the old
    // window does not stand for what was delivered before the resume.
    let first = sandbox.prompt_context(&api, session);
    for line in changed
        .preferences
        .iter()
        .chain([&COACHING_HEADER.to_string()])
    {
        assert!(first.contains(line.as_str()), "{line}: {first}");
    }
    assert!(!first.contains("Standing guidance ("), "{first}");
    // And from there the session is throttled as any other.
    let second = sandbox.prompt_context(&api, session);
    assert!(
        !second.contains(changed.preferences[0].as_str()),
        "{second}"
    );
}

/// With the rules loaded, session start still names what a reader must act
/// on: the recent decisions as before, and every decision the API flags as
/// conflicting with another, with what it conflicts with, however many there
/// are. The prompt hook's own answer may carry none of them.
#[test]
fn startup_only_decisions_survive_a_missing_prompt_copy() {
    let api = Api::start(&HookText::new());
    *api.context.lock().unwrap() =
        "[CONTEXTSTREAM] Default: call context(user_message=\"...\") first.".to_string();
    let flagged: Vec<Value> = (1..=4)
        .map(|number| {
            json!({"title": format!("Flagged decision {number}"), "possible_conflicts": [
                {"summary": format!("Earlier rule {number}"), "relation": "contradicts"}
            ]})
        })
        .collect();
    let mut decisions = vec![json!({"title": "Require approval before release"})];
    decisions.extend(flagged);
    *api.startup.lock().unwrap() = json!({ "recent_decisions": decisions });
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let started = sandbox.session_start(&api, "decisions");
    assert!(
        started.contains("Require approval before release"),
        "{started}"
    );
    for number in 1..=4 {
        let line = started
            .lines()
            .find(|line| line.contains(&format!("Flagged decision {number}")))
            .unwrap_or_else(|| panic!("Flagged decision {number} is not named: {started}"));
        assert!(line.contains(&format!("Earlier rule {number}")), "{line}");
    }
    let first = sandbox.prompt_context(&api, "decisions");
    assert!(!first.contains("Flagged decision"), "{first}");
}

/// Codex is sent what it was sent before this change to what Claude Code is
/// sent: the session-start text and the first prompt's text, for a linked
/// folder with its index built, the standing rules of [`HookText`] and three
/// recent decisions. The two digests are of the texts the commit this change
/// is based on writes for the same input, with the test's folder replaced by
/// `<home>`. Printed with `--nocapture`.
//
// The digests are a snapshot, not a comparison run in this test. The base
// commit is b8d14fcfa50819a338a2971966f2f9277c4d3cb4. To recompute them, from
// the repository root, build the base's crates with this test file, run it,
// and put the current crates back (files the base does not have stay in place
// and are not built):
//
//   git checkout b8d14fcfa50819a338a2971966f2f9277c4d3cb4 -- crates
//   git checkout HEAD -- crates/mcp-server/tests/prompt_hook_standing_once.rs
//   cargo test --locked -p mcp-server --test prompt_hook_standing_once \
//       codex_session_start_and_first_prompt_are_unchanged -- --nocapture
//   git checkout HEAD -- crates
//
// The run prints `codex session start: <bytes> bytes, sha256 <digest>` and
// the same for the first prompt; those are the two constants. A checkout of
// the base (`git worktree add <dir> b8d14fcf`) with this file copied into its
// `crates/mcp-server/tests/` gives the same values.
#[test]
fn codex_session_start_and_first_prompt_are_unchanged() {
    use sha2::{Digest, Sha256};
    const SESSION_START: (usize, &str) = (
        3853,
        "4f46d931cb3ff9873213982732ecb51f879221054251c2bce0a1003c020f1f9a",
    );
    const FIRST_PROMPT: (usize, &str) = (
        2197,
        "4383672ce11e51445e5d6248c4e3cca3436829562b7859e324dc261d6445fd05",
    );
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let home = sandbox.home.path().to_string_lossy().to_string();
    let started = sandbox.hook(
        "session-start",
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "codex-unchanged",
            "model": "gpt-5",
            "permission_mode": "default",
            "source": "startup",
            "cwd": sandbox.home.path(),
        }),
        Some(&api),
        &[],
    );
    let prompt = sandbox.hook(
        "user-prompt-submit",
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "codex-unchanged",
            "turn_id": "turn-1",
            "model": "gpt-5",
            "permission_mode": "default",
            "cwd": sandbox.home.path(),
            "prompt": "Explain this module.",
        }),
        Some(&api),
        &[],
    );
    let sent: Vec<(&str, String, usize, &str)> = [
        ("session start", started, SESSION_START),
        ("first prompt", prompt, FIRST_PROMPT),
    ]
    .into_iter()
    .map(|(name, stdout, (bytes, digest))| {
        let text = context_of(&stdout).replace(&home, "<home>");
        let found = hex::encode(Sha256::digest(text.as_bytes()));
        println!("codex {name}: {} bytes, sha256 {found}\n{text}", text.len());
        assert!(!text.is_empty(), "codex {name} printed no context");
        (name, format!("{} {found}", text.len()), bytes, digest)
    })
    .collect();
    for (name, found, bytes, digest) in sent {
        assert_eq!(
            found,
            format!("{bytes} {digest}"),
            "what Codex is sent at {name} changed"
        );
    }
}

/// An address that takes connections and never answers them: a hook that
/// asks it anything waits until its own time limits.
fn silent_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    url
}

/// A session start on `source` for `session`, as Claude Code sends it.
fn session_start_input(sandbox: &Sandbox, session: &str, source: &str) -> Value {
    json!({
        "hook_event_name": "SessionStart",
        "session_id": session,
        "source": source,
        "cwd": sandbox.home.path(),
    })
}

/// A session whose standing window is open: session start, then a prompt
/// that printed its guidance.
fn open_window(sandbox: &Sandbox, api: &Api, session: &str) {
    sandbox.session_start(api, session);
    sandbox.prompt_context(api, session);
    let (_, state) = sandbox.only_state();
    assert_ne!(
        state["standing_window_started_unix_ms"],
        json!(0),
        "{state}"
    );
}

/// The standing lines of [`HookText::new`], every one of which a prompt
/// delivered in full carries.
fn standing_lines() -> Vec<String> {
    let text = HookText::new();
    let mut lines = text.preferences.clone();
    lines.push(COACHING_HEADER.to_string());
    lines.extend(text.coaching.iter().cloned());
    lines
}

/// A compaction's session start that is stopped before it prints anything
/// (here: while it waits for an API that never answers) has still told the
/// session that what the prompt hook showed before is gone: the next prompt
/// carries its guidance in full, with no "shown earlier" line.
#[test]
fn compact_session_start_killed_before_printing_leaves_next_prompt_full() {
    let api = Api::start(&HookText::new());
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let session = "killed-before-print";
    open_window(&sandbox, &api, session);

    // The session start is stopped once it has said that what the prompt
    // hook showed is gone (its marker beside the session's state) and while
    // it waits for the API, not after a fixed time: a busy host may not have
    // started it by then. It prints only once the API's requests have given
    // up, seconds later.
    let (state, _) = sandbox.only_state();
    let marker = state.with_extension("reset");
    assert!(!marker.exists(), "the prompt took the last marker back");
    let mut child = sandbox.spawn_hook(
        "session-start",
        session_start_input(&sandbox, session, "compact"),
        &silent_api(),
        &[],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !marker.exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the session start ended before it left its marker"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "the session start left no marker within a minute"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let started = child.try_wait().unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(started, None, "the session start was to be stopped first");

    let next = sandbox.prompt_context(&api, session);
    for line in standing_lines() {
        assert!(next.contains(line.as_str()), "{line}: {next}");
    }
    assert!(!next.contains("Standing guidance ("), "{next}");
}

/// A compaction's session start that is stopped after it printed and before
/// it recorded the new window (here: while it waits for the session's state,
/// which another process holds) leaves the next prompt in full too.
#[test]
fn compact_session_start_killed_after_printing_leaves_next_prompt_full() {
    use fs2::FileExt;
    use std::io::BufRead;
    let api = Api::start(&HookText::new());
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let session = "killed-after-print";
    open_window(&sandbox, &api, session);

    let (state, _) = sandbox.only_state();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state.with_extension("lock"))
        .unwrap();
    lock.lock_exclusive().unwrap();
    let mut child = sandbox.spawn_hook(
        "session-start",
        session_start_input(&sandbox, session, "compact"),
        &api.url,
        &[],
    );
    let mut printed = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut printed)
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    lock.unlock().unwrap();
    let printed = context_of(&printed);
    assert!(printed.contains(COACHING_HEADER), "{printed}");

    let next = sandbox.prompt_context(&api, session);
    for line in standing_lines() {
        assert!(next.contains(line.as_str()), "{line}: {next}");
    }
    assert!(!next.contains("Standing guidance ("), "{next}");
}

/// The session-start hook's record that the session still has to call
/// `init` waits no longer than the hook's one-second budget: a session start
/// whose init gate another process holds still prints, and in time.
#[test]
fn session_start_prints_while_the_init_gate_is_held() {
    use fs2::FileExt;
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(
            sandbox
                .home
                .path()
                .join(".contextstream/session-init-state.lock"),
        )
        .unwrap();
    lock.lock_exclusive().unwrap();
    let begun = std::time::Instant::now();
    let started = sandbox.hook_within(
        "session-start",
        session_start_input(&sandbox, "gate-held", "startup"),
        &api,
        HOOK_LIMIT,
    );
    let took = begun.elapsed();
    lock.unlock().unwrap();
    let started = context_of(&started.unwrap_or_else(|| {
        panic!("session start printed nothing within {HOOK_LIMIT:?} while the init gate was held")
    }));
    assert!(started.contains(text.preferences[0].as_str()), "{started}");
    assert!(took < HELD_HOOK_TOOK, "{took:?}");
}

/// A prompt in a session with a live run open records the prompt on the
/// run's state within the hook's one-second budget: a prompt whose run state
/// another process holds still prints its guidance, and in time.
#[test]
fn a_prompt_prints_while_its_run_state_is_held() {
    use fs2::FileExt;
    use sha2::{Digest, Sha256};
    let text = HookText::new();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let session = "run-held";
    let digest = hex::encode(Sha256::digest(session.as_bytes()));
    let runs = sandbox.home.path().join(".contextstream/run-progress");
    std::fs::create_dir_all(&runs).unwrap();
    let state = runs.join(format!("{}.json", &digest[..32]));
    std::fs::write(
        &state,
        json!({
            "cwd": sandbox.home.path(),
            "runs": [{"workspace_id": WORKSPACE, "project_id": PROJECT, "started_ms": 1}],
        })
        .to_string(),
    )
    .unwrap();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state.with_extension("lock"))
        .unwrap();
    lock.lock_exclusive().unwrap();
    let begun = std::time::Instant::now();
    let prompt = sandbox.hook_within_at(
        "user-prompt-submit",
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": session,
            "cwd": sandbox.home.path(),
            "prompt": "Explain this module.",
        }),
        &api.url,
        &[("CONTEXTSTREAM_RUN_PROGRESS_AUTO", "on")],
        HOOK_LIMIT,
    );
    let took = begun.elapsed();
    lock.unlock().unwrap();
    let prompt = context_of(&prompt.unwrap_or_else(|| {
        panic!("the prompt printed nothing within {HOOK_LIMIT:?} while its run state was held")
    }));
    assert!(prompt.contains(text.preferences[0].as_str()), "{prompt}");
    assert!(took < HELD_HOOK_TOOK, "{took:?}");
}

/// What session start prints is taken as shown only while the hook has
/// reason to believe a host shows it whole. A text longer than the
/// 10,000 bytes a host is known to pass whole (a large restore, many
/// standing rules) marks nothing as delivered: the first prompt carries the
/// standing rules again.
#[test]
fn a_session_start_too_long_to_be_shown_whole_marks_nothing_delivered() {
    let mut text = HookText::new();
    text.preferences = (1..=60)
        .map(|n| {
            format!(
                "[PREFERENCE] style: rule_{n}: {{\"value\":\"{}\"}}",
                "choose the plain word ".repeat(8)
            )
        })
        .collect();
    let api = Api::start(&text);
    let sandbox = Sandbox::new();
    sandbox.set_up_for_claude_code();
    let started = sandbox.session_start(&api, "long-start");
    assert!(started.len() > 10_000, "{} bytes", started.len());
    for line in &text.preferences {
        assert!(started.contains(line.as_str()), "{line}");
    }
    let first = sandbox.prompt_context(&api, "long-start");
    for line in &text.preferences {
        assert!(first.contains(line.as_str()), "the prompt left out {line}");
    }
    assert!(!first.contains("Standing guidance ("), "{first}");
}

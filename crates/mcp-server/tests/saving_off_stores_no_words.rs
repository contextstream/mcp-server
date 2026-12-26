//! Where the person has switched conversation saving off, or has said "don't
//! save" of a conversation, no hook stores what they or an agent said: in no
//! transcript, and in no event, plan or task made from it. An event still says
//! which hook, tool and kind it was. Where saving is on, an event masks what a
//! saved conversation masks, and no hook sends an access token.
//!
//! The built binary, run as an editor runs it, with a stand-in API.
#![cfg(unix)]

use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
    routing::any,
    Json, Router,
};
use futures::StreamExt;
use mcp_server::hook_handlers::{
    host::{HookHost, HostEvent},
    HOOKS,
};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const SESSION: &str = "22222222-2222-4222-8222-222222222222";
const ANOTHER_SESSION: &str = "44444444-4444-4444-8444-444444444444";
const PROJECT: &str = "33333333-3333-4333-8333-333333333333";
const RECORD: &str = "55555555-5555-4555-8555-555555555555";

/// A word of each thing said that a hook can be given, in no other text here.
const PROMPT: &str = "plumtree";
const REPLY: &str = "quincewood";
const SUBAGENT: &str = "medlarbush";
const TOOL: &str = "rowanleaf";
const NOTICE: &str = "hazelnook";
const WORDS: [&str; 5] = [PROMPT, REPLY, SUBAGENT, TOOL, NOTICE];

/// The request a hook asks for context with.
const CONTEXT: &str = "POST /api/v1/context/hook";

/// Each way a person or an editor says that the conversation is not saved.
#[derive(Clone, Copy, Debug)]
enum Off {
    Environment(&'static str),
    HookInput(&'static str),
    EntryEnvironment,
    EntryHeader,
}

const OFF: [Off; 6] = [
    Off::Environment("CONTEXTSTREAM_TRANSCRIPTS_ENABLED"),
    Off::Environment("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED"),
    Off::HookInput("transcripts_enabled"),
    Off::HookInput("save_transcript"),
    Off::EntryEnvironment,
    Off::EntryHeader,
];

/// A request the stand-in API was sent.
#[derive(Clone, Debug)]
struct Asked {
    call: String,
    body: Value,
    /// The address and the body as they came.
    text: String,
}

impl Asked {
    fn holds(&self, word: &str) -> bool {
        self.text.contains(word)
    }
}

/// A home folder, a linked project, the files of a session and of its
/// subagent, and an API that takes everything it is sent.
struct Machine {
    _temp: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    url: String,
    /// What its hooks sign in with, and no other machine's do. A process that
    /// a hook left behind may still send when its test has ended, and by then
    /// its machine's port can be this one's.
    key: String,
    asked: Arc<Mutex<Vec<Asked>>>,
    /// What the API answers a request for context about saving, if anything.
    saving: Arc<Mutex<Option<Value>>>,
    /// The hooks hand turns to the coaching loop, which they do on request.
    coaches: bool,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn said(role: &str, content: Value) -> String {
    json!({"type": role, "message": {"role": role, "content": content},
        "timestamp": "2026-11-30T17:23:30.000Z"})
    .to_string()
}

impl Machine {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = temp.path().join("shop");
        std::fs::create_dir_all(home.join(".contextstream")).unwrap();
        std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
        std::fs::write(
            repo.join(".contextstream/config.json"),
            json!({"workspace_id": WORKSPACE, "project_id": PROJECT}).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("session.jsonl"),
            [
                said("user", json!(format!("{PROMPT}: how are prices rounded?"))),
                said(
                    "assistant",
                    json!([{"type": "text", "text": format!("{REPLY}: to cents.")}]),
                ),
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(
            home.join("subagent.jsonl"),
            json!({"type": "assistant", "content": format!("# {SUBAGENT} rounding\n\n1. {SUBAGENT} first")})
                .to_string(),
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let saving = Arc::new(Mutex::new(None));
        static MACHINES: AtomicUsize = AtomicUsize::new(0);
        let key = format!("cs_test_{}", MACHINES.fetch_add(1, Ordering::Relaxed));
        let (takes, answers, own_key) = (asked.clone(), saving.clone(), key.clone());
        let app = Router::new().fallback(any(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let (takes, answers) = (takes.clone(), answers.clone());
            let of_another = headers
                .get("x-api-key")
                .is_some_and(|key| key.as_bytes() != own_key.as_bytes());
            async move {
                if of_another {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let call = format!("{method} {}", uri.path());
                takes.lock().unwrap().push(Asked {
                    call: call.clone(),
                    body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    text: format!("{uri} {}", String::from_utf8_lossy(&body)),
                });
                let saving: Option<Value> = answers.lock().unwrap().clone();
                Ok(Json(if call == "GET /api/v1/transcripts" {
                    json!({"success": true, "data": {"items": [], "total": 0}})
                } else if let Some(saving) = saving.filter(|_| call == CONTEXT) {
                    json!({"success": true, "data": {"context": "[CONTEXTSTREAM]", "saving": saving}})
                } else {
                    json!({"success": true, "data": {"id": RECORD, "items": [],
                            "workspace_id": WORKSPACE, "project_id": PROJECT}})
                }))
            }
        }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            _temp: temp,
            home,
            repo,
            url,
            key,
            asked,
            saving,
            coaches: false,
            server,
        }
    }

    /// From now on the API answers this about saving the conversation.
    fn api_says(&self, choice: bool, kept: bool) {
        *self.saving.lock().unwrap() = Some(json!({"choice": choice, "kept": kept}));
    }

    /// What the last prompt hook told the API was said about saving.
    fn told(&self) -> Option<bool> {
        let asked = self.asked();
        let last = asked
            .iter()
            .rfind(|asked| asked.body["hook_type"] == "user_prompt_submit")
            .expect("a prompt hook asks for context");
        assert_eq!(last.body["session_id"], SESSION);
        last.body["save_choice"].as_bool()
    }

    /// Wait until something was sent that holds `word`.
    async fn sent(&self, word: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        while !self.asked().iter().any(|asked| asked.holds(word)) {
            assert!(
                Instant::now() < until,
                "{word} is not in {:?}",
                self.asked()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The ContextStream entry of the project's `.mcp.json`.
    fn write_entry(&self, entry: Value) {
        std::fs::write(
            self.repo.join(".mcp.json"),
            json!({"mcpServers": {"contextstream": entry}}).to_string(),
        )
        .unwrap();
    }

    /// Run `hook` with `input`, to which what every hook is given is added.
    /// A session file is named as it lies in the home folder.
    async fn run(&self, hook: &str, input: &Value, off: Option<Off>) -> Output {
        let mut input = input.clone();
        for (key, value) in [
            ("session_id", json!(SESSION)),
            ("cwd", json!(self.repo)),
            ("transcript_path", json!("session.jsonl")),
            ("permission_mode", json!("default")),
        ] {
            if input.get(key).is_none() {
                input[key] = value;
            }
        }
        for file in ["transcript_path", "agent_transcript_path"] {
            if let Some(name) = input[file].as_str() {
                input[file] = json!(self.home.join(name));
            }
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(["hook", hook])
            .current_dir(&self.repo)
            .env_clear()
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("CONTEXTSTREAM_API_KEY", &self.key)
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_COACHING_TURNS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.coaches {
            command.env("CONTEXTSTREAM_COACHING_TURNS", "1");
        }
        match off {
            None => {}
            Some(Off::Environment(name)) => {
                command.env(name, "false");
            }
            Some(Off::HookInput(key)) => input[key] = json!(false),
            Some(Off::EntryEnvironment) => self.write_entry(json!({
                "command": "contextstream-mcp",
                "env": {"CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED": "false"},
            })),
            Some(Off::EntryHeader) => self.write_entry(json!({
                "type": "http",
                "url": "https://mcp.contextstream.io/mcp",
                "headers": {"X-ContextStream-Transcripts-Enabled": "false"},
            })),
        }
        let input = input.to_string();
        tokio::task::spawn_blocking(move || {
            let mut child = command.spawn().expect("the binary starts");
            if let Some(mut stdin) = child.stdin.take() {
                // A hook that answers without reading may be gone already.
                match stdin.write_all(input.as_bytes()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                    Err(error) => panic!("write hook stdin: {error}"),
                }
            }
            child.wait_with_output().expect("the hook ends")
        })
        .await
        .unwrap()
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    /// The events stored: each one's title and what it holds.
    fn events(&self) -> Vec<(String, Value)> {
        self.asked()
            .iter()
            .filter(|asked| asked.call == "POST /api/v1/memory/events")
            .map(|asked| {
                (
                    asked.body["title"].as_str().unwrap().to_string(),
                    serde_json::from_str(asked.body["content"].as_str().unwrap()).unwrap(),
                )
            })
            .collect()
    }

    /// Requests that store something said: any that holds one of [`WORDS`],
    /// but for a request for context that says the conversation is not saved
    /// (it needs the words to answer, and the API keeps nothing of them).
    fn stored_words(&self) -> Vec<String> {
        self.asked()
            .iter()
            .filter(|asked| !(asked.call == CONTEXT && asked.body["transcripts_off"] == true))
            .filter_map(|asked| {
                let held: Vec<_> = WORDS.into_iter().filter(|word| asked.holds(word)).collect();
                (!held.is_empty()).then(|| {
                    let title = asked.body["title"].as_str().unwrap_or_default();
                    format!("{} [{title}] holds {}", asked.call, held.join(" "))
                })
            })
            .collect()
    }
}

/// The end of a `context` call with which the person says whether the
/// conversation is to be saved.
fn says(save: bool) -> Value {
    json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "mcp__contextstream__context",
        "tool_use_id": "t0",
        "tool_input": {"user_message": "one more thing", "save_exchange": save},
        "tool_response": [{"type": "text", "text": "[CONTEXTSTREAM]"}],
    })
}

/// A turn that ends with `word` in the reply.
fn turn_ends(word: &str) -> Value {
    json!({"hook_event_name": "Stop", "stop_hook_active": false,
        "last_assistant_message": format!("{word}: they are rounded to cents.")})
}

/// `hook` stores one event named `title`: with `word` in it where saving is
/// on, and without anything said, however saving was switched off. What the
/// event then still says.
async fn event_follows_the_switch(hook: &str, input: Value, word: &str, title: &str) -> Value {
    let on = Machine::new().await;
    let ran = on.run(hook, &input, None).await;
    assert!(ran.status.success(), "{hook}: {ran:?}");
    let events = on.events();
    assert!(
        events
            .iter()
            .any(|(_, content)| content.to_string().contains(word)),
        "{hook} no longer stores `{word}` where saving is on: {events:?}"
    );

    let mut said = Vec::new();
    for off in OFF {
        let machine = Machine::new().await;
        let ran = machine.run(hook, &input, Some(off)).await;
        assert!(ran.status.success(), "{hook}, {off:?}: {ran:?}");
        assert_eq!(
            machine.stored_words(),
            Vec::<String>::new(),
            "{hook}, {off:?}"
        );
        let [(named, content)]: [(String, Value); 1] =
            machine.events().try_into().expect("one event");
        assert_eq!(named, title, "{hook}, {off:?}");
        said.push(content);
    }
    said.swap_remove(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_checkpoint_holds_no_reply() {
    let event = event_follows_the_switch(
        "stop",
        json!({"hook_event_name": "Stop", "stop_hook_active": false,
            "last_assistant_message": format!("{REPLY}: they are rounded to cents.")}),
        REPLY,
        "Stop checkpoint",
    )
    .await;
    assert_eq!(event["session_id"], SESSION);
    assert_eq!(event["reason"], "response_complete");
    assert_eq!(event["last_assistant_message"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_stop_holds_no_reply() {
    let event = event_follows_the_switch(
        "stop-failure",
        json!({"hook_event_name": "StopFailure", "error": "rate_limit",
            "error_details": format!("429 {TOOL}: too many"),
            "last_assistant_message": format!("{REPLY}: they are rounded")}),
        REPLY,
        "Stop failure: rate_limit",
    )
    .await;
    assert_eq!(event["error"], "rate_limit");
    assert_eq!(event["error_details"], Value::Null);
    assert_eq!(event["last_assistant_message"], Value::Null);

    // An editor that says what went wrong where others name the kind of it.
    let event = event_follows_the_switch(
        "stop-failure",
        json!({"hook_event_name": "StopFailure", "error": format!("{TOOL} was refused")}),
        TOOL,
        "Stop failure: unknown",
    )
    .await;
    assert_eq!(event["error"], "unknown");
}

/// What a subagent answered comes from its own file or, where that has no
/// text the hook reads, from the hook's input (`summary` in Cursor).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagents_answer_is_not_stored() {
    for answer in [
        json!({"last_assistant_message": format!("{SUBAGENT}: found it.")}),
        json!({"summary": format!("{SUBAGENT}: found it.")}),
        json!({"agent_transcript_path": "subagent.jsonl"}),
    ] {
        let mut input = json!({"hook_event_name": "SubagentStop", "agent_id": "a1",
            "agent_type": "Explore"});
        input
            .as_object_mut()
            .unwrap()
            .extend(answer.as_object().unwrap().clone());
        let event = event_follows_the_switch(
            "subagent-stop",
            input,
            SUBAGENT,
            "Subagent finished: Explore",
        )
        .await;
        assert_eq!(event["agent_type"], "Explore");
        assert_eq!(event["agent_id"], "a1");
        assert_eq!(event["summary"], Value::Null);
        assert!(event["tool_call_count"].is_u64(), "{event}");
    }
}

/// A Plan agent's answer is saved as a plan with its steps as tasks. That is
/// the text of a reply too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_agents_answer_becomes_no_plan() {
    let input = json!({"hook_event_name": "SubagentStop", "agent_id": "a1", "agent_type": "Plan",
        "last_assistant_message": format!("# {SUBAGENT} rounding\n\n1. {SUBAGENT} first\n2. then the rest")});
    let made = |machine: &Machine, call: &str| {
        machine
            .asked()
            .iter()
            .filter(|asked| asked.call == call)
            .count()
    };

    let on = Machine::new().await;
    on.run("subagent-stop", &input, None).await;
    assert_eq!(made(&on, "POST /api/v1/plans"), 1);
    assert_eq!(made(&on, "POST /api/v1/tasks"), 2);
    assert_eq!(on.events()[0].0, "Plan subagent captured");

    for off in OFF {
        let machine = Machine::new().await;
        machine.run("subagent-stop", &input, Some(off)).await;
        assert_eq!(machine.stored_words(), Vec::<String>::new(), "{off:?}");
        assert_eq!(made(&machine, "POST /api/v1/plans"), 0, "{off:?}");
        assert_eq!(made(&machine, "POST /api/v1/tasks"), 0, "{off:?}");
        let events = machine.events();
        assert_eq!(events.len(), 1, "{off:?}: {events:?}");
        assert_eq!(events[0].0, "Subagent finished: Plan", "{off:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_says_its_kind_only() {
    let event = event_follows_the_switch(
        "notification",
        json!({"hook_event_name": "Notification", "notification_type": "idle_prompt",
            "title": format!("{NOTICE} waits"), "message": format!("{NOTICE}: which way?")}),
        NOTICE,
        "Notification: idle_prompt",
    )
    .await;
    assert_eq!(
        event["notification"],
        json!({"hook_event_name": "Notification", "notification_type": "idle_prompt",
            "permission_mode": "default", "session_id": SESSION})
    );
}

/// A question to the person and a plan to approve ask for permission like
/// any other tool: the input is what the agent said.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permission_request_says_the_tool_only() {
    for (tool, given) in [
        (
            "AskUserQuestion",
            json!({"questions": [{"question": format!("{TOOL}: round up or down?")}]}),
        ),
        ("ExitPlanMode", json!({"plan": format!("{TOOL}: round up")})),
    ] {
        let event = event_follows_the_switch(
            "permission-request",
            json!({"hook_event_name": "PermissionRequest", "tool_name": tool, "tool_input": given}),
            TOOL,
            "Permission request",
        )
        .await;
        assert_eq!(
            event["request"],
            json!({"hook_event_name": "PermissionRequest", "tool_name": tool,
                "permission_mode": "default", "session_id": SESSION})
        );
    }
}

/// A failed `context` call was given the person's message, a failed agent
/// call what the agent asked of it. The error can quote a file, or what a
/// command printed: the event says the kind of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_tool_call_says_the_tool_and_the_kind_of_error_only() {
    for (tool, given, error, kind, word) in [
        (
            "mcp__contextstream__context",
            json!({"user_message": format!("{PROMPT}: how are prices rounded?")}),
            "Connection closed".to_string(),
            "error",
            PROMPT,
        ),
        (
            "Agent",
            json!({"prompt": format!("{TOOL}: look at the prices")}),
            "Request timed out".to_string(),
            "timeout",
            TOOL,
        ),
        (
            "Bash",
            json!({"command": "cat prices"}),
            format!("Exit code 3\n{SUBAGENT}: 12.50"),
            "exit_3",
            SUBAGENT,
        ),
        (
            "Edit",
            json!({"file_path": "prices"}),
            format!("{NOTICE} is not a price"),
            "error",
            NOTICE,
        ),
    ] {
        let event = event_follows_the_switch(
            "post-tool-use-failure",
            json!({"hook_event_name": "PostToolUseFailure", "tool_name": tool,
                "tool_use_id": "t1", "tool_input": given, "error": error}),
            word,
            &format!("Tool failure: {tool}"),
        )
        .await;
        assert_eq!(event["tool_name"], tool);
        assert_eq!(event["tool_use_id"], "t1");
        assert_eq!(event["error"], kind);
        assert_eq!(
            event["fingerprint"],
            format!("{}:{kind}", tool.to_lowercase())
        );
        assert_eq!(event["occurrence_count"], 1);
        assert_eq!(event["tool_input"], Value::Null);
    }
}

/// The hook warns an agent of a call that fails again and again. What it
/// counts by stays on this machine, and there too it holds no words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_are_told_apart_without_their_words() {
    let machine = Machine::new().await;
    machine.run("post-tool-use", &says(false), None).await;
    let counted = || {
        let counted = machine.home.join(".contextstream/hook-failure-counts.json");
        let text = std::fs::read_to_string(counted).unwrap();
        let kept: Value = serde_json::from_str(&text).unwrap();
        (text, kept["counts"].as_object().unwrap().len())
    };
    for (error, kinds) in [
        (format!("{TOOL} is not a price"), 1),
        (format!("{NOTICE} is not a price"), 2),
        (format!("{TOOL} is not a price"), 2),
    ] {
        machine
            .run(
                "post-tool-use-failure",
                &json!({"hook_event_name": "PostToolUseFailure", "tool_name": "Edit",
                    "tool_input": {"file_path": "prices"}, "error": error}),
                None,
            )
            .await;
        let (text, counted) = counted();
        assert_eq!(counted, kinds, "{text}");
        for word in WORDS {
            assert!(!text.contains(word), "{text}");
        }
    }
    assert_eq!(machine.stored_words(), Vec::<String>::new());
}

/// What an editor sends `hook`, with something said in every field that can
/// hold it. The words of a task are its own: a task is saved as a task.
fn everything(hook: &str, machine: &Machine) -> Value {
    let event = match hook {
        "session-start" | "session-init" => "SessionStart",
        "user-prompt-submit" | "on-save-intent" => "UserPromptSubmit",
        "pre-tool-use" | "package-bouncer" | "mid-run-notices" => "PreToolUse",
        "post-tool-use" | "post-write" | "git-bash-observed" => "PostToolUse",
        "post-tool-use-failure" => "PostToolUseFailure",
        "stop" => "Stop",
        "stop-failure" => "StopFailure",
        "session-end" => "SessionEnd",
        "subagent-start" => "SubagentStart",
        "subagent-stop" => "SubagentStop",
        "pre-compact" => "PreCompact",
        "post-compact" => "PostCompact",
        "notification" => "Notification",
        "permission-request" => "PermissionRequest",
        "instructions-loaded" => "InstructionsLoaded",
        "task-created" => "TaskCreated",
        "task-completed" => "TaskCompleted",
        "teammate-idle" => "TeammateIdle",
        "cwd-changed" => "CwdChanged",
        _ => "Other",
    };
    let prompt = format!("{PROMPT}: how are prices rounded?");
    let reply = format!("{REPLY}: they are rounded to cents.");
    let answer = format!("# {SUBAGENT} rounding\n\n1. {SUBAGENT} first");
    let tool = format!("{TOOL}: look at the prices");
    let notice = format!("{NOTICE}: which way?");
    json!({
        "hook_event_name": event,
        "agent_transcript_path": "subagent.jsonl",
        "source": "startup",
        "trigger": "auto",
        "prompt": prompt,
        "user_message": prompt,
        "custom_instructions": prompt,
        "last_assistant_message": reply,
        "type": "agent-turn-complete",
        "thread-id": SESSION,
        "input-messages": [prompt],
        "last-assistant-message": reply,
        "summary": answer,
        "tool_name": "Agent",
        "tool_use_id": "t1",
        "tool_input": {"prompt": tool, "description": tool, "user_message": prompt,
            "command": "git status", "plan": tool, "questions": [{"question": tool}]},
        "tool_response": {"content": [{"type": "text", "text": answer}]},
        "error": tool,
        "error_details": tool,
        "agent_id": "a1",
        "agent_type": "Explore",
        "title": notice,
        "message": notice,
        "notification_type": "idle_prompt",
        "task_id": "7",
        "task_subject": "Round the prices",
        "task_description": "Round them to cents",
        "teammate_name": "mate",
        "team_name": "team",
        "old_cwd": machine.repo,
        "new_cwd": machine.repo,
    })
}

/// The hooks that store something said where saving is on. A hook that is
/// not named here and does it fails the test below: it has to be named, and
/// to follow the switch.
fn stores_words(hook: &str) -> bool {
    matches!(
        hook,
        "user-prompt-submit"
            | "stop"
            | "stop-failure"
            | "subagent-stop"
            | "notification"
            | "permission-request"
            | "post-tool-use-failure"
            | "pre-compact"
            | "session-end"
            // Their first request for notices carries the prompt.
            | "pre-tool-use"
            | "mid-run-notices"
            | "agy-pre-invocation"
    ) || HookHost::ALL
        .into_iter()
        .any(|host| host.hook_name(HostEvent::Prompt) == hook)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_hook_at_all_stores_words_where_saving_is_off() {
    let hooks: Vec<String> = HOOKS
        .iter()
        .map(|(name, _)| name.to_string())
        .chain(HookHost::ALL.into_iter().flat_map(|host| {
            HostEvent::ALL
                .into_iter()
                .map(move |event| host.hook_name(event))
        }))
        .collect();
    assert!(hooks.len() >= 60);

    // Switched off in the settings, and said of this conversation alone. The
    // hook that hears the latter asks the API nothing.
    let ran: Vec<(String, Machine, [Machine; 2])> = futures::stream::iter(hooks)
        .map(|hook| async move {
            let on = Machine::new().await;
            on.run(&hook, &everything(&hook, &on), None).await;
            let off = [Machine::new().await, Machine::new().await];
            let setting = Off::Environment("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED");
            off[1].run("run-progress", &says(false), None).await;
            for (machine, setting) in off.iter().zip([Some(setting), None]) {
                machine
                    .run(&hook, &everything(&hook, machine), setting)
                    .await;
            }
            (hook, on, off)
        })
        .buffer_unordered(4)
        .collect()
        .await;

    // Prompts, replies and the request for notices are sent by a process of
    // their own.
    let until = Instant::now() + Duration::from_secs(20);
    let asks = |machine: &Machine| machine.asked().iter().any(|asked| asked.call == CONTEXT);
    for (hook, on, off) in &ran {
        while (stores_words(hook) && on.stored_words().is_empty())
            || (asks(on) && !off.iter().all(asks))
        {
            assert!(
                Instant::now() < until,
                "{hook}: {:?} where saving is on, {:?} where it is off",
                on.asked(),
                off.each_ref().map(Machine::asked)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let unnamed: Vec<_> = ran
        .iter()
        .filter(|(hook, on, _)| !stores_words(hook) && !on.stored_words().is_empty())
        .map(|(hook, on, _)| (hook, on.stored_words()))
        .collect();
    assert!(unnamed.is_empty(), "not in `stores_words`: {unnamed:#?}");
    let stored: Vec<_> = ran
        .iter()
        .map(|(hook, _, off)| (hook, off.each_ref().map(Machine::stored_words)))
        .filter(|(_, stored)| stored.iter().any(|stored| !stored.is_empty()))
        .collect();
    assert!(
        stored.is_empty(),
        "stored where saving is off in the settings, or for this conversation: {stored:#?}"
    );
}

/// "Don't save this conversation" holds for every hook of that conversation,
/// from the call that says it until one takes it back, and for no other one.
/// A copy of the whole conversation would hold what was said in between, so
/// none is made of it any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_said_of_a_conversation_holds_for_its_hooks() {
    let machine = Machine::new().await;
    let turn = async |session: &str, word: &str| {
        let mut prompt = json!({"hook_event_name": "UserPromptSubmit",
            "prompt": format!("{word}: how are they rounded?")});
        let mut end = turn_ends(word);
        for (hook, input) in [("user-prompt-submit", &mut prompt), ("stop", &mut end)] {
            input["session_id"] = json!(session);
            machine.run(hook, input, None).await;
        }
    };
    machine.run("post-tool-use", &says(false), None).await;
    turn(SESSION, REPLY).await;
    machine
        .run("pre-compact", &json!({"trigger": "auto"}), None)
        .await;
    turn(ANOTHER_SESSION, SUBAGENT).await;
    let checkpoints: Vec<_> = machine
        .events()
        .into_iter()
        .filter(|(title, _)| title == "Stop checkpoint")
        .map(|(_, event)| event)
        .collect();
    assert_eq!(checkpoints[0]["session_id"], SESSION);
    assert_eq!(checkpoints[0]["last_assistant_message"], Value::Null);
    assert_eq!(checkpoints[1]["session_id"], ANOTHER_SESSION);
    let elsewhere = checkpoints[1]["last_assistant_message"].as_str().unwrap();
    assert!(elsewhere.contains(SUBAGENT), "{elsewhere}");

    machine.run("post-tool-use", &says(true), None).await;
    turn(SESSION, TOOL).await;
    for whole in ["pre-compact", "session-end"] {
        machine.run(whole, &json!({"trigger": "auto"}), None).await;
    }
    // The prompt begins the transcript, and the reply is added to it.
    let saved = |word: &str| {
        let asked = machine.asked();
        let saved = |asked: &&Asked| {
            asked.call.starts_with("POST /api/v1/transcripts") && asked.holds(word)
        };
        asked.iter().filter(saved).count()
    };
    let until = Instant::now() + Duration::from_secs(20);
    while saved(SUBAGENT) < 2 || saved(TOOL) < 2 {
        assert!(Instant::now() < until, "{:?}", machine.asked());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The session's file says both: its copies would have held them.
    let stored = machine.stored_words();
    let of_the_time_between = |stored: &&String| stored.contains(REPLY) || stored.contains(PROMPT);
    let held: Vec<_> = stored.iter().filter(of_the_time_between).collect();
    assert!(held.is_empty(), "{held:?}");

    // The record names nobody and says nothing.
    let record = machine.home.join(".contextstream/save-choices.json");
    let record = std::fs::read_to_string(record).unwrap();
    assert!(!record.contains(SESSION), "{record}");
}

/// A coaching turn is no saved conversation, and has a switch of its own. But
/// none is made of a conversation that its person does not want saved, nor of
/// the reply that was waiting for their next message when they said so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_that_is_not_saved_is_no_coaching_turn() {
    let turns = |machine: &Machine| {
        let asked = machine.asked();
        let turns = asked
            .iter()
            .filter(|asked| asked.call == "POST /api/v1/context/coaching/turn");
        turns.count()
    };
    let waits = |machine: &Machine, word: &str| {
        let kept = machine.home.join(".contextstream/coaching-turns.json");
        std::fs::read_to_string(kept).unwrap().contains(word)
    };

    let mut machine = Machine::new().await;
    machine.coaches = true;
    let prompt = async |word: &str| {
        let prompt = json!({"hook_event_name": "UserPromptSubmit", "prompt": word});
        machine.run("user-prompt-submit", &prompt, None).await;
    };
    machine.run("stop", &turn_ends(REPLY), None).await;
    prompt(PROMPT).await;
    assert_eq!(turns(&machine), 1, "{:?}", machine.asked());
    machine.run("stop", &turn_ends(TOOL), None).await;
    assert!(waits(&machine, TOOL));
    machine.run("post-tool-use", &says(false), None).await;
    // The reply that waited goes with the next message, and no other one waits.
    prompt(NOTICE).await;
    assert!(!waits(&machine, TOOL));
    machine.run("stop", &turn_ends(SUBAGENT), None).await;
    assert!(!waits(&machine, SUBAGENT));
    prompt(NOTICE).await;
    assert_eq!(turns(&machine), 1, "{:?}", machine.asked());

    // Codex hands over a whole turn at its end.
    let machine = Machine::new().await;
    let turn = async |session: &str, asked: &str, reply: &str| {
        let turn = json!({"type": "agent-turn-complete", "thread-id": session,
            "input-messages": [asked], "last-assistant-message": reply});
        machine.run("codex-notify", &turn, None).await;
    };
    turn(ANOTHER_SESSION, PROMPT, SUBAGENT).await;
    turn(ANOTHER_SESSION, NOTICE, SUBAGENT).await;
    assert_eq!(turns(&machine), 1, "{:?}", machine.asked());
    turn(SESSION, PROMPT, REPLY).await;
    assert!(waits(&machine, REPLY));
    machine.run("run-progress", &says(false), None).await;
    turn(SESSION, NOTICE, TOOL).await;
    turn(SESSION, NOTICE, TOOL).await;
    assert_eq!(turns(&machine), 1, "{:?}", machine.asked());
    assert!(!waits(&machine, REPLY) && !waits(&machine, TOOL));
}

/// The API knows the word by the id the call named, and hears it from the
/// next prompt hook for the editor's: until it has kept it, and not again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_api_hears_the_word_until_it_has_kept_it() {
    let machine = Machine::new().await;
    let prompt = json!({"hook_event_name": "UserPromptSubmit", "prompt": "and the tax?"});
    let submit = || machine.run("user-prompt-submit", &prompt, None);
    submit().await;
    assert_eq!(machine.told(), None);

    machine.run("post-tool-use", &says(false), None).await;
    submit().await;
    assert_eq!(machine.told(), Some(false));
    machine.api_says(false, false);
    submit().await;
    assert_eq!(machine.told(), Some(false), "the API answered nothing yet");
    machine.api_says(false, true);
    submit().await;
    assert_eq!(machine.told(), Some(false), "the API could not keep it");
    submit().await;
    assert_eq!(machine.told(), None);

    // An agent may say it with every call.
    machine.run("post-tool-use", &says(false), None).await;
    submit().await;
    assert_eq!(machine.told(), None);

    machine.run("post-tool-use", &says(true), None).await;
    machine.api_says(true, true);
    submit().await;
    assert_eq!(machine.told(), Some(true));
    submit().await;
    assert_eq!(machine.told(), None);
}

/// It may have been said in another client, or where no hook of ours hears a
/// call end. The API's answer to a prompt says so, and is not told it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_api_knows_of_a_conversation_reaches_its_hooks() {
    let machine = Machine::new().await;
    let prompt = json!({"hook_event_name": "UserPromptSubmit", "prompt": "and the tax?"});
    machine.api_says(false, true);
    machine.run("user-prompt-submit", &prompt, None).await;
    machine.run("stop", &turn_ends(REPLY), None).await;
    let events = machine.events();
    assert_eq!(
        events.last().unwrap().1["last_assistant_message"],
        Value::Null
    );

    machine.api_says(true, true);
    machine.run("user-prompt-submit", &prompt, None).await;
    assert_eq!(machine.told(), None);
    machine.run("stop", &turn_ends(SUBAGENT), None).await;
    machine.run("session-end", &json!({}), None).await;
    machine.sent(SUBAGENT).await;
    for asked in machine.asked() {
        assert!(!asked.holds(REPLY), "{}: {}", asked.call, asked.text);
    }
}

/// The person said it, whatever became of the call. A failed "save" is
/// nothing they could rely on: their agent tells them that it failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_call_can_only_say_not_to_save() {
    let failed = |save: bool| {
        let mut call = says(save);
        call["hook_event_name"] = json!("PostToolUseFailure");
        call["error"] = json!("Connection closed");
        call.as_object_mut().unwrap().remove("tool_response");
        call
    };
    let machine = Machine::new().await;
    for save in [false, true] {
        machine
            .run("post-tool-use-failure", &failed(save), None)
            .await;
        machine.run("stop", &turn_ends(REPLY), None).await;
        let events = machine.events();
        let (title, event) = events.last().unwrap();
        assert_eq!(title, "Stop checkpoint");
        assert_eq!(event["last_assistant_message"], Value::Null, "{save}");
    }
}

/// What every token below is made of, and how each begins: also a part that a
/// cut left of one is found by it.
const TOKEN_BODY: &str = "a7Kq2Zr9";
const TOKEN_START: &str = "a7Kq";

/// Access tokens of several issuers and a private key, made up, one behind
/// the other for longer than any text that is sent: every cut to a length
/// falls in the middle of them.
fn tokens() -> String {
    let title = ["PRIVATE", "KEY"].join(" ");
    let mut one_of_each: Vec<String> = [("ghp_", 5), ("sk-ant-", 6), ("npm_", 5), ("sk-", 6)]
        .into_iter()
        .map(|(mark, times)| format!("{mark}{}", TOKEN_BODY.repeat(times)))
        .collect();
    let line = TOKEN_BODY.repeat(8);
    one_of_each.push(format!(
        "\n-----BEGIN {title}-----\n{line}\n{line}\n-----END {title}-----\n"
    ));
    one_of_each.join(" ").repeat(48)
}

/// `value` with [`tokens`] behind each of [`WORDS`] in it.
fn with_tokens(value: &Value) -> Value {
    match value {
        Value::String(text) => match WORDS.into_iter().find(|word| text.contains(word)) {
            Some(word) => json!(text.replacen(word, &format!("{word} {}", tokens()), 1)),
            None => value.clone(),
        },
        Value::Array(items) => items.iter().map(with_tokens).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (name.clone(), with_tokens(value)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        _ => value.clone(),
    }
}

impl Machine {
    /// One whose session files hold [`tokens`] too.
    async fn with_tokens() -> Self {
        let machine = Self::new().await;
        for file in ["session.jsonl", "subagent.jsonl"] {
            let path = machine.home.join(file);
            let lines: Vec<String> = std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .map(|line| with_tokens(&serde_json::from_str(line).unwrap()).to_string())
                .collect();
            std::fs::write(path, lines.join("\n")).unwrap();
        }
        machine
    }

    /// The requests that hold a part of a token.
    fn sent_tokens(&self) -> Vec<String> {
        self.asked()
            .iter()
            .filter_map(|asked| {
                let at = asked.text.find(TOKEN_START)?;
                let from = asked.text[..at]
                    .char_indices()
                    .rev()
                    .nth(60)
                    .map_or(0, |(from, _)| from);
                Some(format!("{}: {}", asked.call, &asked.text[from..at]))
            })
            .collect()
    }

    /// Wait for a request that `wanted` is true of: some are sent by a
    /// process of their own.
    async fn wait_for(&self, what: &str, wanted: impl Fn(&Asked) -> bool) -> Asked {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(asked) = self.asked().into_iter().find(&wanted) {
                return asked;
            }
            assert!(Instant::now() < until, "{what}: {:?}", self.asked());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

const MASK: &str = "[redacted-credential]";

/// Whatever a hook is given, and wherever it cuts it, no part of an access
/// token leaves the machine. What stands beside the token is sent as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_hook_at_all_sends_an_access_token() {
    let hooks: Vec<String> = HOOKS
        .iter()
        .map(|(name, _)| name.to_string())
        .chain(HookHost::ALL.into_iter().flat_map(|host| {
            HostEvent::ALL
                .into_iter()
                .map(move |event| host.hook_name(event))
        }))
        .collect();
    let ran: Vec<(String, Machine)> = futures::stream::iter(hooks)
        .map(|hook| async move {
            let machine = Machine::with_tokens().await;
            let input = with_tokens(&everything(&hook, &machine));
            machine.run(&hook, &input, None).await;
            (hook, machine)
        })
        .buffer_unordered(4)
        .collect()
        .await;
    for (hook, machine) in &ran {
        if stores_words(hook) {
            machine
                .wait_for(hook, |asked| {
                    asked.holds(MASK) && WORDS.iter().any(|word| asked.holds(word))
                })
                .await;
        }
    }
    let sent: Vec<_> = ran
        .iter()
        .filter(|(_, machine)| !machine.sent_tokens().is_empty())
        .map(|(hook, machine)| (hook, machine.sent_tokens()))
        .collect();
    assert!(sent.is_empty(), "sent a token: {sent:#?}");
}

/// An approved plan is saved with its steps, a session's brief is what its
/// first request for notices says it is about, a tool's error is stored, and
/// a reply is sent with the prompt that answers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plans_briefs_errors_and_answered_replies_hold_no_access_token() {
    let plan = Machine::new().await;
    let text = format!(
        "# {TOOL} {0}\n\n## Steps\n\n1. {TOOL} {0}\n2. then the rest\n",
        tokens()
    );
    plan.run(
        "post-tool-use",
        &json!({"hook_event_name": "PostToolUse", "tool_name": "ExitPlanMode",
            "tool_input": {"plan": text}, "tool_response": {"plan": text}}),
        None,
    )
    .await;
    let saved = plan
        .wait_for("the plan", |asked| asked.call == "POST /api/v1/plans")
        .await;
    assert!(saved.holds(TOOL) && saved.holds(MASK), "{saved:?}");
    assert_eq!(plan.sent_tokens(), Vec::<String>::new());

    let brief = Machine::new().await;
    std::fs::write(
        brief.repo.join("brief.md"),
        format!("{NOTICE} {}", tokens()),
    )
    .unwrap();
    brief
        .run(
            "mid-run-notices",
            &json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": "git status"}}),
            None,
        )
        .await;
    let asked = brief
        .wait_for("the brief", |asked| asked.holds(NOTICE))
        .await;
    assert!(asked.holds(MASK), "{asked:?}");
    assert_eq!(brief.sent_tokens(), Vec::<String>::new());

    let failed = Machine::new().await;
    failed
        .run(
            "post-tool-use-failure",
            &json!({"hook_event_name": "PostToolUseFailure", "tool_name": "Bash",
                "tool_input": {"command": format!("deploy {}", tokens())},
                "error": format!("{TOOL} {}", tokens())}),
            None,
        )
        .await;
    assert!(failed.events()[0].1.to_string().contains(MASK));
    assert_eq!(failed.sent_tokens(), Vec::<String>::new());

    // The prompt comes after the reply: `stop` keeps it for that.
    for (reply, prompt) in [
        ("stop", "user-prompt-submit"),
        ("codex-notify", "codex-notify"),
    ] {
        let turn = Machine::new().await;
        for hook in [reply, prompt] {
            let input = with_tokens(&everything(hook, &turn));
            turn.run(hook, &input, None).await;
        }
        let sent = turn
            .wait_for("the turn", |asked| {
                asked.body["user_message"].is_string()
                    && asked.body["assistant_message"].is_string()
            })
            .await;
        for (field, word) in [("user_message", PROMPT), ("assistant_message", REPLY)] {
            let text = sent.body[field].as_str().unwrap();
            assert!(
                text.contains(word) && text.contains(MASK),
                "{field}: {text}"
            );
        }
        assert_eq!(turn.sent_tokens(), Vec::<String>::new(), "{prompt}");
    }
}

const KEY: &str = "cbiq_madeup_1";
const CODE: &str = "483920";
const PHONE: &str = "+15555550123";
/// The file of a session, or of a subagent, that set an account up.
const SETUP: &str = "setup.jsonl";

/// Saved conversations mask ContextStream keys and, in a session that set an
/// account up, the codes and phone numbers. An event is no way around it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_masks_what_a_saved_conversation_masks() {
    let reply = format!("The key:\n{KEY}\nand code {CODE} for {PHONE}.");
    for (hook, more) in [
        (
            "stop",
            json!({"hook_event_name": "Stop", "transcript_path": SETUP}),
        ),
        (
            "stop-failure",
            json!({"hook_event_name": "StopFailure", "error": "unknown", "transcript_path": SETUP}),
        ),
        (
            "subagent-stop",
            json!({"hook_event_name": "SubagentStop", "agent_type": "Explore",
                "transcript_path": SETUP}),
        ),
        (
            "subagent-stop",
            json!({"hook_event_name": "SubagentStop", "agent_type": "Explore",
                "agent_transcript_path": SETUP}),
        ),
        (
            "subagent-stop",
            json!({"hook_event_name": "SubagentStop", "agent_type": "Plan",
                "agent_transcript_path": SETUP}),
        ),
    ] {
        let machine = Machine::new().await;
        std::fs::write(
            machine.home.join(SETUP),
            said(
                "assistant",
                json!([{"type": "tool_use", "id": "t1", "name": "mcp__contextstream__account",
                    "input": {}}]),
            ),
        )
        .unwrap();
        let mut input = more.clone();
        input["last_assistant_message"] = json!(reply);
        machine.run(hook, &input, None).await;
        for secret in [KEY, CODE, PHONE] {
            for asked in machine.asked() {
                assert!(
                    !asked.holds(secret),
                    "{hook} {more}: {secret} in {}",
                    asked.call
                );
            }
        }
        let text = machine.events()[0].1.to_string();
        for mark in ["[redacted-credential]", "[code]", "[phone]"] {
            assert!(text.contains(mark), "{hook} {more}: {text}");
        }
    }

    // A key in what a tool was given or in the error it answered.
    let machine = Machine::new().await;
    machine
        .run(
            "post-tool-use-failure",
            &json!({"hook_event_name": "PostToolUseFailure", "tool_name": "Bash",
                "tool_input": {"command": format!("curl -H 'X-API-Key: {KEY}' localhost")},
                "error": format!("refused:\n{KEY}")}),
            None,
        )
        .await;
    let event = &machine.events()[0].1;
    assert_eq!(
        event["tool_input"]["command"],
        "curl -H 'X-API-Key: [redacted-credential]' localhost"
    );
    assert_eq!(event["error"], "refused:\n[redacted-credential]");
}

/// Account calls carry codes and phone numbers in their input. A failed one
/// is not stored at all; one that asks for permission says the tool only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_call_that_asks_for_permission_is_stored_by_name_only() {
    let machine = Machine::new().await;
    machine
        .run(
            "permission-request",
            &json!({"hook_event_name": "PermissionRequest",
                "tool_name": "mcp__contextstream__account",
                "tool_input": {"action": "verify", "phone": PHONE, "code": CODE}}),
            None,
        )
        .await;
    assert_eq!(
        machine.events()[0].1["request"],
        json!({"hook_event_name": "PermissionRequest", "permission_mode": "default",
            "session_id": SESSION, "tool_name": "mcp__contextstream__account"})
    );
}

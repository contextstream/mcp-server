//! What a person does on the Agent Hub reaches their agent: a stop at its next
//! tool call, what wakes a session that rests, and the answer to a question
//! that stands open in it.
//!
//! Each test runs the hook binary the way Claude Code or Codex does, in a home
//! of its own, against a local API that keeps the orders as the real one does.
#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
const FIRST: &str = "01900000-0000-7000-8000-000000000001";
const SECOND: &str = "01900000-0000-7000-8000-000000000002";
const THIRD: &str = "01900000-0000-7000-8000-000000000003";
const FOURTH: &str = "01900000-0000-7000-8000-000000000004";
/// How Claude Code marks its hooks, and what its agent runs in a shell.
const ITS_HOOKS: &str = "claude-code_2-1-358_harness";
const ITS_SHELL: &str = "claude-code_2-1-358_agent";

/// What the agent and its person read of an order.
fn say(does: &str, id: &str) -> String {
    format!("[AGENT HUB] Ada says: {does}. ({})", &id[id.len() - 1..])
}

fn note(does: &str) -> String {
    format!("Ada, on the Agent Hub: {does}.")
}

struct Asked {
    call: String,
    query: String,
    body: Value,
}

struct Given {
    order: Value,
    at: Instant,
}

#[derive(Default)]
struct Orders {
    open: Vec<Given>,
    /// Whether the person's idle agents may be woken.
    wakes: bool,
    /// The API is from before agents at work were told what people write.
    is_older: bool,
    /// What a poll brings besides.
    context: String,
    /// The status of every answer about an order.
    refuses: Option<u16>,
    /// The hub misses that something was said to the agent.
    is_deaf: bool,
    /// What people wrote to the agent.
    messages: Vec<Value>,
    asked: Vec<Asked>,
}

/// The API, as far as it is about orders.
#[derive(Clone, Default)]
struct Hub {
    port: u16,
    orders: Arc<(Mutex<Orders>, Condvar)>,
}

impl Hub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let hub = Self {
            port: listener.local_addr().expect("address").port(),
            ..Self::default()
        };
        let server = hub.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = server.clone();
                std::thread::spawn(move || server.serve(stream));
            }
        });
        hub
    }

    fn change(&self, change: impl FnOnce(&mut Orders)) {
        change(&mut self.orders.0.lock().expect("orders"));
        self.orders.1.notify_all();
    }

    fn orders(&self, id: &str, does: &str) {
        self.gives(json!({
            "id": id, "do": does, "at": "2026-01-01T12:00:00Z",
            "say": say(does, id), "note": note(does),
        }));
    }

    fn gives(&self, order: Value) {
        let at = Instant::now();
        self.change(|orders| orders.open.push(Given { order, at }));
    }

    /// Somebody writes to the agent.
    fn writes(&self, id: &str, words: &str, by_you: bool) {
        let message =
            json!({"id": id, "words": words, "by_you": by_you, "at": "2026-01-01T12:00:00Z"});
        self.change(|orders| orders.messages.push(message));
        self.gives(json!({
            "id": id, "do": "read", "at": "2026-01-01T12:00:00Z",
            "say": say("read", id), "note": note("read"), "soon": true,
        }));
    }

    /// Somebody takes a card off the agent.
    fn takes_off(&self, id: &str) {
        self.gives(json!({
            "id": id, "do": "put_down", "at": "2026-01-01T12:00:00Z",
            "say": say("put_down", id), "note": note("put_down"), "soon": true,
        }));
    }

    /// The agent asks its queue, and has what was written to it.
    fn is_read(&self, id: &str) {
        self.change(|orders| {
            orders.messages.retain(|message| message["id"] != id);
            orders.open.retain(|given| given.order["id"] != id);
        });
    }

    /// The last check-in of the session: how it stands, and what it waits for.
    fn stands(&self) -> Option<(String, Value)> {
        let (_, said) = self.asked("POST /coordination/check-in").pop()?;
        Some((
            said["status"].as_str()?.to_string(),
            said["waiting"].clone(),
        ))
    }

    /// What the session waits for, once the hub is told that it `is_so`.
    fn waits_soon(&self, limit: Duration, is_so: impl Fn(&str, &Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let stands = self.stands();
            if let Some((status, waiting)) = &stands {
                if is_so(status, waiting) {
                    return waiting.clone();
                }
            }
            assert!(started.elapsed() < limit, "after {limit:?}: {stands:#?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn lifts(&self, id: &str) {
        self.change(|orders| orders.open.retain(|given| given.order["id"] != id));
    }

    fn holds(&self, id: &str) -> bool {
        let orders = self.orders.0.lock().expect("orders");
        orders.open.iter().any(|given| given.order["id"] == id)
    }

    /// The questions to `call` so far, by what they said.
    fn asked(&self, call: &str) -> Vec<(String, Value)> {
        let orders = self.orders.0.lock().expect("orders");
        orders
            .asked
            .iter()
            .filter(|asked| asked.call == call)
            .map(|asked| (asked.query.clone(), asked.body.clone()))
            .collect()
    }

    fn prompts(&self) -> Vec<Value> {
        let mut said: Vec<Value> = self
            .asked("POST /context/hook")
            .into_iter()
            .map(|(_, body)| body)
            .collect();
        said.retain(|body| body["hook_type"] == "user_prompt_submit");
        said
    }

    fn lines(&self) -> usize {
        self.asked("GET /coordination/orders/stream").len()
    }

    fn serve(&self, mut stream: TcpStream) -> Option<()> {
        let (head, body) = read_message(&mut stream)?;
        let mut words = head.split(' ');
        let (method, target) = (words.next()?, words.next()?);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let call = format!("{method} {}", path.trim_start_matches("/api/v1"));
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        self.change(|orders| {
            orders.asked.push(Asked {
                call: call.clone(),
                query: query.to_string(),
                body: body.clone(),
            });
        });
        let refuses = self.orders.0.lock().expect("orders").refuses;
        if let Some(status) = refuses.filter(|_| call.contains("/coordination/orders/")) {
            return answer(&mut stream, status, &json!({"success": false}));
        }
        let data = match call.as_str() {
            "GET /coordination/orders/stream" => return self.follow(stream, query),
            "GET /tracking/queue" => {
                let orders = self.orders.0.lock().expect("orders");
                json!({"messages": orders.messages})
            }
            "POST /context/hook" => self.hook(&body),
            "POST /coordination/deliveries/mark" => {
                self.change(|orders| {
                    let said = body["notice_ids"].as_array().cloned().unwrap_or_default();
                    if !orders.is_deaf {
                        orders
                            .open
                            .retain(|given| !said.contains(&given.order["id"]));
                    }
                    if body["state"] == "acked" {
                        orders.messages.retain(|m| !said.contains(&m["id"]));
                    }
                });
                json!({})
            }
            _ => match call.strip_prefix("POST /coordination/orders/") {
                Some(rest) => self.done(rest.trim_end_matches("/done")),
                None => json!({}),
            },
        };
        answer(&mut stream, 200, &json!({"success": true, "data": data}))
    }

    /// A hook asks. Its person's typing ends what was ordered before it.
    fn hook(&self, body: &Value) -> Value {
        let mut data = json!({"context": ""});
        self.change(|orders| {
            if body["hook_type"] == "mid_run_poll" {
                data["context"] = json!(orders.context);
            }
            if body.get("carries").is_none() {
                return;
            }
            if let Some(ago) = body["typed_ago_ms"].as_u64() {
                let typed = Instant::now().checked_sub(Duration::from_millis(ago));
                orders.open.retain(|given| {
                    let holds = given.order["do"] == "stop" || given.order["do"] == "pause";
                    !holds || typed.is_none_or(|typed| typed < given.at)
                });
            }
            // What people wrote stands in the answer itself, for a client that
            // does not say that its agent reads it with a tool.
            let open: Vec<&Value> = orders
                .open
                .iter()
                .map(|given| &given.order)
                .filter(|order| order["soon"] != true || body["reads_queue"] == true)
                .collect();
            data["orders"] = json!(open);
        });
        data
    }

    /// Whether an order still holds. One to go on is carried out with that.
    fn done(&self, id: &str) -> Value {
        let holds = self.holds(id);
        self.change(|orders| {
            let is_deaf = orders.is_deaf;
            orders
                .open
                .retain(|given| is_deaf || given.order["id"] != id || given.order["do"] != "go_on");
        });
        json!({"id": id, "holds": holds})
    }

    /// The line of what waits beside a session: what is open, at once and with
    /// every change. One for an answer, or for what people write, stays open
    /// whether or not its person's idle agents may be woken.
    fn follow(&self, mut stream: TcpStream, query: &str) -> Option<()> {
        let is_older = self.orders.0.lock().expect("orders").is_older;
        let hears_words = query.contains("words") && !is_older;
        let stays = query.contains("listens_for=answer") || hears_words;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .ok()?;
        let mut told = None;
        let mut orders = self.orders.0.lock().expect("orders");
        loop {
            let open: Vec<&Value> = orders.open.iter().map(|given| &given.order).collect();
            let wakes = orders.wakes && query.contains("wake");
            let now = json!({"orders": open, "wakes": wakes, "words": hears_words});
            let says = if told.as_ref() == Some(&now) {
                ": orders.v1\n\n".to_string()
            } else {
                format!("event: orders\ndata: {now}\n\n")
            };
            stream.write_all(says.as_bytes()).ok()?;
            told = Some(now);
            if !wakes && !stays {
                return Some(());
            }
            let wait = Duration::from_secs(1);
            orders = self.orders.1.wait_timeout(orders, wait).expect("orders").0;
        }
    }
}

fn answer(stream: &mut TcpStream, status: u16, says: &Value) -> Option<()> {
    let says = says.to_string();
    write!(
        stream,
        "HTTP/1.1 {status} Answer\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{says}",
        says.len()
    )
    .ok()
}

/// The head and the body of an HTTP message.
fn read_message(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut message = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if let Some(end) = message.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&message[..end]).to_string();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if message.len() >= end + 4 + length {
                return Some((head, message[end + 4..].to_vec()));
            }
        }
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        message.extend_from_slice(&chunk[..read]);
    }
}

/// A process that ends with the test.
struct Process(Option<Child>);

impl Process {
    fn has_ended(&mut self) -> bool {
        let child = self.0.as_mut().expect("child");
        child.try_wait().expect("wait").is_some()
    }

    /// Has it sit there for `long`.
    fn sits_for(&mut self, long: Duration, why: &str) {
        let until = Instant::now() + long;
        while Instant::now() < until {
            if self.has_ended() {
                let ended = self.0.take().expect("child").wait_with_output();
                let ended = ended.expect("output");
                let said = String::from_utf8_lossy(&ended.stderr);
                panic!("{why}, and it ended with {}: {said}", ended.status);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn output_within(mut self, limit: Duration) -> Output {
        let started = Instant::now();
        while !self.has_ended() {
            assert!(started.elapsed() < limit, "it still runs after {limit:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let ended = self.0.take().expect("child").wait_with_output();
        ended.expect("output")
    }

    /// How it ended: its status, and what it wrote to standard error.
    fn ends_within(self, limit: Duration) -> (Option<i32>, String) {
        let ended = self.output_within(limit);
        let said = String::from_utf8_lossy(&ended.stderr).trim().to_string();
        (ended.status.code(), said)
    }

    /// What it answered its client: null for not a word.
    fn answers_within(self, limit: Duration) -> Value {
        let ended = self.output_within(limit);
        assert!(ended.status.success(), "{}", ended.status);
        let said = String::from_utf8_lossy(&ended.stdout).trim().to_string();
        if said.is_empty() {
            return Value::Null;
        }
        serde_json::from_str(&said).expect("JSON")
    }

    /// As the client ends the hook of a card that its person dismissed.
    fn is_asked_to_end(&self) {
        let id = self.0.as_ref().expect("child").id().to_string();
        let ended = Command::new("kill").args(["-TERM", &id]).status();
        assert!(ended.expect("kill").success());
    }

    fn is_killed(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.is_killed();
    }
}

/// A session of a client in a folder of its own.
struct Session {
    hub: Hub,
    /// Stands for the client's own process.
    client: Process,
    ai_agent: &'static str,
    env: Vec<(&'static str, &'static str)>,
    is_codex: bool,
    home: PathBuf,
    repo: PathBuf,
    _temp: tempfile::TempDir,
}

impl Session {
    fn of_claude_code() -> Self {
        let temp = tempfile::tempdir().expect("folder");
        let (home, repo) = (temp.path().join("home"), temp.path().join("repo"));
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(repo.join(".git")).expect("repo");
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        std::fs::create_dir_all(repo.join(".contextstream")).expect("scope");
        std::fs::write(
            repo.join(".contextstream/config.json"),
            json!({"workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID}).to_string(),
        )
        .expect("scope");
        let client = Command::new("sleep").arg("600").spawn().expect("sleep");
        Self {
            hub: Hub::start(),
            client: Process(Some(client)),
            ai_agent: ITS_HOOKS,
            env: Vec::new(),
            is_codex: false,
            home,
            repo,
            _temp: temp,
        }
    }

    fn of_codex() -> Self {
        Self {
            ai_agent: "",
            is_codex: true,
            ..Self::of_claude_code()
        }
    }

    fn input(&self, event: &str, more: Value) -> Value {
        let mut input = json!({
            "hook_event_name": event, "session_id": "01900000-0000-7000-8000-00000000000a",
            "cwd": self.repo, "permission_mode": "default",
        });
        if self.is_codex {
            input["turn_id"] = json!("turn-1");
            input["model"] = json!("gpt-5-codex");
            input["transcript_path"] = Value::Null;
        }
        let more = more.as_object().expect("fields").clone();
        input.as_object_mut().expect("fields").extend(more);
        input
    }

    fn starts(&self, hook: &str, input: &Value) -> Process {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .args(["hook", hook, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("CLAUDE_CONFIG_DIR", self.home.join(".claude"))
            .env(
                "CONTEXTSTREAM_API_URL",
                format!("http://127.0.0.1:{}", self.hub.port),
            )
            .env("CONTEXTSTREAM_API_KEY", "loopback-test-key")
            .env("CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS", "4500")
            // The shortest pause between two questions of the hooks.
            .env("CONTEXTSTREAM_NOTICE_POLL_SECS", "5")
            .current_dir(&self.repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !self.ai_agent.is_empty() {
            let client = self.client.0.as_ref().expect("client").id();
            command
                .env("AI_AGENT", self.ai_agent)
                .env("CLAUDE_PID", client.to_string())
                .env("CLAUDE_CODE_ENTRYPOINT", "cli")
                .env("CLAUDE_CODE_SESSION_ATTENDED", "1");
        }
        command.envs(self.env.iter().copied());
        let mut child = command.spawn().expect("hook");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(input.to_string().as_bytes())
            .expect("input");
        Process(Some(child))
    }

    /// Runs a hook to its end: what it answers.
    fn hook(&self, hook: &str, input: &Value) -> Value {
        let child = self.starts(hook, input).0.take().expect("child");
        let Output { stdout, status, .. } = child.wait_with_output().expect("output");
        assert!(status.success(), "{hook}: {status}");
        serde_json::from_slice(&stdout).unwrap_or(Value::Null)
    }

    /// What the hook of a prompt adds to it.
    fn prompt(&self, words: &str) -> String {
        let input = self.input("UserPromptSubmit", json!({ "prompt": words }));
        let answer = self.hook("user-prompt-submit", &input);
        let added = &answer["hookSpecificOutput"]["additionalContext"];
        added.as_str().unwrap_or_default().to_string()
    }

    /// The agent calls `init`, and has ContextStream's tools from there on.
    fn calls_init(&self) {
        let answer = json!({"success": true, "session_id": "01900000-0000-7000-8000-00000000000b",
            "workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID,
            "resolved_scope": {"workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID}});
        let input = self.input(
            "PostToolUse",
            json!({"tool_name": "mcp__contextstream__init", "tool_input": {"folder_path": self.repo},
                "tool_response": [{"type": "text", "text": answer.to_string()}]}),
        );
        let asked = || self.hub.asked("POST /context/hook").len();
        let before = asked();
        self.hook("post-tool-use", &input);
        // The API is told of its name at once, in the background.
        wait_until("its name", || asked() > before);
        std::thread::sleep(Duration::from_millis(700));
    }

    /// What the next tool calls add, until one of them holds `words`.
    fn is_told_soon(&self, words: &str) -> String {
        let started = Instant::now();
        loop {
            let answer = self.call(json!({})).to_string();
            if answer.contains(words) {
                return answer;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{answer}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn log(&self) -> PathBuf {
        self.home.join("session.jsonl")
    }

    /// The client writes a line to the session's log.
    fn logs(&self, mut line: Value) {
        line["timestamp"] = json!(chrono::Utc::now().to_rfc3339());
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.log());
        writeln!(log.expect("log"), "{line}").expect("line");
    }

    /// The agent calls a tool, and the client shows its person a card for it:
    /// what the hooks are given.
    fn opens_card(&self, id: &str, tool: &str, given: &Value) -> Value {
        self.logs(
            json!({"type": "assistant", "message": {"id": "m1", "content": [
            {"type": "tool_use", "id": id, "name": tool, "input": given}]}}),
        );
        self.input(
            "PermissionRequest",
            json!({"tool_name": tool, "tool_input": given, "transcript_path": self.log()}),
        )
    }

    /// The call `id` has its result: its person answered the card, there or on
    /// the hub.
    fn call_is_over(&self, id: &str) {
        self.logs(json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "content": "…"}]}}));
    }

    /// The hook that waits beside the session, as the client starts it.
    fn waiter(&self) -> Process {
        let input = self.input("UserPromptSubmit", json!({"prompt": "Go on."}));
        self.starts("wait-for-orders", &input)
    }

    /// The answer to a tool call.
    fn call(&self, more: Value) -> Value {
        let mut input = self.input(
            "PreToolUse",
            json!({"tool_name": "WebFetch", "tool_input": {"url": "https://example.com"}}),
        );
        let more = more.as_object().expect("fields").clone();
        input.as_object_mut().expect("fields").extend(more);
        let hook = if self.is_codex {
            "mid-run-notices"
        } else {
            "pre-tool-use"
        };
        self.hook(hook, &input)
    }

    /// Whether a call of the agent goes on: nothing the person ordered is in
    /// its way.
    fn goes_on(&self) -> bool {
        refused_with(&self.call(json!({}))).is_none()
    }

    /// Calls a tool until the hooks heard, in the background, of an order.
    fn is_refused_soon(&self) -> Value {
        let started = Instant::now();
        loop {
            let answer = self.call(json!({}));
            if refused_with(&answer).is_some() {
                return answer;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{answer:#}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn reply_ends(&self, scheduled: &[&str]) {
        let crons: Vec<Value> = scheduled
            .iter()
            .map(|prompt| json!({"id": "1", "schedule": "*/5 * * * *", "prompt": prompt}))
            .collect();
        let input = self.input(
            "Stop",
            json!({"stop_hook_active": false, "last_assistant_message": "Done.", "session_crons": crons}),
        );
        self.hook("stop", &input);
    }

    /// Its person typed something, and stopped it a moment later.
    fn is_stopped(&self) {
        self.prompt("Export the invoices.");
        std::thread::sleep(Duration::from_millis(300));
        self.hub.orders(FIRST, "stop");
    }
}

/// What the person said, where that is why a call was refused.
fn refused_with(answer: &Value) -> Option<&str> {
    let output = &answer["hookSpecificOutput"];
    let why = output["permissionDecisionReason"].as_str()?;
    (output["permissionDecision"] == "deny" && why.starts_with("[AGENT HUB]")).then_some(why)
}

#[test]
fn a_stopped_agent_is_told_first_and_its_turn_ends_if_it_goes_on() {
    let session = Session::of_claude_code();
    session.is_stopped();
    let told = session.is_refused_soon();
    assert_eq!(refused_with(&told), Some(say("stop", FIRST).as_str()));
    // Whoever sits there reads why. The agent ends its reply by itself.
    assert_eq!(told["systemMessage"], note("stop"));
    assert!(told.get("continue").is_none(), "{told:#}");

    // A call it made together with the first one.
    let again = session.call(json!({}));
    assert!(refused_with(&again).is_some(), "{again:#}");
    assert!(again.get("systemMessage").is_none(), "{again:#}");
    assert!(again.get("continue").is_none(), "{again:#}");

    std::thread::sleep(Duration::from_millis(5_100));
    let ended = session.call(json!({}));
    assert!(refused_with(&ended).is_some(), "{ended:#}");
    assert_eq!(ended["continue"], false);
    assert_eq!(ended["stopReason"], note("stop"));

    // The hub was asked before each of the three, with the session's id.
    let asked = session
        .hub
        .asked(&format!("POST /coordination/orders/{FIRST}/done"));
    assert_eq!(asked.len(), 3);
    assert_eq!(asked[0].1["workspace_id"], WORKSPACE_ID);
    assert!(
        asked[0].1["host_session_id"].is_string(),
        "{:#}",
        asked[0].1
    );
}

#[test]
fn its_person_types_and_the_agent_goes_on_at_once() {
    let session = Session::of_claude_code();
    session.is_stopped();
    session.is_refused_soon();
    // Even while the hub cannot be asked.
    session.hub.change(|orders| orders.refuses = Some(503));
    session.prompt("Go on, but leave the old ones out.");
    assert!(session.goes_on());

    // The hub hears of it with the prompt, and holds the agent no longer.
    let said = session.hub.prompts().pop().expect("a prompt");
    assert_eq!(said["carries"], json!(["stop"]));
    assert!(said["typed_ago_ms"].as_u64().expect("a time") < 5_000);
    assert!(!session.hub.holds(FIRST));
}

#[test]
fn a_prompt_that_nobody_typed_leaves_the_stop_as_it_is() {
    let session = Session::of_claude_code();
    session.is_stopped();
    session.is_refused_soon();
    session.reply_ends(&["Look at the build."]);
    for prompt in [
        "<task-notification>\n<summary>The build is through</summary>\n</task-notification>",
        "Look at the build.",
    ] {
        session.prompt(prompt);
        let told = session.call(json!({}));
        // A new reply is told first, as the last one was.
        assert!(refused_with(&told).is_some(), "{prompt}: {told:#}");
        assert_eq!(told["systemMessage"], note("stop"), "{prompt}");
    }
    assert!(session.hub.holds(FIRST));
    session.prompt("Look at the build, and at the tests.");
    assert!(session.goes_on());
    assert!(!session.hub.holds(FIRST));
}

/// The hub is asked before every refusal. One that cannot be asked lifts
/// nothing, and one that has no orders any more holds nobody.
#[test]
fn a_stop_that_was_lifted_holds_nobody() {
    let session = Session::of_claude_code();
    session.is_stopped();
    session.is_refused_soon();

    // The hub cannot be asked: the person said stop.
    session.hub.change(|orders| orders.refuses = Some(503));
    assert!(!session.goes_on());
    session.hub.change(|orders| orders.refuses = None);
    assert!(!session.goes_on());

    session.hub.lifts(FIRST);
    assert!(session.goes_on());
    let done = format!("POST /coordination/orders/{FIRST}/done");
    let asked = session.hub.asked(&done).len();
    assert!(session.goes_on());
    assert_eq!(session.hub.asked(&done).len(), asked, "asked once more");

    // The workspace has no orders any more: nobody could lift one.
    session.hub.orders(SECOND, "stop");
    session.prompt("<task-notification>Done</task-notification>");
    assert!(!session.goes_on());
    session.hub.change(|orders| orders.refuses = Some(404));
    assert!(session.goes_on());
}

#[test]
fn a_subagent_ends_at_its_next_call() {
    let session = Session::of_claude_code();
    session.is_stopped();
    session.is_refused_soon();
    let subagent = session.call(json!({"agent_id": "a1", "agent_type": "Explore"}));
    assert_eq!(refused_with(&subagent), Some(say("stop", FIRST).as_str()));
    assert_eq!(subagent["continue"], false);
    // The agent itself was told a moment ago, and still ends by itself.
    let agent = session.call(json!({}));
    assert!(agent.get("continue").is_none(), "{agent:#}");
}

#[test]
fn codex_is_refused_with_what_its_person_said() {
    let session = Session::of_codex();
    session.is_stopped();
    let said = session.hub.prompts().pop().expect("a prompt");
    assert_eq!(said["carries"], json!(["refuse"]));
    let answer = session.is_refused_soon();
    // Codex takes nothing else in such an answer.
    let expected = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": say("stop", FIRST),
    }});
    assert_eq!(answer, expected);
    assert_eq!(session.call(json!({})), expected);
    session.prompt("Go on.");
    assert!(session.goes_on());
}

/// Another client that takes the same hooks may run a call that was refused,
/// and nobody tried it.
#[test]
fn another_client_is_never_held() {
    for ai_agent in ["", ITS_SHELL, "another-client_1-2-3"] {
        let mut session = Session::of_claude_code();
        session.ai_agent = ai_agent;
        session.is_stopped();
        assert!(session.goes_on());
        std::thread::sleep(Duration::from_secs(2));
        assert!(session.goes_on(), "{ai_agent}");
        for (_, body) in session.hub.asked("POST /context/hook") {
            assert!(body.get("carries").is_none(), "{ai_agent}: {body:#}");
            assert!(body.get("typed_ago_ms").is_none(), "{ai_agent}: {body:#}");
        }
        session.hub.change(|orders| orders.wakes = true);
        let ended = session.waiter().ends_within(Duration::from_secs(10));
        assert_eq!(ended, (Some(0), String::new()), "{ai_agent}");
        assert_eq!(session.hub.lines(), 0, "{ai_agent}");
    }
}

#[test]
fn notices_turned_off_turn_the_orders_off() {
    let mut session = Session::of_claude_code();
    session.env = vec![("CONTEXTSTREAM_MID_RUN_NOTICES", "0")];
    session.is_stopped();
    assert!(session.goes_on());
    let said = session.hub.prompts().pop().expect("a prompt");
    assert!(said.get("carries").is_none(), "{said:#}");
    session.hub.change(|orders| orders.wakes = true);
    let ended = session.waiter().ends_within(Duration::from_secs(10));
    assert_eq!(ended, (Some(0), String::new()));
    assert_eq!(session.hub.lines(), 0);
}

#[test]
fn a_session_that_rests_is_woken_and_told_once() {
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    session.is_stopped();
    let mut waiter = session.waiter();
    session.is_refused_soon();
    session.reply_ends(&[]);
    std::thread::sleep(Duration::from_secs(2));
    assert!(!waiter.has_ended(), "a stop wakes nobody");

    session.hub.lifts(FIRST);
    session.hub.orders(SECOND, "go_on");
    let woken = waiter.ends_within(Duration::from_secs(10));
    assert_eq!(woken, (Some(2), say("go_on", SECOND)));
    assert!(!session.hub.holds(SECOND), "the hub was not told");
    // The wake is a prompt of its own, and starts the next waiter.
    session.prompt("<task-notification>\nStop hook feedback\n</task-notification>");
    assert!(session.goes_on());

    // The hub lists it still, as when the word that it was said got lost.
    session.hub.orders(SECOND, "go_on");
    let mut waiter = session.waiter();
    session.reply_ends(&[]);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!waiter.has_ended(), "said a second time");
    session.hub.orders(FIRST, "go_on");
    let woken = waiter.ends_within(Duration::from_secs(10));
    assert_eq!(woken, (Some(2), say("go_on", FIRST)));
}

/// An error ends the reply, as when the account is out of usage. The hub says
/// so, and until when. The waiter stays for what it is told from there.
#[test]
fn a_session_whose_reply_broke_off_says_why_and_is_woken() {
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    session.prompt("Export the invoices.");
    let mut waiter = session.waiter();
    let fails = |error: &str, says: &str, more: Value| {
        let mut input = session.input(
            "StopFailure",
            json!({"error": error, "last_assistant_message": says}),
        );
        let more = more.as_object().expect("fields").clone();
        input.as_object_mut().expect("fields").extend(more);
        session.hook("stop-failure", &input);
    };

    // A subagent's error is no end of the reply.
    fails("server_error", "API Error: 500", json!({"agent_id": "a1"}));
    assert_eq!(session.hub.stands(), None);

    let limit = "You've hit your weekly limit · resets Jan 2, 9am (UTC) · out of usage credits";
    fails("rate_limit", limit, json!({}));
    let (status, waits) = session.hub.stands().expect("a check-in");
    assert_eq!(
        (status.as_str(), &waits["on"]),
        ("idle", &json!("rate_limit"))
    );
    let until = waits["until"].as_str().expect("a time");
    assert!(until.ends_with("-01-02T09:00:00Z"), "{until}");
    let said = format!("{:?}", session.hub.asked("POST /coordination/check-in"));
    assert!(
        !said.contains("weekly") && !said.contains("credits"),
        "{said}"
    );
    std::thread::sleep(Duration::from_secs(1));
    assert!(!waiter.has_ended(), "nobody let it go on");

    session.hub.orders(SECOND, "go_on");
    let woken = waiter.ends_within(Duration::from_secs(10));
    assert_eq!(woken, (Some(2), say("go_on", SECOND)));

    fails("server_error", "API Error: 500", json!({}));
    let (status, waits) = session.hub.stands().expect("a check-in");
    assert_eq!((status.as_str(), waits), ("idle", json!({"on": "error"})));
}

/// A message comes in two ways: with a tool call, and by a waiter. A poll that
/// fetched it has not shown it yet.
#[test]
fn a_message_is_said_once_whoever_says_it() {
    let line = |id: &str| {
        format!("[COORDINATION] (important) from ada: item={PROJECT_ID} notice_id=\"{id}\" Use the new table.")
    };
    let session = Session::of_claude_code();
    session.hub.change(|orders| {
        orders.wakes = true;
        orders.is_deaf = true;
        orders.context = line(FIRST);
    });
    session.prompt("Export the invoices.");
    let mut waiter = session.waiter();
    // This call has it fetched, in the background. It is the last one of the
    // reply, so no hook shows it.
    std::thread::sleep(Duration::from_millis(5_500));
    session.call(json!({}));
    let state = session.home.join(".contextstream/mid-run-notices");
    wait_until("the poll", || fetched(&state, FIRST));
    session.hub.orders(FIRST, "read");
    std::thread::sleep(Duration::from_secs(2));
    assert!(!waiter.has_ended(), "the agent is at work");
    session.reply_ends(&[]);
    let woken = waiter.ends_within(Duration::from_secs(10));
    assert_eq!(woken, (Some(2), say("read", FIRST)));
    let told = session.hub.asked("POST /coordination/deliveries/mark");
    assert!(
        told.iter()
            .any(|(_, body)| body["notice_ids"] == json!([FIRST])),
        "{told:#?}"
    );

    // No tool call shows it any more.
    session.prompt("<task-notification>\nStop hook feedback\n</task-notification>");
    for _ in 0..2 {
        let answer = session.call(json!({})).to_string();
        assert!(!answer.contains("Use the new table"), "{answer}");
    }

    // And what a tool call showed wakes nobody.
    let session = Session::of_claude_code();
    session.hub.change(|orders| {
        orders.wakes = true;
        orders.is_deaf = true;
        orders.context = line(SECOND);
    });
    session.prompt("Export the invoices.");
    let mut waiter = session.waiter();
    wait_until("the notice", || {
        session
            .call(json!({}))
            .to_string()
            .contains("Use the new table")
    });
    session.hub.orders(SECOND, "read");
    session.reply_ends(&[]);
    std::thread::sleep(Duration::from_secs(4));
    assert!(!waiter.has_ended(), "said a second time");
}

fn wait_until(what: &str, is_so: impl Fn() -> bool) {
    let started = Instant::now();
    while !is_so() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether a session's state holds the notice `id`.
fn fetched(sessions: &std::path::Path, id: &str) -> bool {
    let files = std::fs::read_dir(sessions).into_iter().flatten().flatten();
    files
        .filter_map(|file| std::fs::read_to_string(file.path()).ok())
        .any(|state| state.contains(id))
}

/// The words come from the tool, and the hooks say only that they are there:
/// between two steps, and once more when the reply is over.
#[test]
fn an_agent_at_work_is_told_what_people_write_and_once_more_when_it_rests() {
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    session.prompt("Export the invoices.");
    session.calls_init();
    let waiter = session.waiter();
    session.hub.writes(FIRST, "Use euros.", true);
    let told = waiter.ends_within(Duration::from_secs(15));
    assert_eq!(told, (Some(2), say("read", FIRST)));

    // The client gives that to the agent, and starts the next waiter with it.
    let added = session.prompt("<task-notification>\nStop hook feedback\n</task-notification>");
    assert!(!added.contains(&say("read", FIRST)), "{added}");
    let mut waiter = session.waiter();
    std::thread::sleep(Duration::from_secs(7));
    assert!(!waiter.has_ended(), "said a second time at work");
    let call = session.call(json!({})).to_string();
    assert!(!call.contains(&say("read", FIRST)), "{call}");

    // It went on without reading it.
    session.reply_ends(&[]);
    let told = waiter.ends_within(Duration::from_secs(10));
    assert_eq!(told, (Some(2), say("read", FIRST)));
    session.prompt("<task-notification>\nStop hook feedback\n</task-notification>");
    let mut waiter = session.waiter();
    session.reply_ends(&[]);
    std::thread::sleep(Duration::from_secs(8));
    assert!(!waiter.has_ended(), "said a second time at rest");
    // Its person is there, and what it still has not read goes with their prompt.
    let added = session.prompt("Now the credit notes.");
    assert!(added.starts_with(&say("read", FIRST)), "{added}");
    session.hub.is_read(FIRST);
    let added = session.prompt("And send them.");
    assert!(!added.contains(&say("read", FIRST)), "{added}");

    // No hook held the words, and none said that the agent has them.
    let marked = session.hub.asked("POST /coordination/deliveries/mark");
    assert!(marked.is_empty(), "{marked:#?}");
}

#[test]
fn where_waking_is_turned_off_an_agent_at_work_is_still_reached() {
    let mut session = Session::of_claude_code();
    session.env = vec![("CONTEXTSTREAM_WAKE_IDLE", "false")];
    session.hub.change(|orders| orders.wakes = true);
    session.prompt("Export the invoices.");
    session.calls_init();
    let waiter = session.waiter();
    session.hub.writes(FIRST, "Use euros.", true);
    let told = waiter.ends_within(Duration::from_secs(15));
    assert_eq!(told, (Some(2), say("read", FIRST)));

    // At rest nothing wakes it, and nobody waits beside it.
    let waiter = session.waiter();
    std::thread::sleep(Duration::from_secs(2));
    session.reply_ends(&[]);
    let ended = waiter.ends_within(Duration::from_secs(20));
    assert_eq!(ended, (Some(0), String::new()));
    for (asked, _) in session.hub.asked("GET /coordination/orders/stream") {
        assert!(asked.contains("listens_for=words"), "{asked}");
    }
}

/// Its person has not turned waking on. What they write reaches the agent at
/// work, and at rest it wakes nobody. The waiter stays all the same: as soon as
/// they turn it on, the session begins with what lies there for it.
#[test]
fn a_session_that_rests_begins_once_its_person_lets_it() {
    let session = Session::of_claude_code();
    session.prompt("Export the invoices.");
    session.calls_init();
    let waiter = session.waiter();
    session.hub.writes(FIRST, "Use euros.", true);
    let told = waiter.ends_within(Duration::from_secs(15));
    assert_eq!(told, (Some(2), say("read", FIRST)));
    session.hub.is_read(FIRST);

    let mut waiter = session.waiter();
    wait_until("its line", || session.hub.lines() == 2);
    session.reply_ends(&[]);
    session.hub.writes(SECOND, "And the credit notes.", true);
    // It looks every 15 seconds whether it is still wanted.
    waiter.sits_for(Duration::from_secs(18), "nobody may wake it");
    session.hub.change(|orders| orders.wakes = true);
    let told = waiter.ends_within(Duration::from_secs(15));
    assert_eq!(told, (Some(2), say("read", SECOND)));
    let (asked, _) = session
        .hub
        .asked("GET /coordination/orders/stream")
        .remove(0);
    assert!(
        asked.contains("listens_for=wake%2Ccould_wake%2Cwords"),
        "{asked}"
    );
}

/// A card is taken off the agent: at work it is told at once, once. At rest it
/// has nothing to put down, and is told with its next prompt.
#[test]
fn a_card_that_is_taken_off_an_agent_at_work_is_told_at_once_and_wakes_nobody() {
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    session.prompt("Export the invoices.");
    session.calls_init();
    let waiter = session.waiter();
    session.hub.takes_off(FIRST);
    let told = waiter.ends_within(Duration::from_secs(15));
    assert_eq!(told, (Some(2), say("put_down", FIRST)));
    session.prompt("<task-notification>\nStop hook feedback\n</task-notification>");
    session.hub.is_read(FIRST);

    let mut waiter = session.waiter();
    session.reply_ends(&[]);
    session.hub.takes_off(SECOND);
    std::thread::sleep(Duration::from_secs(8));
    assert!(!waiter.has_ended(), "it woke the agent");
    // The same waiter still wakes it for what a person writes.
    session.hub.writes(THIRD, "Use euros.", true);
    let told = waiter.ends_within(Duration::from_secs(10));
    assert_eq!(told, (Some(2), say("read", THIRD)));
    session.hub.is_read(THIRD);
    let added = session.prompt("Now the credit notes.");
    assert!(added.starts_with(&say("put_down", SECOND)), "{added}");
}

/// Codex has no waiter, and neither has a Claude Code that nobody sits at.
#[test]
fn a_tool_call_says_that_there_is_something_to_read() {
    for session in [Session::of_claude_code(), Session::of_codex()] {
        session.prompt("Export the invoices.");
        session.calls_init();
        session.hub.writes(FIRST, "Use euros.", true);
        let answer = session.is_told_soon(&say("read", FIRST));
        assert!(!answer.contains("Use euros."), "{answer}");
        for _ in 0..3 {
            std::thread::sleep(Duration::from_secs(2));
            let answer = session.call(json!({})).to_string();
            assert!(!answer.contains(&say("read", FIRST)), "twice: {answer}");
        }
        let polls = session.hub.asked("POST /context/hook");
        let last = &polls.last().expect("a poll").1;
        assert_eq!(last["reads_queue"], json!(true), "{last:#}");
    }

    // Without the tools it could not read them: the answer holds the words.
    let session = Session::of_claude_code();
    session.prompt("Export the invoices.");
    wait_until("the poll", || {
        session.call(json!({}));
        session.hub.asked("POST /context/hook").len() > 1
    });
    for (_, body) in session.hub.asked("POST /context/hook") {
        assert!(body.get("reads_queue").is_none(), "{body:#}");
    }
}

#[test]
fn where_nothing_may_wake_it_the_waiter_ends() {
    // The person did not choose it, and the API knows of nothing else. It is
    // asked with every prompt, so that the choice counts from the next one on.
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.is_older = true);
    for prompts in 1..=2 {
        session.prompt("Export the invoices.");
        let ended = session.waiter().ends_within(Duration::from_secs(10));
        assert_eq!(ended, (Some(0), String::new()));
        assert_eq!(session.hub.lines(), prompts);
    }
    let (query, _) = session
        .hub
        .asked("GET /coordination/orders/stream")
        .remove(0);
    assert!(query.contains("listens_for=wake"), "{query}");
    assert!(query.contains(&format!("workspace_id={WORKSPACE_ID}")));

    // The workspace has no such line: it is not asked with every prompt.
    session.hub.change(|orders| {
        orders.wakes = true;
        orders.refuses = Some(404);
    });
    for _ in 0..2 {
        let ended = session.waiter().ends_within(Duration::from_secs(10));
        assert_eq!(ended, (Some(0), String::new()));
    }
    assert_eq!(session.hub.lines(), 3);

    // An older client would hold the prompt for as long as the hook runs.
    let mut session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    session.prompt("Export the invoices.");
    session.ai_agent = "claude-code_2-1-344_harness";
    let ended = session.waiter().ends_within(Duration::from_secs(10));
    assert_eq!(ended, (Some(0), String::new()));
    assert_eq!(session.hub.lines(), 0);
}

/// `claude -p` would not end while a hook waits beside it, and a session in the
/// background would never be shown as done.
#[test]
fn a_session_that_nobody_sits_at_has_no_waiter() {
    for (entrypoint, attended) in [("cli", "0"), ("claude-vscode", "1"), ("sdk-cli", "0")] {
        let mut session = Session::of_claude_code();
        session.env = vec![
            ("CLAUDE_CODE_ENTRYPOINT", entrypoint),
            ("CLAUDE_CODE_SESSION_ATTENDED", attended),
        ];
        session.hub.change(|orders| orders.wakes = true);
        session.is_stopped();
        let ended = session.waiter().ends_within(Duration::from_secs(10));
        assert_eq!(ended, (Some(0), String::new()), "{entrypoint}");
        assert_eq!(session.hub.lines(), 0, "{entrypoint}");
        if entrypoint == "sdk-cli" {
            // It is stopped like any other.
            session.is_refused_soon();
        }
    }
}

#[test]
fn one_waiter_stays_and_ends_with_its_session() {
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    // It can be there before the other hook of the very first prompt.
    let mut waiter = session.waiter();
    wait_until("its line", || session.hub.lines() == 1);
    session.prompt("Export the invoices.");
    session.prompt("And the credit notes.");
    let second = session.waiter().ends_within(Duration::from_secs(10));
    assert_eq!(second, (Some(0), String::new()));
    assert_eq!(session.hub.lines(), 1, "two lines for one session");
    assert!(!waiter.has_ended());

    // `/clear` goes on with another session in the same process.
    let input = session.input("SessionEnd", json!({"reason": "clear"}));
    session.hook("session-end", &input);
    let ended = waiter.ends_within(Duration::from_secs(20));
    assert_eq!(ended, (Some(0), String::new()));
}

#[test]
fn a_waiter_ends_when_its_client_is_gone() {
    let mut session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    session.prompt("Export the invoices.");
    let waiter = session.waiter();
    wait_until("its line", || session.hub.lines() == 1);
    session.client.is_killed();
    let ended = waiter.ends_within(Duration::from_secs(20));
    assert_eq!(ended, (Some(0), String::new()));
}

// ============================================================================
// A card that stands open
// ============================================================================

const WAIT_FOR_ANSWER: &str = "wait-for-answer";
const SOON: Duration = Duration::from_secs(10);

fn two_questions() -> Value {
    json!({"questions": [
        {"question": "Which database?", "header": "Database", "multiSelect": false, "options": [
            {"label": "Postgres (Recommended)", "description": "What the shop runs on."},
            {"label": "SQLite", "description": "One file."},
        ]},
        {"question": "Which features?", "header": "Features", "multiSelect": true, "options": [
            {"label": "Search", "description": ""}, {"label": "Print", "description": ""},
        ]},
    ]})
}

#[test]
fn a_question_is_answered_on_the_hub() {
    let session = Session::of_claude_code();
    let hub = &session.hub;
    // Written before the question stood there: it answers something else.
    hub.writes(THIRD, "Good morning", true);
    let asked = two_questions();
    let input = session.opens_card("t1", "AskUserQuestion", &asked);
    // The client starts both: what shows any card, and what waits for the
    // answer.
    let opened = Instant::now();
    session.hook("permission-request", &input);
    let hook = session.starts(WAIT_FOR_ANSWER, &input);
    let first = hub.waits_soon(SOON, |_, waiting| waiting["takes_answer"] == true);
    assert_eq!(first["on"], "person");
    assert_eq!(first["question"], "Which database? (1 of 2)");
    assert_eq!(
        first["options"][0],
        json!({"label": "Postgres", "detail": "What the shop runs on.", "recommended": true})
    );

    // A teammate's words are no answer.
    hub.writes(SECOND, "SQLite", false);
    std::thread::sleep(Duration::from_millis(500));
    hub.writes(FIRST, "postgres", true);
    let second = hub.waits_soon(SOON, |_, waiting| {
        waiting["question"] == "Which features? (2 of 2)"
    });
    assert_eq!(second["several"], true);
    assert!(second["for_ms"].as_u64().expect("a time") < 1_000);

    // By now the other one shows a card that nobody else speaks for.
    std::thread::sleep(Duration::from_millis(9_500).saturating_sub(opened.elapsed()));
    hub.writes(FOURTH, "print, search", true);
    let answer = hook.answers_within(SOON);
    let decision = &answer["hookSpecificOutput"]["decision"];
    assert_eq!(decision["behavior"], "allow", "{answer:#}");
    assert_eq!(decision["updatedInput"]["questions"], asked["questions"]);
    assert_eq!(
        decision["updatedInput"]["answers"],
        json!({"Which database?": "Postgres (Recommended)", "Which features?": "Print, Search"})
    );

    // The hub shows both as read, and that the session waits for nothing, also
    // before the session's log says that the call is over.
    std::thread::sleep(Duration::from_millis(2_500));
    let marked = hub.asked("POST /coordination/deliveries/mark");
    assert_eq!(marked.len(), 1);
    assert_eq!(marked[0].1["state"], "acked");
    assert_eq!(marked[0].1["notice_ids"], json!([FIRST, FOURTH]));
    assert_eq!(hub.stands(), Some(("working".into(), Value::Null)));
}

#[test]
fn a_question_that_is_answered_in_the_terminal_is_taken_back() {
    let session = Session::of_claude_code();
    let input = session.opens_card("t1", "AskUserQuestion", &two_questions());
    let hook = session.starts(WAIT_FOR_ANSWER, &input);
    let hub = &session.hub;
    hub.waits_soon(SOON, |_, waiting| waiting["takes_answer"] == true);
    session.call_is_over("t1");
    assert_eq!(hook.answers_within(SOON), Value::Null);
    assert_eq!(hub.stands(), Some(("working".into(), Value::Null)));
    assert!(hub.asked("POST /coordination/deliveries/mark").is_empty());
}

#[test]
fn a_question_that_is_dismissed_is_taken_back() {
    let session = Session::of_claude_code();
    let input = session.opens_card("t1", "AskUserQuestion", &two_questions());
    let hook = session.starts(WAIT_FOR_ANSWER, &input);
    let hub = &session.hub;
    hub.waits_soon(SOON, |_, waiting| waiting["takes_answer"] == true);
    hook.is_asked_to_end();
    // The client ends it for good after a second and a half.
    assert_eq!(
        hook.answers_within(Duration::from_millis(1_400)),
        Value::Null
    );
    assert_eq!(hub.stands(), Some(("working".into(), Value::Null)));
}

/// With the client that shows it, a question is gone.
#[test]
fn a_question_goes_with_its_client() {
    let mut session = Session::of_claude_code();
    let input = session.opens_card("t1", "AskUserQuestion", &two_questions());
    let hook = session.starts(WAIT_FOR_ANSWER, &input);
    session
        .hub
        .waits_soon(SOON, |_, waiting| waiting["takes_answer"] == true);
    session.client.is_killed();
    assert_eq!(hook.answers_within(SOON), Value::Null);
    assert_eq!(session.hub.stands(), Some(("offline".into(), Value::Null)));
}

/// The API has no line for answers: the hub shows the question all the same,
/// and that it is answered where the agent runs.
#[test]
fn a_question_that_the_hub_cannot_answer_is_shown() {
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.refuses = Some(404));
    let input = session.opens_card("t1", "AskUserQuestion", &two_questions());
    let hook = session.starts(WAIT_FOR_ANSWER, &input);
    let waits = session
        .hub
        .waits_soon(SOON, |_, waiting| waiting["on"] == "person");
    assert_eq!(waits["takes_answer"], false);
    session.call_is_over("t1");
    assert_eq!(hook.answers_within(SOON), Value::Null);
}

/// Anywhere else than in a terminal the client shows the card once its hooks
/// are through.
#[test]
fn a_question_that_waits_for_its_hooks_is_not_held_up() {
    for (mark, value) in [
        ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts"),
        ("CLAUDE_CODE_SESSION_ATTENDED", "0"),
        ("AI_AGENT", "claude-code_2-1-356_harness"),
    ] {
        let mut session = Session::of_claude_code();
        session.env.push((mark, value));
        let input = session.opens_card("t1", "AskUserQuestion", &two_questions());
        let hook = session.starts(WAIT_FOR_ANSWER, &input);
        assert_eq!(hook.answers_within(SOON), Value::Null, "{mark}");
        assert_eq!(session.hub.lines(), 0, "{mark}");
        assert_eq!(session.hub.stands(), None, "{mark}");
    }
}

/// What a person writes while a question stands open is the answer: a waiter
/// does not take it for the agent's next turn.
#[test]
fn an_answer_wakes_nobody() {
    let session = Session::of_claude_code();
    session.hub.change(|orders| orders.wakes = true);
    session.prompt("Set the shop up.");
    session.reply_ends(&[]);
    let mut waiter = session.waiter();
    let input = session.opens_card("t1", "AskUserQuestion", &two_questions());
    let hook = session.starts(WAIT_FOR_ANSWER, &input);
    let hub = &session.hub;
    hub.waits_soon(SOON, |_, waiting| waiting["takes_answer"] == true);
    hub.writes(FIRST, "SQLite", true);
    hub.waits_soon(SOON, |_, waiting| {
        waiting["question"] == "Which features? (2 of 2)"
    });
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(!waiter.has_ended(), "it took the answer");
    hub.writes(FOURTH, "Search", true);
    let answer = hook.answers_within(SOON);
    let input = &answer["hookSpecificOutput"]["decision"]["updatedInput"];
    assert_eq!(input["answers"]["Which database?"], "SQLite");
    std::thread::sleep(Duration::from_millis(1_500));
    assert!(!waiter.has_ended(), "both were given to the client");
}

#[test]
fn a_permission_that_stands_is_shown_and_no_more() {
    let session = Session::of_claude_code();
    let hub = &session.hub;
    let answered = json!({"command": "deploy --key hunter2"});
    let stands = json!({"command": "drop --all hunter2", "description": "hunter2"});
    for (id, given) in [("t1", &answered), ("t2", &stands)] {
        let input = session.opens_card(id, "Bash", given);
        assert_eq!(session.hook("permission-request", &input), json!({}));
    }
    session.call_is_over("t1");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(hub.stands(), None, "most are answered at once");
    let waits = hub.waits_soon(SOON, |_, waiting| waiting["on"] == "approval");
    assert_eq!(waits["question"], "May it run a command?");
    assert!(waits["for_ms"].as_u64().expect("a time") >= 8_000);
    // Nobody hears more of it than that.
    let said = format!("{:?}", hub.asked("POST /coordination/check-in"));
    assert!(!said.contains("hunter2"), "{said}");
    assert_eq!(hub.lines(), 0, "nothing on the hub allows a call");

    session
        .logs(json!({"type": "call-started", "toolUseId": "t2", "name": "Bash", "input": stands}));
    hub.waits_soon(SOON, |status, waiting| {
        status == "working" && waiting.is_null()
    });
    assert_eq!(hub.asked("POST /coordination/check-in").len(), 2);
}

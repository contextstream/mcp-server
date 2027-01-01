use axum::{
    http::{StatusCode, Uri},
    Json, Router,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{sleep, timeout},
};

const SESSION: &str = "example";

struct Home {
    root: tempfile::TempDir,
    url: String,
    requests: Arc<Mutex<Vec<Uri>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
    /// How many uploads the server refuses first.
    refusals: Arc<AtomicUsize>,
}

impl Home {
    async fn new() -> Self {
        Self::with_upload(false).await
    }

    async fn with_upload(upload: bool) -> Self {
        Self::with_calls(|url| {
            if upload {
                json!({"upload":{"url":format!("{url}/echo")}})
            } else {
                json!({})
            }
        })
        .await
    }

    async fn with_calls(calls: impl FnOnce(&str) -> Value) -> Self {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let received = bodies.clone();
        let refusals = Arc::new(AtomicUsize::new(0));
        let refuse = refusals.clone();
        let calls = calls(&url);
        let app = Router::new().fallback(move |uri: Uri, body:axum::body::Bytes| {
            if uri.path()=="/echo" { received.lock().unwrap().push(serde_json::from_slice(&body).unwrap()); }
            let calls = calls.clone();
            seen.lock().unwrap().push(uri.clone());
            let refused = uri.path() == "/echo"
                && refuse.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok();
            async move {
                if refused {
                    Err(StatusCode::SERVICE_UNAVAILABLE)
                } else if uri.path().ends_with("/mcp/hook-rules") {
                    Ok(Json(json!({"version":1,"calls":calls,"classes":[{"id":"t","patterns":["^echo "]}]})))
                } else {
                    Ok(Json(json!({"data":{}})))
                }
            }
        });
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        Self {
            root: tempfile::tempdir().unwrap(),
            url,
            requests,
            bodies,
            refusals,
        }
    }

    fn dir(&self) -> PathBuf {
        self.dir_of(SESSION)
    }

    fn dir_of(&self, session: &str) -> PathBuf {
        self.root
            .path()
            .join(".contextstream/journal")
            .join(hex::encode(Sha256::digest(format!("session:{session}"))))
    }

    fn count(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.path().ends_with("/mcp/hook-rules"))
            .count()
    }

    /// Until the sender has noted that all entries of `session` were taken. It
    /// holds the state's lock for that. On a busy machine it can hold it for
    /// longer than the 50 ms a hook waits, and the hook leaves its entry out.
    async fn all_sent(&self, session: &str) {
        let state = self.dir_of(session).join("state.json");
        timeout(Duration::from_secs(20), async {
            loop {
                let state: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
                if state["sent_seq"] == state["seq"] {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("entries wait");
    }

    async fn hook(&self, name: &str, switch: &str, key: &str, mut input: Value) {
        if input["session_id"].is_null() {
            input["session_id"] = json!(SESSION);
        }
        let cwd = input["cwd"].take();
        input["cwd"] = if cwd.is_null() {
            json!(self.root.path())
        } else {
            cwd
        };
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path())
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("CONTEXTSTREAM_API_KEY", key)
            .env("CONTEXTSTREAM_SESSION_JOURNAL", "on")
            .env("CONTEXTSTREAM_HOOK_RULES", switch)
            .current_dir(self.root.path())
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .await;
        let out = timeout(Duration::from_secs(30), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn a_prompt_fetches_rules_for_later_commands_in_this_session_only() {
    let home = Home::new().await;
    let prompt = json!({"hook_event_name":"UserPromptSubmit","prompt":"hello"});
    home.hook("user-prompt-submit", "off", "example-key", prompt.clone())
        .await;
    home.hook("hook-rules-fetch", "off", "example-key", json!({}))
        .await;
    assert_eq!(home.count(), 0);
    home.hook("user-prompt-submit", "on", "example-key", prompt.clone())
        .await;
    let rules = home.dir().join("rules.json");
    timeout(Duration::from_secs(5), async {
        while !rules.is_file() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("prompt did not cache rules");
    assert!(!std::fs::read_to_string(&rules)
        .unwrap()
        .contains("example-key"));
    home.hook("user-prompt-submit", "on", "example-key", prompt)
        .await;
    let input = json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
        "tool_input":{"command":"echo hi"},"tool_response":{"stdout":"hi","interrupted":false}});
    for (switch, key) in [
        ("on", "example-key"),
        ("off", "example-key"),
        ("on", "another-key"),
    ] {
        home.hook("git-bash-observed", switch, key, input.clone())
            .await;
    }
    let mut unmatched = input;
    unmatched["tool_input"]["command"] = json!("echo");
    home.hook("git-bash-observed", "on", "example-key", unmatched)
        .await;
    let entries: Vec<Value> = std::fs::read_to_string(home.dir().join("entries.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries[0]["class"], "t");
    assert_eq!(entries[1]["class"], "shell");
    assert_eq!(entries[2]["class"], "shell");
    assert!(entries[3].get("class").is_none());
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.dir().join("state.json")).unwrap()).unwrap();
    assert_eq!(state["last_ok"]["t"]["seq"], 1);
    assert_eq!(state["last_ok"]["shell"]["seq"], 4);
    assert_eq!(home.count(), 1);
}

#[tokio::test]
async fn a_prompt_renews_an_active_pack_before_it_expires_but_leaves_disabled_packs_alone() {
    let home = Home::new().await;
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    let path = home.dir().join("rules.json");
    let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cache["written"] = json!(cache["written"].as_u64().unwrap() - 180);
    cache["rules"]["ttl_secs"] = json!(300);
    std::fs::write(&path, cache.to_string()).unwrap();
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    assert_eq!(home.count(), 1);
    cache["rules"]["calls"]["stop"] = json!({"url":format!("{}/stop",home.url),"budget_ms":600});
    std::fs::write(&path, cache.to_string()).unwrap();
    let prompt = json!({"hook_event_name":"UserPromptSubmit","prompt":"continue"});
    home.hook("user-prompt-submit", "on", "example-key", prompt)
        .await;
    timeout(Duration::from_secs(4), async {
        while home.count() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no early renewal for the next turn");
    assert_eq!(home.count(), 2);
}

#[tokio::test]
async fn only_unsent_entries_go_to_the_named_endpoint() {
    for with_url in [false, true] {
        let home = Home::with_upload(with_url).await;
        home.hook("hook-rules-fetch", "on", "example-key", json!({}))
            .await;
        let path = home.dir().join("state.json");
        std::fs::write(&path, json!({"seq":25}).to_string()).unwrap();
        let lines = (1..=25).map(|seq| json!({"seq":seq,"kind":"edit","path":"private","tool":"private","sha256":"private"}).to_string()+"\n").collect::<String>();
        std::fs::write(home.dir().join("entries.jsonl"), lines).unwrap();
        for _ in 0..2 {
            home.hook("journal-send", "on", "example-key", json!({}))
                .await;
        }
        let bodies = home.bodies.lock().unwrap();
        if !with_url {
            assert!(bodies.is_empty());
            continue;
        }
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["entries"].as_array().unwrap().len(), 25);
        assert!(!bodies[0].to_string().contains("private"));
        let state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(state["sent_seq"], 25);
    }
}

/// A server that says how long an entry may wait gets the first one at once
/// and what follows together, by one process that stays for that long.
#[tokio::test]
async fn an_entry_waits_no_longer_than_the_server_says_and_no_request_follows_sooner() {
    let home =
        Home::with_calls(|url| json!({"upload":{"url":format!("{url}/echo"),"every_secs":5}}))
            .await;
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    let sent = || -> Vec<usize> {
        let bodies = home.bodies.lock().unwrap();
        let count = |body: &Value| body["entries"].as_array().unwrap().len();
        bodies.iter().map(count).collect()
    };
    let arrived = |uploads: usize| {
        let sent = &sent;
        async move {
            timeout(Duration::from_secs(20), async {
                while sent().len() < uploads {
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("no upload");
        }
    };
    let ran = |command: &str| {
        json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
            "tool_input":{"command":command},"tool_response":{"stdout":"","interrupted":false}})
    };
    home.hook("git-bash-observed", "on", "example-key", ran("echo one"))
        .await;
    arrived(1).await;
    let first = std::time::Instant::now();
    home.all_sent(SESSION).await;
    for command in ["echo two", "echo three"] {
        home.hook("git-bash-observed", "on", "example-key", ran(command))
            .await;
    }
    assert_eq!(sent(), [1], "the others wait for the one that is at work");
    arrived(2).await;
    assert!(first.elapsed() > Duration::from_secs(4));
    assert_eq!(sent(), [1, 2]);
    home.all_sent(SESSION).await;
    // The server is away for a moment: the same process sends it again, at
    // the same pace, and nobody has to ask.
    home.refusals.store(1, Ordering::SeqCst);
    home.hook("git-bash-observed", "on", "example-key", ran("echo four"))
        .await;
    arrived(4).await;
    let bodies = home.bodies.lock().unwrap();
    assert_eq!(bodies[2], bodies[3]);
}

/// A session's shell moves about in its checkout, and its rules hold there.
#[tokio::test]
async fn a_session_goes_on_in_another_folder_of_its_checkout() {
    let home = Home::with_upload(true).await;
    let (web, other) = (home.root.path().join("web"), home.root.path().join("other"));
    for folder in [
        home.root.path().join(".git"),
        web.clone(),
        other.join(".git"),
    ] {
        std::fs::create_dir_all(folder).unwrap();
    }
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    let ran = |folder: &PathBuf| {
        json!({"hook_event_name":"PostToolUse","tool_name":"Bash","cwd":folder,
            "tool_input":{"command":"echo one"},"tool_response":{"stdout":"one","interrupted":false}})
    };
    for folder in [&web, &other] {
        home.hook("git-bash-observed", "on", "example-key", ran(folder))
            .await;
    }
    let read = |file: &str| std::fs::read_to_string(home.dir().join(file)).unwrap();
    let classes: Vec<Value> = read("entries.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["class"].take())
        .collect();
    assert_eq!(
        classes,
        ["t", "shell"],
        "another checkout has its own rules"
    );
    let after = || serde_json::from_str::<Value>(&read("rules.json")).unwrap()["after_seq"].take();
    // The next prompt comes from there: what waits is still sent.
    home.hook("hook-rules-fetch", "on", "example-key", json!({"cwd":web}))
        .await;
    assert_eq!(after(), 0);
    home.hook("journal-send", "on", "example-key", json!({"cwd":other}))
        .await;
    assert!(home.bodies.lock().unwrap().is_empty());
    home.hook("journal-send", "on", "example-key", json!({"cwd":web}))
        .await;
    assert_eq!(home.bodies.lock().unwrap().len(), 1);
}

#[cfg(unix)]
impl Home {
    /// A server that takes the entries and is asked at each turn's end.
    async fn with_stop_calls() -> Self {
        Self::with_calls(|url| {
            let url = format!("{url}/echo");
            json!({"upload":{"url":url},"stop":{"url":url,"budget_ms":2000}})
        })
        .await
    }

    /// Turns of `session`, each with a command and until what it left is sent
    /// ([`Self::all_sent`]). A turn whose end was left out looked like one of a
    /// session that was never cleared.
    async fn turns(&self, session: &str, count: usize) {
        for _ in 0..count {
            for (name, mut input) in [
                ("hook-rules-fetch", json!({})),
                (
                    "git-bash-observed",
                    json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
                        "tool_input":{"command":"echo one"},
                        "tool_response":{"stdout":"one","interrupted":false}}),
                ),
                (
                    "stop",
                    json!({"hook_event_name":"Stop","stop_hook_active":false,
                        "last_assistant_message":"Ready.","transcripts_enabled":false}),
                ),
            ] {
                input["session_id"] = json!(session);
                self.hook(name, "on", "example-key", input).await;
            }
            self.all_sent(session).await;
        }
    }

    /// The number of each turn of `session` whose end the server was asked
    /// about. It knows a turn by its number, and can tell what was done in it
    /// when the call names every entry that was sent under that number.
    fn turn_numbers(&self, session: &str) -> Vec<u64> {
        let bodies = self.bodies.lock().unwrap();
        let ids = |body: &Value, turn: &Value| -> Vec<Value> {
            let entries = body["entries"].as_array().unwrap().iter();
            let of_turn = entries.filter(|entry| entry["turn"] == *turn);
            of_turn.map(|entry| entry["event_id"].clone()).collect()
        };
        let (calls, uploads): (Vec<&Value>, Vec<&Value>) = bodies
            .iter()
            .filter(|body| body["session_key"] == session)
            .partition(|body| body.get("turn").is_some());
        let mut numbers = Vec::new();
        for call in calls {
            let turn = &call["turn"];
            // Each once, as the server keeps them: a sender that cannot note in
            // time that an entry was taken sends it again under its id.
            let mut sent: Vec<Value> = Vec::new();
            for id in uploads.iter().flat_map(|body| ids(body, turn)) {
                if !sent.contains(&id) {
                    sent.push(id);
                }
            }
            assert!(!sent.is_empty());
            assert_eq!(ids(call, turn), sent, "the call at the end of turn {turn}");
            numbers.push(turn.as_u64().unwrap());
        }
        numbers
    }

    /// Whether the entries of `session` were removed with the rest.
    fn cleared(&self, session: &str) -> bool {
        !self.dir_of(session).join("entries.jsonl").exists()
    }

    /// Have the folder of `session` last written to eight days ago.
    fn age(&self, session: &str) {
        let old = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        let dir = self.dir_of(session);
        let held = std::fs::read_dir(&dir).unwrap();
        for path in held.map(|entry| entry.unwrap().path()).chain([dir.clone()]) {
            let file = std::fs::File::open(path).unwrap();
            file.set_modified(old).unwrap();
        }
    }
}

/// Once nothing was written to a session's folder for a week, all it holds is
/// removed but the session's numbers. A session that goes on after that, also
/// where the removal was cut short, gives no turn a number under which entries
/// of another were sent.
#[cfg(unix)]
#[tokio::test]
async fn a_session_whose_folder_was_cleared_goes_on_with_a_new_turn() {
    // In the order they go.
    const REMOVED: [&str; 3] = ["rules.json", "entries.jsonl", "stop-results.jsonl"];
    let home = Home::with_stop_calls().await;
    let dir = home.dir();
    for cut_after in 0..=REMOVED.len() {
        home.turns(SESSION, 2).await;
        let held = REMOVED.map(|name| std::fs::read(dir.join(name)).unwrap());
        timeout(Duration::from_secs(20), async {
            // A sender that has not ended yet keeps the folder as it is.
            while !home.cleared(SESSION) {
                home.age(SESSION);
                let job = json!({"own_journal":"another"});
                home.hook("journal-sweep", "on", "example-key", job).await;
            }
        })
        .await
        .expect("the folder stays");
        for (n, (name, bytes)) in REMOVED.iter().zip(held).enumerate() {
            assert!(!dir.join(name).exists(), "{name}");
            if n >= cut_after {
                std::fs::write(dir.join(name), bytes).unwrap();
            }
        }
    }
    home.turns(SESSION, 2).await;
    // Each removal passes one number over: that of the entry that ended the
    // turn before it, which no later call can name.
    assert_eq!(
        home.turn_numbers(SESSION),
        [0, 1, 3, 4, 6, 7, 9, 10, 12, 13]
    );
}

/// The look that one session's start begins leaves that session's folder alone
/// and not the other's, and each of the two can begin one.
#[cfg(unix)]
#[tokio::test]
async fn two_sessions_that_start_together_after_a_week_both_go_on() {
    let home = Home::with_stop_calls().await;
    let both = ["one", "two"];
    for session in both {
        home.turns(session, 2).await;
    }
    let start = |session: &str| {
        let input =
            json!({"session_id":session,"hook_event_name":"SessionStart","source":"resume"});
        home.hook("session-start", "on", "example-key", input)
    };
    timeout(Duration::from_secs(20), async {
        // A sender that has not ended yet keeps its session's folder as it is.
        while !both.iter().any(|session| home.cleared(session)) {
            both.iter().for_each(|session| home.age(session));
            let _ = std::fs::remove_file(home.dir().with_file_name("swept"));
            tokio::join!(start(both[0]), start(both[1]));
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("both folders stay");
    let mut went_on = Vec::new();
    for session in both {
        home.turns(session, 2).await;
        went_on.push(home.turn_numbers(session));
    }
    let (whole, cleared) = ([0, 1, 2, 3], [0, 1, 3, 4]);
    assert!(went_on.iter().any(|turns| *turns == cleared), "{went_on:?}");
    for turns in went_on {
        assert!(turns == whole || turns == cleared, "{turns:?}");
    }
}

/// What each command of a line was is said to a server that takes it, and to
/// no other.
#[tokio::test]
async fn the_commands_of_a_line_are_told_only_where_the_rules_take_them() {
    for (takes, told) in [(json!(["parts"]), true), (json!([]), false)] {
        let home = Home::with_upload(true).await;
        home.hook("hook-rules-fetch", "on", "example-key", json!({}))
            .await;
        let path = home.dir().join("rules.json");
        let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cache["rules"]["takes"] = takes;
        std::fs::write(&path, cache.to_string()).unwrap();
        let commands = [
            ("echo one", None),
            ("ls && echo one", Some(json!([true]))),
            ("echo one | tail", Some(json!([null]))),
            ("ls | tail", None),
        ];
        for (command, _) in &commands {
            home.hook(
                "git-bash-observed",
                "on",
                "example-key",
                json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
                    "tool_input":{"command":command},"tool_response":{"stdout":"one","interrupted":false}}),
            )
            .await;
        }
        home.hook("journal-send", "on", "example-key", json!({}))
            .await;
        let bodies = home.bodies.lock().unwrap();
        let sent = bodies[0]["entries"].as_array().unwrap();
        assert_eq!(sent.len(), commands.len());
        for (entry, (command, ended)) in sent.iter().zip(commands) {
            let parts = entry.get("parts").map(|parts| {
                let parts = parts.as_array().unwrap();
                assert!(parts.iter().all(|part| part["class"] == "t"), "{command}");
                json!(parts.iter().map(|part| &part["ok"]).collect::<Vec<_>>())
            });
            assert_eq!(parts, ended.filter(|_| told), "{command}");
        }
    }
}

#[tokio::test]
async fn explicit_failures_and_interruptions_cannot_record_a_successful_command() {
    let home = Home::with_upload(true).await;
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    let path = home.dir().join("rules.json");
    let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cache["rules"]["numeric_output_class"] = json!({"id":"quantity","patterns":["^show "]});
    std::fs::write(&path, cache.to_string()).unwrap();
    let cases = [
        ("echo one", json!({}), Some(true), Some("t"), Some(0)),
        (
            "echo two",
            json!({"exit_code":7}),
            Some(false),
            Some("t"),
            Some(7),
        ),
        (
            "echo three",
            json!({"interrupted":true,"exit_code":0}),
            None,
            Some("t"),
            None,
        ),
        (
            "show sample",
            json!({"stdout":"private 10 ms","exit_code":1}),
            Some(false),
            None,
            Some(1),
        ),
        (
            "echo four",
            json!({"exitCode":"2"}),
            Some(false),
            Some("t"),
            Some(2),
        ),
        (
            "echo five",
            json!({"exit_code":0,"success":false}),
            Some(false),
            Some("t"),
            None,
        ),
        (
            "echo six && cd web",
            json!({"exit_code":1,"stderr":"bash: line 1: cd: web: No such file or directory"}),
            None,
            Some("t"),
            None,
        ),
    ];
    for (cmd, response, ..) in &cases {
        home.hook(
            "git-bash-observed",
            "on",
            "example-key",
            json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
                   "tool_input":{"command":cmd},"tool_response":response}),
        )
        .await;
    }
    home.hook("journal-send", "on", "example-key", json!({}))
        .await;
    let bodies = home.bodies.lock().unwrap();
    let sent = &bodies[0]["entries"];
    assert_eq!(sent.as_array().unwrap().len(), cases.len());
    for (i, (_, _, ok, class, code)) in cases.iter().enumerate() {
        assert_eq!(sent[i]["ok"].as_bool(), *ok, "row {i}");
        assert_eq!(sent[i]["class"].as_str(), *class, "row {i}");
        assert_eq!(sent[i]["exit_code"].as_i64(), *code, "row {i}");
    }
    assert!(!sent.to_string().contains("private"));
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.dir().join("state.json")).unwrap()).unwrap();
    assert_eq!(state["last_ok"]["t"]["seq"], 1);
    assert_eq!(state["last_ok"]["shell"]["seq"], 1);
}

/// A failed call says of the command it made only what became of the command.
#[tokio::test]
async fn a_command_that_was_stopped_or_never_ran_is_sent_without_a_result() {
    let home = Home::with_upload(true).await;
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    let cases = [
        ("Exit code 7\none failed", false, json!([false, 7, 41])),
        ("Exit code 137\nstopped", true, json!([null, null, null])),
        (
            "Exit code 1\nbash: line 1: cd: web: No such file or directory",
            false,
            json!([null, null, null]),
        ),
    ];
    for (error, stopped, _) in &cases {
        home.hook(
            "post-tool-use-failure",
            "on",
            "example-key",
            json!({"hook_event_name":"PostToolUseFailure","tool_name":"Bash",
                "tool_input":{"command":"cd web && echo one"},"error":error,"is_interrupt":stopped,
                "duration_ms":41}),
        )
        .await;
    }
    home.hook("journal-send", "on", "example-key", json!({}))
        .await;
    let bodies = home.bodies.lock().unwrap();
    let sent = bodies[0]["entries"].as_array().unwrap();
    assert_eq!(sent.len(), cases.len());
    for (entry, (error, _, ended)) in sent.iter().zip(&cases) {
        let told = json!([entry["ok"], entry["exit_code"], entry["duration_ms"]]);
        assert_eq!(&told, ended, "{error}");
    }
}

/// A script that names its check, and an edit of documentation, are told of by
/// a class alone, and only to a server that takes it.
#[tokio::test]
async fn what_a_script_printed_and_what_was_edited_are_told_by_a_class_alone() {
    for (takes, script, edit) in [
        (
            json!(["parts", "docs"]),
            json!("lint_masked"),
            json!("docs"),
        ),
        (json!([]), Value::Null, Value::Null),
    ] {
        let home = Home::with_upload(true).await;
        home.hook("hook-rules-fetch", "on", "example-key", json!({}))
            .await;
        let path = home.dir().join("rules.json");
        let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cache["rules"]["takes"] = takes;
        cache["rules"]["classes"] = json!([{"id":"lint_masked","patterns":["^gofmt$"]}]);
        std::fs::write(&path, cache.to_string()).unwrap();
        home.hook(
            "git-bash-observed",
            "on",
            "example-key",
            json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
                "tool_input":{"command":"./quick.sh private"},
                "tool_response":{"stdout":"rustfmt 0 on private","interrupted":false}}),
        )
        .await;
        for file in ["/private/README.md", "/private/lib.rs"] {
            home.hook(
                "post-tool-use",
                "on",
                "example-key",
                json!({"hook_event_name":"PostToolUse","tool_name":"Edit",
                    "tool_input":{"file_path":file},"tool_response":{"filePath":file}}),
            )
            .await;
        }
        home.hook("journal-send", "on", "example-key", json!({}))
            .await;
        let bodies = home.bodies.lock().unwrap();
        let sent = bodies[0]["entries"].as_array().unwrap();
        let classes: Vec<_> = sent.iter().map(|entry| entry["class"].clone()).collect();
        assert_eq!(classes, [script.clone(), edit, Value::Null]);
        if !script.is_null() {
            assert_eq!(sent[0]["parts"][0]["class"], script);
            assert!(sent[0]["parts"][0]["ok"].is_null());
        }
        for word in ["private", "rustfmt", "README", "quick"] {
            assert!(!json!(sent).to_string().contains(word), "{word}");
        }
    }
}

/// What a command that still runs is sent as: that it ran, of which class, and
/// no result. A class that needs a quantity in the output waits for the end too.
#[tokio::test]
async fn a_command_that_still_runs_is_sent_without_a_result() {
    let home = Home::with_upload(true).await;
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    let path = home.dir().join("rules.json");
    let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cache["rules"]["numeric_output_class"] = json!({"id":"quantity","patterns":["^show "]});
    std::fs::write(&path, cache.to_string()).unwrap();
    for command in ["echo one", "show sample"] {
        home.hook(
            "git-bash-observed",
            "on",
            "example-key",
            json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
                "tool_input":{"command":command,"run_in_background":true},
                "tool_response":{"stdout":"private 10 ms","stderr":"","interrupted":false,
                    "isImage":false,"noOutputExpected":false,"backgroundTaskId":"b0a1c2d3e",
                    "backgroundOutputPath":"/private/b0a1c2d3e.output"},"duration_ms":41}),
        )
        .await;
    }
    home.hook("journal-send", "on", "example-key", json!({}))
        .await;
    let bodies = home.bodies.lock().unwrap();
    let sent = bodies[0]["entries"].as_array().unwrap();
    assert_eq!(sent.len(), 2);
    for (entry, class) in sent.iter().zip([json!("t"), Value::Null]) {
        assert_eq!(entry["kind"], "command");
        assert_eq!(entry["class"], class);
        for unknown in ["ok", "exit_code", "duration_ms"] {
            assert!(entry[unknown].is_null(), "{unknown}: {entry}");
        }
    }
    assert!(!bodies[0].to_string().contains("private"));
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.dir().join("state.json")).unwrap()).unwrap();
    assert_eq!(state["last_ok"], json!({}));
}

#[tokio::test]
async fn only_the_class_of_a_numeric_result_is_kept_and_sent() {
    let home = Home::with_upload(true).await;
    home.hook("hook-rules-fetch", "on", "example-key", json!({}))
        .await;
    let path = home.dir().join("rules.json");
    let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cache["rules"]["numeric_output_class"] = json!({"id":"quantity","patterns":["^show "]});
    std::fs::write(&path, cache.to_string()).unwrap();
    let cases = [
        ("show sample", "private 381379.3756 ms", Some("quantity")),
        (
            "show sample",
            "private count: 381379.3756",
            Some("quantity"),
        ),
        ("show sample", "private job 381379.3756 started", None),
        ("show sample", "", None),
        ("other", "private 381379.3756 ms", None),
        ("echo value", "private 381379.3756 ms", Some("t")),
    ];
    for (cmd, output, _) in cases {
        home.hook("git-bash-observed","on","example-key",json!({"hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":cmd},"tool_response":{"stdout":output,"stderr":"private 381379.3756 ms","interrupted":false}})).await;
    }
    home.hook("journal-send", "on", "example-key", json!({}))
        .await;
    let entries = std::fs::read_to_string(home.dir().join("entries.jsonl")).unwrap();
    let bodies = home.bodies.lock().unwrap();
    let sent = &bodies[0]["entries"];
    assert_eq!(sent.as_array().unwrap().len(), cases.len());
    for (i, (_, _, expected)) in cases.iter().enumerate() {
        assert_eq!(sent[i]["class"].as_str(), *expected, "row {i}");
    }
    for data in [
        entries,
        sent.to_string(),
        std::fs::read_to_string(home.dir().join("state.json")).unwrap(),
    ] {
        assert!(!data.contains("381379.3756") && !data.contains("private"));
    }
}

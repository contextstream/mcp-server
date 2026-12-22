use axum::{http::Uri, Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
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
        let calls = calls(&url);
        let app = Router::new().fallback(move |uri: Uri, body:axum::body::Bytes| {
            if uri.path()=="/echo" { received.lock().unwrap().push(serde_json::from_slice(&body).unwrap()); }
            let calls = calls.clone();
            seen.lock().unwrap().push(uri.clone());
            async move {
                if uri.path().ends_with("/mcp/hook-rules") {
                    Json(json!({"version":1,"calls":calls,"classes":[{"id":"t","patterns":["^echo "]}]}))
                } else {
                    Json(json!({"data":{}}))
                }
            }
        });
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        Self {
            root: tempfile::tempdir().unwrap(),
            url,
            requests,
            bodies,
        }
    }

    fn dir(&self) -> PathBuf {
        self.root
            .path()
            .join(".contextstream/journal")
            .join(hex::encode(Sha256::digest(format!("session:{SESSION}"))))
    }

    fn count(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.path().ends_with("/mcp/hook-rules"))
            .count()
    }

    async fn hook(&self, name: &str, switch: &str, key: &str, mut input: Value) {
        input["session_id"] = json!(SESSION);
        input["cwd"] = json!(self.root.path());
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
    for command in ["echo two", "echo three"] {
        home.hook("git-bash-observed", "on", "example-key", ran(command))
            .await;
    }
    assert_eq!(sent(), [1], "the others wait for the one that is at work");
    arrived(2).await;
    assert!(first.elapsed() > Duration::from_secs(4));
    assert_eq!(sent(), [1, 2]);
}

/// Whether the exit status is that of the part its class names is said to a
/// server that takes it, and to no other.
#[tokio::test]
async fn how_a_line_goes_on_is_told_only_where_the_rules_take_it() {
    for (takes, told) in [(json!(["then"]), true), (json!([]), false)] {
        let home = Home::with_upload(true).await;
        home.hook("hook-rules-fetch", "on", "example-key", json!({}))
            .await;
        let path = home.dir().join("rules.json");
        let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cache["rules"]["takes"] = takes;
        std::fs::write(&path, cache.to_string()).unwrap();
        let commands = [
            ("echo one", None),
            ("echo one && ls", Some("and")),
            ("echo one | tail", Some("more")),
            ("ls | tail", None),
        ];
        for (command, _) in commands {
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
        for (entry, (command, then)) in sent.iter().zip(commands) {
            let then = then.filter(|_| told);
            assert_eq!(entry.get("then").and_then(Value::as_str), then, "{command}");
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
        ("echo one", json!({}), true, Some("t"), Some(0)),
        (
            "echo two",
            json!({"exit_code":7}),
            false,
            Some("t"),
            Some(7),
        ),
        (
            "echo three",
            json!({"interrupted":true,"exit_code":0}),
            false,
            Some("t"),
            None,
        ),
        (
            "show sample",
            json!({"stdout":"private 10 ms","exit_code":1}),
            false,
            None,
            Some(1),
        ),
        (
            "echo four",
            json!({"exitCode":"2"}),
            false,
            Some("t"),
            Some(2),
        ),
        (
            "echo five",
            json!({"exit_code":0,"success":false}),
            false,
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
        assert_eq!(sent[i]["ok"].as_bool(), Some(*ok), "row {i}");
        assert_eq!(sent[i]["class"].as_str(), *class, "row {i}");
        assert_eq!(sent[i]["exit_code"].as_i64(), *code, "row {i}");
    }
    assert!(!sent.to_string().contains("private"));
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.dir().join("state.json")).unwrap()).unwrap();
    assert_eq!(state["last_ok"]["t"]["seq"], 1);
    assert_eq!(state["last_ok"]["shell"]["seq"], 1);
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

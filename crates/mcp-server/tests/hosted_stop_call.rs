use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    Json, Router,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{sleep, timeout},
};

enum Timing {
    Normal,
    SlowReply,
    #[cfg(target_os = "linux")]
    LateInput,
}

struct Home {
    root: tempfile::TempDir,
    url: String,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl Home {
    async fn new(answer: Value) -> Self {
        Self::with_reply(answer, StatusCode::OK, Timing::Normal, 0).await
    }

    async fn with_reply(answer: Value, status: StatusCode, timing: Timing, limit: u32) -> Self {
        Self::with_request_id(answer, status, timing, limit, None).await
    }

    /// [`Self::with_reply`], with the id the server gives each request.
    async fn with_request_id(
        answer: Value,
        status: StatusCode,
        timing: Timing,
        limit: u32,
        request_id: Option<&str>,
    ) -> Self {
        // The budget starts at process launch, before stdin, checkout and HTTP.
        // Only the late-input case should expire before a request is sent.
        let (budget_ms, delay_ms) = match timing {
            Timing::Normal => (2000, 0),
            Timing::SlowReply => (1000, 3000),
            #[cfg(target_os = "linux")]
            Timing::LateInput => (200, 0),
        };
        let mut headers = HeaderMap::new();
        if let Some(id) = request_id {
            headers.insert("x-request-id", HeaderValue::from_str(id).unwrap());
        }
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let seen = bodies.clone();
        let rules = json!({"version":1,"calls":{"stop":{"url":format!("{url}/echo"),
            "budget_ms":budget_ms,"detail":"labels"}},
            "budgets":{"stop_blocks_per_turn":limit}});
        let app = Router::new().fallback(move |uri: Uri, body: axum::body::Bytes| {
            let rules = rules.clone();
            let reply = answer.clone();
            let seen = seen.clone();
            let headers = headers.clone();
            async move {
                if uri.path().ends_with("/mcp/hook-rules") {
                    (StatusCode::OK, HeaderMap::new(), Json(rules))
                } else if uri.path() == "/echo" {
                    seen.lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).unwrap());
                    if delay_ms > 0 {
                        sleep(Duration::from_millis(delay_ms)).await;
                    }
                    (status, headers, Json(reply))
                } else {
                    (StatusCode::OK, HeaderMap::new(), Json(json!({"data":{}})))
                }
            }
        });
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let home = Self {
            root: tempfile::tempdir().unwrap(),
            url,
            bodies,
        };
        home.hook("hook-rules-fetch", "on", json!({})).await;
        assert!(home.dir().join("rules.json").exists());
        home
    }

    fn dir(&self) -> PathBuf {
        self.root
            .path()
            .join(".contextstream/journal")
            .join(hex::encode(Sha256::digest(b"session:example")))
    }

    async fn hook(&self, name: &str, switch: &str, input: Value) -> Vec<u8> {
        self.hook_after(name, switch, input, Duration::ZERO).await
    }

    async fn hook_after(
        &self,
        name: &str,
        switch: &str,
        mut input: Value,
        delay: Duration,
    ) -> Vec<u8> {
        input["session_id"] = json!("example");
        input["cwd"] = json!(self.root.path());
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["hook", name, "--contextstream-managed-hook=v1"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.path())
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("CONTEXTSTREAM_API_KEY", "example-key")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("CONTEXTSTREAM_SESSION_JOURNAL", "on")
            .env("CONTEXTSTREAM_HOOK_RULES", switch)
            .current_dir(self.root.path())
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if !delay.is_zero() {
            sleep(delay).await;
        }
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .await
            .unwrap();
        let out = timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    async fn stop(&self, active: bool) -> Value {
        let bytes = self.hook("stop", "on", stop(active)).await;
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn stop(active: bool) -> Value {
    json!({"hook_event_name":"Stop","stop_hook_active":active,
        "last_assistant_message":"Ready.","transcripts_enabled":false})
}

fn block() -> Value {
    json!({"decision":"block","reason":"Please wait."})
}

#[tokio::test]
async fn an_answer_with_a_message_is_printed_as_the_system_message() {
    let home = Home::new(json!({"systemMessage":"Received.","extra":"ignored"})).await;
    assert_eq!(home.stop(false).await, json!({"systemMessage":"Received."}));
    let bodies = home.bodies.lock().unwrap();
    assert_eq!(
        bodies.as_slice(),
        &[json!({"session_key":"example","turn":0,
        "message":"Ready.","stop_hook_active":false,"tree":null,"repo_key":null,"entries":[]})]
    );
}

/// With the files of another repository in the checkout the reply goes without a tree: a check
/// that passed on the same one somewhere else never saw them. What ran here is told as ever.
#[tokio::test]
async fn a_checkout_with_another_repositorys_files_is_told_by_what_ran_here() {
    let home = Home::new(json!({})).await;
    let top = home.root.path();
    let init = |folder: &Path| {
        let mut git = std::process::Command::new("git");
        git.args(["init", "-q"]).arg(folder);
        assert!(git.status().unwrap().success());
    };
    init(top);
    let why = "contextstream: running it here instead (lib is a git repository of its own, and \
               its files are not sent)\n";
    let check = |id: &str| {
        json!({"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":id,
            "tool_input":{"command":"contextstream-mcp run -- npm test"},"duration_ms":5,
            "tool_response":{"stdout":"# pass 1\n# fail 0\n","stderr":why,"interrupted":false}})
    };
    home.hook("git-bash-observed", "on", check("toolu_1")).await;
    home.stop(false).await;

    init(&top.join("lib"));
    std::fs::write(top.join("lib/x.txt"), "x\n").unwrap();
    home.hook("git-bash-observed", "on", check("toolu_2")).await;
    home.stop(false).await;

    let bodies = home.bodies.lock().unwrap();
    assert!(bodies[0]["tree"].is_string(), "{}", bodies[0]);
    assert!(bodies[1]["tree"].is_null(), "{}", bodies[1]);
    for (turn, body) in bodies.iter().enumerate() {
        let told = body["entries"].as_array().unwrap();
        let passed = |e: &&Value| e["kind"] == "command" && e["ok"] == true;
        assert_eq!(told.iter().filter(passed).count(), 1, "turn {turn}: {body}");
    }
}

#[tokio::test]
async fn a_block_with_a_reason_is_printed_as_a_block() {
    let home = Home::new(block()).await;
    assert_eq!(home.stop(false).await, block());
}

#[tokio::test]
async fn a_block_without_a_reason_is_not_printed() {
    for answer in [
        json!({"decision":"block"}),
        json!({"decision":"block","reason":"   "}),
        json!({"decision":"Block","reason":"Please wait."}),
    ] {
        let home = Home::new(answer).await;
        assert_eq!(home.stop(false).await, json!({}));
        assert_eq!(home.bodies.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_slow_endpoint_leaves_the_empty_answer_within_the_budget() {
    let home = Home::with_reply(block(), StatusCode::OK, Timing::SlowReply, 0).await;
    let start = Instant::now();
    // Simulate a busy host consuming more than the late-input fixture allows.
    let reply = home
        .hook_after("stop", "on", stop(false), Duration::from_millis(300))
        .await;
    assert_eq!(serde_json::from_slice::<Value>(&reply).unwrap(), json!({}));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(home.bodies.lock().unwrap().len(), 1);
    let records = results(&home);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["result"], "timeout");
    assert!(records[0]["call"]["request_ms"].is_u64());
}

#[tokio::test]
async fn a_third_block_in_one_turn_is_not_printed() {
    let home = Home::new(block()).await;
    assert_eq!(home.stop(false).await, block());
    assert_eq!(home.stop(true).await, block());
    assert_eq!(home.stop(true).await, json!({}));
    assert_eq!(home.stop(false).await, block());
    let bodies = home.bodies.lock().unwrap();
    let turns: Vec<_> = bodies
        .iter()
        .map(|body| body["turn"].as_u64().unwrap())
        .collect();
    assert_eq!(turns, [0, 0, 0, 1]);
    assert_eq!(bodies[1]["stop_hook_active"], true);
}

#[tokio::test]
async fn with_the_switch_off_the_endpoint_is_never_called() {
    let home = Home::new(block()).await;
    let bytes = home.hook("stop", "off", stop(false)).await;
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({}));
    assert!(home.bodies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn other_clients_leave_the_endpoint_alone() {
    let home = Home::new(block()).await;
    let mut cursor = stop(false);
    cursor["hook_event_name"] = json!("stop");
    let mut codex = stop(false);
    codex["turn_id"] = json!("example");
    codex["model"] = json!("example");
    for input in [cursor, codex, json!({})] {
        home.hook("stop", "on", input).await;
    }
    assert!(home.bodies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_custom_limit_keeps_the_message_on_the_last_reply() {
    let mut reply = block();
    reply["systemMessage"] = json!("Received.");
    let home = Home::with_reply(reply.clone(), StatusCode::OK, Timing::Normal, 1).await;
    assert_eq!(home.stop(false).await, reply);
    assert_eq!(home.stop(true).await, json!({"systemMessage":"Received."}));
}

#[tokio::test]
async fn an_error_status_cannot_block() {
    let home = Home::with_reply(block(), StatusCode::SERVICE_UNAVAILABLE, Timing::Normal, 0).await;
    assert_eq!(home.stop(false).await, json!({}));
    assert_eq!(home.bodies.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn only_the_current_turn_is_sent_even_when_already_delivered() {
    let home = Home::new(json!({})).await;
    let marked = json!({"seq":215,"turn":1,"sent_seq":215});
    std::fs::write(home.dir().join("state.json"), marked.to_string()).unwrap();
    let lines = (1..=215)
        .map(|seq| {
            json!({"seq":seq,"turn":if seq>10 {1}else{0},
        "kind":"edit","path":"private","command":"private","tool":"private"})
            .to_string()
                + "\n"
        })
        .collect::<String>();
    std::fs::write(home.dir().join("entries.jsonl"), lines).unwrap();
    assert_eq!(home.stop(false).await, json!({}));
    let bodies = home.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let rows = bodies[0]["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 200);
    assert_eq!(rows[0]["seq"], 16);
    assert_eq!(rows[199]["seq"], 215);
    assert!(rows.iter().all(|r| r["turn"] == 1));
    assert!(!bodies[0].to_string().contains("private"));
}

#[tokio::test]
async fn a_busy_journal_cannot_leave_a_block_uncounted() {
    let mut reply = block();
    reply["systemMessage"] = json!("Received.");
    let home = Home::new(reply).await;
    let lock = std::fs::File::create(home.dir().join("state.lock")).unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    assert_eq!(home.stop(false).await, json!({"systemMessage":"Received."}));
    drop(lock);
    assert_eq!(home.stop(false).await["decision"], "block");
}

#[tokio::test]
async fn an_interrupted_attempt_cannot_block_the_retry() {
    let home = Home::new(block()).await;
    std::fs::write(
        home.dir().join("state.json"),
        json!({"stop_pending":true}).to_string(),
    )
    .unwrap();
    assert_eq!(home.stop(true).await, json!({}));
    assert_eq!(home.stop(false).await, block());
    let state: Value =
        serde_json::from_slice(&std::fs::read(home.dir().join("state.json")).unwrap()).unwrap();
    assert_eq!(state["stop_blocks"], 1);
    assert!(state.get("stop_pending").is_none());
}

#[tokio::test]
async fn a_reply_sent_for_a_hook_call_has_credential_tokens_removed() {
    let home = Home::new(json!({})).await;
    let mut input = stop(false);
    input["last_assistant_message"] =
        json!("Ready. https://example.invalid/#h=abcdefghijklmnopqrstuvwxy");
    home.hook("stop", "on", input).await;
    let bodies = home.bodies.lock().unwrap();
    assert_eq!(
        bodies[0]["message"],
        "Ready. https://example.invalid/#h=[redacted]"
    );
}

#[tokio::test]
async fn a_short_turn_keeps_its_entries_across_rotation() {
    let home = Home::new(json!({})).await;
    let dir = home.dir();
    std::fs::write(
        dir.join("state.json"),
        json!({"seq":5,"turn":2}).to_string(),
    )
    .unwrap();
    let row = |seq, turn| {
        json!({"seq":seq,"turn":turn,"kind":"read","path":"private"}).to_string() + "\n"
    };
    std::fs::write(
        dir.join("entries.1.jsonl"),
        row(1, 1) + &row(2, 1) + &row(3, 2),
    )
    .unwrap();
    std::fs::write(dir.join("entries.jsonl"), row(4, 2) + &row(5, 2)).unwrap();
    assert_eq!(home.stop(false).await, json!({}));
    let bodies = home.bodies.lock().unwrap();
    let rows = bodies[0]["entries"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [3, 4, 5]
    );
    assert!(rows
        .iter()
        .all(|r| r["turn"] == 2 && r.get("path").is_none()));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_late_input_leaves_no_time_for_a_hosted_call() {
    let home = Home::with_reply(block(), StatusCode::OK, Timing::LateInput, 0).await;
    let bytes = home
        .hook_after("stop", "on", stop(false), Duration::from_millis(350))
        .await;
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({}));
    assert!(home.bodies.lock().unwrap().is_empty());
    assert_eq!(results(&home)[0]["result"], "budget_expired");
    assert!(results(&home)[0]["call"].is_null());
}

fn results(home: &Home) -> Vec<Value> {
    let log = std::fs::read_to_string(home.dir().join("stop-results.jsonl")).unwrap();
    assert!(!log.contains("Ready.") && !log.contains("Please wait.") && !log.contains("example"));
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn local_results_separate_a_printed_block_from_suppression_and_an_allowed_turn() {
    let home = Home::with_reply(block(), StatusCode::OK, Timing::Normal, 1).await;
    assert_eq!(home.stop(false).await, block());
    assert_eq!(home.stop(true).await, json!({}));
    let log = results(&home);
    assert_eq!(log.len(), 2);
    assert_eq!(log[0]["turn"], 0);
    assert_eq!(log[0]["result"], "blocked");
    assert_eq!(log[1]["turn"], 0);
    assert_eq!(log[1]["result"], "suppressed");
    for row in log {
        assert!(row["elapsed_ms"].is_u64());
        assert!(row["wait_ms"].is_u64());
        let checkout = row["call"]["checkout_ms"].as_u64().unwrap();
        let request = row["call"]["request_ms"].as_u64().unwrap();
        assert!(checkout + request <= row["wait_ms"].as_u64().unwrap());
        assert!(row["call"]["checkout_timeout"].is_boolean());
        assert_eq!(row["call"].as_object().unwrap().len(), 3);
    }
    let allowed = Home::new(json!({"systemMessage":"Hello."})).await;
    allowed.stop(false).await;
    assert_eq!(results(&allowed)[0]["result"], "allowed");
}

#[tokio::test]
async fn timeouts_errors_and_missing_rules_are_distinct_and_disabled_hooks_leave_no_log() {
    let slow = Home::with_reply(block(), StatusCode::OK, Timing::SlowReply, 0).await;
    assert_eq!(slow.stop(false).await, json!({}));
    assert_eq!(results(&slow)[0]["result"], "timeout");
    assert!(results(&slow)[0]["call"]["request_ms"].is_u64());
    let bad = Home::with_reply(block(), StatusCode::SERVICE_UNAVAILABLE, Timing::Normal, 0).await;
    bad.stop(false).await;
    assert_eq!(results(&bad)[0]["result"], "error");
    let home = Home::new(block()).await;
    home.hook("stop", "off", stop(false)).await;
    assert!(!home.dir().join("stop-results.jsonl").exists());
    std::fs::remove_file(home.dir().join("rules.json")).unwrap();
    home.stop(false).await;
    assert_eq!(results(&home)[0]["result"], "no_rules");
}

/// What was printed can be matched with what the server decided: the server's
/// own id for the request is kept with the local result, also of an answer
/// that decided nothing here.
#[tokio::test]
async fn the_servers_id_for_the_request_is_kept_with_the_local_result() {
    let id = "11111111-2222-4333-8444-555555555555";
    for (answer, status, result) in [
        (block(), StatusCode::OK, "blocked"),
        (json!({}), StatusCode::OK, "allowed"),
        (block(), StatusCode::SERVICE_UNAVAILABLE, "error"),
    ] {
        let home = Home::with_request_id(answer, status, Timing::Normal, 0, Some(id)).await;
        home.stop(false).await;
        let log = results(&home);
        assert_eq!(log[0]["result"], result);
        assert_eq!(log[0]["request_id"], id, "{result}");
        // It stays here: the request had none, and a later one names none.
        home.stop(false).await;
        for body in home.bodies.lock().unwrap().iter() {
            assert!(!body.to_string().contains(id) && body.get("request_id").is_none());
        }
    }
    // No answer in time: there is no id to keep. Nor is there one of a call
    // that was not made.
    let slow = Home::with_request_id(block(), StatusCode::OK, Timing::SlowReply, 0, Some(id)).await;
    slow.stop(false).await;
    std::fs::remove_file(slow.dir().join("rules.json")).unwrap();
    slow.stop(false).await;
    for (row, result) in results(&slow).iter().zip(["timeout", "no_rules"]) {
        assert_eq!(row["result"], result);
        assert!(row.get("request_id").is_none(), "{row}");
    }
}

/// Only a plain id is written. Anything else a header can hold is left out,
/// and the line is then the one it always was.
#[tokio::test]
async fn a_request_id_that_is_not_a_plain_one_is_left_out_of_the_local_result() {
    let long = "a".repeat(65);
    for id in [
        "",
        "   ",
        "a b",
        "a\"b",
        "../a",
        "a;b",
        "a\tb",
        long.as_str(),
    ] {
        let home =
            Home::with_request_id(json!({}), StatusCode::OK, Timing::Normal, 0, Some(id)).await;
        home.stop(false).await;
        let row = &results(&home)[0];
        assert_eq!(row["result"], "allowed", "{id:?}");
        let mut keys: Vec<&String> = row.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["at_ms", "call", "elapsed_ms", "result", "turn", "wait_ms"],
            "{id:?}"
        );
    }
}

#[tokio::test]
async fn a_skipped_call_records_why_and_cannot_leak_into_a_later_request() {
    let home = Home::new(block()).await;
    let path = home.dir().join("rules.json");
    let original: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (why, field, value) in [
        ("expired", "/written", json!(0)),
        ("scope_changed", "/scope", json!("different")),
        ("no_endpoint", "/rules/calls/stop", Value::Null),
    ] {
        let mut cache = original.clone();
        *cache.pointer_mut(field).unwrap() = value;
        std::fs::write(&path, cache.to_string()).unwrap();
        assert_eq!(home.stop(false).await, json!({}));
        assert_eq!(results(&home).last().unwrap()["result"], why);
    }
    assert!(home.bodies.lock().unwrap().is_empty());
    std::fs::write(&path, original.to_string()).unwrap();
    assert_eq!(home.stop(false).await, block());
    let bodies = home.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let wire = bodies[0].to_string();
    assert!(!wire.contains("result") && !wire.contains("expired") && !wire.contains("wait_ms"));
}

#[tokio::test]
async fn an_absent_cache_before_the_first_tool_still_records_the_skip() {
    let home = Home::new(block()).await;
    std::fs::remove_dir_all(home.dir()).unwrap();
    assert_eq!(home.stop(false).await, json!({}));
    assert_eq!(results(&home)[0]["result"], "no_rules");
}

#[cfg(unix)]
#[tokio::test]
async fn an_unwritable_results_file_does_not_change_the_answer() {
    let home = Home::new(block()).await;
    let target = home.root.path().join("untouched");
    std::fs::write(&target, "test").unwrap();
    std::os::unix::fs::symlink(&target, home.dir().join("stop-results.jsonl")).unwrap();
    assert_eq!(home.stop(false).await, block());
    assert_eq!(std::fs::read_to_string(target).unwrap(), "test");
}

//! Exercise the separate run, edit hook and detached worker processes on loopback.
use super::*;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use tokio::io::AsyncWriteExt;

const CHECK: &str = "pytest -q -k 'one or two' tests/test_api.py";

struct Fixture {
    cli: Cli,
    opened: Arc<Mutex<Vec<Opened>>>,
    calls: Arc<Mutex<Vec<Value>>>,
    fail_refresh: Arc<AtomicBool>,
    enable_during_call: Arc<Mutex<Option<std::path::PathBuf>>>,
    reject_before_stream: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
}

impl Fixture {
    async fn new(scripts: Vec<Vec<Act>>) -> Self {
        let (worker_url, opened) = scripted_worker(scripts).await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let fail_refresh = Arc::new(AtomicBool::new(false));
        let fail = fail_refresh.clone();
        let enable_during_call = Arc::new(Mutex::new(None::<std::path::PathBuf>));
        let enable = enable_during_call.clone();
        let reject_before_stream = Arc::new(Mutex::new(None::<Arc<tokio::sync::Notify>>));
        let reject = reject_before_stream.clone();
        let api = serve(Router::new()
            .route(CATALOG, get(move || async move {
                if fail.swap(false, Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                }
                let mut tools = catalog();
                tools["tools"][0]["command_hints"] = json!({
                    "argument": "command", "cwd_argument": "cwd", "patterns": ["^pytest .+$"]
                });
                (StatusCode::OK, Json(json!({"success": true, "data": tools})))
            }))
            .route(CALL, post(move |Json(body): Json<Value>| async move {
                if let Some(path) = enable.lock().unwrap().take() {
                    let mut cache: Cache = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                    cache.speculative_checks = Some(true);
                    std::fs::write(path, serde_json::to_vec(&cache).unwrap()).unwrap();
                }
                let args = &body["arguments"];
                let id = {
                    let mut log = log.lock().unwrap();
                    log.push(body.clone());
                    format!("call-{}", log.len())
                };
                let mut request = json!({
                    "id": id, "repo_key": "test-repo", "command": args["command"],
                    "cwd": args["cwd"], "env_names": ["CI"], "timeout_s": 60, "wait_s": 10
                });
                if args["command"] == "true --key unused" {
                    // A call that ends at the API never gets a stream.
                    return Json(json!({"call":{"id":id}}));
                }
                if args["speculative"] == true {
                    request["speculative"] = json!(true);
                    request["wait_s"] = args["wait_seconds"].clone();
                }
                let reject = reject.lock().unwrap().take();
                let protocol = if let Some(release) = reject {
                    release.notified().await;
                    "unsupported"
                } else {
                    "frames/1"
                };
                Json(json!({
                    "call": {"id": id, "credits_per_10s": 1,
                             "speculative_credit_limit": args["speculative_credit_limit"]},
                    "stream": {"url": worker_url, "token": "one-call", "protocol": protocol, "request": request}
                }))
            }))).await;
        let cli = Cli::new(api);
        std::fs::create_dir(cli.repo.path().join("app")).unwrap();
        Self {
            cli,
            opened,
            calls,
            fail_refresh,
            enable_during_call,
            reject_before_stream,
        }
    }

    fn configure(&self, command: &mut Command) {
        command
            .env("TMPDIR", self.cli.home.path())
            .env("CI", "yes")
            .env("CONTEXTSTREAM_SESSION_GRANT", "off")
            .env("CONTEXTSTREAM_SPECULATIVE_CHECKS", "on");
    }

    fn ask(&self, session: &str, command: &str) -> Command {
        let mut run = self.cli.run_command(&["--tool", "check"], command);
        self.configure(&mut run);
        run.current_dir(self.cli.repo.path().join("app"))
            .env("CLAUDE_CODE_SESSION_ID", session);
        run
    }

    async fn seed(&self) {
        let first = self.ask("editor", CHECK).output().await.unwrap();
        assert!(first.status.success(), "{first:?}");
    }

    async fn edit(&self, session: &str, text: &str, enabled: bool) {
        self.edit_in(self.cli.repo.path(), session, text, enabled)
            .await;
    }

    async fn edit_in(&self, cwd: &std::path::Path, session: &str, text: &str, enabled: bool) {
        let path = self.cli.repo.path().join("app/source.py");
        std::fs::write(&path, text).unwrap();
        let mut hook = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        hook.args(["hook", "post-tool-use", "--contextstream-managed-hook=v1"])
            .current_dir(cwd)
            .env_clear()
            .env("HOME", self.cli.home.path())
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("CONTEXTSTREAM_API_URL", &self.cli.url)
            .env("CONTEXTSTREAM_API_KEY", KEY)
            .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE)
            .env("CONTEXTSTREAM_POSTWRITE_ENABLED", "false")
            .env("CONTEXTSTREAM_WATCH", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.configure(&mut hook);
        if !enabled {
            hook.env("CONTEXTSTREAM_SPECULATIVE_CHECKS", "off");
        }
        let mut hook = hook.spawn().unwrap();
        let input = json!({
            "hook_event_name": "PostToolUse", "session_id": session,
            "cwd": cwd, "tool_name": "Edit", "tool_input": {"file_path": path},
            "tool_response": {"success": true}
        });
        hook.stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .await
            .unwrap();
        let result = hook.wait_with_output().await.unwrap();
        assert!(result.status.success(), "{result:?}");
    }

    async fn wait_for_offer(&self) {
        self.wait_for_hook().await;
        let path = self
            .cli
            .cache_file("speculative-checks-")
            .with_extension("json");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                if state["offer"]["tree"].is_string() || state["offered_tree"].is_string() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("tree confirmed");
    }

    async fn wait_for_hook(&self) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while !self
                .opened
                .lock()
                .unwrap()
                .iter()
                .any(|call| call.hello["speculative"] == true)
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the hook offered a check");
    }
}

#[tokio::test]
async fn exact_tree_uses_the_real_hello_and_sends_the_pack_only_with_the_edit() {
    let release = Arc::new(tokio::sync::Notify::new());
    let fixture = Fixture::new(vec![
        vec![ran()],
        vec![Act::Wait(release.clone()), short_run(0)],
        vec![output("answer"), ran()],
    ])
    .await;
    fixture.seed().await;
    fixture.edit("editor", "x = 1", true).await;
    fixture.wait_for_offer().await;
    let result = fixture.ask("editor", CHECK).output().await.unwrap();
    release.notify_one();
    fixture.credits_after_refund().await;
    assert!(result.status.success());
    assert_eq!(result.stdout, b"answer");
    let opened = fixture.opened.lock().unwrap();
    assert_eq!(opened.len(), 3);
    let (ahead, real) = (&opened[1].hello, &opened[2].hello);
    assert_eq!(ahead["speculative"], true);
    assert_ne!(real["speculative"], true);
    assert_ne!(opened[0].hello["target_tree"], ahead["target_tree"]);
    assert_eq!(ahead["command"], CHECK);
    assert_eq!(ahead["cwd"], "app");
    assert_eq!(ahead["env"], json!({"CI": "yes"}));
    assert!(ahead["environment"]["cpus"].as_u64().unwrap() > 0);
    // The machine keys on target_tree, cwd, command, env, environment.cpus,
    // environment.nofile and git_version. Compare optional fields even when
    // absent, the full environment, and the whole checkout description.
    for field in [
        "target_tree",
        "cwd",
        "command",
        "env",
        "environment",
        "git_version",
        "contract_overlay",
        "repo_key",
        "root",
        "base_tree",
        "overlay",
        "deletes",
    ] {
        assert_eq!(
            ahead
                .get(field)
                .map(|value| serde_json::to_vec(value).unwrap()),
            real.get(field)
                .map(|value| serde_json::to_vec(value).unwrap()),
            "{field}"
        );
    }
    assert!(opened[1].pack_bytes > 0);
    assert_eq!(opened[2].pack_bytes, 0);
}

#[tokio::test]
async fn ten_edits_start_at_most_two_checks() {
    let fixture = Fixture::new(vec![vec![short_run(0)]; 12]).await;
    fixture.seed().await;
    for n in 0..10 {
        let cwd = fixture.cli.repo.path().join(format!("app/part{n}"));
        std::fs::create_dir(&cwd).unwrap();
        fixture
            .edit_in(&cwd, "editor", &format!("x = {n}"), true)
            .await;
    }
    fixture.wait_for_hook().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let calls = fixture.calls.lock().unwrap();
    assert!((1..=2).contains(
        &calls
            .iter()
            .filter(|call| call["arguments"]["speculative"] == true)
            .count()
    ));
}

#[tokio::test]
async fn off_records_no_history_or_edit_and_sends_no_background_call() {
    let fixture = Fixture::new(vec![vec![ran()]; 4]).await;
    for setting in [None, Some("off")] {
        let mut ask = fixture.ask("editor", CHECK);
        ask.env_remove("CONTEXTSTREAM_SPECULATIVE_CHECKS");
        if let Some(value) = setting {
            ask.env("CONTEXTSTREAM_SPECULATIVE_CHECKS", value);
        }
        assert!(ask.output().await.unwrap().status.success());
    }
    fixture.edit("editor", "x = 1", false).await;
    assert!(!std::fs::read_dir(fixture.cli.hints_dir())
        .unwrap()
        .flatten()
        .any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with("speculative-")));
    assert_eq!(fixture.calls.lock().unwrap().len(), 2);

    // Disabling the hook after a real ask must also suppress a known candidate.
    fixture.seed().await;
    let history = fixture
        .cli
        .cache_file("speculative-checks-")
        .with_extension("json");
    let before = std::fs::read(&history).unwrap();
    let answer = fixture
        .ask("editor", "pytest other")
        .env("CONTEXTSTREAM_SPECULATIVE_CHECKS", "off")
        .output()
        .await
        .unwrap();
    assert!(answer.status.success());
    fixture.edit("editor", "x = 2", false).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(std::fs::read(&history).unwrap(), before);
    assert_eq!(fixture.calls.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn last_three_distinct_checks_belong_to_one_session_and_workspace() {
    let fixture = Fixture::new(vec![vec![ran()]; 10]).await;
    for suffix in ["a", "b", "c", "d", "b"] {
        let result = fixture
            .ask("editor", &format!("pytest {suffix}"))
            .output()
            .await
            .unwrap();
        assert!(result.status.success());
    }
    let path = fixture.cli.cache_file("speculative-checks-");
    let read = || {
        serde_json::from_slice::<Value>(&std::fs::read(path.with_extension("json")).unwrap())
            .unwrap()
    };
    let expected = json!([
        {"command": "pytest b", "cwd": "app"},
        {"command": "pytest d", "cwd": "app"},
        {"command": "pytest c", "cwd": "app"}
    ]);
    assert_eq!(read()["checks"], expected);
    assert!(fixture
        .ask("elsewhere", "pytest other")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(fixture
        .ask("editor", "pytest another")
        .env(
            "CONTEXTSTREAM_WORKSPACE_ID",
            uuid::Uuid::new_v4().to_string()
        )
        .output()
        .await
        .unwrap()
        .status
        .success());
    let other = Cli::new(fixture.cli.url.clone());
    let check = fixture
        .ask("editor", "pytest other-repo")
        .current_dir(other.repo.path())
        .output()
        .await
        .unwrap();
    assert!(check.status.success());
    assert_eq!(read()["checks"], expected);
    fixture.edit("new-session", "x = 1", true).await;
    fixture.edit("editor", "x = 2", true).await;
    fixture.wait_for_hook().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let calls = fixture.calls.lock().unwrap();
    assert_eq!(calls.len(), 9, "only the first candidate should start");
    assert_eq!(calls[8]["arguments"]["command"], "pytest b");
}

#[tokio::test]
async fn a_failed_speculation_cannot_change_the_real_result_or_prevent_a_blob_request() {
    let fixture = Fixture::new(vec![
        vec![ran()],
        vec![Act::Cut],
        vec![
            Act::NeedOverlay,
            output("real output"),
            json_frame(json!({"type": "result", "ran": true, "exit": 23})),
        ],
    ])
    .await;
    fixture.seed().await;
    fixture.edit("editor", "x = 1", true).await;
    fixture.wait_for_hook().await;
    let result = fixture.ask("editor", CHECK).output().await.unwrap();
    assert_eq!(result.status.code(), Some(23));
    assert_eq!(result.stdout, b"real output");
}

#[tokio::test]
async fn an_edit_after_the_offer_sends_the_new_tree_with_the_real_check() {
    let fixture = Fixture::new(vec![vec![ran()]; 3]).await;
    fixture.seed().await;
    fixture.edit("editor", "x = 1", true).await;
    fixture.wait_for_hook().await;
    std::fs::write(fixture.cli.repo.path().join("app/source.py"), "x = 2").unwrap();
    let result = fixture.ask("editor", CHECK).output().await.unwrap();
    assert!(result.status.success());
    let opened = fixture.opened.lock().unwrap();
    assert_ne!(
        opened[1].hello["target_tree"],
        opened[2].hello["target_tree"]
    );
    assert!(opened[2].pack_bytes > 0);
}

#[tokio::test]
async fn a_failed_catalog_refresh_leaves_the_real_check_free_to_try_again() {
    let fixture = Fixture::new(vec![vec![ran()]; 2]).await;
    fixture.seed().await;
    let path = fixture.cli.cache_file(command_hints::CACHE_FILE);
    let mut cache: Cache = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cache.written_at -= 301;
    std::fs::write(path, serde_json::to_vec(&cache).unwrap()).unwrap();
    fixture.fail_refresh.store(true, Ordering::SeqCst);
    fixture.edit("editor", "x = 1", true).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.fail_refresh.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let result = fixture.ask("editor", CHECK).output().await.unwrap();
    assert!(result.status.success());
    assert_eq!(fixture.calls.lock().unwrap().len(), 2);
    assert!(!std::fs::read_dir(fixture.cli.hints_dir())
        .unwrap()
        .flatten()
        .any(|entry| entry
            .file_name()
            .to_string_lossy()
            .contains("catalog-unreachable")));
}

#[tokio::test]
async fn only_the_answering_attempt_reaches_stdout_and_stderr() {
    let answer = vec![
        info("answering check"),
        Act::Frame(b'O', vec![0xff, 0, b'a']),
        output("nswer\n"),
        json_frame(json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5})),
    ];
    let restart = json_frame(json!({"type": "info", "restarted": true, "text": "starting over"}));
    let fixture = Fixture::new(vec![
        answer.clone(),
        [
            vec![info("discard this"), output("partial"), restart.clone()],
            answer.clone(),
        ]
        .concat(),
        vec![accepted(), kept(), output("before disconnect"), Act::Cut],
        [
            vec![Act::Joined, output("more"), restart.clone()],
            answer.clone(),
        ]
        .concat(),
        [
            vec![
                output("first"),
                restart.clone(),
                info("second"),
                output("second"),
                restart,
            ],
            answer,
        ]
        .concat(),
    ])
    .await;
    let ordinary = fixture.ask("editor", CHECK).output().await.unwrap();
    assert_eq!(ordinary.status.code(), Some(23));
    assert_eq!(ordinary.stdout, b"\xff\0answer\n");
    let restarted = fixture.ask("editor", CHECK).output().await.unwrap();
    assert_eq!(restarted.status, ordinary.status);
    assert_eq!(restarted.stdout, ordinary.stdout);
    assert_eq!(restarted.stderr, ordinary.stderr);
    let rejoined = fixture.ask("editor", CHECK).output().await.unwrap();
    assert_eq!(rejoined.status, ordinary.status);
    assert_eq!(rejoined.stdout, ordinary.stdout);
    assert_eq!(
        stderr_lines(&rejoined)
            .into_iter()
            .filter(|line| line != BROKE)
            .collect::<Vec<_>>(),
        stderr_lines(&ordinary)
    );
    // An explicit check can join another session's work even with local
    // speculation disabled. A leading change of directory is still eligible.
    let other = fixture
        .ask("other", "cd src && pytest -q")
        .env("CONTEXTSTREAM_SPECULATIVE_CHECKS", "off")
        .output()
        .await
        .unwrap();
    assert_eq!(other.status, ordinary.status);
    assert_eq!(other.stdout, ordinary.stdout);
    assert_eq!(other.stderr, ordinary.stderr);
}

#[tokio::test]
async fn a_cut_after_provisional_output_neither_prints_it_nor_runs_again_here() {
    let fixture = Fixture::new(vec![vec![
        accepted(),
        info("unconfirmed"),
        output("partial"),
        Act::Cut,
    ]])
    .await;
    let result = fixture
        .ask("editor", "printf repeated")
        .output()
        .await
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(!stderr.contains("unconfirmed"));
    assert!(stderr.contains("ended without a result"));
    assert_eq!(fixture.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn skipping_an_unsafe_command_forgets_the_previous_candidate() {
    let fixture = Fixture::new(vec![vec![ran()]; 4]).await;
    fixture.seed().await;
    let path = fixture
        .cli
        .cache_file("speculative-checks-")
        .with_extension("json");
    let result = fixture
        .ask("editor", "pytest --token dummy-value")
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    assert!(!path.exists());
    for file in std::fs::read_dir(fixture.cli.hints_dir())
        .unwrap()
        .flatten()
    {
        if let Ok(contents) = std::fs::read_to_string(file.path()) {
            assert!(!contents.contains("dummy-value"));
        }
    }
    fixture.edit("editor", "x = 1", true).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(fixture.calls.lock().unwrap().len(), 2);
    fixture.seed().await;
    assert!(path.exists());
    let local = fixture
        .ask("editor", "true --key unused")
        .output()
        .await
        .unwrap();
    assert!(local.status.success());
    assert!(
        !path.exists(),
        "the API never opened a stream for this command"
    );
    assert_eq!(fixture.opened.lock().unwrap().len(), 3);
}

impl Fixture {
    async fn credits_after_refund(&self) -> Value {
        let file = self
            .cli
            .cache_file("speculative-credits-")
            .with_extension("json");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let credits: Value =
                    serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                if credits["global_used"].as_u64().unwrap() < 15 {
                    return credits;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("reservation settled")
    }
}

#[tokio::test]
async fn refusal_cools_down_background_checks_and_leaves_real_checks_alone() {
    let refused = json_frame(json!({"type":"result", "ran":false, "exit":75,
        "refused":"background checks are disabled"}));
    let fixture = Fixture::new(vec![vec![ran()], vec![refused], vec![ran()]]).await;
    fixture.seed().await;
    fixture.edit("editor", "x = 1", true).await;
    fixture.wait_for_hook().await;
    let credits = fixture.credits_after_refund().await;
    assert_eq!(credits["global_used"], 0);
    assert!(credits["cooldown_until_epoch_s"].is_u64());
    fixture.edit("editor", "x = 2", true).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    fixture.seed().await;
    let calls = fixture.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1]["arguments"]["speculative"], true);
    assert_ne!(calls[2]["arguments"]["speculative"], true);
}

#[tokio::test]
async fn a_check_uses_the_opt_in_from_its_original_catalog_read() {
    let fixture = Fixture::new(vec![vec![ran()]; 3]).await;
    let ask = || {
        let mut cmd = fixture.ask("editor", CHECK);
        cmd.env_remove("CONTEXTSTREAM_SPECULATIVE_CHECKS");
        cmd
    };
    assert!(ask().output().await.unwrap().status.success());
    *fixture.enable_during_call.lock().unwrap() =
        Some(fixture.cli.cache_file(command_hints::CACHE_FILE));
    assert!(ask().output().await.unwrap().status.success());
    let files = || {
        std::fs::read_dir(fixture.cli.hints_dir())
            .unwrap()
            .flatten()
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("speculative-")
            })
    };
    assert!(
        !files(),
        "a setting changed during the call affects only the next check"
    );
    assert!(ask().output().await.unwrap().status.success());
    assert!(files());
}

#[tokio::test]
async fn a_locked_history_does_not_delay_a_real_check_or_defer_its_pack() {
    let fixture = Fixture::new(vec![vec![ran()]; 3]).await;
    fixture.seed().await;
    fixture.edit("editor", "x = 1", true).await;
    fixture.wait_for_offer().await;
    wait_until_ended(&fixture.opened, 1).await;
    let path = fixture
        .cli
        .cache_file("speculative-checks-")
        .with_extension("json");
    let lock = std::fs::File::open(path.with_extension("lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let before = std::fs::read(&path).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.ask("editor", CHECK).output(),
    )
    .await
    .expect("the real check did not wait")
    .unwrap();
    assert!(result.status.success());
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert!(fixture.opened.lock().unwrap()[2].pack_bytes > 0);
}

fn short_run(exit: i32) -> Act {
    json_frame(json!({"type":"result", "ran":true, "exit":exit,
                      "cache":"miss", "ran_seconds":0.18, "seconds":0.25}))
}

#[tokio::test]
async fn spaced_edits_across_sessions_share_two_starts_even_after_refunds() {
    let fixture = Fixture::new(vec![vec![short_run(0)]; 12]).await;
    for session in ["editor", "second"] {
        assert!(fixture
            .ask(session, CHECK)
            .output()
            .await
            .unwrap()
            .status
            .success());
    }
    for n in 0..10 {
        fixture
            .edit(["editor", "second"][n % 2], &format!("x = {n}"), true)
            .await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    let credits = fixture.credits_after_refund().await;
    assert_eq!(credits["global_used"], 2);
    let calls = fixture.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c["arguments"]["speculative"] == true)
            .count(),
        2
    );
}

#[tokio::test]
async fn an_edit_reverted_before_the_snapshot_starts_nothing() {
    let fixture = Fixture::new(vec![vec![short_run(0)]; 2]).await;
    fixture.seed().await;
    fixture.edit("editor", "x = 1", true).await;
    std::fs::remove_file(fixture.cli.repo.path().join("app/source.py")).unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(fixture.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_executed_exit_75_costs_the_metered_time() {
    let fixture = Fixture::new(vec![vec![ran()], vec![short_run(75)]]).await;
    fixture.seed().await;
    fixture.edit("editor", "x = 1", true).await;
    fixture.wait_for_hook().await;
    let credits = fixture.credits_after_refund().await;
    assert_eq!(credits["global_used"], 1);
    assert!(credits["cooldown_until_epoch_s"].is_null());
}

#[tokio::test]
async fn a_conversation_exported_to_the_shell_matches_the_edit_hook() {
    let fixture = Fixture::new(vec![vec![short_run(0)]; 2]).await;
    let result = fixture
        .ask("unused", CHECK)
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env("CURSOR_CONVERSATION_ID", "conversation")
        .output()
        .await
        .unwrap();
    assert!(result.status.success());
    fixture.edit("conversation", "x = 1", true).await;
    fixture.wait_for_hook().await;
    assert_eq!(fixture.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn before_the_hello_there_is_no_offer_and_a_failure_refunds_every_credit() {
    let fixture = Fixture::new(vec![vec![ran()]]).await;
    fixture.seed().await;
    let release = Arc::new(tokio::sync::Notify::new());
    *fixture.reject_before_stream.lock().unwrap() = Some(release.clone());
    fixture.edit("editor", "x = 1", true).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while fixture.calls.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a background call reached the API");
    let path = fixture
        .cli
        .cache_file("speculative-checks-")
        .with_extension("json");
    let history: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    release.notify_one();
    assert!(history["offer"].is_null() && history["offered_tree"].is_null());
    assert_eq!(fixture.credits_after_refund().await["global_used"], 0);
    assert_eq!(fixture.opened.lock().unwrap().len(), 1);
    let history: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(history["offer"].is_null());
}

#[tokio::test]
async fn a_failed_or_refused_upload_never_defers_the_next_real_pack() {
    for end in [
        Act::Cut,
        json_frame(json!({"type":"result","ran":false,"exit":75})),
        short_run(1),
    ] {
        let release = Arc::new(tokio::sync::Notify::new());
        let fixture = Fixture::new(vec![
            vec![ran()],
            vec![Act::Wait(release.clone()), end],
            vec![ran()],
        ])
        .await;
        fixture.seed().await;
        fixture.edit("editor", "x = 1", true).await;
        fixture.wait_for_offer().await;
        release.notify_one();
        let path = fixture
            .cli
            .cache_file("speculative-checks-")
            .with_extension("json");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let history: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                if history["offer"].is_null() && history["offered_tree"].is_null() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the failed check withdrew its offer");
        fixture.seed().await;
        let opened = fixture.opened.lock().unwrap();
        assert_eq!(
            opened[1].hello["target_tree"],
            opened[2].hello["target_tree"]
        );
        assert!(opened[2].pack_bytes > 0);
    }
}

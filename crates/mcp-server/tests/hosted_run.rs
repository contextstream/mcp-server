//! Run the actual CLI in separate processes against a local catalog and worker.
#![cfg(unix)]

use axum::{
    http::{HeaderMap, StatusCode, Uri},
    routing::{get, post},
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use mcp_client::check_routing;
use mcp_client::command_hints::{self, Cache};
use mcp_client::frames::{encode_frame, FrameBuffer};
use serde_json::{json, Value};
use std::process::Output;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "stub-hosted-run";
const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const CATALOG: &str = "/api/v1/mcp/hosted-tools";
const CALL: &str = "/api/v1/mcp/hosted-tools/check/call";
const CALL_ID: &str = "22222222-2222-4222-8222-222222222222";
const COMMAND: &str = "printf local-output && exit 7";

struct Cli {
    url: String,
    home: tempfile::TempDir,
    repo: tempfile::TempDir,
}

impl Cli {
    fn new(url: String) -> Self {
        let cli = Self {
            url,
            home: tempfile::tempdir().unwrap(),
            repo: tempfile::tempdir().unwrap(),
        };
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-qm",
                "initial",
            ],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(cli.repo.path())
                .env("HOME", cli.home.path())
                .status()
                .unwrap()
                .success());
        }
        cli
    }

    fn run(&self, options: &[&str]) -> Command {
        self.run_command(options, COMMAND)
    }

    fn run_command(&self, options: &[&str], run: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        command
            .arg("run")
            .args(options)
            .args(["--", run])
            .current_dir(self.repo.path())
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("CONTEXTSTREAM_API_KEY", KEY)
            .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE)
            .kill_on_drop(true);
        command
    }

    fn hints_dir(&self) -> std::path::PathBuf {
        self.home.path().join(".contextstream")
    }

    fn cache_file(&self, start: &str) -> std::path::PathBuf {
        std::fs::read_dir(self.hints_dir())
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_string_lossy().starts_with(start))
            .unwrap()
            .path()
    }
}

async fn serve(api: Router) -> String {
    serve_until_ended(api).await.0
}

/// [`serve`], with the task that serves, for [`end_service`].
async fn serve_until_ended(api: Router) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    (url, serving)
}

/// End the service at `url`. Its port stays taken, or it could become that of another test's service, which would
/// answer: whoever connects there is turned away at once.
async fn end_service(url: &str, serving: JoinHandle<()>) {
    serving.abort();
    let _ = serving.await;
    let at = url.trim_start_matches("http://");
    for _ in 0..500 {
        // A process that another test starts at this moment holds the old socket until it runs.
        if let Ok(door) = TcpListener::bind(at).await {
            tokio::spawn(async move { while door.accept().await.is_ok() {} });
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{at} was not let go");
}

fn catalog() -> Value {
    json!({"tools": [{
        "name": "check", "description": "Remote checks", "input_schema": {"type": "object"},
        "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"],
        "command_hints": {"argument": "command", "patterns": [format!("^{COMMAND}$")]}
    }]})
}

async fn streaming_api(worker_url: String) -> (String, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let url = serve(
        Router::new()
            .route(
                CATALOG,
                get(move |headers: HeaderMap, uri: Uri| async move {
                    assert_eq!(headers["x-api-key"], KEY);
                    assert_eq!(
                        uri.query(),
                        Some(format!("workspace_id={WORKSPACE}").as_str())
                    );
                    count.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"success": true, "data": catalog()}))
                }),
            )
            .route(
                CALL,
                post(move |Json(body): Json<Value>| async move {
                    assert_eq!(body["workspace_id"], WORKSPACE);
                    assert_eq!(body["arguments"]["command"], COMMAND);
                    assert!(body["checkout"].is_object());
                    Json(json!({
                        "call": {"id": CALL_ID},
                        "stream": {
                            "url": worker_url, "token": "one-call", "protocol": "frames/1",
                            "request": {"id": CALL_ID, "repo_key": "test-repo",
                                "command": COMMAND, "timeout_s": 10, "wait_s": 5}
                        }
                    }))
                }),
            ),
    )
    .await;
    (url, reads)
}

async fn worker(results: Vec<Value>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        for result in results {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut buffer = FrameBuffer::default();
            let mut received = Vec::new();
            while received.len() < 2 {
                let Message::Binary(bytes) = socket.next().await.unwrap().unwrap() else {
                    panic!("expected a checkout frame");
                };
                buffer.push(&bytes);
                while let Some(frame) = buffer.next_frame().unwrap() {
                    received.push(frame);
                }
            }
            let (kind, hello) = &received[0];
            assert_eq!(*kind, b'J');
            assert_eq!(
                serde_json::from_slice::<Value>(hello).unwrap()["id"],
                CALL_ID
            );
            assert_eq!(received[1].0, b'D');
            if result["ran"] == true {
                socket
                    .send(Message::binary(encode_frame(b'O', b"remote-output")))
                    .await
                    .unwrap();
            }
            socket
                .send(Message::binary(encode_frame(
                    b'J',
                    result.to_string().as_bytes(),
                )))
                .await
                .unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        }
    });
    (url, task)
}

#[tokio::test]
async fn hosted_run_fetches_missing_and_stale_hints_and_runs_remotely() {
    let result = json!({"type": "result", "ran": true, "exit": 23});
    let (worker_url, worker) = worker(vec![result; 3]).await;
    let (api, reads) = streaming_api(worker_url).await;
    let cli = Cli::new(api);
    assert!(!cli.hints_dir().exists());
    for (index, expected_gets) in [1, 1, 2].into_iter().enumerate() {
        if index == 2 {
            let path = cli.cache_file(command_hints::CACHE_FILE);
            let mut old: Cache = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            old.written_at -= 301;
            std::fs::write(path, serde_json::to_vec(&old).unwrap()).unwrap();
        }
        let output = cli.run(&[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert_eq!(output.stdout, b"remote-output");
        assert_eq!(reads.load(Ordering::SeqCst), expected_gets);
        let path = cli.cache_file(command_hints::CACHE_FILE);
        let hints = command_hints::read_from(&path, &command_hints::local_identity(KEY), &cli.url)
            .expect("run shared the hints with the editor hook");
        assert!(hints.is_fresh(mcp_client::hosted_tools::KNOWN_TTL));
        assert_eq!(hints.tool_for(COMMAND).unwrap().name, "check");
    }
    worker.await.unwrap();
}

#[tokio::test]
async fn hosted_run_verbose_shows_the_call_id_and_the_decline() {
    let reason = "the session runs Node 26 and this host runs Node 22 or 24 or 20";
    let result = json!({"type": "result", "ran": false, "exit": 75,
        "refused": format!("\0{reason}, so it runs in the session\r\n")});
    let (worker_url, worker) = worker(vec![result.clone(), result]).await;
    let (api, _) = streaming_api(worker_url).await;
    let cli = Cli::new(api);
    for verbose in [false, true] {
        let options = if verbose { &["-v"][..] } else { &[] };
        // Each of these two runs asks the host: what the first one learned is set aside.
        let _ = std::fs::remove_file(cli.hints_dir().join("check-times.json"));
        let output = cli.run(options).output().await.unwrap();
        assert_local(&output);
        let text = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            text.lines()
                .any(|line| line == format!("contextstream: remote call {CALL_ID}")),
            verbose,
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line == format!("contextstream: running it here instead ({reason})")),
            "{text}"
        );
    }
    // It took a moment here, so it is not sent again: it runs here at once,
    // with no call (the worker has no third answer to give), and `-v` says why.
    let again = cli.run(&["-v"]).output().await.unwrap();
    assert_local(&again);
    assert_eq!(
        String::from_utf8_lossy(&again.stderr),
        "contextstream: running it here: its last run took 0.0 s here\n"
    );
    let quiet = cli.run(&[]).output().await.unwrap();
    assert_local(&quiet);
    assert!(quiet.stderr.is_empty(), "{quiet:?}");
    worker.await.unwrap();
}

/// A command nothing was asked about runs here without a word, as ever; `-v` says why it does.
#[tokio::test]
async fn verbose_says_why_a_command_the_service_was_not_asked_about_runs_here() {
    let (worker_url, _) = scripted_worker(Vec::new()).await;
    let (api, calls) = calls_api(worker_url).await;
    let cli = Cli::new(api);
    let other = "printf other";
    for (command, switch, why) in [
        (
            other,
            "",
            "no hosted tool of this account takes the command",
        ),
        (
            COMMAND,
            "off",
            "hosted tools are off (CONTEXTSTREAM_HOSTED_TOOLS=off)",
        ),
    ] {
        for verbose in [false, true] {
            let options = if verbose { &["-v"][..] } else { &[] };
            let ran = cli
                .run_command(options, command)
                .env(command_hints::ENV_SWITCH, switch)
                .output()
                .await
                .unwrap();
            let expected = if verbose {
                vec![format!("contextstream: running it here: {why}")]
            } else {
                Vec::new()
            };
            assert_eq!(stderr_lines(&ran), expected, "{command}: {ran:?}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

// ---- A command that is never to run here ------------------------------------------------------

/// The end of `--remote-only` without a result, where no run is known to have begun ([`assert_no_result`]).
fn assert_not_run(cli: &Cli, output: &Output, why: &str) {
    assert_no_result(cli, output, "not run", why);
}

/// The end of `--remote-only` without a result: 78, nothing run here, neither a time nor a receipt
/// kept, and a last line that says `what` there was and why.
fn assert_no_result(cli: &Cli, output: &Output, what: &str, why: &str) {
    assert_eq!(output.status.code(), Some(78), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("local-output"), "it ran here: {output:?}");
    let lines = stderr_lines(output);
    let last = lines.last().map(String::as_str).unwrap_or_default();
    assert!(
        last.starts_with(&format!(
            "contextstream: {what}: --remote-only keeps it off this machine, and {why}"
        )),
        "{why}: {lines:?}"
    );
    assert!(!time_kept(cli), "a time was kept");
    assert_eq!(receipts(cli), 0, "a receipt was left");
}

/// Whether a time is on record for a command that names `local-output`.
fn time_kept(cli: &Cli) -> bool {
    std::fs::read_to_string(cli.hints_dir().join("check-times.json"))
        .unwrap_or_default()
        .contains("local-output")
}

/// How many receipts for the editor hooks are on disk.
fn receipts(cli: &Cli) -> usize {
    std::fs::read_dir(cli.hints_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("remote-run-receipt-")
        })
        .count()
}

#[tokio::test]
async fn remote_only_ends_with_78_where_the_service_has_no_result_and_runs_nothing_here() {
    let declined = json!({"type": "result", "ran": false, "exit": 75,
        "refused": "every machine is taken, so it runs in the session"});
    let dropped =
        json!({"type": "result", "ran": false, "exit": 75, "refused_code": "run_wrote_tree"});
    let no_exit = json!({"type": "result", "ran": true});
    let not_known = "the remote run ended without one, so its outcome is not known (";
    for (acts, shown, what, why) in [
        (
            vec![json_frame(declined)],
            "",
            "not run",
            "the service gave no result (every machine is taken)".to_string(),
        ),
        (
            vec![accepted(), output("remote-output"), json_frame(dropped)],
            "remote-output",
            "no result",
            "the remote run's output above doesn't count: run_wrote_tree".to_string(),
        ),
        (
            vec![accepted(), output("remote-output"), Act::Cut],
            "remote-output",
            "no result",
            format!("{not_known}the stream was cut "),
        ),
        (
            vec![accepted(), Act::Cut],
            "",
            "no result",
            format!("{not_known}the stream was cut "),
        ),
        (
            vec![accepted(), output("remote-output"), json_frame(no_exit)],
            "remote-output",
            "no result",
            format!("{not_known}the service said that it ran, and not how it ended)"),
        ),
    ] {
        let (worker_url, _) = scripted_worker(vec![acts]).await;
        let (api, calls) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let ran = cli.run(&["--remote-only"]).output().await.unwrap();
        assert_no_result(&cli, &ran, what, &why);
        assert_eq!(String::from_utf8_lossy(&ran.stdout), shown, "{why}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{why}");
        // What is said before the output does not promise a run here.
        let promised = stderr_lines(&ran)
            .iter()
            .any(|line| line.contains("runs here"));
        assert!(!promised, "{ran:?}");
    }
}

/// What a person and an agent read when an account is low on credits, word for word: of a run that the service ended, of
/// one it did not start because others need the credits that are left, and of one that the rest is too little for. `check`
/// of the MCP server has its own test (`the_remote_machine_is_blamed_only_for_what_it_said_itself`).
#[tokio::test]
async fn a_check_without_credits_says_so_plainly_wherever_it_is_read() {
    let credits = "add credits at https://contextstream.io/account/billing";
    let needed = format!(
        "checks that began earlier need the account's remaining credits; {credits} or start it again when they are done"
    );
    let few = format!(
        "the account has too few credits left to start a check; {credits} to run it remotely"
    );
    let ended =
        format!("the remote run gave no result, so its output above doesn't count: {needed}");
    let path = std::env::var_os("PATH").unwrap();
    for (shown, code, reason, why) in [
        (true, "credits_held", &needed, &ended),
        (false, "credits_held", &needed, &needed),
        (false, "credits_ran_out", &few, &few),
    ] {
        // As the service sends it.
        let refused = json!({"type": "result", "ran": false, "exit": 75, "refused": reason, "host": "gateway",
            "refused_code": code, "refused_class": "host", "detail": reason});
        let acts = || match shown {
            true => vec![
                accepted(),
                output("remote-output"),
                json_frame(refused.clone()),
            ],
            false => vec![json_frame(refused.clone())],
        };

        // `run`: the command runs here, and its own exit counts.
        let (worker_url, _) = scripted_worker(vec![acts()]).await;
        let (api, _) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let here = cli.run(&[]).output().await.unwrap();
        assert_eq!(here.status.code(), Some(7), "{here:?}");
        let (printed, mark) = match shown {
            true => ("remote-outputlocal-output", Some(MARK.to_string())),
            false => ("local-output", None),
        };
        assert_eq!(String::from_utf8_lossy(&here.stdout), printed);
        let line = format!("contextstream: running it here instead ({why})");
        assert_eq!(
            stderr_lines(&here),
            mark.into_iter().chain([line]).collect::<Vec<_>>()
        );

        // The hook after it: one line for the person, one for the agent.
        let typed = format!(
            "{} run --tool check -- {}",
            command_hints::shell_quote(env!("CARGO_BIN_EXE_contextstream-mcp")),
            command_hints::shell_quote(COMMAND)
        );
        let input = json!({
            "hook_event_name": "PostToolUseFailure", "session_id": "low", "tool_use_id": "toolu_low",
            "cwd": cli.repo.path(), "tool_name": "Bash", "tool_input": {"command": typed},
            "error": format!("Exit code 7\n{printed}"),
        });
        let said = hook_answers(&cli, "post-tool-use-failure", &path, None, &input).await;
        let said = said
            .iter()
            .find(|answer| answer.get("systemMessage").is_some());
        let said = said.expect("the hook says what happened");
        assert_eq!(
            said["systemMessage"],
            format!("MachineStream: not used ({why}); ran here (exit 7)")
        );
        let above = match shown {
            true => " The output holds what the hosted run printed before it was dropped, then the run on this machine: only the later part counts.",
            false => "",
        };
        assert_eq!(
            said["hookSpecificOutput"]["additionalContext"],
            format!("The hosted runner did not complete `{COMMAND}` ({why}), so it ran on this machine instead: exit 7.{above} Its result stands; do not run it again to check.")
        );

        // `run --remote-only`: nothing runs here.
        let (worker_url, _) = scripted_worker(vec![acts()]).await;
        let (api, _) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let there = cli.run(&["--remote-only"]).output().await.unwrap();
        let (what, why) = match shown {
            true => ("no result", why.to_string()),
            false => ("not run", format!("the service gave no result ({why})")),
        };
        assert_no_result(&cli, &there, what, &why);
        let last =
            format!("contextstream: {what}: --remote-only keeps it off this machine, and {why}");
        assert_eq!(stderr_lines(&there).last(), Some(&last));
    }
}

/// Puts a repository of its own into the checkout, in the folder `lib`: as a submodule, or as a clone
/// that the checkout does not track.
fn put_another_repository(cli: &Cli, submodule: bool) {
    let git = |at: &std::path::Path, args: &[&str]| {
        let mut command = std::process::Command::new("git");
        // Git takes no submodule from a folder of the disk by itself.
        command.args(["-c", "protocol.file.allow=always"]);
        command.args(["-c", "user.name=test", "-c", "user.email=test@example.test"]);
        let ended = command
            .args(args)
            .current_dir(at)
            .env("HOME", cli.home.path());
        assert!(ended.status().unwrap().success(), "git {args:?}");
    };
    let library = cli.home.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    git(&library, &["init", "-q"]);
    std::fs::write(library.join("x.txt"), "x\n").unwrap();
    git(&library, &["add", "-A"]);
    git(&library, &["commit", "--no-gpg-sign", "-qm", "first"]);
    let from = library.to_str().unwrap();
    let put = if submodule {
        &["submodule", "add", "-q", from, "lib"][..]
    } else {
        &["clone", "-q", from, "lib"]
    };
    git(cli.repo.path(), put);
}

/// What reads another repository's files runs where they are, once and with its own end, and the
/// person reads which folder it was. A submodule is seen before the service is asked.
#[tokio::test]
async fn a_check_beside_another_repositorys_files_runs_here() {
    let why = "lib is a git repository of its own, and its files are not sent";
    for (submodule, most_calls) in [(true, 0), (false, 1)] {
        for remote_only in [false, true] {
            let (worker_url, opened) = scripted_worker(vec![vec![accepted(), ran()]]).await;
            let (api, calls) = calls_api(worker_url).await;
            let cli = Cli::new(api);
            put_another_repository(&cli, submodule);
            let options = if remote_only {
                &["--remote-only"][..]
            } else {
                &[]
            };
            let ended = cli.run(options).output().await.unwrap();
            if remote_only {
                let said = format!("the service gave no result ({why})");
                assert_not_run(&cli, &ended, &said);
            } else {
                assert_local(&ended);
                let said = format!("contextstream: running it here instead ({why})");
                assert_eq!(stderr_lines(&ended), [said], "{submodule}");
            }
            assert!(opened.lock().unwrap().is_empty(), "{submodule}");
            assert!(calls.load(Ordering::SeqCst) <= most_calls, "{submodule}");
        }
    }
}

/// Whatever else keeps a checkout from being sent, the person reads it where it is theirs to know.
#[tokio::test]
async fn a_checkout_that_is_not_sent_says_why() {
    type Put = fn(&std::path::Path);
    let reasons: [(Put, &str); 3] = [
        (
            |repo| {
                std::fs::create_dir(repo.join(".contextstream")).unwrap();
                let off = r#"{"checkout_snapshot": false}"#;
                std::fs::write(repo.join(".contextstream/config.json"), off).unwrap();
            },
            "this project turns checkout snapshots off (checkout_snapshot in .contextstream/config.json)",
        ),
        (
            |repo| std::fs::write(repo.join("huge.bin"), vec![0u8; 17 << 20]).unwrap(),
            "huge.bin is 17 MB, over the per-file limit",
        ),
        (
            |repo| std::fs::write(repo.join(".git/index"), "no index").unwrap(),
            "this checkout could not be described",
        ),
    ];
    for (put, why) in reasons {
        let (worker_url, opened) = scripted_worker(vec![vec![accepted(), ran()]]).await;
        let (api, _) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        put(cli.repo.path());
        let ended = cli.run(&[]).output().await.unwrap();
        assert_local(&ended);
        let said = format!("contextstream: running it here instead ({why})");
        assert_eq!(stderr_lines(&ended), [said]);
        assert!(opened.lock().unwrap().is_empty(), "{why}");
    }
}

/// What the command came to there is the end, whatever its host says of it and whatever this machine has: `sh` and
/// `PATH` are here, for which the same results are run here again without the flag. The last line says what the host
/// doubts, and tells the command's own 78 from an end without a result.
#[tokio::test]
async fn remote_only_ends_as_the_command_ended_there() {
    let named = |exit: i64, code: &str, detail: &str| {
        json!({"type": "result", "ran": true, "exit": exit, "seconds": 3.2,
            "environment": {"refused_code": code, "detail": detail}})
    };
    let oom = "the host ran out of memory during the run";
    let path = "the run reads PATH, which the session sets and the host doesn't";
    let not_set =
        "the run reads CONTEXTSTREAM_TEST_LARGE_FIXTURE, which the session sets and the host doesn't";
    let sh = "sh is not on the host";
    let skipped = "it passed, but may have skipped what the host lacks";
    for (result, status, last, timed) in [
        (
            named(0, "env_var_needed", path),
            0,
            format!("[ran remotely: 3.2 s; {skipped}: {path}]"),
            false,
        ),
        // Not set here either, whatever the host supposes: no doubt.
        (
            named(0, "env_var_needed", not_set),
            0,
            "[ran remotely: 3.2 s]".to_string(),
            true,
        ),
        (
            named(0, "command_missing", sh),
            0,
            format!("[ran remotely: 3.2 s; {skipped}: {sh}]"),
            false,
        ),
        (
            named(1, "host_oom", oom),
            1,
            format!("[ran remotely: 3.2 s; exit 1 may be the host's fault, not your change's: {oom}]"),
            false,
        ),
        (
            json!({"type": "result", "ran": true, "exit": 78, "seconds": 1.0}),
            78,
            "[ran remotely: 1.0 s]".to_string(),
            true,
        ),
        // An answer from the host's cache.
        (
            json!({"type": "result", "ran": true, "exit": 0, "seconds": 0.3, "cache": "hit"}),
            0,
            "[ran remotely: 0.3 s, verified exact-tree cache hit (identical git tree and command, no rerun needed)]"
                .to_string(),
            false,
        ),
    ] {
        let (worker_url, _) = scripted_worker(vec![vec![
            accepted(),
            output("remote-output"),
            json_frame(result.clone()),
        ]])
        .await;
        let (api, _) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let ran = cli.run(&["--remote-only"]).output().await.unwrap();
        assert_eq!(ran.status.code(), Some(status), "{result}: {ran:?}");
        assert_eq!(ran.stdout, b"remote-output", "{result}");
        assert_eq!(stderr_lines(&ran).last(), Some(&last), "{result}");
        // How long it took there is kept only where it is a time of the command, and no receipt ever is.
        assert_eq!(time_kept(&cli), timed, "{result}");
        assert_eq!(receipts(&cli), 0, "{result}");
    }
}

/// Without the flag a result that names no exit ends as a stream that was cut: with 1 after its output, here where
/// none was shown. It was taken for a success.
#[tokio::test]
async fn a_run_whose_exit_is_not_named_is_no_success() {
    let no_exit = || json_frame(json!({"type": "result", "ran": true, "exit": null}));
    let (worker_url, _) = scripted_worker(vec![
        vec![accepted(), output("remote-output"), no_exit()],
        vec![accepted(), no_exit()],
    ])
    .await;
    let (api, _) = calls_api(worker_url).await;
    let cli = Cli::new(api);
    let shown = cli.run(&[]).output().await.unwrap();
    assert_eq!(shown.status.code(), Some(1), "{shown:?}");
    assert_eq!(shown.stdout, b"remote-output");
    assert_eq!(
        stderr_lines(&shown).last().map(String::as_str),
        Some("contextstream: the remote run ended without a result (the service said that it ran, and not how it ended)")
    );
    let quiet = cli.run(&[]).output().await.unwrap();
    assert_local(&quiet);
    assert_eq!(
        stderr_lines(&quiet),
        ["contextstream: running it here instead (the service said that it ran, and not how it ended)"]
    );
}

#[tokio::test]
async fn remote_only_ends_with_78_where_the_service_is_not_asked() {
    let (worker_url, _) = scripted_worker(Vec::new()).await;
    let (api, calls) = calls_api(worker_url).await;
    let cli = Cli::new(api);
    // The switch that is set is the one named, and nothing is asked or kept.
    for (name, value) in [
        (command_hints::ENV_SWITCH, "off"),
        (command_hints::ENV_SWITCH, "0"),
        (command_hints::ENV_SWITCH_ALSO, "off"),
    ] {
        let why = format!("hosted tools are off ({name}={value})");
        let off = cli
            .run(&["--remote-only"])
            .env(name, value)
            .output()
            .await
            .unwrap();
        assert_not_run(&cli, &off, &why);
        let on_the_line = format!("{name}={value} {COMMAND}");
        let off = cli
            .run_command(&["--remote-only"], &on_the_line)
            .output()
            .await
            .unwrap();
        assert_not_run(&cli, &off, &why);
    }
    assert!(!cli.hints_dir().exists());
    let not_taken = cli
        .run_command(&["--remote-only"], "printf 'local-output, of no tool'")
        .output()
        .await
        .unwrap();
    assert_not_run(
        &cli,
        &not_taken,
        "no hosted tool of this account takes the command",
    );
    let unknown = cli
        .run(&["--remote-only", "--tool", "other"])
        .output()
        .await
        .unwrap();
    assert_not_run(
        &cli,
        &unknown,
        "this account has no hosted tool named other",
    );
    let mut nobody = cli.run(&["--remote-only"]);
    nobody.env_remove("CONTEXTSTREAM_API_KEY");
    let nobody = nobody.output().await.unwrap();
    assert_not_run(
        &cli,
        &nobody,
        "no ContextStream account is set up for this folder",
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// A check that is fast here stays here; with `--remote-only` the service is asked all the same,
/// and the command's end there is the end.
#[tokio::test]
async fn remote_only_asks_the_service_whatever_was_timed_here() {
    let declined = json!({"type": "result", "ran": false, "exit": 75, "refused": "busy"});
    let ran = json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5});
    let (worker_url, _) = scripted_worker(vec![
        vec![json_frame(declined)],
        vec![accepted(), output("remote-output"), json_frame(ran)],
    ])
    .await;
    let (api, calls) = calls_api(worker_url).await;
    let cli = Cli::new(api);
    // Declined once, it ran here in a moment; after that it is not sent.
    assert_local(&cli.run(&[]).output().await.unwrap());
    assert_local(&cli.run(&[]).output().await.unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let there = cli.run(&["--remote-only"]).output().await.unwrap();
    assert_eq!(there.status.code(), Some(23), "{there:?}");
    assert_eq!(there.stdout, b"remote-output");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Offline, whether or not it is known what the service takes, and without credits.
#[tokio::test]
async fn remote_only_ends_with_78_offline_and_without_credits() {
    let ran = json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5});
    let (worker_url, _) = scripted_worker(vec![vec![
        accepted(),
        output("remote-output"),
        json_frame(ran),
    ]])
    .await;
    let (calls, _) = calls_route(worker_url);
    let (url, api) =
        serve_until_ended(calls.route(CATALOG, get(|| async { Json(catalog()) }))).await;
    let known = Cli::new(url.clone());
    let there = known.run(&["--remote-only"]).output().await.unwrap();
    assert_eq!(there.status.code(), Some(23), "{there:?}");
    std::fs::remove_file(known.hints_dir().join("check-times.json")).unwrap();
    end_service(&url, api).await;
    let offline = known.run(&["--remote-only"]).output().await.unwrap();
    assert_not_run(&known, &offline, "the service gave no result (");
    // Nobody listens there.
    let unknown = Cli::new("http://127.0.0.1:1".to_string());
    for _ in 0..2 {
        let offline = unknown.run(&["--remote-only"]).output().await.unwrap();
        assert_not_run(
            &unknown,
            &offline,
            "the service could not be asked what it takes",
        );
    }

    let api = serve(
        Router::new()
            .route(CATALOG, get(|| async { Json(catalog()) }))
            .route(
                CALL,
                post(|| async {
                    let error = json!({"code": "INSUFFICIENT_CREDITS", "message": "no credits"});
                    (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(json!({"success": false, "error": error})),
                    )
                }),
            ),
    )
    .await;
    let cli = Cli::new(api);
    let broke = cli.run(&["--remote-only"]).output().await.unwrap();
    assert_not_run(
        &cli,
        &broke,
        "Your account is out of Context Credits for remote checks.",
    );
}

/// What sends a command to the service, a chain, a pipe and a local queue wrapper: declined there, nothing of the
/// line runs here.
#[tokio::test]
async fn remote_only_runs_nothing_here_whatever_the_line_and_the_switch_say() {
    let declined =
        || json_frame(json!({"type": "result", "ran": false, "exit": 75, "refused": "busy"}));
    let why = "the service gave no result (busy)";
    for (line, switch) in [
        (COMMAND, "always"),
        (COMMAND, "force"),
        (COMMAND, "remote"),
        ("printf local-output | cat", ""),
        ("printf local-output; exit 0", ""),
        ("true && printf local-output", ""),
        ("false || printf local-output", "always"),
    ] {
        let (worker_url, _) = scripted_worker(vec![vec![declined()]]).await;
        let (api, calls) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let ran = cli
            .run_command(&["--remote-only", "--tool", "check"], line)
            .env(command_hints::ENV_SWITCH, switch)
            .output()
            .await
            .unwrap();
        assert_not_run(&cli, &ran, why);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{line}");
    }
    let (worker_url, _) = scripted_worker(vec![vec![declined()]]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let (path, notes) = queue_wrapper(&cli);
    let ran = cli
        .run_command(&["--remote-only"], QUEUED)
        .env("PATH", &path)
        .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot")
        .output()
        .await
        .unwrap();
    assert_not_run(&cli, &ran, why);
    assert_eq!(*sent.lock().unwrap(), [CHECK]);
    assert!(!notes.exists(), "its wrapper ran here");
}

/// A plain run gives a slow service a second and a half to say what it takes, then runs here, and the next one does
/// not ask at all for a while. A command that has nowhere else to go asks again and waits longer.
#[tokio::test]
async fn remote_only_asks_a_slow_service_again_and_waits_for_its_answer() {
    let ran = json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5});
    let (worker_url, _) = scripted_worker(vec![vec![
        accepted(),
        output("remote-output"),
        json_frame(ran),
    ]])
    .await;
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let slow = get(move || async move {
        count.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(4)).await;
        Json(catalog())
    });
    let (calls, _) = calls_route(worker_url);
    let cli = Cli::new(serve(calls.route(CATALOG, slow)).await);
    for _ in 0..2 {
        assert_local(&cli.run(&[]).output().await.unwrap());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
    let there = cli.run(&["--remote-only"]).output().await.unwrap();
    assert_eq!(there.status.code(), Some(23), "{there:?}");
    assert_eq!(there.stdout, b"remote-output");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

/// The wait has an end: ten seconds for a service that never says what it takes.
#[tokio::test]
async fn remote_only_does_not_wait_for_ever_for_what_the_service_takes() {
    let never = get(|| async { std::future::pending::<Json<Value>>().await });
    let cli = Cli::new(serve(Router::new().route(CATALOG, never)).await);
    // Well under the API client's own thirty seconds, with room for a busy host to start the process.
    let ran = tokio::time::timeout(
        Duration::from_secs(25),
        cli.run(&["--remote-only"]).output(),
    )
    .await
    .expect("the wait was bounded")
    .unwrap();
    assert_not_run(&cli, &ran, "the service could not be asked what it takes");
}

/// A stand-in that turns a command away ends in a moment. That is no time of the check, or the
/// next run would stay here for being fast.
#[tokio::test]
async fn a_command_that_did_not_get_to_run_here_is_sent_again() {
    for (check, asked) in [
        ("sh -c 'exit 78'", 2),
        ("sh -c 'exit 75'", 2),
        ("sh -c 'exit 126'", 2),
        ("sh -c 'exit 127'", 2),
        ("sh -c 'exit 1'", 1),
    ] {
        let declined =
            || json_frame(json!({"type": "result", "ran": false, "exit": 75, "refused": "busy"}));
        let (worker_url, _) = scripted_worker(vec![vec![declined()], vec![declined()]]).await;
        let (api, sent) = queue_api_taking(worker_url, check).await;
        let cli = Cli::new(api);
        for _ in 0..2 {
            cli.run_command(&[], check).output().await.unwrap();
        }
        assert_eq!(sent.lock().unwrap().len(), asked, "{check}");
    }
}

#[tokio::test]
async fn hosted_run_respects_off_and_remembers_timed_out_and_failed_catalog_reads() {
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let api = serve(Router::new().route(
        CATALOG,
        get(move || async move {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                std::future::pending().await
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }),
    ))
    .await;
    let cli = Cli::new(api);
    let off = cli
        .run(&[])
        .env(command_hints::ENV_SWITCH, "off")
        .output()
        .await
        .unwrap();
    assert_local(&off);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert!(!cli.hints_dir().exists());

    for (index, expected_gets) in [1, 1, 2, 2].into_iter().enumerate() {
        if index == 2 {
            std::fs::File::open(cli.cache_file("remote-checks-catalog-unreachable-"))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(31))
                .unwrap();
        }
        // The catalog is waited for a second and a half at most; a run that
        // waited on the read that never answers would wait for the API
        // client's own thirty seconds, or for ever. The bound sits between
        // the two, with room for a busy host to start the process.
        let output = tokio::time::timeout(Duration::from_secs(20), cli.run(&[]).output())
            .await
            .expect("the catalog wait was bounded")
            .unwrap();
        assert_local(&output);
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(reads.load(Ordering::SeqCst), expected_gets);
    }
}

#[tokio::test]
async fn hosted_run_explains_api_refusals_before_a_stream_opens() {
    for message in [
        "This tool is not available for your account.",
        "Additional check engines are off for this account.",
    ] {
        let api = serve(
            Router::new()
                .route(CATALOG, get(|| async { Json(catalog()) }))
                .route(
                    CALL,
                    post(move || async move {
                        (
                            StatusCode::FORBIDDEN,
                            Json(json!({
                                "success": false, "error": {"code": "FORBIDDEN", "message": message}
                            })),
                        )
                    }),
                ),
        )
        .await;
        let output = Cli::new(api).run(&[]).output().await.unwrap();
        assert_local(&output);
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim(),
            format!("contextstream: running it here instead ({message})")
        );
    }
}

fn assert_local(output: &Output) {
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(output.stdout, b"local-output");
}

// ---- A check queued for a local slot --------------------------------------------------------

/// The check, as the service takes it.
const CHECK: &str = "sh -c 'printf local-output; exit 7'";
/// The same check as typed on a shared machine, where heavy jobs wait for a local slot.
const QUEUED: &str = "queue-slot sh -c 'printf local-output; exit 7'";

/// A `queue-slot` on `PATH` that notes each command it is given, then runs it: the `PATH` to run
/// with, and the file of its notes.
fn queue_wrapper(cli: &Cli) -> (std::ffi::OsString, std::path::PathBuf) {
    wrapper_named(cli, "queue-slot")
}

/// A program called `name` on `PATH` that notes each command it is given, then runs it: the
/// `PATH` to run with, and the file of its notes.
fn wrapper_named(cli: &Cli, name: &str) -> (std::ffi::OsString, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let bin = cli.home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let notes = cli.home.path().join(format!("{name}.log"));
    let wrapper = bin.join(name);
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec \"$@\"\n",
            notes.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    (path, notes)
}

/// An API whose `check` takes [`CHECK`] and answers each call with a stream at `worker_url`: the
/// commands it was sent.
async fn queue_api(worker_url: String) -> (String, Arc<Mutex<Vec<String>>>) {
    queue_api_taking(worker_url, CHECK).await
}

/// [`queue_api`], with the one command its `check` takes given.
async fn queue_api_taking(
    worker_url: String,
    check: &'static str,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let url = serve(
        Router::new()
            .route(
                CATALOG,
                get(move || async move {
                    Json(json!({"success": true, "data": {"tools": [{
                        "name": "check", "description": "Remote checks", "input_schema": {"type": "object"},
                        "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"],
                        "command_hints": {"argument": "command", "patterns": [format!("^{check}$")]}
                    }]}}))
                }),
            )
            .route(
                CALL,
                post(move |Json(body): Json<Value>| async move {
                    let command = body["arguments"]["command"].clone();
                    log.lock()
                        .unwrap()
                        .push(command.as_str().unwrap_or_default().to_string());
                    Json(json!({
                        "call": {"id": CALL_ID},
                        "stream": {
                            "url": worker_url, "token": "one-call", "protocol": "frames/1",
                            "request": {"id": CALL_ID, "repo_key": "test-repo",
                                "command": command, "timeout_s": 60, "wait_s": 5}
                        }
                    }))
                }),
            ),
    )
    .await;
    (url, sent)
}

/// [`queue_api`], with a second tool, `other`, that nobody asks who does not name it. Which tool was asked is kept.
async fn api_of_two_tools(worker_url: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let tool = |name: &str, pattern: String| {
        json!({"name": name, "description": "Remote checks", "input_schema": {"type": "object"},
            "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"],
            "command_hints": {"argument": "command", "patterns": [pattern]}})
    };
    let tools = [
        tool("check", format!("^{CHECK}$")),
        tool("other", "^other ".to_string()),
    ];
    let catalog = json!({"success": true, "data": {"tools": tools}});
    let call = |name: &'static str| {
        let (log, worker_url) = (asked.clone(), worker_url.clone());
        post(move |Json(body): Json<Value>| async move {
            log.lock().unwrap().push(name.to_string());
            Json(json!({
                "call": {"id": CALL_ID},
                "stream": {
                    "url": worker_url, "token": "one-call", "protocol": "frames/1",
                    "request": {"id": CALL_ID, "repo_key": "test-repo",
                        "command": body["arguments"]["command"], "timeout_s": 60, "wait_s": 5}
                }
            }))
        })
    };
    let url = serve(
        Router::new()
            .route(CATALOG, get(move || async move { Json(catalog) }))
            .route(CALL, call("check"))
            .route("/api/v1/mcp/hosted-tools/other/call", call("other")),
    )
    .await;
    (url, asked)
}

#[tokio::test]
async fn a_queued_check_is_sent_without_its_wrapper_and_takes_no_slot_here_when_it_runs_there() {
    // Handed over by the hook, its tool named; and typed by hand, routed by `run`, with the
    // wrapper named among others and beside an entry that names nothing.
    for (options, wrappers) in [
        (&["--tool", "check"][..], "queue-slot"),
        (&[][..], " other-slot,./queue-slot , queue-slot"),
    ] {
        let (worker_url, _) = scripted_worker(vec![vec![
            output("remote-output"),
            json_frame(json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5})),
        ]])
        .await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        let (path, notes) = queue_wrapper(&cli);
        let output = cli
            .run_command(options, QUEUED)
            .env("PATH", &path)
            .env(check_routing::QUEUE_WRAPPERS_ENV, wrappers)
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(23), "{options:?}: {output:?}");
        assert_eq!(output.stdout, b"remote-output", "{options:?}");
        assert_eq!(*sent.lock().unwrap(), [CHECK], "{options:?}");
        assert!(!notes.exists(), "{options:?}: the wrapper ran here");
    }
}

#[tokio::test]
async fn a_run_that_made_something_there_says_that_it_is_not_here() {
    let plain = "[ran remotely: 1.5 s]";
    let there = |what: &str| {
        format!("[ran remotely: 1.5 s; {what} are there, not here: to have them here, put CONTEXTSTREAM_HOSTED_TOOLS=off in front of the command]")
    };
    let (files, report) = ("the files it built", "the files of its report");
    for (typed, exit, last) in [
        ("npm run build", 0, there(files)),
        ("queue-slot npm run build", 0, there(files)),
        ("npm run build", 1, plain.to_string()),
        ("npm test", 0, plain.to_string()),
        ("npm run e2e", 1, there(report)),
        ("npx playwright test", 0, there(report)),
    ] {
        let (worker_url, _) = scripted_worker(vec![vec![
            output("remote-output"),
            json_frame(json!({"type": "result", "ran": true, "exit": exit, "seconds": 1.5})),
        ]])
        .await;
        let (api, _) = queue_api_taking(worker_url, "np[mx] .*").await;
        let cli = Cli::new(api);
        std::fs::write(
            cli.repo.path().join("package.json"),
            r#"{"scripts": {"build": "vite build", "test": "vitest run", "e2e": "playwright test"}}"#,
        )
        .unwrap();
        let (path, _) = queue_wrapper(&cli);
        let ran = cli
            .run_command(&["--tool", "check"], typed)
            .env("PATH", &path)
            .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot")
            .output()
            .await
            .unwrap();
        assert_eq!(ran.status.code(), Some(exit), "{typed}: {ran:?}");
        assert_eq!(ran.stdout, b"remote-output", "{typed}");
        assert_eq!(stderr_lines(&ran).last(), Some(&last), "{typed}");
        // What the hook after the command reads.
        let receipt = std::fs::read(cli.cache_file("remote-run-receipt-")).unwrap();
        let receipt: Value = serde_json::from_slice(&receipt).unwrap();
        assert_eq!(receipt["line"], last, "{typed}");
        assert_eq!(receipt["stays_there"].is_string(), last != plain, "{typed}");
    }

    // Where nothing is to run here, there is no advice to run it here.
    let (worker_url, _) = scripted_worker(vec![vec![json_frame(
        json!({"type": "result", "ran": true, "exit": 0, "seconds": 1.5}),
    )]])
    .await;
    let (api, _) = queue_api_taking(worker_url, "npm .*").await;
    let ran = Cli::new(api)
        .run_command(&["--remote-only"], "npm run build")
        .output()
        .await
        .unwrap();
    let last = "[ran remotely: 1.5 s; the files it built are there, not here]";
    assert_eq!(stderr_lines(&ran).last().map(String::as_str), Some(last));
}

#[tokio::test]
async fn a_queued_check_that_runs_here_runs_as_typed_and_waits_for_its_slot() {
    let declined = json_frame(json!({"type": "result", "ran": false, "exit": 75,
        "refused": "every slot is taken, so it runs in the session"}));
    let (worker_url, _) = scripted_worker(vec![vec![declined]]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let (path, notes) = queue_wrapper(&cli);
    let run = |options: &[&str]| {
        let mut command = cli.run_command(options, QUEUED);
        command
            .env("PATH", &path)
            .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot");
        command
    };
    let slots_taken = || {
        std::fs::read_to_string(&notes)
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == "sh -c printf local-output; exit 7")
            .count()
    };

    // The service, sent the check alone, declines it: the line as typed runs here, in the queue.
    let declined = run(&["--tool", "check"]).output().await.unwrap();
    assert_local(&declined);
    assert_eq!(*sent.lock().unwrap(), [CHECK]);
    assert_eq!(slots_taken(), 1);
    // The receipt the hook after the call reads is the command's as it was handed over.
    let receipt: Value =
        serde_json::from_slice(&std::fs::read(cli.cache_file("remote-run-receipt-")).unwrap())
            .unwrap();
    assert_eq!(receipt["command"], QUEUED);

    // It ran here in a moment, so routing keeps it here: as typed, with no call.
    assert_local(&run(&[]).output().await.unwrap());
    // The switch off, and a tool that is not there: as typed too.
    assert_local(
        &run(&["--tool", "check"])
            .env(command_hints::ENV_SWITCH, "off")
            .output()
            .await
            .unwrap(),
    );
    assert_local(&run(&["--tool", "none"]).output().await.unwrap());
    assert_eq!(slots_taken(), 4);
    assert_eq!(sent.lock().unwrap().len(), 1);
}

/// How many times the wrapper of [`queue_wrapper`] ran [`CHECK`] here.
fn slots_taken(notes: &std::path::Path) -> usize {
    std::fs::read_to_string(notes)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == "sh -c printf local-output; exit 7")
        .count()
}

/// This process's `PATH` without the folders that hold a `queue-slot`: a machine with no such
/// program, or with one the shell knows only as a function or an alias.
fn path_without_a_wrapper() -> std::ffi::OsString {
    std::env::join_paths(
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .filter(|folder| !folder.join("queue-slot").exists()),
    )
    .unwrap()
}

/// The command the editor hook hands a Claude Code `Bash` call of `line` over as, with `path` as
/// the hook's `PATH` and `wrappers`, if any, as its `CONTEXTSTREAM_QUEUE_WRAPPERS`; `None` when it
/// leaves the call as it is.
async fn handed_over(
    cli: &Cli,
    path: &std::ffi::OsStr,
    wrappers: Option<&str>,
    line: &str,
) -> Option<String> {
    let input = json!({
        "hook_event_name": "PreToolUse", "session_id": "queued-check", "tool_use_id": "toolu_queued",
        "cwd": cli.repo.path(), "tool_name": "Bash", "tool_input": {"command": line},
    });
    hook_answers(cli, "pre-tool-use", path, wrappers, &input)
        .await
        .iter()
        .find_map(|answer| {
            answer
                .pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

/// What the editor hook `name` prints for `input`, run as in [`handed_over`].
async fn hook_answers(
    cli: &Cli,
    name: &str,
    path: &std::ffi::OsStr,
    wrappers: Option<&str>,
    input: &Value,
) -> Vec<Value> {
    use tokio::io::AsyncWriteExt;
    let mut hook = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    hook.args(["hook", name, "--contextstream-managed-hook=v1"])
        .current_dir(cli.repo.path())
        .env_clear()
        .env("HOME", cli.home.path())
        .env("PATH", path)
        .env("CONTEXTSTREAM_API_URL", &cli.url)
        .env("CONTEXTSTREAM_API_KEY", KEY)
        .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE)
        .env("CONTEXTSTREAM_REMINDER_ENABLED", "false")
        .env("CONTEXTSTREAM_WATCH", "0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(wrappers) = wrappers {
        hook.env(check_routing::QUEUE_WRAPPERS_ENV, wrappers);
    }
    let mut hook = hook.spawn().unwrap();
    let mut stdin = hook.stdin.take().unwrap();
    stdin.write_all(input.to_string().as_bytes()).await.unwrap();
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(60), hook.wait_with_output())
        .await
        .expect("the hook answered")
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// A `queue-slot` inside a quoted value is part of the value, not a wrapper: what the service is
/// sent is the line as typed, as it was before wrappers were read past.
#[tokio::test]
async fn a_wrapper_word_inside_a_quoted_value_is_sent_as_typed() {
    const QUOTED: &str = r#"FOO="a queue-slot b" sh -c 'printf local-output; exit 7'"#;
    let (worker_url, _) = scripted_worker(vec![vec![
        output("remote-output"),
        json_frame(json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5})),
    ]])
    .await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let (path, notes) = queue_wrapper(&cli);
    let output = cli
        .run_command(&["--tool", "check"], QUOTED)
        .env("PATH", &path)
        .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot")
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(23), "{output:?}");
    assert_eq!(*sent.lock().unwrap(), [QUOTED]);
    assert_eq!(slots_taken(&notes), 0);
}

/// Where `queue-slot` is no program the shell finds on `PATH` (a person's own shell function or
/// alias of that name, or none at all), what it is cannot be told here: the line is read as
/// typed, as it was before wrappers were read past. The hook leaves it to the person's shell, and
/// `run` neither sends it nor ends it with "not run": it runs it here, as the shell would.
#[tokio::test]
async fn a_line_whose_wrapper_is_not_on_path_is_left_to_the_shell_as_before() {
    let declined = json_frame(json!({"type": "result", "ran": false, "exit": 75,
        "refused": "every slot is taken, so it runs in the session"}));
    let (worker_url, _) = scripted_worker(vec![vec![declined]]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let (with_wrapper, _) = queue_wrapper(&cli);
    let without_wrapper = path_without_a_wrapper();
    // The hints the hook reads, as `run` keeps them.
    let fetched = cli
        .run_command(&["--tool", "none"], "true")
        .output()
        .await
        .unwrap();
    assert!(fetched.status.success(), "{fetched:?}");

    // The hook: with a wrapper on its `PATH` the line is handed to `run` as typed; with none,
    // left alone.
    let run = format!(
        "{} run --tool {} -- {}",
        command_hints::shell_quote(env!("CARGO_BIN_EXE_contextstream-mcp")),
        command_hints::shell_quote("check"),
        command_hints::shell_quote(QUEUED)
    );
    assert_eq!(
        handed_over(&cli, &with_wrapper, Some("queue-slot"), QUEUED).await,
        Some(run)
    );
    assert_eq!(
        handed_over(&cli, &without_wrapper, Some("queue-slot"), QUEUED).await,
        None
    );
    // On its `PATH` but not named: left alone too.
    assert_eq!(
        handed_over(&cli, &with_wrapper, Some("other-slot"), QUEUED).await,
        None
    );

    // `run`, routing it itself: the service is not asked, and the shell says the line's word.
    let output = cli
        .run_command(&[], QUEUED)
        .env("PATH", &without_wrapper)
        .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot")
        .output()
        .await
        .unwrap();
    assert!(
        sent.lock().unwrap().is_empty(),
        "{:?}",
        sent.lock().unwrap()
    );
    assert_eq!(output.status.code(), Some(127), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("queue-slot"),
        "{output:?}"
    );
}

/// A program's name is no reason to read past it. Unless `CONTEXTSTREAM_QUEUE_WRAPPERS` names it,
/// `pool-heavy` (a real wrapper's name, used here on purpose), even one on `PATH`, is a program
/// like any other, and a line behind it is handled exactly as before wrappers were read past: no
/// tool takes it as typed, so `run` runs it here and the hook leaves it alone; a tool named by
/// hand is sent it as typed.
#[tokio::test]
async fn with_no_queue_wrapper_named_a_line_behind_one_is_handled_as_before() {
    const POOL: &str = "pool-heavy sh -c 'printf local-output; exit 7'";
    let (worker_url, _) = scripted_worker(vec![vec![
        output("remote-output"),
        json_frame(json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5})),
    ]])
    .await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let (path, notes) = wrapper_named(&cli, "pool-heavy");

    let routed = cli
        .run_command(&[], POOL)
        .env("PATH", &path)
        .output()
        .await
        .unwrap();
    assert_local(&routed);
    assert_eq!(slots_taken(&notes), 1);
    assert!(
        sent.lock().unwrap().is_empty(),
        "{:?}",
        sent.lock().unwrap()
    );
    assert_eq!(handed_over(&cli, &path, None, POOL).await, None);

    let named = cli
        .run_command(&["--tool", "check"], POOL)
        .env("PATH", &path)
        .output()
        .await
        .unwrap();
    assert_eq!(named.status.code(), Some(23), "{named:?}");
    assert_eq!(*sent.lock().unwrap(), [POOL]);
    assert_eq!(slots_taken(&notes), 1);
}

/// The hook and `run` each read `CONTEXTSTREAM_QUEUE_WRAPPERS` from their own environment: the
/// editor's, and the shell's that runs the hook's command. Where the hook names the wrapper and
/// that shell does not, the line handed over is sent as typed, wrapper included, as `run` reads it;
/// declined, it runs here once, as typed, so it still waits for its slot. Nothing runs twice and
/// no wrapper is dropped here.
#[tokio::test]
async fn a_wrapper_the_hook_names_and_runs_shell_does_not_is_sent_and_run_as_typed() {
    let declined = json_frame(json!({"type": "result", "ran": false, "exit": 75,
        "refused": "a command this service does not take"}));
    let (worker_url, _) = scripted_worker(vec![vec![declined]]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let (path, notes) = queue_wrapper(&cli);
    // The hints the hook reads, as `run` keeps them.
    let fetched = cli
        .run_command(&["--tool", "none"], "true")
        .output()
        .await
        .unwrap();
    assert!(fetched.status.success(), "{fetched:?}");
    let run = format!(
        "{} run --tool {} -- {}",
        command_hints::shell_quote(env!("CARGO_BIN_EXE_contextstream-mcp")),
        command_hints::shell_quote("check"),
        command_hints::shell_quote(QUEUED)
    );
    assert_eq!(
        handed_over(&cli, &path, Some("queue-slot"), QUEUED).await,
        Some(run)
    );

    // What the hook's command runs, in a shell without the variable.
    let output = cli
        .run_command(&["--tool", "check"], QUEUED)
        .env("PATH", &path)
        .output()
        .await
        .unwrap();
    assert_local(&output);
    assert_eq!(*sent.lock().unwrap(), [QUEUED]);
    assert_eq!(slots_taken(&notes), 1);
}

/// A line a tool takes as typed is never read past, whatever the list names. With a check's own
/// program named (`cargo`), `cargo test -p api` without its first word is `test -p api`, which is
/// no check: the hook hands the line over as typed, and `run` sends it as typed, with its tool
/// named and routed by itself.
#[tokio::test]
async fn a_check_a_tool_takes_as_typed_is_sent_as_typed_with_its_program_named_a_wrapper() {
    const PLAIN: &str = "cargo test -p api";
    let ran = || {
        vec![
            output("remote-output"),
            json_frame(json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5})),
        ]
    };
    let (worker_url, _) = scripted_worker(vec![ran(), ran()]).await;
    let (api, sent) = queue_api_taking(worker_url, PLAIN).await;
    let cli = Cli::new(api);
    // A `cargo` the shell finds here, as a named wrapper must be to be read past.
    let (path, notes) = wrapper_named(&cli, "cargo");
    // The hints the hook reads, as `run` keeps them.
    let fetched = cli
        .run_command(&["--tool", "none"], "true")
        .output()
        .await
        .unwrap();
    assert!(fetched.status.success(), "{fetched:?}");
    for options in [&["--tool", "check"][..], &[][..]] {
        let output = cli
            .run_command(options, PLAIN)
            .env("PATH", &path)
            .env(check_routing::QUEUE_WRAPPERS_ENV, "cargo")
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(23), "{options:?}: {output:?}");
        assert_eq!(output.stdout, b"remote-output", "{options:?}");
        assert_eq!(sent.lock().unwrap().last().unwrap(), PLAIN, "{options:?}");
    }
    assert_eq!(*sent.lock().unwrap(), [PLAIN, PLAIN]);
    assert!(!notes.exists(), "the check ran here");

    let run = format!(
        "{} run --tool {} -- {}",
        command_hints::shell_quote(env!("CARGO_BIN_EXE_contextstream-mcp")),
        command_hints::shell_quote("check"),
        command_hints::shell_quote(PLAIN)
    );
    assert_eq!(
        handed_over(&cli, &path, Some("cargo"), PLAIN).await,
        Some(run)
    );
}

/// A session is in one checkout and types checks of another (`cd <other> && tsc`). What is known of
/// the session's checkout says nothing about the other's: with its packages installed here and the
/// other's not, the other's check goes to the hosted runner; the other way round it stays here, and
/// the time it took is kept for the checkout and the folder it ran in.
#[tokio::test]
async fn a_check_typed_after_a_cd_is_judged_and_timed_in_the_checkout_it_runs_in() {
    use std::os::unix::fs::PermissionsExt;
    const TYPES: &str = "tsc --noEmit";
    let (worker_url, _) = scripted_worker(vec![]).await;
    let (api, _) = queue_api_taking(worker_url, TYPES).await;
    let cli = Cli::new(api);
    // A `tsc` on `PATH`, so nothing but the packages of a checkout speaks for one place or the other.
    let (path, _) = wrapper_named(&cli, "tsc");
    let tsc = cli.home.path().join("bin").join("tsc");
    std::fs::write(&tsc, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&tsc, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The hints the hook reads, as `run` keeps them.
    let fetched = cli
        .run_command(&["--tool", "none"], "true")
        .output()
        .await
        .unwrap();
    assert!(fetched.status.success(), "{fetched:?}");

    let session = cli.repo.path().canonicalize().unwrap();
    let others = tempfile::tempdir().unwrap();
    let other = others.path().canonicalize().unwrap().join("other app");
    std::fs::create_dir_all(other.join("web")).unwrap();
    std::fs::create_dir(other.join(".git")).unwrap();
    std::fs::create_dir(session.join("node_modules")).unwrap();
    let there = format!("cd '{}/web' && {TYPES} | cat", other.display());
    let sent = format!(
        "cd '{}/web' && {} run --tool {} -- {} | cat",
        other.display(),
        command_hints::shell_quote(env!("CARGO_BIN_EXE_contextstream-mcp")),
        command_hints::shell_quote("check"),
        command_hints::shell_quote(TYPES)
    );
    let handed = |line: String| {
        let (cli, path) = (&cli, &path);
        async move { handed_over(cli, path, None, &line).await }
    };

    // Installed in the session's checkout alone.
    assert_eq!(handed(TYPES.to_string()).await, None);
    assert_eq!(handed(there.clone()).await, Some(sent.clone()));
    // Back in the session's folder, the check is the session's again.
    let both = format!("({there}); {TYPES} | cat");
    assert_eq!(handed(both).await, Some(format!("({sent}); {TYPES} | cat")));
    assert!(!cli.hints_dir().join("check-times.json").exists());

    // Installed in the other checkout alone.
    std::fs::remove_dir(session.join("node_modules")).unwrap();
    std::fs::create_dir(other.join("node_modules")).unwrap();
    assert!(handed(TYPES.to_string()).await.is_some());
    assert_eq!(handed(there.clone()).await, None);
    let ended = json!({
        "hook_event_name": "PostToolUse", "session_id": "queued-check", "tool_use_id": "toolu_queued",
        "cwd": session, "tool_name": "Bash", "tool_input": {"command": there},
        "tool_response": {"stdout": "", "exit_code": 0},
    });
    hook_answers(&cli, "git-bash-observed", &path, None, &ended).await;
    let times: Value = serde_json::from_slice(
        &std::fs::read(cli.hints_dir().join("check-times.json")).expect("a time was kept"),
    )
    .unwrap();
    let checkouts = times["checkouts"].as_object().unwrap();
    let (checkout, repository) = (
        other.display().to_string(),
        other.join(".git").display().to_string(),
    );
    assert_eq!(
        checkouts.keys().collect::<Vec<_>>(),
        [&checkout, &repository],
        "{times}"
    );
    for kept_for in [checkout, repository] {
        let line = format!("cd web && {TYPES}");
        assert!(checkouts[&kept_for][&line]["here_ms"].is_u64(), "{times}");
    }
}

/// The check of [`a_check_whose_program_is_named_a_wrapper_is_kept_here_as_with_nothing_named`]
/// and [`a_declined_check_whose_program_is_named_a_wrapper_runs_here_as_typed`].
const CLIPPY: &str = "cargo clippy --workspace";

/// A CLI whose API's `check` takes [`CLIPPY`] and declines it each time, with its hints fetched,
/// and a `cargo` here that notes what it is given and ends as the check does here: the CLI, the
/// commands sent, the `PATH` to run with, and the file of the notes.
async fn clippy_declined_and_cargo_here() -> (
    Cli,
    Arc<Mutex<Vec<String>>>,
    std::ffi::OsString,
    std::path::PathBuf,
) {
    use std::os::unix::fs::PermissionsExt;
    let declined = || {
        vec![json_frame(
            json!({"type": "result", "ran": false, "exit": 75,
            "refused": "every slot is taken, so it runs in the session"}),
        )]
    };
    let (worker_url, _) = scripted_worker(vec![declined(), declined()]).await;
    let (api, sent) = queue_api_taking(worker_url, CLIPPY).await;
    let cli = Cli::new(api);
    let (path, notes) = wrapper_named(&cli, "cargo");
    let cargo = cli.home.path().join("bin").join("cargo");
    std::fs::write(
        &cargo,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf local-output\nexit 7\n",
            notes.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        std::env::split_paths(&path).all(|folder| !folder.join("clippy").exists()),
        "a `clippy` program on PATH would hide what this tests"
    );
    // The hints the hook reads, as `run` keeps them.
    let fetched = cli
        .run_command(&["--tool", "none"], "true")
        .output()
        .await
        .unwrap();
    assert!(fetched.status.success(), "{fetched:?}");
    (cli, sent, path, notes)
}

/// How many times the `cargo` of [`clippy_declined_and_cargo_here`] ran [`CLIPPY`] here.
fn clippy_ran_here(notes: &std::path::Path) -> usize {
    std::fs::read_to_string(notes)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == "clippy --workspace")
        .count()
}

/// A line a tool takes as typed is never read past where it is routed either. With a check's own
/// program named (`cargo`), `cargo clippy --workspace` is not a `clippy` program behind a wrapper,
/// which is not installed here and so goes to the hosted runner whatever is known: one that ran
/// here in a moment is kept here, as with nothing named.
#[tokio::test]
async fn a_check_whose_program_is_named_a_wrapper_is_kept_here_as_with_nothing_named() {
    let (cli, _, path, notes) = clippy_declined_and_cargo_here().await;
    // With nothing named it runs here (declined there, or kept here), in a moment, and is timed.
    let first = cli
        .run_command(&[], CLIPPY)
        .env("PATH", &path)
        .output()
        .await
        .unwrap();
    assert_local(&first);
    assert_eq!(clippy_ran_here(&notes), 1);
    // So the hook keeps it here, with nothing named and with its program named.
    assert_eq!(handed_over(&cli, &path, None, CLIPPY).await, None);
    assert_eq!(
        handed_over(&cli, &path, Some("cargo"), CLIPPY).await,
        None,
        "routed as a `clippy` program that is not installed here"
    );
}

/// A line a tool takes as typed is never read past where it falls back here either. With a
/// check's own program named (`cargo`), `cargo clippy --workspace` handed to its tool (as the hook
/// hands it over) and declined runs here as typed, instead of ending unrun because no `clippy`
/// program is installed here.
#[tokio::test]
async fn a_declined_check_whose_program_is_named_a_wrapper_runs_here_as_typed() {
    let (cli, sent, path, notes) = clippy_declined_and_cargo_here().await;
    let declined = cli
        .run_command(&["--tool", "check"], CLIPPY)
        .env("PATH", &path)
        .env(check_routing::QUEUE_WRAPPERS_ENV, "cargo")
        .output()
        .await
        .unwrap();
    assert_local(&declined);
    assert_eq!(clippy_ran_here(&notes), 1);
    assert_eq!(*sent.lock().unwrap(), [CLIPPY]);
}

/// A program that is never a queue wrapper (`sudo`, `doas`, `xargs`) is not read past when the
/// list names it: an entry that names one is ignored, so a line behind it is handled as with
/// nothing named. The hook leaves it alone; `run` runs it here as typed, and sends a tool named by
/// hand the line as typed. The wrapper named beside it is read past as before.
#[tokio::test]
async fn a_program_that_is_no_queue_wrapper_is_not_read_past_when_the_list_names_it() {
    for name in ["sudo", "doas", "xargs"] {
        let line = format!("{name} {CHECK}");
        let named = format!("{name}, queue-slot");
        let ran = || {
            vec![
                output("remote-output"),
                json_frame(json!({"type": "result", "ran": true, "exit": 23, "seconds": 1.5})),
            ]
        };
        let (worker_url, _) = scripted_worker(vec![ran(), ran()]).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        // A program of that name on `PATH`, which notes what it is given and runs it.
        let (_, notes) = wrapper_named(&cli, name);
        let (path, slot_notes) = queue_wrapper(&cli);
        // The hints the hook reads, as `run` keeps them.
        let fetched = cli
            .run_command(&["--tool", "none"], "true")
            .output()
            .await
            .unwrap();
        assert!(fetched.status.success(), "{fetched:?}");
        let run = |options: &[&str], line: &str| {
            let mut command = cli.run_command(options, line);
            command
                .env("PATH", &path)
                .env(check_routing::QUEUE_WRAPPERS_ENV, &named);
            command
        };

        // The hook: the line is no check, and the one behind the wrapper still is.
        assert_eq!(
            handed_over(&cli, &path, Some(&named), &line).await,
            None,
            "{name}"
        );
        assert_eq!(
            handed_over(&cli, &path, Some(&named), QUEUED).await,
            Some(format!(
                "{} run --tool {} -- {}",
                command_hints::shell_quote(env!("CARGO_BIN_EXE_contextstream-mcp")),
                command_hints::shell_quote("check"),
                command_hints::shell_quote(QUEUED)
            )),
            "{name}"
        );

        // `run`, routing it itself: no tool takes the line, so it runs here, as typed.
        assert_local(&run(&[], &line).output().await.unwrap());
        assert_eq!(slots_taken(&notes), 1, "{name}");
        assert!(
            sent.lock().unwrap().is_empty(),
            "{name}: {:?}",
            sent.lock().unwrap()
        );

        // A tool named by hand is sent the line as typed, and the queued check without its wrapper.
        let by_hand = run(&["--tool", "check"], &line).output().await.unwrap();
        assert_eq!(by_hand.status.code(), Some(23), "{name}: {by_hand:?}");
        let queued = run(&["--tool", "check"], QUEUED).output().await.unwrap();
        assert_eq!(queued.status.code(), Some(23), "{name}: {queued:?}");
        assert_eq!(*sent.lock().unwrap(), [line.as_str(), CHECK], "{name}");
        assert_eq!(slots_taken(&notes), 1, "{name}");
        assert_eq!(slots_taken(&slot_notes), 0, "{name}");
    }
}

/// Every way a hosted run falls back to this machine runs the line as typed, so it waits for its
/// slot, and runs it once; a run that broke after its output does not run here at all.
#[tokio::test]
async fn a_queued_check_that_falls_back_here_waits_for_its_slot_and_runs_once() {
    // Out of credits.
    let api = serve(
        Router::new()
            .route(
                CATALOG,
                get(|| async {
                    Json(json!({"success": true, "data": {"tools": [{
                        "name": "check", "description": "Remote checks", "input_schema": {"type": "object"},
                        "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"],
                        "command_hints": {"argument": "command", "patterns": [format!("^{CHECK}$")]}
                    }]}}))
                }),
            )
            .route(
                CALL,
                post(|| async {
                    (
                        StatusCode::PAYMENT_REQUIRED,
                        Json(json!({"error": {"code": "INSUFFICIENT_CREDITS"}})),
                    )
                }),
            ),
    )
    .await;
    let cli = Cli::new(api);
    let (path, notes) = queue_wrapper(&cli);
    let no_credits = cli
        .run_command(&["--tool", "check"], QUEUED)
        .env("PATH", &path)
        .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot")
        .output()
        .await
        .unwrap();
    assert_local(&no_credits);
    assert_eq!(slots_taken(&notes), 1, "out of credits");

    // The stream: cut before any output; the host's own failure, after its output; a refusal
    // after its output; cut after its output, which is not run here.
    let host_fault = json!({"type": "result", "ran": true, "exit": 1, "environment": {
        "refused_code": "host_oom", "detail": "the host ran out of memory during the run"}});
    let refused =
        json!({"type": "result", "ran": false, "exit": 75, "refused_code": "run_wrote_tree"});
    for (script, status, stdout, slots) in [
        (vec![accepted(), Act::Cut], 7, "local-output", 1),
        (
            vec![accepted(), output("remote-output"), json_frame(host_fault)],
            7,
            "remote-outputlocal-output",
            1,
        ),
        (
            vec![accepted(), output("remote-output"), json_frame(refused)],
            7,
            "remote-outputlocal-output",
            1,
        ),
        (
            vec![accepted(), output("remote-output"), Act::Cut],
            1,
            "remote-output",
            0,
        ),
    ] {
        let (worker_url, _) = scripted_worker(vec![script]).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        let (path, notes) = queue_wrapper(&cli);
        let ran = cli
            .run_command(&["--tool", "check"], QUEUED)
            .env("PATH", &path)
            .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot")
            .output()
            .await
            .unwrap();
        assert_eq!(ran.status.code(), Some(status), "{ran:?}");
        assert_eq!(String::from_utf8_lossy(&ran.stdout), stdout, "{ran:?}");
        assert_eq!(*sent.lock().unwrap(), [CHECK]);
        assert_eq!(slots_taken(&notes), slots, "{ran:?}");
    }
}

/// A pass the host calls its own fault, because a test it skipped printed that a variable is not set: with that
/// variable not set here either the pass stands; with it set here the skipped test may run, so the command runs here.
#[tokio::test]
async fn a_pass_stands_unless_the_variable_it_names_is_set_here() {
    const NAME: &str = "CONTEXTSTREAM_TEST_LARGE_FIXTURE";
    for (set, status, stdout) in [
        (false, 0, "remote-output"),
        (true, 7, "remote-outputlocal-output"),
    ] {
        let pass = json!({"type": "result", "ran": true, "exit": 0, "seconds": 383.3, "environment": {
            "refused_code": "env_var_needed", "refused_class": "repo",
            "detail": format!("the run reads {NAME}, which the session sets and the host doesn't")}});
        let (worker_url, _) = scripted_worker(vec![vec![
            accepted(),
            output("remote-output"),
            json_frame(pass),
        ]])
        .await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        let (path, _) = queue_wrapper(&cli);
        let mut command = cli.run_command(&["--tool", "check"], QUEUED);
        command
            .env("PATH", &path)
            .env(check_routing::QUEUE_WRAPPERS_ENV, "queue-slot");
        if set {
            command.env(NAME, "1");
        }
        let ran = command.output().await.unwrap();
        assert_eq!(ran.status.code(), Some(status), "{ran:?}");
        assert_eq!(String::from_utf8_lossy(&ran.stdout), stdout, "{ran:?}");
        assert_eq!(*sent.lock().unwrap(), [CHECK]);
        let said = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(said.contains("[ran remotely: 383.3 s]"), !set, "{said}");
        assert_eq!(said.contains("the host's fault"), set, "{said}");
    }
}

/// What a scripted worker sends for a run that its host does not stand by, for a reason of `class` and `code`.
fn doubted(class: &str, code: &str) -> Vec<Act> {
    let environment = json!({"refused_class": class, "refused_code": code, "stage": "after the run",
        "detail": "the run needs a service at localhost:5432"});
    let result = json!({"type": "result", "ran": true, "exit": 1, "seconds": 40.0, "environment": environment});
    vec![accepted(), output("remote-output"), json_frame(result)]
}

/// What a scripted worker sends for a run that counts, and passes.
fn counts() -> Vec<Act> {
    vec![
        accepted(),
        output("remote-output"),
        json_frame(json!({"type": "result", "ran": true, "exit": 0, "seconds": 40.0})),
    ]
}

/// Change what is remembered of each check that ran.
fn change_times(cli: &Cli, change: impl Fn(&mut Value)) {
    let path = cli.hints_dir().join("check-times.json");
    let mut times: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for checkout in times["checkouts"].as_object_mut().unwrap().values_mut() {
        checkout
            .as_object_mut()
            .unwrap()
            .values_mut()
            .for_each(&change);
    }
    std::fs::write(&path, times.to_string()).unwrap();
}

/// [`CHECK`] is over in a moment, so it would stay here for that alone. As if it had taken minutes.
fn slow_here(times: &mut Value) {
    if times["here_ms"].is_u64() {
        times["here_ms"] = json!(200_000);
    }
}

const SHOWN_BOTH: &str = "remote-outputlocal-output";
const HERE_INSTEAD: &str = "contextstream: running it here instead (the remote run's output above doesn't count: the host's fault, not your change: the run needs a service at localhost:5432)";
const FOR_A_DAY: &str = "; for the next day it runs here right away";

/// A run there that its host does not stand by was made again at every call, to be dropped again: a suite that needs a
/// service of this machine ran twice each time. Its command runs here right away for a day, and then it is asked again.
#[tokio::test]
async fn a_run_that_did_not_count_is_not_made_again_for_a_day() {
    for (class, code) in [
        ("repo", "service_needed"),
        ("session", "session_path"),
        ("transient", "network_failed"),
    ] {
        let (worker_url, _) =
            scripted_worker(vec![doubted(class, code), doubted(class, code)]).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        let path = std::env::var_os("PATH").unwrap();
        let first = cli.run_command(&[], CHECK).output().await.unwrap();
        assert_eq!(first.status.code(), Some(7), "{code}: {first:?}");
        assert_eq!(String::from_utf8_lossy(&first.stdout), SHOWN_BOTH, "{code}");
        assert!(
            stderr_lines(&first).contains(&format!("{HERE_INSTEAD}{FOR_A_DAY}")),
            "{code}: {first:?}"
        );
        // What the hook after the command tells the agent.
        let receipt = std::fs::read(cli.cache_file("remote-run-receipt-")).unwrap();
        let receipt: Value = serde_json::from_slice(&receipt).unwrap();
        assert_eq!(receipt["kept_here"], true, "{code}: {receipt}");

        // It takes minutes here, and still nothing is sent, by `run` or by the hook, and nothing said of it.
        change_times(&cli, slow_here);
        let second = cli.run_command(&[], CHECK).output().await.unwrap();
        assert_local(&second);
        assert_eq!(stderr_lines(&second), [""; 0], "{code}");
        change_times(&cli, slow_here);
        assert_eq!(handed_over(&cli, &path, None, CHECK).await, None, "{code}");
        assert_eq!(sent.lock().unwrap().len(), 1, "{code}");

        // A day later.
        change_times(&cli, |times| {
            let refused_at = times["refused_at"].as_u64().unwrap();
            times["refused_at"] = json!(refused_at - 25 * 3600);
        });
        assert!(
            handed_over(&cli, &path, None, CHECK).await.is_some(),
            "{code}"
        );
        let third = cli.run_command(&[], CHECK).output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&third.stdout), SHOWN_BOTH, "{code}");
        assert_eq!(sent.lock().unwrap().len(), 2, "{code}");
    }
}

/// The host's own trouble is over the next time, and a command whose runs there count may have made a slip: both are
/// sent once more. The second run in a row that does not count is no slip.
#[tokio::test]
async fn a_run_that_did_not_count_for_now_is_made_once_more() {
    // A letter for each call: a run that counts, the host's own trouble, a run that needs what the host lacks. Whether
    // the command stays here after the last one; it never does before.
    for (calls, kept) in [
        ("tt", false),
        ("cnn", true),
        ("cncn", false),
        ("cntn", true),
    ] {
        let scripts = calls.chars().map(|call| match call {
            't' => doubted("host", "host_resources"),
            'n' => doubted("repo", "service_needed"),
            _ => counts(),
        });
        let (worker_url, _) = scripted_worker(scripts.collect()).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        for (at, call) in calls.chars().enumerate() {
            let ran = cli.run_command(&[], CHECK).output().await.unwrap();
            assert_eq!(sent.lock().unwrap().len(), at + 1, "{calls}: {ran:?}");
            let shown = if call == 'c' {
                "remote-output"
            } else {
                SHOWN_BOTH
            };
            assert_eq!(String::from_utf8_lossy(&ran.stdout), shown, "{calls}, {at}");
            let said = stderr_lines(&ran).join("\n");
            let last = at + 1 == calls.len();
            assert_eq!(
                said.contains(FOR_A_DAY),
                last && kept,
                "{calls}, {at}: {said}"
            );
            let receipt = std::fs::read(cli.cache_file("remote-run-receipt-")).unwrap();
            let receipt: Value = serde_json::from_slice(&receipt).unwrap();
            assert_eq!(
                receipt["kept_here"] == true,
                last && kept,
                "{calls}, {at}: {receipt}"
            );
            change_times(&cli, slow_here);
        }
        let path = std::env::var_os("PATH").unwrap();
        let handed = handed_over(&cli, &path, None, CHECK).await;
        assert_eq!(handed.is_none(), kept, "{calls}: {handed:?}");
    }
}

/// Whoever names the tool has chosen the place: a command that is fast here goes there all the same.
#[tokio::test]
async fn a_command_that_names_its_tool_goes_there_though_it_is_fast_here() {
    let scripts = vec![doubted("host", "host_resources"), counts()];
    let (worker_url, _) = scripted_worker(scripts).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let timed = cli.run_command(&[], CHECK).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&timed.stdout), SHOWN_BOTH);
    assert_local(&cli.run_command(&[], CHECK).output().await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 1);
    let mut named = cli.run_command(&["--tool", "check"], CHECK);
    let named = named.output().await.unwrap();
    assert_eq!(named.stdout, b"remote-output", "{named:?}");
    assert_eq!(sent.lock().unwrap().len(), 2);
}

/// An agent works in a new worktree for each task. What the service could not do for the command in one checkout of the
/// repository, it cannot do in the others; `-v` says where that was. Another repository knows nothing of it.
#[tokio::test]
async fn a_run_that_did_not_count_counts_for_the_repositorys_other_checkouts() {
    let needs = || doubted("repo", "service_needed");
    let (worker_url, _) = scripted_worker(vec![needs(), needs()]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let git = |folder: &std::path::Path, args: &[&str]| {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=test", "-c", "user.email=test@example.test"])
            .args(args)
            .current_dir(folder)
            .env("HOME", cli.home.path());
        assert!(git.status().unwrap().success(), "{args:?}");
    };
    let others = tempfile::tempdir().unwrap();
    let (worktree, stranger) = (
        others.path().join("worktree"),
        others.path().join("stranger"),
    );
    git(
        cli.repo.path(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            worktree.to_str().unwrap(),
        ],
    );
    std::fs::create_dir(&stranger).unwrap();
    git(&stranger, &["init", "-q"]);
    git(
        &stranger,
        &["commit", "--allow-empty", "--no-gpg-sign", "-qm", "initial"],
    );

    let run_in = |folder: &std::path::Path| {
        let mut run = cli.run_command(&["-v"], CHECK);
        run.current_dir(folder);
        run
    };
    let first = run_in(cli.repo.path()).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&first.stdout), SHOWN_BOTH);
    let there = run_in(&worktree).output().await.unwrap();
    assert_local(&there);
    assert_eq!(
        stderr_lines(&there),
        ["contextstream: running it here: in one of the repository's checkouts, its run on the service did not count within the last day"]
    );
    assert_eq!(sent.lock().unwrap().len(), 1);
    let elsewhere = run_in(&stranger).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&elsewhere.stdout), SHOWN_BOTH);
    assert_eq!(sent.lock().unwrap().len(), 2);

    // The worktree of a task is removed after it. What it learned stays for the next one.
    let task = |name: &str| {
        let folder = others.path().join(name);
        let path = folder.to_str().unwrap();
        git(
            cli.repo.path(),
            &["worktree", "add", "-q", "--detach", path],
        );
        folder
    };
    let (worker_url, _) = scripted_worker(vec![needs()]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli_of_tasks = Cli::new(api);
    let run_in = |folder: &std::path::Path| {
        let mut run = cli_of_tasks.run_command(&["-v"], CHECK);
        run.current_dir(folder);
        run
    };
    let first = task("first-task");
    let ran = run_in(&first).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout), SHOWN_BOTH);
    git(
        cli.repo.path(),
        &["worktree", "remove", "--force", first.to_str().unwrap()],
    );
    assert!(!first.exists());
    assert_local(&run_in(&task("second-task")).output().await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Turned away without a run, it may be so for a file that one checkout alone has: the others ask for themselves.
    let refused = json!({"type": "result", "ran": false, "exit": 75, "refused_class": "repo",
        "refused_code": "dependency_not_locked", "refused": "the lock file is behind its manifest"});
    let (worker_url, _) = scripted_worker(vec![vec![json_frame(refused)], counts()]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli_of_a_refusal = Cli::new(api);
    let run_in = |folder: &std::path::Path| {
        let mut run = cli_of_a_refusal.run_command(&[], CHECK);
        run.current_dir(folder);
        run
    };
    let (third, fourth) = (task("third-task"), task("fourth-task"));
    let ran = run_in(&third).output().await.unwrap();
    assert_local(&ran);
    assert!(
        String::from_utf8_lossy(&ran.stderr).contains(FOR_A_DAY),
        "{ran:?}"
    );
    change_times(&cli_of_a_refusal, slow_here);
    assert_local(&run_in(&third).output().await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 1);
    change_times(&cli_of_a_refusal, slow_here);
    let ran = run_in(&fourth).output().await.unwrap();
    assert_eq!(ran.stdout, b"remote-output", "{ran:?}");
    assert_eq!(sent.lock().unwrap().len(), 2);
}

/// The account's `check` cannot do the command, and another tool may. Whoever names that one asks it all the same, and
/// what it says is its own word: a call that names no tool goes to `check` and to nobody else.
#[tokio::test]
async fn a_run_that_did_not_count_keeps_the_command_from_its_own_tool_alone() {
    const CHECK_NAMED: &[&str] = &["--tool", "check"];
    const OTHER: &[&str] = &["--tool", "other"];
    const OTHER_THERE: &[&str] = &["--tool", "other", "--remote-only"];
    let needs = || doubted("repo", "service_needed");
    // Each call: its options, what is shown, the tool that is asked, and whether the command is to stay here for a day.
    type Call = (
        &'static [&'static str],
        &'static str,
        Option<&'static str>,
        bool,
    );
    let first: Vec<Call> = vec![
        (&[], SHOWN_BOTH, Some("check"), true),
        (OTHER, "remote-output", Some("other"), false),
        (&[], "local-output", None, false),
        (CHECK_NAMED, "local-output", None, false),
        (OTHER, SHOWN_BOTH, Some("other"), false),
        (OTHER, SHOWN_BOTH, Some("other"), false),
        (CHECK_NAMED, "local-output", None, false),
    ];
    let second: Vec<Call> = vec![
        (OTHER, SHOWN_BOTH, Some("other"), false),
        (&[], "remote-output", Some("check"), false),
    ];
    let third: Vec<Call> = vec![
        (OTHER_THERE, "remote-output", Some("other"), false),
        (&[], "remote-output", Some("check"), false),
    ];
    for (calls, scripts) in [
        (first, vec![needs(), counts(), needs(), needs()]),
        (second, vec![needs(), counts()]),
        (third, vec![needs(), counts()]),
    ] {
        let (worker_url, _) = scripted_worker(scripts).await;
        let (api, asked) = api_of_two_tools(worker_url).await;
        let cli = Cli::new(api);
        let mut expected = Vec::new();
        for (at, (options, shown, tool, for_a_day)) in calls.into_iter().enumerate() {
            // (The first call may leave nothing to go by.)
            if cli.hints_dir().join("check-times.json").exists() {
                change_times(&cli, slow_here);
            }
            let ran = cli.run_command(options, CHECK).output().await.unwrap();
            assert_eq!(String::from_utf8_lossy(&ran.stdout), shown, "{at}: {ran:?}");
            expected.extend(tool.map(str::to_string));
            assert_eq!(*asked.lock().unwrap(), expected, "{at}");
            let said = String::from_utf8_lossy(&ran.stderr);
            assert_eq!(said.contains(FOR_A_DAY), for_a_day, "{at}: {said}");
        }
    }
}

/// A folder with a blank in its name, and one that only the shell can name: `run` said that the line stays here for a
/// day, and sent it again each time, for it took `cd` for a program that is not here.
#[tokio::test]
async fn a_run_that_did_not_count_is_remembered_whatever_folder_the_line_changes_to() {
    for folder in ["'my app'", "\"$PWD/my app\""] {
        let needs = || doubted("repo", "service_needed");
        let (worker_url, _) = scripted_worker(vec![needs(), needs()]).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        std::fs::create_dir(cli.repo.path().join("my app")).unwrap();
        let line = format!("cd {folder} && {CHECK}");
        let run = || cli.run_command(&["--tool", "check"], &line).output();
        let first = run().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&first.stdout), SHOWN_BOTH, "{line}");
        assert!(
            String::from_utf8_lossy(&first.stderr).contains(FOR_A_DAY),
            "{line}: {first:?}"
        );
        change_times(&cli, slow_here);
        assert_local(&run().await.unwrap());
        assert_eq!(sent.lock().unwrap().len(), 1, "{line}");
        // Where the folder can be read, it is the check as typed in that folder.
        if folder.starts_with('\'') {
            let mut inside = cli.run_command(&[], CHECK);
            inside.current_dir(cli.repo.path().join("my app"));
            assert_local(&inside.output().await.unwrap());
            assert_eq!(sent.lock().unwrap().len(), 1, "{line}");
        }
    }
}

/// Folders whose names differ in one character that a line cannot hold as it is: what a run in one of them came to kept
/// the others' checks here for a day.
#[tokio::test]
async fn what_a_run_in_one_folder_came_to_is_not_its_neighbours() {
    let folders = ["app ui", "app&ui", "app?ui", "app%20ui"];
    let needs = folders.map(|_| doubted("repo", "service_needed"));
    let (worker_url, _) = scripted_worker(needs.to_vec()).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    for (before, folder) in folders.iter().enumerate() {
        std::fs::create_dir(cli.repo.path().join(folder)).unwrap();
        let line = format!("cd '{folder}' && {CHECK}");
        let first = cli.run_command(&["--tool", "check"], &line).output();
        let first = first.await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), before + 1, "{line}: {first:?}");
        change_times(&cli, slow_here);
        // The same check typed in the folder itself is known there, and there alone.
        let mut inside = cli.run_command(&["--tool", "check"], CHECK);
        inside.current_dir(cli.repo.path().join(folder));
        assert_local(&inside.output().await.unwrap());
        assert_eq!(sent.lock().unwrap().len(), before + 1, "{line}");
    }
}

/// What `run` says of the next call is what that call does, however the line begins. It said that a line stays here for a
/// day, and sent it again each time, where the line began with a word of the shell's own (`export`, `set`, `.`).
#[tokio::test]
async fn what_run_says_of_the_next_call_is_what_it_does() {
    use std::os::unix::fs::PermissionsExt;
    for (line, stays_here) in [
        ("RUN", true),
        ("export X=1 && RUN", true),
        ("set -e; RUN", true),
        (". ./env && RUN", true),
        ("X=1; RUN", true),
        ("time RUN", true),
        ("(RUN)", true),
        ("cd ~/app && ./suite", true),
        ("cd $HOME/app && ./suite", true),
        // A formatter always runs here, but its tool is asked where it is named.
        ("prettier --check .", true),
        // It cannot run here, or not to its end.
        ("./suite", false),
        ("RUN && no-such-program-for-this-test", false),
    ] {
        let line = line.replace("RUN", CHECK);
        let needs = || doubted("repo", "service_needed");
        let (worker_url, _) = scripted_worker(vec![needs(), needs()]).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        let (app, bin) = (cli.home.path().join("app"), cli.home.path().join("bin"));
        for (folder, program) in [(&app, "suite"), (&bin, "prettier")] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join(program), format!("#!/bin/sh\n{CHECK}\n")).unwrap();
            let may_run = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(folder.join(program), may_run).unwrap();
        }
        std::fs::write(cli.repo.path().join("env"), "").unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths([bin].into_iter().chain(std::env::split_paths(&path)));
        let run = || {
            let mut run = cli.run_command(&["--tool", "check"], &line);
            run.env("PATH", path.as_ref().unwrap()).output()
        };
        let first = run().await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1, "{line}: {first:?}");
        let said = String::from_utf8_lossy(&first.stderr).contains(FOR_A_DAY);
        assert_eq!(said, stays_here, "{line}: {first:?}");
        if cli.hints_dir().join("check-times.json").exists() {
            change_times(&cli, slow_here);
        }
        let next = run().await.unwrap();
        let calls = if said { 1 } else { 2 };
        assert_eq!(sent.lock().unwrap().len(), calls, "{line}: {next:?}");
        if said {
            assert_local(&next);
        }
    }
}

/// What the service could not do keeps a command here only where this machine can run it: with a program missing, the
/// next call would end with the shell's 127, which reads as a broken build.
#[tokio::test]
async fn a_command_that_lacks_a_program_here_is_never_kept_here() {
    let refused = json!({"type": "result", "ran": false, "exit": 2, "host": "gateway",
        "refused": "this gateway does not run that command",
        "refused_code": "command_not_run", "refused_class": "host"});
    // The one that is missing may stand behind another that is here.
    let first_missing = "true && no-such-program-for-this-test";
    let later_missing = "sh -c true && no-such-program-for-this-test";
    for (first, status, line) in [first_missing, later_missing].iter().flat_map(|line| {
        [
            (doubted("repo", "service_needed"), 1, *line),
            (vec![json_frame(refused.clone())], 78, *line),
        ]
    }) {
        let (worker_url, _) = scripted_worker(vec![first, counts()]).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        let there = cli
            .run_command(&["--tool", "check", "--remote-only"], line)
            .output()
            .await
            .unwrap();
        assert_eq!(there.status.code(), Some(status), "{there:?}");
        let mut next = cli.run_command(&["--tool", "check"], line);
        let next = next.output().await.unwrap();
        assert_eq!(next.stdout, b"remote-output", "{next:?}");
        assert_eq!(sent.lock().unwrap().len(), 2);
    }
}

/// The packages of a repository have the same words for tests of their own. The one that needs a service of this machine
/// stays here, and the others are sent as before, whichever way the folder is named.
#[tokio::test]
async fn a_run_that_did_not_count_says_nothing_of_the_same_words_in_another_package() {
    let needs = doubted("repo", "service_needed");
    let (worker_url, _) = scripted_worker(vec![needs, counts(), counts()]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let path = std::env::var_os("PATH").unwrap();
    let folder = |name: &str| cli.repo.path().join("packages").join(name);
    for name in ["db", "ui"] {
        std::fs::create_dir_all(folder(name)).unwrap();
    }
    let run_in = |name: &str| {
        let mut run = cli.run_command(&[], CHECK);
        run.current_dir(folder(name));
        run
    };
    let db = run_in("db").output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&db.stdout), SHOWN_BOTH);
    assert!(
        stderr_lines(&db).contains(&format!("{HERE_INSTEAD}{FOR_A_DAY}")),
        "{db:?}"
    );
    for round in 1..=2 {
        change_times(&cli, slow_here);
        let ui = run_in("ui").output().await.unwrap();
        assert_eq!(ui.stdout, b"remote-output", "{round}: {ui:?}");
        assert_local(&run_in("db").output().await.unwrap());
        assert_eq!(sent.lock().unwrap().len(), 1 + round);
    }
    // The hook knows them apart by the folder that the line changes to.
    change_times(&cli, slow_here);
    for (name, stays) in [("db", true), ("ui", false)] {
        let line = format!("cd packages/{name} && {CHECK}");
        let handed = handed_over(&cli, &path, None, &line).await;
        assert_eq!(handed.is_none(), stays, "{line}: {handed:?}");
    }
}

/// `--remote-only` asks whatever is known, and what it learns counts for the next call without it. Where every check is
/// sent whatever is known of it, nobody says that the next one is not.
#[tokio::test]
async fn a_run_that_did_not_count_changes_nothing_for_whoever_wants_it_there() {
    let needs = || doubted("repo", "service_needed");
    let (worker_url, _) = scripted_worker(vec![needs(), needs()]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    for call in 1..=2 {
        let there = cli
            .run_command(&["--remote-only"], CHECK)
            .output()
            .await
            .unwrap();
        assert_eq!(there.status.code(), Some(1), "{there:?}");
        assert_eq!(there.stdout, b"remote-output");
        assert_eq!(sent.lock().unwrap().len(), call);
    }
    // Neither does whoever names the tool, as the hook does, ask for more than that one: `run` said that the command
    // stays here, and it does, however it is typed.
    for options in [&[][..], &["--tool", "check"][..]] {
        assert_local(&cli.run_command(options, CHECK).output().await.unwrap());
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    // A refusal about the command itself, without a run, says the same of the next call.
    let refused = json!({"type": "result", "ran": false, "exit": 2, "host": "gateway",
        "refused": "this gateway does not run that command",
        "refused_code": "command_not_run", "refused_class": "host"});
    let (worker_url, _) = scripted_worker(vec![vec![json_frame(refused)]]).await;
    let (api, sent) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let there = cli
        .run_command(&["--remote-only"], CHECK)
        .output()
        .await
        .unwrap();
    assert_eq!(there.status.code(), Some(78), "{there:?}");
    assert_local(&cli.run_command(&[], CHECK).output().await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Forced by the environment, or by the line itself (named, as no hint takes a line that begins with a variable).
    let forced_line = format!("{}=always {CHECK}", command_hints::ENV_SWITCH);
    for (options, line, in_env) in [
        (&[][..], CHECK, Some("always")),
        (&["--tool", "check"][..], forced_line.as_str(), None),
    ] {
        let (worker_url, _) = scripted_worker(vec![needs(), needs()]).await;
        let (api, sent) = queue_api(worker_url).await;
        let cli = Cli::new(api);
        for call in 1..=2 {
            let mut run = cli.run_command(options, line);
            run.envs(in_env.map(|value| (command_hints::ENV_SWITCH, value)));
            let ran = run.output().await.unwrap();
            assert_eq!(String::from_utf8_lossy(&ran.stdout), SHOWN_BOTH, "{line}");
            assert!(
                stderr_lines(&ran).contains(&HERE_INSTEAD.to_string()),
                "{ran:?}"
            );
            assert_eq!(sent.lock().unwrap().len(), call, "{line}");
        }
    }
}

/// The words typed after `run --` reach the command as they were typed.
#[tokio::test]
async fn several_words_are_one_command_with_its_words() {
    let (worker_url, _) = scripted_worker(vec![]).await;
    let (api, _) = queue_api(worker_url).await;
    let cli = Cli::new(api);
    let ran = cli
        .run_command(&["--tool", "none"], "printf")
        .args(["%s|", "^(A|B)$", "two words", "$HOME", "it's", ""])
        .output()
        .await
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "^(A|B)$|two words|$HOME|it's||"
    );
}

// ---- A run whose stream breaks is joined again; a run that is stopped is closed ---------------

/// What a scripted worker does with a socket once it has the hello and the pack.
#[derive(Clone)]
enum Act {
    Frame(u8, Vec<u8>),
    /// Bytes as they are: a frame the cut takes.
    Raw(Vec<u8>),
    /// The first answer to a call that comes back for its run: joined, from the bytes its
    /// hello says it holds.
    Joined,
    /// End the connection with no closing frame.
    Cut,
}

fn json_frame(value: Value) -> Act {
    Act::Frame(b'J', value.to_string().into_bytes())
}

fn output(text: &str) -> Act {
    Act::Frame(b'O', text.as_bytes().to_vec())
}

/// The worker's first word, as it sends it: for this client, with the machine's name in it.
fn accepted() -> Act {
    json_frame(json!({"type": "info", "text": "accepted by host-7", "accepted": true}))
}

/// The `info` frame a worker that keeps runs sends once it asks its client for nothing more.
fn kept() -> Act {
    json_frame(
        json!({"type": "info", "kept": true, "text": "this run is kept for a minute if its stream breaks"}),
    )
}

/// The bytes of the run's frames a client holds after `acts`, when it took each one whole.
fn held(acts: &[Act]) -> u64 {
    acts.iter()
        .map(|act| match act {
            Act::Frame(_, payload) => 5 + payload.len() as u64,
            _ => 0,
        })
        .sum()
}

/// What a scripted worker saw of one socket.
#[derive(Debug, Clone, Default)]
struct Opened {
    hello: Value,
    /// The code and word of the closing frame the client ended the socket with.
    closed: Option<(u16, String)>,
    /// The worker read the end of the socket: what it saw of it is complete.
    ended: bool,
}

/// Wait, a minute at most, until the worker read the end of socket `index`,
/// if it was opened. The worker notes how the client closed it on a task of
/// its own, which a busy host may run after the client process is gone.
async fn wait_until_ended(opened: &Mutex<Vec<Opened>>, index: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while opened
        .lock()
        .unwrap()
        .get(index)
        .is_some_and(|seen| !seen.ended)
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A worker whose sockets each get their own acts, in the order they are opened. A socket past
/// the last script gets nothing and is held.
async fn scripted_worker(scripts: Vec<Vec<Act>>) -> (String, Arc<Mutex<Vec<Opened>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let opened = Arc::new(Mutex::new(Vec::new()));
    let log = opened.clone();
    tokio::spawn(async move {
        let mut scripts = scripts.into_iter();
        while let Ok((stream, _)) = listener.accept().await {
            let acts = scripts.next().unwrap_or_default();
            let log = log.clone();
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut buffer = FrameBuffer::default();
                let mut received = Vec::new();
                while received.len() < 2 {
                    let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
                        return;
                    };
                    buffer.push(&bytes);
                    while let Some(frame) = buffer.next_frame().unwrap() {
                        received.push(frame);
                    }
                }
                let hello: Value = serde_json::from_slice(&received[0].1).unwrap();
                assert_eq!(received[1].0, b'D', "the pack is sent as always");
                let index = {
                    let mut log = log.lock().unwrap();
                    log.push(Opened {
                        hello: hello.clone(),
                        closed: None,
                        ended: false,
                    });
                    log.len() - 1
                };
                for act in acts {
                    let bytes = match act {
                        Act::Frame(kind, payload) => encode_frame(kind, &payload),
                        Act::Raw(bytes) => bytes,
                        Act::Joined => encode_frame(
                            b'J',
                            json!({"type": "info", "joined": true,
                                "have": hello.get("have").cloned().unwrap_or(json!(0)),
                                "text": "joined the run in progress"})
                            .to_string()
                            .as_bytes(),
                        ),
                        Act::Cut => return,
                    };
                    let _ = socket.send(Message::binary(bytes)).await;
                }
                // Hold the socket until the client ends it, and note how.
                while let Some(message) = socket.next().await {
                    if let Ok(Message::Close(frame)) = message {
                        log.lock().unwrap()[index].closed = Some(match frame {
                            Some(frame) => (u16::from(frame.code), frame.reason.to_string()),
                            None => (1005, String::new()),
                        });
                    }
                }
                log.lock().unwrap()[index].ended = true;
            });
        }
    });
    (url, opened)
}

/// An API that answers every call to `check` with a stream at `worker_url`, and counts them.
async fn calls_api(worker_url: String) -> (String, Arc<AtomicUsize>) {
    let (calls, count) = calls_route(worker_url);
    let catalog = get(|| async { Json(json!({"success": true, "data": catalog()})) });
    let url = serve(calls.route(CATALOG, catalog)).await;
    (url, count)
}

/// [`calls_api`] without its catalog.
fn calls_route(worker_url: String) -> (Router, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let route = Router::new().route(
        CALL,
        post(move |Json(body): Json<Value>| async move {
            count.fetch_add(1, Ordering::SeqCst);
            Json(json!({
                "call": {"id": CALL_ID},
                "stream": {
                    "url": worker_url, "token": "one-call", "protocol": "frames/1",
                    "request": {"id": CALL_ID, "repo_key": "test-repo",
                        "command": body["arguments"]["command"], "timeout_s": 60, "wait_s": 5}
                }
            }))
        }),
    );
    (route, calls)
}

fn stderr_lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(str::to_string)
        .collect()
}

const BROKE: &str = "contextstream: the connection to the remote run broke; joining the run again";

#[tokio::test]
async fn hosted_run_joins_a_run_whose_stream_was_cut_and_shows_its_output_once_in_order() {
    let first = vec![accepted(), kept(), output("one\n")];
    let holds = held(&first);
    let cut_short = encode_frame(b'O', b"two\n")[..6].to_vec();
    let (worker_url, opened) = scripted_worker(vec![
        [first, vec![Act::Raw(cut_short), Act::Cut]].concat(),
        vec![
            Act::Joined,
            output("two\n"),
            output("three\n"),
            json_frame(json!({"type": "result", "ran": true, "exit": 5, "seconds": 1.5})),
        ],
    ])
    .await;
    let (api, calls) = calls_api(worker_url).await;
    let cli = Cli::new(api);
    let output = cli.run(&["--tool", "check"]).output().await.unwrap();
    // The run's own status and all of its output, each byte once.
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "one\ntwo\nthree\n");
    let lines = stderr_lines(&output);
    assert_eq!(
        lines.iter().filter(|line| *line == BROKE).count(),
        1,
        "one plain line says the run is joined again: {lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("[ran remotely: 1.5 s]")
    );
    // The call that came back: a new call of the API, the same key, and what was held.
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let opened = opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 2);
    let key = opened[0].hello["run_key"].as_str().expect("a key");
    assert!(key.starts_with("r-") && key.len() == 34, "{key}");
    assert!(
        opened[0].hello.get("have").is_none(),
        "{:?}",
        opened[0].hello
    );
    assert_eq!(opened[1].hello["run_key"], key);
    assert_eq!(opened[1].hello["have"], json!(holds));
}

/// The line before a run's output promises that a later one says so where it doesn't count. It promised a run here "without
/// a result", and where the stream breaks after output nothing runs here.
#[tokio::test]
async fn a_later_line_says_so_exactly_where_the_output_does_not_count() {
    enum Then {
        Counts,
        RunsHere,
        NobodyKnows,
    }
    use Then::*;
    let no_outcome = |more: Value| {
        let mut frame = json!({"type": "result", "ran": false, "exit": 75});
        frame
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        json_frame(frame)
    };
    for (end, then) in [
        (
            json_frame(json!({"type": "result", "ran": true, "exit": 3})),
            Counts,
        ),
        (
            no_outcome(json!({"refused_code": "run_wrote_tree"})),
            RunsHere,
        ),
        (
            no_outcome(
                json!({"host": "gateway", "refused": "the call passed its deadline (600 s)"}),
            ),
            RunsHere,
        ),
        (
            no_outcome(json!({"exit": 70, "refused": "git fetch failed"})),
            RunsHere,
        ),
        // The command ended there, and its machine says that the end may be its own doing: a failure, and a pass.
        (
            json_frame(
                json!({"type": "result", "ran": true, "exit": 1, "environment":
                {"refused_code": "host_oom", "refused_class": "host", "detail": "the host ran out of memory"}}),
            ),
            RunsHere,
        ),
        (
            json_frame(
                json!({"type": "result", "ran": true, "exit": 0, "environment":
                {"refused_code": "git_metadata_needed", "refused_class": "repo", "detail": "the run reads git metadata"}}),
            ),
            RunsHere,
        ),
        (Act::Cut, NobodyKnows),
        (
            json_frame(json!({"type": "result", "ran": true, "exit": null})),
            NobodyKnows,
        ),
    ] {
        let (worker_url, _) =
            scripted_worker(vec![vec![accepted(), output("remote-output"), end]]).await;
        let (api, _) = calls_api(worker_url).await;
        let ended = Cli::new(api).run(&[]).output().await.unwrap();
        let lines = stderr_lines(&ended);
        assert_eq!(lines[0], MARK);
        let (later, status, printed) = match then {
            Counts => (None, 3, "remote-output"),
            RunsHere => (
                Some("output above doesn't count"),
                7,
                "remote-outputlocal-output",
            ),
            NobodyKnows => (
                Some("the remote run ended without a result"),
                1,
                "remote-output",
            ),
        };
        // The second is said of no other end: an exit 1 after it says nothing of the command.
        for words in [
            "output above doesn't count",
            "the remote run ended without a result",
        ] {
            let said = lines[1..]
                .iter()
                .filter(|line| line.contains(words))
                .count();
            assert_eq!(
                said,
                usize::from(later == Some(words)),
                "{words}: {lines:?}"
            );
        }
        assert_eq!(ended.status.code(), Some(status), "{lines:?}");
        assert_eq!(String::from_utf8_lossy(&ended.stdout), printed, "{lines:?}");
    }
}

/// Output of a run there was shown and dropped, and the command can't run here: it read "not run", with the output above it.
#[tokio::test]
async fn a_run_that_was_dropped_has_no_result_where_its_program_is_not_installed() {
    let command = "no-such-program-here --version";
    let ended = json!({"type": "result", "ran": false, "exit": 75, "host": "gateway",
        "refused": "the call passed its deadline (600 s)"});
    let doubted = json!({"type": "result", "ran": true, "exit": 1, "environment":
        {"refused_code": "network_failed", "refused_class": "transient", "detail": "a network call failed on the host"}});
    for (ended, shown, last) in [
        (
            &ended,
            true,
            "contextstream: no result: no-such-program-here is not installed on this machine, and the remote run gave no result, so its output above doesn't count: the call passed its deadline (600 s)",
        ),
        (
            &ended,
            false,
            "contextstream: not run: the service gave no usable result (the call passed its deadline (600 s)), and no-such-program-here is not installed on this machine",
        ),
        (
            &doubted,
            false,
            "contextstream: not run: the service gave no usable result (the host's fault, not your change: a network call failed on the host), and no-such-program-here is not installed on this machine",
        ),
        (
            &doubted,
            true,
            "contextstream: no result: no-such-program-here is not installed on this machine, and the remote run's output above doesn't count: the host's fault, not your change: a network call failed on the host",
        ),
    ] {
        let acts = match shown {
            true => vec![accepted(), output("remote-output"), json_frame(ended.clone())],
            false => vec![accepted(), json_frame(ended.clone())],
        };
        let (worker_url, _) = scripted_worker(vec![acts]).await;
        let (api, _) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let output = cli
            .run_command(&["--tool", "check"], command)
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(75), "{output:?}");
        let lines = stderr_lines(&output);
        assert_eq!(lines.last().map(String::as_str), Some(last));
        let receipt: Value =
            serde_json::from_slice(&std::fs::read(cli.cache_file("remote-run-receipt-")).unwrap())
                .unwrap();
        assert_eq!(receipt["hosted_output_shown"], shown, "{receipt}");
    }
}

#[tokio::test]
async fn hosted_run_says_why_a_run_ended_without_a_result() {
    // A worker that keeps runs, and no longer has this one when the call comes back: it
    // starts the run again, and the call is closed. Then a worker that knows nothing of keys.
    let gone = vec![
        vec![accepted(), kept(), output("one\n"), Act::Cut],
        vec![accepted(), kept(), output("one\n")],
    ];
    let knows_no_keys = vec![vec![accepted(), output("one\n"), Act::Cut]];
    for (scripts, expect_calls, expect_end) in [
        (
            gone,
            2,
            " s into the call, with no closing exchange; the run could not be joined again: the service no longer had it)",
        ),
        (
            knows_no_keys,
            1,
            " s into the call, with no closing exchange)",
        ),
    ] {
        let (worker_url, opened) = scripted_worker(scripts).await;
        let (api, calls) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let output = cli.run(&["--tool", "check"]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        // Its output is shown once; nothing runs here after it.
        assert_eq!(String::from_utf8_lossy(&output.stdout), "one\n");
        let lines = stderr_lines(&output);
        let last = lines.last().expect("a last line");
        assert!(
            last.starts_with(
                "contextstream: the remote run ended without a result (the stream was cut "
            ) && last.ends_with(expect_end),
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|line| *line == BROKE).count(),
            expect_calls - 1,
            "{lines:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), expect_calls);
        wait_until_ended(&opened, 1).await;
        let opened = opened.lock().unwrap().clone();
        assert_eq!(opened.len(), expect_calls);
        if expect_calls == 2 {
            // What the worker started for the call that came back is stopped at once.
            assert_eq!(opened[1].closed, Some((1000, "stopped".to_string())));
        }
    }
}

/// Read the process's output until it holds `marker`.
async fn read_until(stdout: &mut tokio::process::ChildStdout, marker: &str) {
    let mut got = Vec::new();
    let mut buffer = [0u8; 256];
    while !String::from_utf8_lossy(&got).contains(marker) {
        let read = tokio::time::timeout(Duration::from_secs(60), stdout.read(&mut buffer))
            .await
            .expect("the output came in time")
            .unwrap();
        assert!(
            read > 0,
            "it ended early: {:?}",
            String::from_utf8_lossy(&got)
        );
        got.extend_from_slice(&buffer[..read]);
    }
}

fn send_signal(name: &str, pid: u32) {
    assert!(std::process::Command::new("kill")
        .args([format!("-{name}"), pid.to_string()])
        .status()
        .unwrap()
        .success());
}

/// Wait, a minute at most, until process `pid` handles signal `number`
/// itself. The CLI watches for signals on a thread of its own and opens its
/// stream once that thread watches, or after half a second when a busy host
/// has not run the thread yet; a signal sent before it watches ends the
/// process as the system ends it, with no closing exchange. Linux shows the
/// signals a process handles in `/proc`; elsewhere this returns at once.
async fn wait_until_handled(pid: u32, number: i32) {
    let status = format!("/proc/{pid}/status");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let Ok(text) = std::fs::read_to_string(&status) else {
            return;
        };
        let handled = text
            .lines()
            .find_map(|line| line.strip_prefix("SigCgt:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .unwrap_or(0);
        if handled & (1_u64 << (number - 1)) != 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the process never handled signal {number}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn hosted_run_stopped_by_a_signal_closes_its_stream_and_no_call_comes_back() {
    use std::os::unix::process::ExitStatusExt;
    // Ctrl-C, and the signal a caller's timeout sends.
    for (options, name, number) in [
        (&["--tool", "check"][..], "INT", 2),
        (&["--tool", "check"], "TERM", 15),
        (&["--remote-only"], "TERM", 15),
    ] {
        let (worker_url, opened) =
            scripted_worker(vec![vec![accepted(), kept(), output("one\n")]]).await;
        let (api, calls) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let mut child = cli
            .run(options)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        read_until(&mut stdout, "one\n").await;
        wait_until_handled(child.id().unwrap(), number).await;
        send_signal(name, child.id().unwrap());
        let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .expect("it ended")
            .unwrap();
        // It ends as that signal ends a process, after closing its stream with a normal close:
        // the worker reads that as a stop, never as a stream that broke, and keeps no run.
        assert_eq!(status.signal(), Some(number), "{name}: {status:?}");
        // Nothing runs here after it.
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "", "{name}");
        wait_until_ended(&opened, 0).await;
        let opened = opened.lock().unwrap().clone();
        assert_eq!(opened.len(), 1, "{name}");
        assert_eq!(
            opened[0].closed,
            Some((1000, "stopped".to_string())),
            "{name}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{name}");
    }
}

#[tokio::test]
async fn a_signal_while_the_command_runs_here_ends_the_process_at_once_as_before() {
    use std::os::unix::process::ExitStatusExt;
    let declined = json_frame(json!({"type": "result", "ran": false, "exit": 75,
        "refused": "every slot is taken, so it runs in the session"}));
    let (worker_url, _) = scripted_worker(vec![vec![declined]]).await;
    let (api, _) = calls_api(worker_url).await;
    let cli = Cli::new(api);
    // The command runs for a minute: a process that waited for it would end
    // a minute after the signal, one that ends at once takes a moment even
    // on a busy host. The bound sits well between the two.
    let mut child = cli
        .run_command(&["--tool", "check"], "printf started && sleep 60")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    read_until(&mut stdout, "started").await;
    let asked = Instant::now();
    send_signal("TERM", child.id().unwrap());
    let status = tokio::time::timeout(Duration::from_secs(40), child.wait())
        .await
        .expect("it ended")
        .unwrap();
    assert_eq!(status.signal(), Some(15), "{status:?}");
    assert!(
        asked.elapsed() < Duration::from_secs(30),
        "it did not wait for the command"
    );
}

// ---- What the service says for the person is shown; what it says to this client is not --------

/// The line before the first byte of a run's output.
const MARK: &str = "contextstream: running remotely on MachineStream (output as it prints; a later line says so if it doesn't count)";

/// An `info` frame that is only its text: the service's word for the person.
fn info(text: &str) -> Act {
    json_frame(json!({"type": "info", "text": text}))
}

/// The `info` frames the service sends this client and no person, as it sends them: the
/// gateway's timings, the worker's first word, that the run is kept, a beat while the call is
/// quiet, and a stage of a chain. Each has a text, and each carries something besides.
fn for_this_client() -> Vec<Act> {
    vec![
        json_frame(json!({"type": "info", "text": "gateway timings",
            "gateway_timings_ms": {"admission": 3, "route": 12}})),
        accepted(),
        kept(),
        json_frame(json!({"type": "info", "beat": true, "text": "still working (20 s)"})),
        json_frame(
            json!({"type": "info", "stage": "cargo test", "step": 1, "total": 2,
            "message": "Step 1/2: cargo test"}),
        ),
    ]
}

fn ran() -> Act {
    json_frame(json!({"type": "result", "ran": true, "exit": 0, "seconds": 1.5}))
}

/// What `run` wrote besides the command's output, for a call the worker answers with `acts`.
async fn said_on_stderr(acts: Vec<Act>) -> String {
    let (worker_url, _) = scripted_worker(vec![acts]).await;
    let (api, _) = calls_api(worker_url).await;
    let cli = Cli::new(api);
    let output = cli.run(&["--tool", "check"]).output().await.unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "one\n");
    String::from_utf8(output.stderr).unwrap()
}

/// A call in which the service says nothing for the person: what `run` writes is byte for
/// byte what it always wrote, whatever the service said to this client meanwhile.
#[tokio::test]
async fn hosted_run_shows_nothing_of_what_the_service_says_to_this_client() {
    let acts = [
        for_this_client(),
        vec![output("one\n")],
        for_this_client()[3..].to_vec(),
        vec![ran()],
    ]
    .concat();
    assert_eq!(
        said_on_stderr(acts).await,
        format!("{MARK}\n[ran remotely: 1.5 s]\n")
    );
}

/// What the service says for the person (a machine that lacks a library the tests need, say,
/// so that its fault is not taken for the code's) is shown where it came, as one plain line of
/// `run`'s own, and never twice in one call.
#[tokio::test]
async fn hosted_run_shows_what_the_service_says_for_the_person_once_as_one_plain_line() {
    let lacks = "this machine lacks libpq.so.5, which the test executables need: a failure to \
                 load it is this machine's, not the code's";
    let acts = [
        for_this_client(),
        vec![
            info(lacks),
            output("one\n"),
            info(lacks),
            // Several lines, an escape sequence, a character that turns the text around.
            info("the install failed (exit 1):\n\u{1b}[31mnpm ERR!\u{202e} code\0 E404\r\n  not found"),
            info(&"x".repeat(2000)),
            info(lacks),
        ],
        for_this_client()[3..].to_vec(),
        vec![ran()],
    ]
    .concat();
    let expected = [
        format!("contextstream: {lacks}"),
        MARK.to_string(),
        "contextstream: the install failed (exit 1): [31mnpm ERR! code E404 not found".to_string(),
        format!("contextstream: {}", "x".repeat(500)),
        "[ran remotely: 1.5 s]".to_string(),
        String::new(),
    ];
    assert_eq!(said_on_stderr(acts).await, expected.join("\n"));
}

/// A service that says a great deal is shown twenty lines of it in one call, and one line
/// more that says the rest is left out.
#[tokio::test]
async fn hosted_run_shows_twenty_lines_of_what_the_service_says_and_says_that_more_came() {
    let notes: Vec<String> = (1..=25).map(|note| format!("note {note}")).collect();
    let acts = [
        notes.iter().map(|note| info(note)).collect(),
        vec![output("one\n"), info("note 26"), ran()],
    ]
    .concat();
    let mut expected: Vec<String> = notes[..20]
        .iter()
        .map(|note| format!("contextstream: {note}"))
        .collect();
    expected.extend([
        "contextstream: the service said more than these 20 lines, and the rest is left out"
            .to_string(),
        MARK.to_string(),
        "[ran remotely: 1.5 s]".to_string(),
        String::new(),
    ]);
    assert_eq!(said_on_stderr(acts).await, expected.join("\n"));
}

// ---- run --tests-here: the tests are compiled remotely and their executables run here ---------

#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests_here {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;

    const KIND: &str = "cargo-test-executables";
    /// A line as a person types it, and what the service is asked to run for it.
    const LINE: &str = "cargo test -p api -- --exact one";
    const SENT: &str = "cargo test -p api --no-run --message-format=json-render-diagnostics";
    /// The words the fake `cargo` is given when the line runs here as typed, and its exit.
    const AS_TYPED: &str = "test -p api -- --exact one";
    const CARGO_HERE: i32 = 9;
    const MARKER: &str = "read through the path the tests were built at";
    const EXE: &str = "api-0123456789abcdef";
    const REFUSE: &str = "CONTEXTSTREAM_TEST_REFUSE_NAMESPACES";
    const DECODER_ABORTS: &str = "CONTEXTSTREAM_TEST_DECODER_ABORTS";
    const BIN: &str = env!("CARGO_BIN_EXE_contextstream-mcp");

    /// A checkout set up for take-back: a package folder, a file its tests read, `target`
    /// ignored, a fake `cargo` on PATH that notes each call, and a folder elsewhere for a path
    /// the tests were built at that is not this checkout.
    struct Checkout {
        cli: Cli,
        bin: tempfile::TempDir,
        elsewhere: tempfile::TempDir,
    }

    impl Checkout {
        /// Its API is set once the fake service, which needs its paths, is up.
        fn new() -> Self {
            let cli = Cli::new(String::new());
            let repo = cli.repo.path();
            std::fs::create_dir_all(repo.join("crates/api")).unwrap();
            std::fs::write(repo.join("marker.txt"), MARKER).unwrap();
            std::fs::write(repo.join(".gitignore"), "/target\n").unwrap();
            let bin = tempfile::tempdir().unwrap();
            let cargo = bin.path().join("cargo");
            let calls = bin.path().join("calls");
            std::fs::write(
                &cargo,
                format!(
                    "#!/bin/sh\necho \"$*\" >> '{}'\nexit {CARGO_HERE}\n",
                    calls.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                cli,
                bin,
                elsewhere: tempfile::tempdir().unwrap(),
            }
        }

        /// The checkout's root, as git names it.
        fn root(&self) -> PathBuf {
            std::fs::canonicalize(self.cli.repo.path()).unwrap()
        }

        /// A path the tests were built at that is not this checkout: they run with it bound.
        fn elsewhere(&self) -> PathBuf {
            std::fs::canonicalize(self.elsewhere.path())
                .unwrap()
                .join("at/family/tree")
        }

        fn run(&self, line: &str, options: &[&str]) -> Command {
            let options = [&["--tests-here"][..], options].concat();
            let mut command = self.cli.run_command(&options, line);
            let path = std::env::join_paths(
                std::iter::once(self.bin.path().to_path_buf())
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            command.env("PATH", path);
            command
        }

        /// What the fake `cargo` was called with, one line a call.
        fn cargo_calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.bin.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn folder(&self) -> PathBuf {
            self.cli.repo.path().join("target/take-back")
        }

        /// The files in the take-back folder, its own dot-files aside.
        fn kept(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.folder())
                .map(|entries| {
                    entries
                        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                        .filter(|name| !name.starts_with('.'))
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }
    }

    fn sha256(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    /// A test executable as the fake service sends it: a script that prints its folder, its
    /// arguments, `CARGO_MANIFEST_DIR` and the file it reads through `tree_at`, then exits.
    fn script(label: &str, tree_at: &Path, exit: i32) -> Vec<u8> {
        format!(
            "#!/bin/sh\necho \"{label} cwd=$(pwd)\"\necho \"{label} args=$*\"\n\
             echo \"{label} manifest=$CARGO_MANIFEST_DIR\"\n\
             echo \"{label} through=$(cat '{}/marker.txt')\"\nexit {exit}\n",
            tree_at.display()
        )
        .into_bytes()
    }

    /// The frames of one executable: its `artifact` frame naming `sha256`, its zstd stream in
    /// `A` frames of `piece` bytes, and its `artifact_end`.
    fn frames_of(name: &str, file: &[u8], sha256: &str, piece: usize) -> Vec<Act> {
        let packed =
            ruzstd::encoding::compress_to_vec(file, ruzstd::encoding::CompressionLevel::Fastest);
        let path = format!("target/debug/deps/{name}");
        let mut acts = vec![json_frame(json!({"type": "artifact", "take": true,
            "path": path, "name": name, "package": "crates/api", "target": "api", "kind": "lib",
            "bytes": file.len(), "sha256": sha256, "encoding": "zstd"}))];
        acts.extend(
            packed
                .chunks(piece)
                .map(|chunk| Act::Frame(b'A', chunk.to_vec())),
        );
        acts.push(json_frame(
            json!({"type": "artifact_end", "path": path, "compressed": packed.len()}),
        ));
        acts
    }

    /// An executable sent whole, in `A` frames of 512 KiB at most.
    fn sent(name: &str, file: &[u8]) -> Vec<Act> {
        frames_of(name, file, &sha256(file), 512 << 10)
    }

    /// An executable the hello said is here already with the sha256 it has.
    fn same(name: &str, file: &[u8]) -> Vec<Act> {
        let path = format!("target/debug/deps/{name}");
        vec![
            json_frame(
                json!({"type": "artifact", "take": true, "path": path, "name": name,
                "package": "crates/api", "target": "api", "kind": "lib", "bytes": file.len(),
                "sha256": sha256(file), "same": true}),
            ),
            json_frame(json!({"type": "artifact_end", "path": path, "compressed": 0})),
        ]
    }

    /// The result of a build whose executables are `files`, built at `tree_at`.
    fn built(tree_at: &Path, files: &[&[u8]]) -> Act {
        let bytes: usize = files.iter().map(|file| file.len()).sum();
        json_frame(
            json!({"type": "result", "ran": true, "exit": 0, "seconds": 2.5,
            "take": {"tree_at": tree_at,
                "host": {"triple": "x86_64-unknown-linux-gnu", "glibc": "2.39"},
                "executables": files.len(), "bytes": bytes, "sent": bytes, "seconds": 0.1}}),
        )
    }

    /// Where the service has the checkout, said before it compiles there.
    fn told(tree_at: &Path) -> Act {
        json_frame(json!({"type": "info", "tree_at": tree_at}))
    }

    /// The two commands that link the path `tree_at` to the checkout, as an administrator would.
    fn link(checkout: &Checkout, tree_at: &Path) -> String {
        format!(
            "(umask 022; mkdir -p {} && ln -sn {} {})",
            tree_at.parent().unwrap().display(),
            checkout.root().display(),
            tree_at.display()
        )
    }

    /// An API whose `check` takes `cargo test` lines and answers each call with a stream at
    /// `worker_url`; the account may take test executables back when `allowed`. The body of each
    /// call is kept.
    async fn take_api(worker_url: String, allowed: bool) -> (String, Arc<Mutex<Vec<Value>>>) {
        take_api_for(worker_url, allowed, usize::MAX).await
    }

    /// [`take_api`] for an account whose credits are used up after `credit_for` calls.
    async fn take_api_for(
        worker_url: String,
        allowed: bool,
        credit_for: usize,
    ) -> (String, Arc<Mutex<Vec<Value>>>) {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let kept = bodies.clone();
        let catalog = json!({"tools": [{
            "name": "check", "description": "Remote checks", "input_schema": {"type": "object"},
            "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"],
            "command_hints": {"argument": "command", "patterns": ["^cargo test "]}
        }]});
        let url = serve(
            Router::new()
                .route(
                    CATALOG,
                    get(move || async move { Json(json!({"success": true, "data": catalog})) }),
                )
                .route(
                    CALL,
                    post(move |Json(body): Json<Value>| async move {
                        let calls = {
                            let mut kept = kept.lock().unwrap();
                            kept.push(body.clone());
                            kept.len()
                        };
                        if calls > credit_for {
                            let error =
                                json!({"code": "INSUFFICIENT_CREDITS", "message": "no credits"});
                            let refusal = json!({"success": false, "error": error});
                            return (StatusCode::PAYMENT_REQUIRED, Json(refusal));
                        }
                        let mut stream = json!({
                            "url": worker_url, "token": "one-call", "protocol": "frames/1",
                            "request": {"id": CALL_ID, "repo_key": "test-repo",
                                "command": body["arguments"]["command"], "timeout_s": 60,
                                "wait_s": 5}
                        });
                        if allowed {
                            stream["take"] = json!([KIND]);
                        }
                        let answer = json!({"call": {"id": CALL_ID}, "stream": stream});
                        (StatusCode::OK, Json(answer))
                    }),
                ),
        )
        .await;
        (url, bodies)
    }

    /// Why this machine does not let a process of this user bind a path in namespaces of its
    /// own, when it does not: the CLI's helper is asked to try it and run nothing.
    fn namespaces_refused() -> Option<String> {
        let at = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(BIN)
            .args(["__bound-exec", "--probe", "--at"])
            .arg(at.path().join("at/family/tree"))
            .arg("--tree")
            .arg(tree.path())
            .arg("--cwd")
            .arg(tree.path())
            .output()
            .unwrap();
        (!output.status.success()).then(|| {
            format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })
    }

    /// The line ran here as typed after a line that says why, and no executable ran.
    fn assert_ran_as_typed(checkout: &Checkout, output: &Output) {
        assert_eq!(output.status.code(), Some(CARGO_HERE), "{output:?}");
        assert_eq!(checkout.cargo_calls(), [AS_TYPED], "{output:?}");
        assert!(
            stderr_lines(output)
                .iter()
                .any(|line| line.starts_with("contextstream: running it here instead (")),
            "{output:?}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("api cwd="),
            "{output:?}"
        );
    }

    /// The line is compiled remotely with the two flags, the executable comes back in small
    /// pieces, is put in place, and runs here from its package's folder with the tests'
    /// arguments, reading a file through the path it was built at.
    async fn compiled_remotely_and_run_here(built_at: impl Fn(&Checkout) -> PathBuf) {
        let mut checkout = Checkout::new();
        let tree_at = built_at(&checkout);
        let file = script("api", &tree_at, 3);
        let (worker_url, opened) = scripted_worker(vec![[
            vec![
                accepted(),
                told(&tree_at),
                output("   Compiling api v0.1.0\n"),
            ],
            frames_of(EXE, &file, &sha256(&file), 5),
            vec![built(&tree_at, &[&file])],
        ]
        .concat()])
        .await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        // The tests' own exit, and their own output after cargo's; nothing ran as typed.
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let folder = checkout.root().join("crates/api");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(stdout.starts_with("   Compiling api v0.1.0\n"), "{stdout}");
        for line in [
            format!("api cwd={}", folder.display()),
            "api args=--exact one".to_string(),
            format!("api manifest={}", folder.display()),
            format!("api through={MARKER}"),
        ] {
            assert!(
                stdout.lines().any(|seen| seen == line),
                "{line} in {stdout}"
            );
        }
        assert!(checkout.cargo_calls().is_empty(), "{output:?}");
        let lines = stderr_lines(&output);
        let last = lines.last().map(String::as_str).unwrap_or_default();
        assert!(
            last.starts_with("[built remotely: 2.5 s; ran here: ") && last.ends_with(" s]"),
            "{lines:?}"
        );
        // In place as it was sent, mode 0755, and nothing left on its way in.
        assert_eq!(checkout.kept(), [EXE]);
        let taken = checkout.folder().join(EXE);
        assert_eq!(std::fs::read(&taken).unwrap(), file);
        let mode = std::fs::metadata(&taken).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        // The service was asked for cargo's part and the two flags, and the hello says what may
        // come back: the kind, this machine, and nothing here yet.
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["arguments"]["command"], SENT);
        let opened = opened.lock().unwrap().clone();
        assert_eq!(opened.len(), 1);
        let hello = &opened[0].hello;
        assert_eq!(hello["command"], SENT);
        let take = &hello["take"];
        assert_eq!(take["kind"], KIND);
        assert_eq!(
            take["host"]["triple"],
            format!("{}-unknown-linux-gnu", std::env::consts::ARCH)
        );
        let glibc = take["host"]["glibc"].as_str().unwrap_or_default();
        assert!(glibc.starts_with("2."), "{take}");
        assert!(take.get("have").is_none(), "{take}");
    }

    #[tokio::test]
    async fn tests_here_compiles_remotely_and_runs_the_executables_here() {
        compiled_remotely_and_run_here(Checkout::root).await;
    }

    #[tokio::test]
    async fn tests_here_runs_an_executable_with_the_checkout_bound_where_it_was_built() {
        if let Some(why) = namespaces_refused() {
            eprintln!("skipped: user namespaces are refused here ({why})");
            return;
        }
        compiled_remotely_and_run_here(Checkout::elsewhere).await;
    }

    #[tokio::test]
    async fn tests_here_says_what_is_here_and_runs_it_when_the_service_has_the_same() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 0);
        let (worker_url, opened) = scripted_worker(vec![
            [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat(),
            [same(EXE, &file), vec![built(&tree_at, &[&file])]].concat(),
        ])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        for _ in 0..2 {
            let output = checkout.run(LINE, &[]).output().await.unwrap();
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains(&format!("api through={MARKER}")),
                "{stdout}"
            );
        }
        let opened = opened.lock().unwrap().clone();
        assert_eq!(opened.len(), 2);
        assert!(opened[0].hello["take"].get("have").is_none());
        assert_eq!(opened[1].hello["take"]["have"], json!({EXE: sha256(&file)}));
        assert_eq!(checkout.kept(), [EXE]);
    }

    #[tokio::test]
    async fn tests_here_asks_once_more_for_an_executable_that_does_not_verify() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let wrong = sha256(b"another file");
        let (worker_url, opened) = scripted_worker(vec![
            [
                frames_of(EXE, &file, &wrong, 512 << 10),
                vec![built(&tree_at, &[&file])],
            ]
            .concat(),
            [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat(),
        ])
        .await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let lines = stderr_lines(&output);
        assert!(
            lines
                .iter()
                .any(|line| line.contains(EXE) && line.ends_with("; asking the service once more")),
            "{lines:?}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert_eq!(opened.lock().unwrap().len(), 2);
        assert!(checkout.cargo_calls().is_empty());
        assert_eq!(checkout.kept(), [EXE]);
    }

    #[tokio::test]
    async fn tests_here_runs_the_line_here_when_an_executable_does_not_verify_twice() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let wrong = sha256(b"another file");
        let once = [
            frames_of(EXE, &file, &wrong, 512 << 10),
            vec![built(&tree_at, &[&file])],
        ]
        .concat();
        let (worker_url, _) = scripted_worker(vec![once.clone(), once]).await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_ran_as_typed(&checkout, &output);
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert!(checkout.kept().is_empty(), "{:?}", checkout.kept());
    }

    #[tokio::test]
    async fn tests_here_asks_once_more_when_the_stream_is_cut_in_the_middle_of_an_executable() {
        let mut checkout = Checkout::new();
        // What a stream cut in an earlier run left is removed. The folder is as that run made
        // it: under a umask that leaves the group its write bit, one made here would be a
        // folder others can write to, which is not used.
        std::fs::create_dir_all(checkout.folder()).unwrap();
        std::fs::set_permissions(checkout.folder(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::write(checkout.folder().join("api-old.part"), b"cut").unwrap();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let pieces = frames_of(EXE, &file, &sha256(&file), 16);
        let (worker_url, _) = scripted_worker(vec![
            [
                vec![output("   Compiling api v0.1.0\n")],
                pieces[..3].to_vec(),
                vec![Act::Cut],
            ]
            .concat(),
            [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat(),
        ])
        .await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert_eq!(bodies.lock().unwrap().len(), 2);
        // Not "ended without a result": that line says that nothing of the command is known, and here it goes on.
        assert!(
            stderr_lines(&output).iter().any(|line| line
                .starts_with("contextstream: the remote run gave no result (the stream was cut ")
                && line.ends_with("; asking the service once more")),
            "{output:?}"
        );
        assert_eq!(checkout.kept(), [EXE]);
    }

    #[tokio::test]
    async fn tests_here_asks_once_more_when_the_call_passes_its_deadline_during_the_transfer() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let pieces = frames_of(EXE, &file, &sha256(&file), 16);
        let late = json_frame(json!({"type": "result", "ran": false, "exit": 75,
            "refused": "the call passed its deadline"}));
        let (worker_url, _) = scripted_worker(vec![
            [pieces[..2].to_vec(), vec![late]].concat(),
            [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat(),
        ])
        .await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert!(checkout.cargo_calls().is_empty(), "{output:?}");
        assert_eq!(checkout.kept(), [EXE]);
    }

    #[tokio::test]
    async fn tests_here_runs_the_line_here_when_the_service_will_not_send_the_executables() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        // As a machine says it. Where it runs is said by this client.
        let refused = "17 executables are over the worker's 16 to send back; run it here";
        let (worker_url, _) = scripted_worker(vec![vec![
            output("   Compiling api v0.1.0\n"),
            json_frame(
                json!({"type": "result", "ran": true, "exit": 0, "seconds": 2.5,
                "take": {"refused": refused, "tree_at": tree_at,
                    "host": {"triple": "x86_64-unknown-linux-gnu", "glibc": "2.39"}}}),
            ),
        ]])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_ran_as_typed(&checkout, &output);
        assert!(
            stderr_lines(&output)
                .iter()
                .any(|line| line == "contextstream: running it here instead (the service did not send the test executables back: 17 executables are over the worker's 16 to send back)"),
            "{output:?}"
        );
    }

    /// What a build there shows before its stream breaks.
    const COMPILING: &str = "   Compiling api v0.1.0\n";
    const NO_CREDITS: &str = "Your account is out of Context Credits for remote checks.";

    /// A stream that breaks, after output or before any.
    fn broken(shown: bool) -> Vec<Act> {
        let mut acts = vec![Act::Cut];
        if shown {
            acts.insert(0, super::output(COMPILING));
        }
        acts
    }

    fn receipt_of(cli: &super::Cli) -> Value {
        let receipt = std::fs::read(cli.cache_file("remote-run-receipt-"));
        serde_json::from_slice(&receipt.unwrap()).unwrap()
    }

    /// A build there breaks off, and the second asking comes to nothing either. Output that was shown doesn't count: who reads
    /// only the last line or the receipt is told so too. Where none was shown, the receipt speaks of none; with
    /// `--remote-only` it is "no result" all the same, because the build may have begun.
    #[tokio::test]
    async fn tests_here_counts_what_the_first_asking_showed_when_the_second_is_refused() {
        let busy = "the repo-1 workspace is busy";
        let refused = || {
            vec![json_frame(
                json!({"type": "result", "ran": false, "exit": 75, "refused": busy}),
            )]
        };
        for (first, second, shown) in [
            (true, Some(refused()), true),
            (false, Some(refused()), false),
            (true, Some(broken(false)), true),
            (false, Some(broken(true)), true),
            (false, Some(broken(false)), false),
            // The account's credits are used up by then.
            (true, None, true),
            (false, None, false),
        ] {
            let why = match &second {
                None => NO_CREDITS,
                Some(acts) if matches!(acts.last(), Some(Act::Cut)) => {
                    "the remote run gave no result (the stream was cut "
                }
                Some(_) => busy,
            };
            for options in [&["--remote-only"][..], &[][..]] {
                let mut checkout = Checkout::new();
                let credit_for = if second.is_some() { 2 } else { 1 };
                let scripts = std::iter::once(broken(first)).chain(second.clone());
                let (worker_url, _) = scripted_worker(scripts.collect()).await;
                let (api, bodies) = take_api_for(worker_url, true, credit_for).await;
                checkout.cli.url = api;
                let output = checkout.run(LINE, options).output().await.unwrap();
                assert_eq!(bodies.lock().unwrap().len(), 2, "{output:?}");
                if !options.is_empty() {
                    assert_no_result(&checkout.cli, &output, "no result", why);
                    assert!(checkout.cargo_calls().is_empty(), "{output:?}");
                } else if second.is_some() {
                    assert_ran_as_typed(&checkout, &output);
                    let receipt = receipt_of(&checkout.cli);
                    assert_eq!(receipt["hosted_output_shown"], shown, "{receipt}");
                } else {
                    // Without credits no receipt is left: the line before the run here says it.
                    assert_eq!(output.status.code(), Some(CARGO_HERE), "{output:?}");
                    assert_eq!(receipts(&checkout.cli), 0);
                }
            }
        }
    }

    /// The same where the line can't run here either, because there is no cargo.
    #[tokio::test]
    async fn tests_here_without_cargo_says_whether_output_was_shown_before_the_credits_were_used_up(
    ) {
        for (shown, end) in [
            (
                true,
                format!("no result: cargo is not installed on this machine, and {NO_CREDITS}"),
            ),
            (
                false,
                format!("not run: the service gave no usable result ({NO_CREDITS}"),
            ),
        ] {
            let mut checkout = Checkout::new();
            let (worker_url, _) = scripted_worker(vec![broken(shown)]).await;
            let (api, bodies) = take_api_for(worker_url, true, 1).await;
            checkout.cli.url = api;
            // Git and a shell, and nothing else.
            let few = tempfile::tempdir().unwrap();
            for name in ["git", "sh"] {
                let there = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                    .map(|folder| folder.join(name))
                    .find(|path| path.is_file())
                    .unwrap();
                std::os::unix::fs::symlink(there, few.path().join(name)).unwrap();
            }
            let mut run = checkout.run(LINE, &[]);
            let output = run.env("PATH", few.path()).output().await.unwrap();
            assert_eq!(output.status.code(), Some(75), "{output:?}");
            assert_eq!(bodies.lock().unwrap().len(), 2, "{output:?}");
            let last = stderr_lines(&output).pop().unwrap_or_default();
            assert!(last.starts_with(&format!("contextstream: {end}")), "{last}");
            let receipt = receipt_of(&checkout.cli);
            assert_eq!(receipt["hosted_output_shown"], shown, "{receipt}");
        }
    }

    #[tokio::test]
    async fn tests_here_runs_the_line_here_when_the_machine_builds_for_another_host() {
        let mut checkout = Checkout::new();
        let refused = "take-back: this machine builds for x86_64-unknown-linux-gnu glibc 2.41; \
                       the session is x86_64-unknown-linux-gnu glibc 2.39";
        let (worker_url, _) = scripted_worker(vec![vec![json_frame(
            json!({"type": "result", "ran": false, "exit": 75, "refused": refused}),
        )]])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_ran_as_typed(&checkout, &output);
        assert!(
            stderr_lines(&output)
                .iter()
                .any(|line| line.contains("this machine builds for")),
            "{output:?}"
        );
    }

    #[tokio::test]
    async fn tests_here_asks_the_service_nothing_when_the_account_may_not_take_back() {
        let mut checkout = Checkout::new();
        let (worker_url, opened) = scripted_worker(Vec::new()).await;
        let (api, bodies) = take_api(worker_url, false).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_ran_as_typed(&checkout, &output);
        assert!(
            stderr_lines(&output).iter().any(|line| line
                == "contextstream: running it here instead (take-back is not on for this account)"),
            "{output:?}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 1);
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tests_here_ends_with_cargos_exit_when_the_build_fails_remotely() {
        let mut checkout = Checkout::new();
        let (worker_url, _) = scripted_worker(vec![vec![
            output("error[E0308]: mismatched types\n"),
            json_frame(json!({"type": "result", "ran": true, "exit": 101, "seconds": 3.0})),
        ]])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(101), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("error[E0308]"));
        assert!(checkout.cargo_calls().is_empty(), "{output:?}");
        assert_eq!(
            stderr_lines(&output).last().map(String::as_str),
            Some("[ran remotely: 3.0 s]")
        );
        assert!(checkout.kept().is_empty());
    }

    #[tokio::test]
    async fn tests_here_stops_at_the_first_executable_that_fails_unless_cargo_is_told_not_to() {
        for (line, second_runs) in [
            (LINE, false),
            ("cargo test -p api --no-fail-fast -- --exact one", true),
        ] {
            let mut checkout = Checkout::new();
            let tree_at = checkout.root();
            let (first, second) = (script("first", &tree_at, 1), script("second", &tree_at, 0));
            let (worker_url, _) = scripted_worker(vec![[
                sent("api-1111111111111111", &first),
                sent("api_two-2222222222222222", &second),
                vec![built(&tree_at, &[&first, &second])],
            ]
            .concat()])
            .await;
            let (api, _) = take_api(worker_url, true).await;
            checkout.cli.url = api;
            let output = checkout.run(line, &[]).output().await.unwrap();
            assert_eq!(output.status.code(), Some(1), "{line}: {output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("first args=--exact one"),
                "{line}: {stdout}"
            );
            assert_eq!(
                stdout.contains("second args=--exact one"),
                second_runs,
                "{line}: {stdout}"
            );
        }
    }

    #[tokio::test]
    async fn tests_here_where_namespaces_are_refused_runs_the_line_here_and_says_how_to_link() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.elsewhere();
        let file = script("api", &tree_at, 3);
        let (worker_url, _) =
            scripted_worker(vec![
                [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat()
            ])
            .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout
            .run(LINE, &[])
            .env(REFUSE, "1")
            .output()
            .await
            .unwrap();
        assert_ran_as_typed(&checkout, &output);
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains(&link(&checkout, &tree_at)), "{said}");
    }

    /// The service says where it has the checkout before it compiles there. Where what it would
    /// build could not run here, the call ends at that word: the service is told to stop, nothing
    /// is waited for or built, and the next run does not ask, as the path is kept.
    #[tokio::test]
    async fn tests_here_ends_the_call_before_a_build_whose_executables_could_not_run() {
        for options in [&["--remote-only"][..], &[]] {
            let mut checkout = Checkout::new();
            let tree_at = checkout.elsewhere();
            // No result ever comes: a client that waited for one would wait for a minute.
            let (worker_url, opened) =
                scripted_worker(vec![vec![accepted(), kept(), told(&tree_at)]]).await;
            let (api, bodies) = take_api(worker_url, true).await;
            checkout.cli.url = api;
            for (options, first) in [(options, true), (&["--remote-only"][..], false)] {
                let began = Instant::now();
                let output = checkout
                    .run(LINE, options)
                    .env(REFUSE, "1")
                    .output()
                    .await
                    .unwrap();
                assert!(began.elapsed() < Duration::from_secs(30), "{output:?}");
                let said = String::from_utf8_lossy(&output.stderr).into_owned();
                for word in [
                    &format!("user namespaces are refused here ({REFUSE} is set)"),
                    &link(&checkout, &tree_at),
                    "with --no-run among cargo's arguments",
                ] {
                    assert_eq!(said.matches(word).count(), 1, "{word}: {said}");
                }
                // Only a path that may have changed since is said to be the last build's.
                assert_eq!(said.contains(".built-at"), !first, "{said}");
                if options.is_empty() {
                    assert_ran_as_typed(&checkout, &output);
                } else {
                    assert_eq!(output.status.code(), Some(78), "{output:?}");
                }
                assert_eq!(bodies.lock().unwrap().len(), 1, "{said}");
            }
            wait_until_ended(&opened, 0).await;
            assert_eq!(
                opened.lock().unwrap()[0].closed,
                Some((1000, "stopped".to_string())),
                "the service is told that nobody waits for the build"
            );
            assert!(checkout.kept().is_empty());
        }
    }

    /// A path that leads to the checkout is all an executable needs: nothing is asked of the
    /// kernel, and the build goes on where it would refuse.
    #[tokio::test]
    async fn tests_here_builds_where_the_path_the_service_says_leads_to_the_checkout() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.elsewhere();
        std::fs::create_dir_all(tree_at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(checkout.root(), &tree_at).unwrap();
        let file = script("api", &tree_at, 3);
        let (worker_url, _) = scripted_worker(vec![[
            vec![told(&tree_at)],
            sent(EXE, &file),
            vec![built(&tree_at, &[&file])],
        ]
        .concat()])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout
            .run(LINE, &["--remote-only"])
            .env(REFUSE, "1")
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("namespaces"),
            "{output:?}"
        );
    }

    /// All checkouts of a repository are built at one path. Where it leads to another one of them,
    /// the tests would read that one's files: they are not built, and the command that is named has
    /// the path lead here. Brought back to be started by hand, they come with a word on that.
    #[tokio::test]
    async fn tests_here_says_that_the_path_leads_to_another_checkout() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.elsewhere();
        let other = tree_at.parent().unwrap().join("another checkout");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, &tree_at).unwrap();
        let file = script("api", &tree_at, 3);
        let build = [
            vec![told(&tree_at)],
            sent(EXE, &file),
            vec![built(&tree_at, &[&file])],
        ]
        .concat();
        let again = [
            vec![told(&tree_at)],
            same(EXE, &file),
            vec![built(&tree_at, &[&file])],
        ]
        .concat();
        let (worker_url, _) = scripted_worker(vec![vec![told(&tree_at)], build, again]).await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let mut said = Vec::new();
        for (line, exit) in [(LINE, 78), ("cargo test --no-run -p api", 0)] {
            let output = checkout
                .run(line, &["--remote-only"])
                .env(REFUSE, "1")
                .output()
                .await
                .unwrap();
            assert_eq!(output.status.code(), Some(exit), "{output:?}");
            said.push(stderr_lines(&output));
        }
        let other = std::fs::canonicalize(&other).unwrap();
        let words = format!(
            "their tests look for this checkout at {}, which leads to {}: one that reads a file \
             through env!(\"CARGO_MANIFEST_DIR\") reads that folder's file, not this checkout's",
            tree_at.display(),
            other.display()
        );
        assert!(
            said[1].contains(&format!("contextstream: {words}")),
            "{said:?}"
        );
        let (before, command) = said[0].last().unwrap().rsplit_once(": ").unwrap();
        assert!(
            before.ends_with(&format!(
                "which leads to '{}' now, lead here",
                other.display()
            )),
            "{before}"
        );
        let ran = std::process::Command::new("sh")
            .args(["-c", command])
            .status()
            .unwrap();
        assert!(ran.success(), "{command}");
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0, "{command}");
        let output = checkout
            .run(LINE, &["--remote-only"])
            .env(REFUSE, "1")
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
    }

    /// A link that this user cannot see for an administrator's closed folders, and one that leads
    /// into somebody's closed folder. The words had the first one made again, inside the checkout,
    /// and the second one taken away from whoever uses it.
    #[tokio::test]
    async fn tests_here_says_no_command_for_a_path_that_this_user_cannot_see() {
        for made_for_this_checkout in [true, false] {
            let mut checkout = Checkout::new();
            let tree_at = checkout.elsewhere();
            let above = tree_at.parent().unwrap();
            std::fs::create_dir_all(above).unwrap();
            let theirs = above.parent().unwrap().join("closed/theirs");
            std::fs::create_dir_all(&theirs).unwrap();
            let (leads_to, closed) = match made_for_this_checkout {
                true => (checkout.root(), above),
                false => (theirs.clone(), theirs.parent().unwrap()),
            };
            std::os::unix::fs::symlink(&leads_to, &tree_at).unwrap();
            let file = script("api", &tree_at, 3);
            let (worker_url, _) = scripted_worker(vec![
                vec![told(&tree_at)],
                [
                    vec![told(&tree_at)],
                    sent(EXE, &file),
                    vec![built(&tree_at, &[&file])],
                ]
                .concat(),
            ])
            .await;
            let (api, _) = take_api(worker_url, true).await;
            checkout.cli.url = api;
            let mode = |mode: u32| {
                std::fs::set_permissions(closed, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            mode(0o000);
            let seen = std::fs::canonicalize(&tree_at).is_ok();
            let mut said = Vec::new();
            for line in [LINE, "cargo test --no-run -p api"] {
                let run = checkout
                    .run(line, &["--remote-only"])
                    .env(REFUSE, "1")
                    .output();
                said.push((run.await.unwrap(), line));
            }
            mode(0o755);
            if seen {
                eprintln!("skipped: run as root, who may enter every folder");
                return;
            }
            let [(refused, _), (built_only, _)] = &said[..] else {
                unreachable!()
            };
            assert_eq!(refused.status.code(), Some(78), "{refused:?}");
            assert_eq!(built_only.status.code(), Some(0), "{built_only:?}");
            let (refused, built_only) = (stderr_lines(refused), stderr_lines(built_only));
            let last = refused.last().unwrap();
            let (at, to) = (tree_at.display(), theirs.display());
            let (words, looks) = match made_for_this_checkout {
                true => (
                    format!("an administrator has to look at {at}, which this user cannot see (permission denied): it has to be a link to {}, and this user has to be let into the folders above it", checkout.root().display()),
                    format!("look for this checkout at {at}, which this user cannot see: one that reads a file through env!(\"CARGO_MANIFEST_DIR\") fails"),
                ),
                false => (
                    format!("an administrator has to look at {at}: it leads to {to} now, which this user cannot see (permission denied) and somebody may be using"),
                    format!("look for this checkout at {at}, which leads to {to}, which this user cannot see: one that reads a file through env!(\"CARGO_MANIFEST_DIR\") fails"),
                ),
            };
            assert!(last.ends_with(&words), "{last}");
            for command in ["mkdir -p", "ln -s"] {
                assert!(!last.contains(command), "{last}");
            }
            assert!(
                built_only.iter().any(|line| line.ends_with(&looks)),
                "{built_only:?}"
            );
        }
    }

    /// `--no-run` among cargo's words: the service builds the same line, the executables come back
    /// and none is run, also where they could not run by themselves. Each is named with the words
    /// that start it as cargo would.
    #[tokio::test]
    async fn tests_here_with_no_run_brings_the_executables_and_says_how_to_start_them() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.elsewhere();
        let file = script("api", &tree_at, 3);
        let (worker_url, opened) = scripted_worker(vec![
            vec![told(&tree_at)],
            [
                vec![told(&tree_at)],
                sent(EXE, &file),
                vec![built(&tree_at, &[&file])],
            ]
            .concat(),
        ])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        // The path is known, and that nothing can run at it here: it does not stand in the way.
        let refused = checkout
            .run(LINE, &["--remote-only"])
            .env(REFUSE, "1")
            .output()
            .await
            .unwrap();
        assert_eq!(refused.status.code(), Some(78), "{refused:?}");
        let output = checkout
            .run("cargo test --no-run -p api -- --exact one", &[])
            .env(REFUSE, "1")
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(checkout.cargo_calls().is_empty(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(checkout.kept(), [EXE]);
        assert_eq!(opened.lock().unwrap()[1].hello["command"], SENT);
        let lines = stderr_lines(&output);
        assert_eq!(
            lines.last().map(String::as_str),
            Some("[built remotely: 2.5 s; not run (--no-run)]"),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains(&format!(
                "look for this checkout at {}, which does not lead here",
                tree_at.display()
            ))),
            "{lines:?}"
        );
        // The words that are to start it do.
        let start = lines
            .iter()
            .find_map(|line| line.strip_prefix("contextstream:   "))
            .unwrap_or_else(|| panic!("{lines:?}"));
        let started = std::process::Command::new("sh")
            .args(["-c", start])
            .output()
            .unwrap();
        assert_eq!(started.status.code(), Some(3), "{started:?}");
        let folder = checkout.root().join("crates/api");
        let printed = String::from_utf8_lossy(&started.stdout);
        for line in [
            format!("api cwd={}", folder.display()),
            format!("api manifest={}", folder.display()),
        ] {
            assert!(printed.lines().any(|seen| seen == line), "{printed}");
        }
    }

    /// Two packages' tests take turns in one checkout: each line runs its own executables alone,
    /// and what the other brought is still here, so it is not sent again.
    #[tokio::test]
    async fn tests_here_keeps_what_another_packages_line_brought() {
        const OTHER: &str = "cli-fedcba9876543210";
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let (api_file, cli_file) = (script("api", &tree_at, 0), script("cli", &tree_at, 0));
        let (worker_url, opened) = scripted_worker(vec![
            [sent(EXE, &api_file), vec![built(&tree_at, &[&api_file])]].concat(),
            [sent(OTHER, &cli_file), vec![built(&tree_at, &[&cli_file])]].concat(),
            [same(EXE, &api_file), vec![built(&tree_at, &[&api_file])]].concat(),
        ])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        for (line, runs, not) in [
            (LINE, "api cwd=", "cli cwd="),
            ("cargo test -p cli", "cli cwd=", "api cwd="),
            (LINE, "api cwd=", "cli cwd="),
        ] {
            let output = checkout.run(line, &[]).output().await.unwrap();
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains(runs) && !stdout.contains(not), "{stdout}");
        }
        assert_eq!(checkout.kept(), [EXE, OTHER]);
        let opened = opened.lock().unwrap().clone();
        let have = |index: usize| opened[index].hello["take"].get("have").cloned();
        assert_eq!(have(0), None);
        assert_eq!(have(1), Some(json!({EXE: sha256(&api_file)})));
        assert_eq!(
            have(2),
            Some(json!({EXE: sha256(&api_file), OTHER: sha256(&cli_file)}))
        );
    }

    /// A service that says the path only with what it built: until something here leads to it, the
    /// next runs end before anything is built; once an administrator linked it, the tests are built
    /// and run again.
    #[tokio::test]
    async fn tests_here_says_before_the_next_build_that_its_executables_could_not_run() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.elsewhere();
        let file = script("api", &tree_at, 3);
        let once = [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat();
        let again = [same(EXE, &file), vec![built(&tree_at, &[&file])]].concat();
        let (worker_url, _) = scripted_worker(vec![once, again]).await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let kept_in = checkout.root().join("target/take-back/.built-at");
        for (options, first) in [
            (&["--remote-only"][..], true),
            (&["--remote-only"], false),
            (&[], false),
        ] {
            let output = checkout
                .run(LINE, options)
                .env(REFUSE, "1")
                .output()
                .await
                .unwrap();
            let said = stderr_lines(&output);
            let last = said.last().unwrap();
            assert!(last.contains(&link(&checkout, &tree_at)), "{said:?}");
            // Where nothing was built for it, the line names the file the path was kept in.
            let removed = format!("removing {} has the next run ask", kept_in.display());
            assert_eq!(last.contains(&removed), !first, "{said:?}");
            if options.is_empty() {
                assert_ran_as_typed(&checkout, &output);
            } else {
                assert_eq!(output.status.code(), Some(78), "{output:?}");
                assert!(checkout.cargo_calls().is_empty(), "{output:?}");
            }
            assert_eq!(bodies.lock().unwrap().len(), 1, "{said:?}");
        }
        std::fs::create_dir_all(tree_at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(checkout.root(), &tree_at).unwrap();
        let linked = checkout
            .run(LINE, &["--remote-only"])
            .env(REFUSE, "1")
            .output()
            .await
            .unwrap();
        assert_eq!(linked.status.code(), Some(3), "{linked:?}");
        assert!(
            String::from_utf8_lossy(&linked.stdout).contains(&format!("api through={MARKER}")),
            "{linked:?}"
        );
        assert!(
            !String::from_utf8_lossy(&linked.stderr).contains("namespaces"),
            "{linked:?}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 2);
    }

    /// The service may build the checkout at another path than the last time, one that would do here. The path kept
    /// of the last build then stands in the way of asking, until the file the line names is removed.
    #[tokio::test]
    async fn tests_here_builds_again_once_the_file_of_an_outdated_path_is_removed() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let (worker_url, _) =
            scripted_worker(vec![
                [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat()
            ])
            .await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        std::fs::create_dir_all(checkout.folder()).unwrap();
        std::fs::set_permissions(checkout.folder(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let kept_in = checkout.root().join("target/take-back/.built-at");
        std::fs::write(&kept_in, checkout.elsewhere().to_str().unwrap()).unwrap();
        let run = || {
            checkout
                .run(LINE, &["--remote-only"])
                .env(REFUSE, "1")
                .output()
        };
        let blocked = run().await.unwrap();
        assert_not_run(
            &checkout.cli,
            &blocked,
            "the tests cannot run at the path they are built at: user namespaces are refused here",
        );
        let said = String::from_utf8_lossy(&blocked.stderr);
        assert!(said.contains(kept_in.to_str().unwrap()), "{said}");
        assert!(bodies.lock().unwrap().is_empty());
        std::fs::remove_file(&kept_in).unwrap();
        let asked = run().await.unwrap();
        assert_eq!(asked.status.code(), Some(3), "{asked:?}");
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    /// A library an executable needs that is not here, as `ldd` says it: nothing runs, and the status is `run`'s own,
    /// 75, or 78 with `--remote-only`.
    #[tokio::test]
    async fn tests_here_runs_nothing_where_a_library_is_missing() {
        for (options, status, left) in [(&[][..], 75, 1), (&["--remote-only"], 78, 0)] {
            let mut checkout = Checkout::new();
            let tree_at = checkout.root();
            let ldd = checkout.bin.path().join("ldd");
            std::fs::write(&ldd, "#!/bin/sh\necho '\tlibpq.so.5 => not found'\n").unwrap();
            std::fs::set_permissions(&ldd, std::fs::Permissions::from_mode(0o755)).unwrap();
            let file = script("api", &tree_at, 3);
            let (worker_url, _) =
                scripted_worker(vec![
                    [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat()
                ])
                .await;
            let (api, _) = take_api(worker_url, true).await;
            checkout.cli.url = api;
            let output = checkout.run(LINE, options).output().await.unwrap();
            assert_eq!(output.status.code(), Some(status), "{output:?}");
            assert_eq!(
                stderr_lines(&output).last().map(String::as_str),
                Some(
                    "contextstream: not run: the test executables need what this machine does not \
                     have: libpq.so.5; install it, then run the line again"
                )
            );
            assert!(output.stdout.is_empty(), "{output:?}");
            assert!(checkout.cargo_calls().is_empty(), "{output:?}");
            assert_eq!(receipts(&checkout.cli), left, "{options:?}");
        }
    }

    /// `--remote-only` keeps cargo off this machine and the tests on it.
    #[tokio::test]
    async fn tests_here_with_remote_only_runs_the_executables_here_and_compiles_nothing_here() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let (worker_url, _) =
            scripted_worker(vec![
                [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat()
            ])
            .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout
            .run(LINE, &["--remote-only"])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("api args=--exact one"),
            "{output:?}"
        );
        assert!(checkout.cargo_calls().is_empty(), "{output:?}");
        assert_eq!(receipts(&checkout.cli), 0);

        // Cargo fails there, and the host says that this may be its own fault: cargo's end is the end.
        let mut checkout = Checkout::new();
        let (worker_url, _) = scripted_worker(vec![vec![
            super::output("error: could not compile `api`\n"),
            json_frame(json!({"type": "result", "ran": true, "exit": 101, "seconds": 3.0,
                "environment": {"refused_code": "host_oom", "detail": "the host ran out of memory"}})),
        ]])
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout
            .run(LINE, &["--remote-only"])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(101), "{output:?}");
        assert_eq!(
            stderr_lines(&output).last().map(String::as_str),
            Some("[ran remotely: 3.0 s; exit 101 may be the host's fault, not your change's: the host ran out of memory]")
        );
        assert!(checkout.cargo_calls().is_empty(), "{output:?}");
        assert_eq!(receipts(&checkout.cli), 0);

        // The service ends the build after output, or keeps what was built: "no result", and nothing of it here. Without any
        // output it is "not run", as without the other flag.
        let ended = json!({"type": "result", "ran": false, "exit": 75, "host": "gateway",
            "refused": "the call passed its deadline (600 s)"});
        let kept = json!({"type": "result", "ran": true, "exit": 0, "seconds": 2.5,
            "take": {"refused": "17 executables are over the worker's 16 to send back; run it here"}});
        for (shown, frame, why) in [
            (
                true,
                &ended,
                "the remote run gave no result, so its output above doesn't count: the call passed its deadline (600 s)",
            ),
            (
                true,
                &kept,
                "the service did not send the test executables back: 17 executables are over the worker's 16 to send back",
            ),
            (false, &ended, "the call passed its deadline (600 s)"),
        ] {
            let mut checkout = Checkout::new();
            let mut acts = vec![json_frame(frame.clone())];
            if shown {
                acts.insert(0, super::output("   Compiling api v0.1.0\n"));
            }
            let (worker_url, _) = scripted_worker(vec![acts]).await;
            let (api, _) = take_api(worker_url, true).await;
            checkout.cli.url = api;
            let output = checkout
                .run(LINE, &["--remote-only"])
                .output()
                .await
                .unwrap();
            let what = if shown { "no result" } else { "not run" };
            assert_no_result(&checkout.cli, &output, what, why);
            let last = stderr_lines(&output).pop().unwrap_or_default();
            assert!(!last.contains("run it here"), "{last}");
            assert!(checkout.cargo_calls().is_empty(), "{output:?}");
        }

        // An account that may not take them back: nothing runs, and it says so.
        let mut checkout = Checkout::new();
        let (worker_url, _) = scripted_worker(Vec::new()).await;
        let (api, _) = take_api(worker_url, false).await;
        checkout.cli.url = api;
        let output = checkout
            .run(LINE, &["--remote-only"])
            .output()
            .await
            .unwrap();
        assert_not_run(
            &checkout.cli,
            &output,
            "take-back is not on for this account",
        );
        assert!(checkout.cargo_calls().is_empty(), "{output:?}");
    }

    /// The test switch that refuses namespaces, given as one of the line's own variables: the
    /// executables run with those, and so does the helper that binds the path for each. The
    /// question asked of the kernel before any executable runs is asked as they will run, and the
    /// line runs here as typed; no executable ends 125. So is the one asked before they are built,
    /// where the service says the path then: here it says nothing after it.
    #[tokio::test]
    async fn tests_here_asks_the_kernel_with_the_lines_own_variables() {
        for before in [false, true] {
            let mut checkout = Checkout::new();
            let tree_at = checkout.elsewhere();
            let file = script("api", &tree_at, 3);
            let acts = match before {
                true => vec![told(&tree_at)],
                false => [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat(),
            };
            let (worker_url, _) = scripted_worker(vec![acts]).await;
            let (api, _) = take_api(worker_url, true).await;
            checkout.cli.url = api;
            // Named, as no hint takes a line that begins with a variable.
            let output = checkout
                .run(&format!("{REFUSE}=1 {LINE}"), &["--tool", "check"])
                .output()
                .await
                .unwrap();
            assert_ran_as_typed(&checkout, &output);
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(
                said.contains(&format!(
                    "user namespaces are refused here ({REFUSE} is set)"
                )),
                "{before}: {said}"
            );
            assert!(
                said.contains(&link(&checkout, &tree_at)),
                "{before}: {said}"
            );
        }
    }

    /// A stream that decodes to far more than the size the service named, through the decoder's
    /// own process: what comes out is read no further than that size, the decoder is stopped
    /// while it still has more to give, and the call ends as any stream that did not come whole.
    #[tokio::test]
    async fn tests_here_stops_a_decoder_whose_file_comes_out_larger_than_named() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        // 16 MiB of zeros pack to a few kilobytes: far more than the decoder's pipe holds.
        let mut bomb = file.clone();
        bomb.resize(16 << 20, 0);
        let mut once = frames_of(EXE, &bomb, &sha256(&file), 512 << 10);
        let Act::Frame(b'J', begin) = &once[0] else {
            unreachable!()
        };
        let mut begin: Value = serde_json::from_slice(begin).unwrap();
        begin["bytes"] = json!(file.len());
        once[0] = json_frame(begin);
        once.push(built(&tree_at, &[&file]));
        let (worker_url, _) = scripted_worker(vec![once.clone(), once]).await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output =
            tokio::time::timeout(Duration::from_secs(120), checkout.run(LINE, &[]).output())
                .await
                .expect("run ends")
                .unwrap();
        assert_ran_as_typed(&checkout, &output);
        let why = format!(
            "contextstream: {EXE} came as more than the {} bytes the service named; asking the \
             service once more",
            file.len()
        );
        assert!(
            stderr_lines(&output).contains(&why),
            "{:?}",
            stderr_lines(&output)
        );
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert!(checkout.kept().is_empty(), "{:?}", checkout.kept());
    }

    /// A stream the decoder cannot survive (a panic in it ends its process in a release build,
    /// which aborts on a panic) ends as any stream that did not come whole: a line that says
    /// why, the call once more, then the line here as typed, and nothing of it kept or run.
    #[tokio::test]
    async fn tests_here_runs_the_line_here_when_the_decoder_of_an_executable_dies() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let once = [
            vec![output("   Compiling api v0.1.0\n")],
            sent(EXE, &file),
            vec![built(&tree_at, &[&file])],
        ]
        .concat();
        let (worker_url, _) = scripted_worker(vec![once.clone(), once]).await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout
            .run(LINE, &[])
            .env(DECODER_ABORTS, "1")
            .output()
            .await
            .unwrap();
        assert_ran_as_typed(&checkout, &output);
        let lines = stderr_lines(&output);
        assert!(
            lines.iter().any(|line| line.contains(EXE)
                && line.contains("decoder")
                && line.ends_with("; asking the service once more")),
            "{lines:?}"
        );
        // It was the decoder's process that ended so, and `run` says how.
        let how = format!(
            "the zstd stream of {EXE} was not decoded: its decoder ended with signal: 6 (SIGABRT)"
        );
        let said = |start: &str, end: &str| {
            lines.iter().any(|line| {
                line.strip_prefix(start)
                    .and_then(|rest| rest.strip_prefix(how.as_str()))
                    .is_some_and(|rest| rest.ends_with(end))
            })
        };
        assert!(
            said("contextstream: ", "; asking the service once more"),
            "{lines:?}"
        );
        assert!(
            said(
                "contextstream: running it here instead (",
                ", the second time too)"
            ),
            "{lines:?}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert!(checkout.kept().is_empty(), "{:?}", checkout.kept());
    }

    /// An executable of several megabytes, more than the pipes to and from its decoder hold at
    /// once: its stream goes in while what it decodes to comes out, and the file verifies.
    #[tokio::test]
    async fn tests_here_takes_back_an_executable_larger_than_its_decoders_pipes() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        // The shell reads no further than `exit`: what follows only makes the file large, and
        // packs to about half its size.
        let mut file = script("api", &tree_at, 3);
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        while file.len() < 6 << 20 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            file.extend_from_slice(format!("# {state:016x}\n").as_bytes());
        }
        let frames = sent(EXE, &file);
        assert!(frames.len() > 4, "{} frames", frames.len());
        let (worker_url, _) =
            scripted_worker(vec![[frames, vec![built(&tree_at, &[&file])]].concat()]).await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{:?}", stderr_lines(&output));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("api through={MARKER}")),
            "{stdout}"
        );
        assert_eq!(checkout.kept(), [EXE]);
        assert!(std::fs::read(checkout.folder().join(EXE)).unwrap() == file);
    }

    /// A stream that is no zstd: its decoder says so and ends, and `run` passes that on.
    #[tokio::test]
    async fn tests_here_says_why_the_stream_of_an_executable_was_not_decoded() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let mut once = sent(EXE, &file);
        once[1] = Act::Frame(b'A', b"no zstd at all".to_vec());
        once.push(built(&tree_at, &[&file]));
        let (worker_url, _) = scripted_worker(vec![once.clone(), once]).await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_ran_as_typed(&checkout, &output);
        let lines = stderr_lines(&output);
        let why = format!(
            "contextstream: the zstd stream of {EXE} was not decoded: it is no zstd stream this \
             client reads ("
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with(&why)
                    && line.ends_with("; asking the service once more")),
            "{lines:?}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert!(checkout.kept().is_empty(), "{:?}", checkout.kept());
    }

    /// The decoder itself, run for real: the stream on its input comes out decoded on its
    /// output, a stream that is none ends it with a line that says why, and a panic in it (an
    /// abort, in a release build) ends its own process and no other.
    #[test]
    fn the_decoder_helper_decodes_its_input_and_ends_alone_when_it_cannot() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;
        use std::process::Stdio;
        let decoded = |input: &[u8], aborts: bool| {
            let mut helper = std::process::Command::new(BIN);
            helper
                .arg("__zstd-decode")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if aborts {
                helper.env(DECODER_ABORTS, "1");
            }
            let mut helper = helper.spawn().unwrap();
            // A helper that has ended takes no more of it.
            let _ = helper.stdin.take().unwrap().write_all(input);
            helper.wait_with_output().unwrap()
        };
        // Small enough to wait in the helper's pipes while its input is written.
        let file = b"a test executable\n".repeat(2000);
        let packed = ruzstd::encoding::compress_to_vec(
            file.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let whole = decoded(&packed, false);
        assert!(whole.status.success(), "{whole:?}");
        assert!(whole.stdout == file);
        assert!(whole.stderr.is_empty(), "{whole:?}");
        let none = decoded(b"#!/bin/sh\nexit 0\n", false);
        assert_eq!(none.status.code(), Some(1), "{none:?}");
        assert!(none.stdout.is_empty(), "{none:?}");
        let said = String::from_utf8_lossy(&none.stderr);
        assert!(
            said.starts_with("contextstream: it is no zstd stream this client reads ("),
            "{said}"
        );
        let aborted = decoded(&packed, true);
        assert_eq!(aborted.status.signal(), Some(6), "{aborted:?}");
        assert!(aborted.stdout.is_empty(), "{aborted:?}");
    }

    /// One name for two executables: the second would take the first's place and run twice, a
    /// green run in which the first one's tests never ran. Nothing of it is kept or run.
    #[tokio::test]
    async fn tests_here_runs_nothing_when_the_service_names_one_executable_twice() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let (first, second) = (script("first", &tree_at, 1), script("second", &tree_at, 0));
        let once = [
            sent(EXE, &first),
            sent(EXE, &second),
            vec![built(&tree_at, &[&first, &second])],
        ]
        .concat();
        let (worker_url, _) = scripted_worker(vec![once.clone(), once]).await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_ran_as_typed(&checkout, &output);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("first args=") && !stdout.contains("second args="),
            "{stdout}"
        );
        let lines = stderr_lines(&output);
        assert!(
            lines
                .iter()
                .any(|line| line.contains(EXE) && line.contains("twice")),
            "{lines:?}"
        );
        assert_eq!(bodies.lock().unwrap().len(), 2);
        assert!(checkout.kept().is_empty(), "{:?}", checkout.kept());
    }

    /// `target` is a link into the folder the tmpfs would go on: bound there, no executable
    /// would be found. That is known before any of them runs.
    #[tokio::test]
    async fn tests_here_runs_the_line_here_when_binding_would_cover_the_take_back_folder() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.elsewhere();
        let builds = std::fs::canonicalize(checkout.elsewhere.path())
            .unwrap()
            .join("builds");
        std::fs::create_dir(&builds).unwrap();
        std::os::unix::fs::symlink(&builds, checkout.cli.repo.path().join("target")).unwrap();
        let file = script("api", &tree_at, 3);
        let (worker_url, _) =
            scripted_worker(vec![
                [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat()
            ])
            .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_ran_as_typed(&checkout, &output);
        let said = String::from_utf8_lossy(&output.stderr);
        let folder = builds.join("take-back");
        assert!(
            said.contains(&format!(
                "the take-back folder {} lies under",
                folder.display()
            )),
            "{said}"
        );
    }

    /// Where nothing ignores `target`, what take-back keeps there is still nothing git lists:
    /// not for `git add -A`, and not for the snapshot of the next call.
    #[tokio::test]
    async fn tests_here_leaves_nothing_for_git_to_list_where_target_is_not_ignored() {
        let mut checkout = Checkout::new();
        std::fs::remove_file(checkout.cli.repo.path().join(".gitignore")).unwrap();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 3);
        let (worker_url, _) =
            scripted_worker(vec![
                [sent(EXE, &file), vec![built(&tree_at, &[&file])]].concat()
            ])
            .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert_eq!(checkout.kept(), [EXE]);
        let listed = std::process::Command::new("git")
            .args(["status", "--porcelain", "--untracked-files=all", "--"])
            .arg("target")
            .current_dir(checkout.cli.repo.path())
            .env("HOME", checkout.cli.home.path())
            .output()
            .unwrap();
        assert!(listed.status.success(), "{listed:?}");
        assert_eq!(String::from_utf8_lossy(&listed.stdout), "");
    }

    /// The helper itself, run for real: inside, the checkout is seen at the bound path, the
    /// folder the tmpfs covers shows nothing else, and the user is itself; outside nothing
    /// changed. Skipped where the kernel refuses user namespaces to this user.
    #[test]
    fn the_bound_path_helper_binds_the_checkout_for_its_own_process_only() {
        if let Some(why) = namespaces_refused() {
            eprintln!("skipped: user namespaces are refused here ({why})");
            return;
        }
        let elsewhere = tempfile::tempdir().unwrap();
        let elsewhere = std::fs::canonicalize(elsewhere.path()).unwrap();
        std::fs::write(elsewhere.join("covered.txt"), b"covered").unwrap();
        let tree = tempfile::tempdir().unwrap();
        let tree = std::fs::canonicalize(tree.path()).unwrap();
        std::fs::write(tree.join("marker.txt"), MARKER).unwrap();
        let at = elsewhere.join("at/family/tree");
        let output = std::process::Command::new(BIN)
            .arg("__bound-exec")
            .arg("--at")
            .arg(&at)
            .arg("--tree")
            .arg(&tree)
            .arg("--cwd")
            .arg(&tree)
            .args(["--", "/bin/sh", "-c"])
            .arg(format!(
                "pwd; cat '{}/marker.txt'; echo; ls '{}'; id -u",
                at.display(),
                elsewhere.display()
            ))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let uid = std::process::Command::new("id").arg("-u").output().unwrap();
        let uid = String::from_utf8(uid.stdout).unwrap();
        let shown = tree.display().to_string();
        let seen = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            seen.lines().collect::<Vec<_>>(),
            [shown.as_str(), MARKER, "at", uid.trim()]
        );
        assert!(!at.exists());
        assert!(elsewhere.join("covered.txt").exists());
    }

    // ---- The client acknowledges what it takes, and the service sends one window ahead ---------

    /// How long a worker that paces itself waits for an acknowledgement before it ends the call.
    const STARVED: Duration = Duration::from_secs(20);
    const MIB: u64 = 1 << 20;

    /// What a worker that paces itself by the client's acknowledgements saw of one socket.
    #[derive(Debug, Clone, Default)]
    struct Paced {
        hello: Value,
        /// Each `take_ack` the client sent: the bytes it named, and the payload bytes of the `A`
        /// frames this worker had sent by then.
        acks: Vec<(u64, u64)>,
        /// Each `artifact_end` sent after bytes: the payload bytes of the `A` frames sent by
        /// then, and whether an acknowledgement came after it.
        ends: Vec<(u64, bool)>,
        /// Why the worker ended the call: the acknowledgement it waited for did not come.
        starved: Option<&'static str>,
        /// The worker read the end of the socket: what it saw of it is complete.
        ended: bool,
    }

    /// Wait until `enough` holds of what the client acknowledged, the largest count it named and
    /// how many acknowledgements it sent; false when it does not within [`STARVED`], or the
    /// client is gone.
    async fn acknowledged(
        acked: &mut tokio::sync::watch::Receiver<(u64, usize)>,
        enough: impl Fn((u64, usize)) -> bool,
    ) -> bool {
        let waited = async {
            loop {
                let state = *acked.borrow();
                if enough(state) {
                    return true;
                }
                if acked.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::time::timeout(STARVED, waited).await.unwrap_or(false)
    }

    /// One socket of a [`pacing_worker`].
    async fn pace(
        stream: tokio::net::TcpStream,
        acts: Vec<Act>,
        window: Option<u64>,
        log: Arc<Mutex<Vec<Paced>>>,
    ) {
        let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut sink, mut stream) = socket.split();
        let mut buffer = FrameBuffer::default();
        let mut received = Vec::new();
        while received.len() < 2 {
            let Some(Ok(Message::Binary(bytes))) = stream.next().await else {
                return;
            };
            buffer.push(&bytes);
            while let Some(frame) = buffer.next_frame().unwrap() {
                received.push(frame);
            }
        }
        let hello: Value = serde_json::from_slice(&received[0].1).unwrap();
        assert_eq!(received[1].0, b'D', "the pack is sent as always");
        let index = {
            let mut log = log.lock().unwrap();
            log.push(Paced {
                hello,
                ..Paced::default()
            });
            log.len() - 1
        };
        let sent = Arc::new(AtomicU64::new(0));
        let (told, mut acked) = tokio::sync::watch::channel((0_u64, 0_usize));
        // What the client sends while the frames go out: its acknowledgements are noted as
        // they come, each with what had been sent by then.
        let reader = tokio::spawn({
            let (log, sent) = (log.clone(), sent.clone());
            async move {
                while let Some(Ok(message)) = stream.next().await {
                    let Message::Binary(bytes) = message else {
                        continue;
                    };
                    buffer.push(&bytes);
                    while let Some((kind, payload)) = buffer.next_frame().unwrap() {
                        let frame: Value = if kind == b'J' {
                            serde_json::from_slice(&payload).unwrap_or_default()
                        } else {
                            Value::Null
                        };
                        if frame["type"] != "take_ack" {
                            continue;
                        }
                        let received = frame["received"].as_u64().expect("a count of bytes");
                        log.lock().unwrap()[index]
                            .acks
                            .push((received, sent.load(Ordering::SeqCst)));
                        told.send_modify(|(most, count)| {
                            *most = (*most).max(received);
                            *count += 1;
                        });
                    }
                }
                log.lock().unwrap()[index].ended = true;
            }
        });
        let mut starved = None;
        // The payload bytes of the `A` frames sent since the last `artifact_end`.
        let mut of_this_file = 0_u64;
        for act in acts {
            let Act::Frame(kind, payload) = act else {
                // A cut: the connection ends with no closing frame.
                reader.abort();
                return;
            };
            let frame: Value = if kind == b'J' {
                serde_json::from_slice(&payload).unwrap_or_default()
            } else {
                Value::Null
            };
            let ends_a_file = frame["type"] == "artifact_end" && of_this_file > 0;
            let total = sent.load(Ordering::SeqCst);
            if kind == b'A' {
                // An `A` frame goes out only while less than one window is unacknowledged.
                if let Some(window) = window {
                    let open = |(most, _): (u64, usize)| total.saturating_sub(most) < window;
                    if !acknowledged(&mut acked, open).await {
                        starved = Some("the window stayed full");
                        break;
                    }
                }
                sent.fetch_add(payload.len() as u64, Ordering::SeqCst);
                of_this_file += payload.len() as u64;
            }
            if ends_a_file && !acknowledged(&mut acked, |(most, _)| most >= total).await {
                starved = Some("the bytes of a file were not all acknowledged");
                break;
            }
            let before = acked.borrow().1;
            if sink
                .send(Message::binary(encode_frame(kind, &payload)))
                .await
                .is_err()
            {
                break;
            }
            if ends_a_file {
                let after = acknowledged(&mut acked, |(_, count)| count > before).await;
                log.lock().unwrap()[index].ends.push((total, after));
                if !after {
                    starved = Some("no acknowledgement came after the end of a file");
                    break;
                }
                of_this_file = 0;
            }
        }
        if let Some(why) = starved {
            // As the service ends a call whose client stopped acknowledging: no result.
            log.lock().unwrap()[index].starved = Some(why);
            let _ = sink.close().await;
        }
        // Hold the socket until the client ends it.
        let _ = reader.await;
    }

    /// A worker that paces itself as the service does: each socket gets its own acts, in the
    /// order the sockets are opened, and what the client sends meanwhile is read. Before the
    /// `artifact_end` of a file whose bytes it sent, it waits until the client has acknowledged
    /// all of them, and after it for one acknowledgement more. With a `window`, an `A` frame goes
    /// out only while fewer payload bytes than that are sent and not acknowledged. An
    /// acknowledgement that does not come within [`STARVED`] ends the call with no result.
    async fn pacing_worker(
        scripts: Vec<Vec<Act>>,
        window: Option<u64>,
    ) -> (String, Arc<Mutex<Vec<Paced>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut scripts = scripts.into_iter();
            while let Ok((stream, _)) = listener.accept().await {
                let acts = scripts.next().unwrap_or_default();
                tokio::spawn(pace(stream, acts, window, log.clone()));
            }
        });
        (url, seen)
    }

    /// What the worker saw of its sockets, once it read the end of the first `sockets` of them
    /// (a minute at most: it notes the end on a task of its own).
    async fn paced(seen: &Mutex<Vec<Paced>>, sockets: usize) -> Vec<Paced> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let now = seen.lock().unwrap().clone();
            let ended = now.len() >= sockets && now.iter().take(sockets).all(|socket| socket.ended);
            if ended || Instant::now() >= deadline {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A test executable of `bytes` bytes that pack to nearly as many. The shell reads no further
    /// than its `exit`; what follows is one comment line of bytes zstd cannot make much smaller.
    fn large(label: &str, tree_at: &Path, exit: i32, bytes: usize) -> Vec<u8> {
        let mut file = script(label, tree_at, exit);
        file.push(b'#');
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        while file.len() < bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            file.extend(state.to_le_bytes().map(|byte| byte | 0x80));
        }
        file.truncate(bytes);
        file
    }

    /// The payload bytes of the `A` frames among `acts`.
    fn travelling(acts: &[Act]) -> u64 {
        acts.iter()
            .map(|act| match act {
                Act::Frame(b'A', payload) => payload.len() as u64,
                _ => 0,
            })
            .sum()
    }

    /// The acknowledgements of one socket: each names all that was taken so far and no more
    /// than had been sent by then, one comes for every 4 MiB at least, and the last names `all`.
    fn assert_acknowledged(socket: &Paced, all: u64) {
        assert_eq!(socket.starved, None, "{:?}", socket.acks);
        let mut last = 0;
        for (received, sent) in &socket.acks {
            assert!(*received >= last, "the count only grows: {:?}", socket.acks);
            assert!(
                received <= sent,
                "no more is named than was sent: {:?}",
                socket.acks
            );
            assert!(
                received - last <= 4 * MIB,
                "one comes for every 4 MiB at least: {:?}",
                socket.acks
            );
            last = *received;
        }
        assert_eq!(last, all, "{:?}", socket.acks);
    }

    /// The hello says that this client acknowledges. While two executables come back, the
    /// first of several mebibytes, the service is told what was taken as it is taken: the count
    /// is of the call, so the second executable's goes on from the first's, and one
    /// acknowledgement follows the end of each.
    #[tokio::test]
    async fn tests_here_acknowledges_what_it_takes_of_the_executables_as_they_come() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let first = large("first", &tree_at, 0, 6 << 20);
        let second = large("second", &tree_at, 3, 3 << 19);
        let one = sent("api-1111111111111111", &first);
        let two = sent("api_two-2222222222222222", &second);
        let (of_one, of_two) = (travelling(&one), travelling(&two));
        assert!(of_one > 4 * MIB, "{of_one} bytes travel");
        let (worker_url, seen) = pacing_worker(
            vec![[one, two, vec![built(&tree_at, &[&first, &second])]].concat()],
            None,
        )
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{:?}", stderr_lines(&output));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("first args=--exact one"), "{stdout}");
        assert!(stdout.contains("second args=--exact one"), "{stdout}");
        let seen = paced(&seen, 1).await;
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].hello["take"]["ack"], 1, "{}", seen[0].hello["take"]);
        assert_acknowledged(&seen[0], of_one + of_two);
        assert_eq!(seen[0].ends, [(of_one, true), (of_one + of_two, true)]);
    }

    /// A service that sends no further than one mebibyte ahead of what was acknowledged sends
    /// a file of several to its end: the client does not wait for the end of a file to say what
    /// it has taken of it.
    #[tokio::test]
    async fn tests_here_acknowledges_before_the_end_of_a_file_so_a_service_that_waits_goes_on() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = large("api", &tree_at, 3, 6 << 20);
        let frames = sent(EXE, &file);
        let travels = travelling(&frames);
        assert!(travels > 4 * MIB, "{travels} bytes travel");
        let (worker_url, seen) = pacing_worker(
            vec![[frames, vec![built(&tree_at, &[&file])]].concat()],
            Some(MIB),
        )
        .await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{:?}", stderr_lines(&output));
        assert_eq!(bodies.lock().unwrap().len(), 1, "one call was enough");
        assert!(std::fs::read(checkout.folder().join(EXE)).unwrap() == file);
        let seen = paced(&seen, 1).await;
        assert_eq!(seen.len(), 1);
        assert_acknowledged(&seen[0], travels);
    }

    /// An executable that is here already sends no byte, and nothing is acknowledged for it.
    #[tokio::test]
    async fn tests_here_acknowledges_nothing_for_an_executable_that_is_here_already() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = script("api", &tree_at, 0);
        let whole = sent(EXE, &file);
        let travels = travelling(&whole);
        let (worker_url, seen) = pacing_worker(
            vec![
                [whole, vec![built(&tree_at, &[&file])]].concat(),
                [same(EXE, &file), vec![built(&tree_at, &[&file])]].concat(),
            ],
            None,
        )
        .await;
        let (api, _) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        for _ in 0..2 {
            let output = checkout.run(LINE, &[]).output().await.unwrap();
            assert_eq!(output.status.code(), Some(0), "{:?}", stderr_lines(&output));
        }
        let seen = paced(&seen, 2).await;
        assert_eq!(seen.len(), 2);
        assert_acknowledged(&seen[0], travels);
        assert_eq!(seen[1].hello["take"]["ack"], 1, "{}", seen[1].hello["take"]);
        assert_eq!(seen[1].hello["take"]["have"], json!({EXE: sha256(&file)}));
        assert!(seen[1].ended, "the second call was read to its end");
        assert!(
            seen[1].acks.is_empty(),
            "nothing came, so nothing is acknowledged: {:?}",
            seen[1].acks
        );
    }

    /// The call made once more counts from nothing: what the first call took is not named to
    /// the second, which has sent none of it.
    #[tokio::test]
    async fn tests_here_counts_from_nothing_when_the_call_is_made_once_more() {
        let mut checkout = Checkout::new();
        let tree_at = checkout.root();
        let file = large("api", &tree_at, 3, 2 << 20);
        let wrong = frames_of(EXE, &file, &sha256(b"another file"), 512 << 10);
        let right = sent(EXE, &file);
        let travels = travelling(&right);
        assert!(travels > MIB, "{travels} bytes travel");
        let (worker_url, seen) = pacing_worker(
            vec![
                [wrong, vec![built(&tree_at, &[&file])]].concat(),
                [right, vec![built(&tree_at, &[&file])]].concat(),
            ],
            None,
        )
        .await;
        let (api, bodies) = take_api(worker_url, true).await;
        checkout.cli.url = api;
        let output = checkout.run(LINE, &[]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(3), "{:?}", stderr_lines(&output));
        assert_eq!(bodies.lock().unwrap().len(), 2);
        let seen = paced(&seen, 2).await;
        assert_eq!(seen.len(), 2);
        // Each call's count is its own: the second names no more than the second sent.
        assert_acknowledged(&seen[0], travels);
        assert_acknowledged(&seen[1], travels);
    }
}

/// The session grant: a command the API described to an earlier `run`, in a workspace whose
/// grant is kept on disk, goes straight to the grant's session, and the API is asked for
/// nothing. Each `run` is a process of its own, so everything it finds was kept on disk.
mod session_grant {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    const GRANT: &str = "/api/v1/mcp/hosted-tools/grant";

    /// What the stand-in API saw.
    #[derive(Default)]
    struct ApiSeen {
        /// Every request, whatever it was for.
        requests: AtomicUsize,
        calls: AtomicUsize,
        grants: AtomicUsize,
        /// The API has answered a request for a grant.
        grant_answered: AtomicBool,
        grant_bodies: Mutex<Vec<Value>>,
    }

    /// How the stand-in API answers.
    #[derive(Clone, Default)]
    struct ApiPlan {
        /// Its answers to a request for a grant, in order (the last one again after that):
        /// a grant with this many seconds left (429 for none left), or 403.
        grants: Vec<Option<u64>>,
        /// How long every answer takes.
        latency: Duration,
        /// How much longer the answer to a request for a grant takes.
        grant_latency: Duration,
    }

    fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn grant_token(number: usize) -> String {
        format!("mcg1.grant-{number}.signature")
    }

    /// An API that describes every call to `check` as one for a token's stream at `run_url`,
    /// and answers for grants of sessions at `session_url` as `plan` says.
    async fn grant_api(
        run_url: String,
        session_url: String,
        plan: ApiPlan,
    ) -> (String, Arc<ApiSeen>) {
        let seen = Arc::new(ApiSeen::default());
        let catalog_route = {
            let (seen, plan) = (seen.clone(), plan.clone());
            get(move || {
                let (seen, plan) = (seen.clone(), plan.clone());
                async move {
                    seen.requests.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(plan.latency).await;
                    Json(json!({"success": true, "data": catalog()}))
                }
            })
        };
        let call_route = {
            let (seen, plan) = (seen.clone(), plan.clone());
            post(move |Json(body): Json<Value>| {
                let (seen, plan, run_url) = (seen.clone(), plan.clone(), run_url.clone());
                async move {
                    seen.requests.fetch_add(1, Ordering::SeqCst);
                    seen.calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(plan.latency).await;
                    // The repository's key is the API's to make, from who the repository is.
                    let repo = &body["checkout"]["repo"];
                    let repo_key = mcp_tools::domains::hosted_tools::prepare_repo_key(
                        repo["name"].as_str().unwrap(),
                        repo["origin_sha256"].as_str().unwrap(),
                    );
                    Json(json!({
                        "call": {"id": CALL_ID},
                        "stream": {
                            "url": run_url, "token": "one-call", "protocol": "frames/1",
                            "request": {"id": CALL_ID, "repo_key": repo_key,
                                "command": body["arguments"]["command"], "timeout_s": 60, "wait_s": 5}
                        }
                    }))
                }
            })
        };
        let grant_route = {
            let (seen, plan) = (seen.clone(), plan.clone());
            post(move |Json(body): Json<Value>| {
                let (seen, plan, session_url) = (seen.clone(), plan.clone(), session_url.clone());
                async move {
                    seen.requests.fetch_add(1, Ordering::SeqCst);
                    let asked = seen.grants.fetch_add(1, Ordering::SeqCst);
                    seen.grant_bodies.lock().unwrap().push(body);
                    tokio::time::sleep(plan.latency + plan.grant_latency).await;
                    seen.grant_answered.store(true, Ordering::SeqCst);
                    match plan.grants.get(asked).or(plan.grants.last()) {
                        Some(Some(0)) => (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({"success": false, "error": {"code": "RATE_LIMITED",
                                "message": "Too many checks were started in the last minute; wait a moment."}})),
                        ),
                        Some(Some(left_s)) => (
                            StatusCode::OK,
                            Json(json!({"success": true, "data": {
                                "grant": grant_token(asked + 1),
                                "exp": unix_now() + left_s,
                                "url": session_url,
                            }})),
                        ),
                        _ => (
                            StatusCode::FORBIDDEN,
                            Json(json!({"success": false, "error": {"code": "FORBIDDEN",
                                "message": "Session grants are not enabled for this account."}})),
                        ),
                    }
                }
            })
        };
        let other = {
            let seen = seen.clone();
            move || {
                let seen = seen.clone();
                async move {
                    seen.requests.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NOT_FOUND
                }
            }
        };
        let url = serve(
            Router::new()
                .route(CATALOG, catalog_route)
                .route(CALL, call_route)
                .route(GRANT, grant_route)
                .fallback(other),
        )
        .await;
        (url, seen)
    }

    /// What the stand-in service does with a stream opened on a session.
    #[derive(Clone, Copy)]
    enum OnSession {
        /// Run it: the output, the result, and the stream's end.
        Answer,
        /// Close the session with this code, and no answer.
        Close(u16),
        /// Refuse the grant: a result that ran nothing, the stream's and the socket's end, and
        /// close 1008.
        Refuse,
        /// Output, then a result that says nothing ran (exit 2), and the stream's end.
        OutputThenDeclined,
        /// A run that goes on until it is cancelled: its first line, and nothing after it.
        FirstLine,
    }

    /// What the stand-in service saw.
    #[derive(Default)]
    struct ServiceSeen {
        /// Each socket's path and `Authorization`, in the order they were opened.
        sockets: Vec<(String, Option<String>)>,
        /// The hello of each stream opened on a session, with its number.
        streams: Vec<(u32, Value)>,
        /// The hello of each call with a token.
        runs: Vec<Value>,
        /// How the client ended each session: the code of its closing frame, or none.
        session_ends: Vec<Option<u16>>,
        /// When a stream was cancelled.
        cancelled: Vec<Instant>,
    }

    impl ServiceSeen {
        fn sessions(&self) -> Vec<String> {
            self.sockets
                .iter()
                .filter(|(path, _)| path == "/v2/session")
                .map(|(_, authorization)| authorization.clone().unwrap_or_default())
                .collect()
        }
    }

    type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    fn record(kind: u8, stream: u32, payload: &[u8]) -> Message {
        let mut record = vec![kind];
        record.extend_from_slice(&stream.to_be_bytes());
        record.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        record.extend_from_slice(payload);
        Message::binary(record)
    }

    /// The frames of a run that printed and exited with 23.
    fn ran_frames() -> Vec<u8> {
        let result = json!({"type": "result", "ran": true, "exit": 23});
        [
            encode_frame(b'O', b"remote-output"),
            encode_frame(b'J', result.to_string().as_bytes()),
        ]
        .concat()
    }

    /// A call with a token, as the service answers one today: after `redeem`, the time it
    /// takes to ask the API about the token.
    async fn serve_run(mut socket: Socket, redeem: Duration, seen: Arc<Mutex<ServiceSeen>>) {
        let mut buffer = FrameBuffer::default();
        let mut received = Vec::new();
        while received.len() < 2 {
            let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
                return;
            };
            buffer.push(&bytes);
            while let Some(frame) = buffer.next_frame().unwrap() {
                received.push(frame);
            }
        }
        let hello = serde_json::from_slice(&received[0].1).unwrap();
        seen.lock().unwrap().runs.push(hello);
        tokio::time::sleep(redeem).await;
        let _ = socket.send(Message::binary(ran_frames())).await;
        while socket.next().await.is_some() {}
    }

    /// A session: each stream opened on it gets the next of `script` (the last again after
    /// that), once its hello and pack have come.
    async fn serve_session(
        mut socket: Socket,
        script: Arc<Mutex<Vec<OnSession>>>,
        seen: Arc<Mutex<ServiceSeen>>,
    ) {
        let mut buffer = FrameBuffer::default();
        let mut received: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut open = 0u32;
        let mut ended = None;
        while let Some(Ok(message)) = socket.next().await {
            let bytes = match message {
                Message::Binary(bytes) => bytes,
                Message::Close(frame) => {
                    ended = Some(frame.map_or(1005, |frame| u16::from(frame.code)));
                    continue;
                }
                _ => continue,
            };
            let stream = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
            match bytes[0] {
                1 => {
                    open = stream;
                    buffer = FrameBuffer::default();
                    received.clear();
                    buffer.push(&bytes[9..]);
                }
                2 if stream == open => buffer.push(&bytes[9..]),
                3 => {
                    seen.lock().unwrap().cancelled.push(Instant::now());
                    let _ = socket.send(record(4, stream, &[])).await;
                    continue;
                }
                _ => continue,
            }
            while let Some(frame) = buffer.next_frame().unwrap() {
                received.push(frame);
            }
            if received.len() < 2 {
                continue;
            }
            let hello = serde_json::from_slice(&received[0].1).unwrap();
            seen.lock().unwrap().streams.push((stream, hello));
            open = 0;
            received.clear();
            let step = {
                let mut script = script.lock().unwrap();
                if script.len() > 1 {
                    script.remove(0)
                } else {
                    script[0]
                }
            };
            match step {
                OnSession::Answer => {
                    let _ = socket.send(record(2, stream, &ran_frames())).await;
                    let _ = socket.send(record(4, stream, &[])).await;
                }
                OnSession::Close(code) => {
                    let frame = tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: code.into(),
                        reason: "".into(),
                    };
                    let _ = socket.close(Some(frame)).await;
                }
                OnSession::OutputThenDeclined => {
                    let refusal = json!({"type": "result", "ran": false, "exit": 2,
                        "refused": "the hello's timeout is over the grant's limit", "host": "gateway"});
                    let frames = [
                        encode_frame(b'O', b"remote-output"),
                        encode_frame(b'J', refusal.to_string().as_bytes()),
                    ]
                    .concat();
                    let _ = socket.send(record(2, stream, &frames)).await;
                    let _ = socket.send(record(4, stream, &[])).await;
                }
                OnSession::FirstLine => {
                    let frame = encode_frame(b'O', b"one\n");
                    let _ = socket.send(record(2, stream, &frame)).await;
                }
                OnSession::Refuse => {
                    let refusal = json!({"type": "result", "ran": false, "exit": 2,
                        "refused": "the session grant is not one this service takes", "host": "gateway"});
                    let frame = encode_frame(b'J', refusal.to_string().as_bytes());
                    let _ = socket.send(record(2, stream, &frame)).await;
                    let _ = socket.send(record(4, stream, &[1])).await;
                    let frame = tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: 1008.into(),
                        reason: "".into(),
                    };
                    let _ = socket.close(Some(frame)).await;
                }
            }
        }
        seen.lock().unwrap().session_ends.push(ended);
    }

    /// A stand-in service: where it takes a call with a token, where it takes a session, and
    /// what it saw.
    #[allow(clippy::result_large_err)]
    async fn service(
        script: Vec<OnSession>,
        redeem: Duration,
    ) -> (String, String, Arc<Mutex<ServiceSeen>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(ServiceSeen::default()));
        let script = Arc::new(Mutex::new(script));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (log, script) = (log.clone(), script.clone());
                tokio::spawn(async move {
                    let head = Arc::new(Mutex::new(None));
                    let capture = head.clone();
                    let Ok(socket) = tokio_tungstenite::accept_hdr_async(
                        stream,
                        move |request: &Request, response: Response| {
                            let authorization = request
                                .headers()
                                .get("authorization")
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_string);
                            *capture.lock().unwrap() =
                                Some((request.uri().path().to_string(), authorization));
                            Ok(response)
                        },
                    )
                    .await
                    else {
                        return;
                    };
                    let (path, authorization) = head.lock().unwrap().take().unwrap();
                    log.lock()
                        .unwrap()
                        .sockets
                        .push((path.clone(), authorization));
                    if path == "/v2/session" {
                        serve_session(socket, script, log).await;
                    } else {
                        serve_run(socket, redeem, log).await;
                    }
                });
            }
        });
        (
            format!("ws://{address}/v1/run"),
            format!("ws://{address}/v2/session"),
            seen,
        )
    }

    /// A checkout, an API and a service for it.
    struct Scene {
        cli: Cli,
        api: Arc<ApiSeen>,
        service: Arc<Mutex<ServiceSeen>>,
    }

    /// How long a call with a token takes at the stand-in service, so that the grant asked for
    /// beside it has come before its process ends, as with a command that takes any time.
    const RUN_TAKES: Duration = Duration::from_millis(300);

    impl Scene {
        async fn begin(plan: ApiPlan, script: Vec<OnSession>) -> Self {
            Self::begin_taking(plan, script, RUN_TAKES).await
        }

        async fn begin_taking(plan: ApiPlan, script: Vec<OnSession>, redeem: Duration) -> Self {
            let (run_url, session_url, service) = service(script, redeem).await;
            let (url, api) = grant_api(run_url, session_url, plan).await;
            Self {
                cli: Cli::new(url),
                api,
                service,
            }
        }

        async fn run(&self) -> Output {
            self.cli.run(&[]).output().await.unwrap()
        }

        /// The files kept for grants (`grant`) or for what the API made of calls (`request`).
        fn kept(&self, kind: &str) -> Vec<std::path::PathBuf> {
            let folder = self.cli.hints_dir().join("session-grants");
            let Ok(entries) = std::fs::read_dir(folder) else {
                return Vec::new();
            };
            entries
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    let name = path.file_name().unwrap().to_string_lossy().to_string();
                    name.starts_with(kind) && name.ends_with(".json")
                })
                .collect()
        }

        /// Whether a grant with `least_s` seconds or more left is kept.
        fn grant_kept(&self, least_s: u64) -> bool {
            self.kept("grant").iter().any(|path| {
                let kept: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                kept["exp"]
                    .as_u64()
                    .is_some_and(|exp| exp >= unix_now() + least_s)
            })
        }

        /// Run the command, if need be, until what a later run needs is on disk: the grant
        /// and what the API made of the call. On a host too busy for the grant to come before
        /// a run's process ends, the next run asks again.
        async fn primed(&self) {
            for _ in 0..10 {
                if self.grant_kept(60) && !self.kept("request").is_empty() {
                    return;
                }
                let output = self.run().await;
                assert_eq!(output.status.code(), Some(23), "{output:?}");
            }
            panic!("no grant came to be kept on disk");
        }

        fn requests(&self) -> usize {
            self.api.requests.load(Ordering::SeqCst)
        }

        fn calls(&self) -> usize {
            self.api.calls.load(Ordering::SeqCst)
        }

        fn grants(&self) -> usize {
            self.api.grants.load(Ordering::SeqCst)
        }

        fn sessions(&self) -> Vec<String> {
            self.service.lock().unwrap().sessions()
        }

        /// Wait, a minute at most, until the service has read the end of `count` sessions.
        async fn sessions_ended(&self, count: usize) -> Vec<Option<u16>> {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let ends = self.service.lock().unwrap().session_ends.clone();
                if ends.len() >= count || Instant::now() >= deadline {
                    return ends;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    /// What a run showed: its exit status, its output, and its own lines.
    fn shown(output: &Output) -> (Option<i32>, String, Vec<String>) {
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).to_string(),
            stderr_lines(output),
        )
    }

    fn one_grant() -> ApiPlan {
        ApiPlan {
            grants: vec![Some(300)],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_repeated_run_goes_straight_to_the_grants_session_and_asks_the_api_for_nothing() {
        let scene = Scene::begin(one_grant(), vec![OnSession::Answer]).await;
        // The first run is made as before: the API describes the call, and the workspace's
        // grant is asked for beside it.
        let first = scene.run().await;
        assert_eq!(first.status.code(), Some(23), "{first:?}");
        assert_eq!(first.stdout, b"remote-output");
        assert_eq!(scene.calls(), 1);
        scene.primed().await;
        assert!(scene.sessions().is_empty());
        let asked = scene.api.grant_bodies.lock().unwrap()[0].clone();
        let repo_key = scene.service.lock().unwrap().runs[0]["repo_key"].clone();
        assert_eq!(
            asked,
            json!({"workspace": repo_key, "workspace_id": WORKSPACE})
        );

        // The same command again: one session with the grant, one stream on it, a closing
        // frame, and not one request to the API.
        let (requests, calls) = (scene.requests(), scene.calls());
        let again = scene.run().await;
        assert_eq!(shown(&again), shown(&first));
        assert_eq!(scene.requests(), requests);
        assert_eq!(scene.calls(), calls);
        assert_eq!(scene.sessions().len(), 1);
        assert!(
            scene.sessions()[0].starts_with("Grant mcg1.grant-"),
            "{:?}",
            scene.sessions()
        );
        assert_eq!(scene.sessions_ended(1).await, [Some(1000)]);
        let service = scene.service.lock().unwrap();
        assert_eq!(service.streams.len(), 1);
        let (stream, hello) = &service.streams[0];
        assert_eq!(*stream, 1);
        // The service is told of the call what it was told of the one with a token, under an
        // id and a run key of its own.
        let (mut on_session, mut with_token) = (hello.clone(), service.runs[0].clone());
        assert!(on_session["id"].as_str().unwrap().starts_with("mc-"));
        for hello in [&mut on_session, &mut with_token] {
            let fields = hello.as_object_mut().unwrap();
            assert!(fields.remove("id").is_some() && fields.remove("run_key").is_some());
        }
        assert_eq!(on_session, with_token);
    }

    /// What runs at the service is paid for until the service hears of the stop. The call's own
    /// socket did not end while its stream was carried, so a call that was stopped waited its two
    /// seconds for that end first, and the stream was cancelled only then.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_that_is_stopped_on_a_session_is_cancelled_at_once() {
        use std::os::unix::process::ExitStatusExt;
        let scene = Scene::begin(one_grant(), vec![OnSession::FirstLine]).await;
        scene.primed().await;
        let mut child = scene
            .cli
            .run(&[])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        read_until(&mut stdout, "one\n").await;
        wait_until_handled(child.id().unwrap(), 2).await;
        let asked = Instant::now();
        send_signal("INT", child.id().unwrap());
        let status = tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .expect("it ended")
            .unwrap();
        assert_eq!(status.signal(), Some(2), "{status:?}");
        assert_eq!(scene.sessions().len(), 1);
        let cancelled = scene.service.lock().unwrap().cancelled.clone();
        assert_eq!(cancelled.len(), 1);
        let after = cancelled[0] - asked;
        assert!(after < Duration::from_millis(1500), "{after:?} after it");
        // Its stream had its end, so the session was as good as after any call, and was closed.
        assert_eq!(scene.sessions_ended(1).await, [Some(1000)]);
    }

    #[tokio::test]
    async fn two_runs_at_once_in_one_workspace_each_have_their_result() {
        let scene = Scene::begin(one_grant(), vec![OnSession::Answer]).await;
        // Two at once with nothing kept yet: both are made as before, and both write.
        let (one, other) = tokio::join!(scene.run(), scene.run());
        for output in [&one, &other] {
            assert_eq!(output.status.code(), Some(23), "{output:?}");
            assert_eq!(output.stdout, b"remote-output");
        }
        scene.primed().await;
        // Two at once with the grant kept: a session each, and nothing asked of the API.
        let (requests, sessions) = (scene.requests(), scene.sessions().len());
        let (one, other) = tokio::join!(scene.run(), scene.run());
        assert_eq!(shown(&one), shown(&other));
        assert_eq!(one.status.code(), Some(23), "{one:?}");
        assert_eq!(one.stdout, b"remote-output");
        assert_eq!(scene.requests(), requests);
        assert_eq!(scene.sessions().len(), sessions + 2);
        // What is kept is whole: one file for the grant, one for the call, nothing beside them.
        assert_eq!(
            (scene.kept("grant").len(), scene.kept("request").len()),
            (1, 1)
        );
        let folder = scene.cli.hints_dir().join("session-grants");
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn the_apis_403_is_kept_on_disk_and_no_later_run_asks_for_a_grant() {
        let plan = ApiPlan {
            grants: vec![None],
            ..Default::default()
        };
        let scene = Scene::begin(plan, vec![OnSession::Answer]).await;
        // Run as before until the API's answer has come and is kept.
        let mut runs = 0;
        while scene.kept("grant").is_empty() {
            assert_eq!(scene.run().await.status.code(), Some(23));
            runs += 1;
            assert!(runs < 10, "the API's answer was never kept");
        }
        let asked = scene.grants();
        for _ in 0..2 {
            let output = scene.run().await;
            assert_eq!(output.status.code(), Some(23), "{output:?}");
            assert_eq!(output.stdout, b"remote-output");
        }
        assert_eq!(scene.grants(), asked);
        assert_eq!(scene.calls(), runs + 2);
        assert!(scene.sessions().is_empty());
    }

    #[tokio::test]
    async fn the_apis_refusal_for_now_is_kept_on_disk_and_the_next_runs_do_not_ask() {
        let plan = ApiPlan {
            grants: vec![Some(0)],
            ..Default::default()
        };
        let scene = Scene::begin(plan, vec![OnSession::Answer]).await;
        let mut runs = 0;
        while scene.kept("grant").is_empty() {
            assert_eq!(scene.run().await.status.code(), Some(23));
            runs += 1;
            assert!(runs < 10, "the API's answer was never kept");
        }
        // Too many calls for now: for a minute no run asks again, and each is made as before.
        let asked = scene.grants();
        for _ in 0..2 {
            let output = scene.run().await;
            assert_eq!(output.status.code(), Some(23), "{output:?}");
            assert_eq!(output.stdout, b"remote-output");
        }
        assert_eq!(scene.grants(), asked);
        assert_eq!(scene.calls(), runs + 2);
    }

    #[tokio::test]
    async fn a_run_does_not_wait_for_the_answer_about_a_grant() {
        // The API takes three seconds to say that the caller has no grant: less than this
        // client would wait for the answer if it waited for it.
        let plan = ApiPlan {
            grants: vec![None],
            grant_latency: Duration::from_secs(3),
            ..Default::default()
        };
        let scene = Scene::begin(plan, vec![OnSession::Answer]).await;
        let output = scene.run().await;
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert_eq!(output.stdout, b"remote-output");
        // It was asked, beside the call, and the run was over before it answered.
        assert_eq!((scene.calls(), scene.grants()), (1, 1));
        assert!(!scene.api.grant_answered.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_grant_with_under_a_minute_left_is_not_used_and_a_new_one_is_asked_for() {
        let plan = ApiPlan {
            grants: vec![Some(30), Some(300)],
            ..Default::default()
        };
        let scene = Scene::begin(plan, vec![OnSession::Answer]).await;
        let mut runs = 0;
        while scene.kept("grant").is_empty() {
            assert_eq!(scene.run().await.status.code(), Some(23));
            runs += 1;
            assert!(runs < 10, "no grant was ever kept");
        }
        // Half a minute is left of the grant kept: the next run is made as before.
        assert_eq!(scene.grants(), 1);
        assert!(!scene.grant_kept(60));
        let output = scene.run().await;
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert_eq!(scene.calls(), runs + 1);
        assert!(scene.sessions().is_empty());
        // Beside it the API was asked again, and the run after goes on a session.
        scene.primed().await;
        let calls = scene.calls();
        let output = scene.run().await;
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert_eq!(scene.calls(), calls);
        assert_eq!(scene.sessions().len(), 1);
    }

    #[tokio::test]
    async fn a_damaged_file_is_a_miss_and_the_run_is_made_as_before() {
        let scene = Scene::begin(one_grant(), vec![OnSession::Answer]).await;
        scene.primed().await;
        let whole = scene.run().await;
        assert_eq!(scene.sessions().len(), 1);
        for kind in ["grant", "request"] {
            scene.primed().await;
            let path = scene.kept(kind).remove(0);
            let kept = std::fs::read(&path).unwrap();
            std::fs::write(&path, &kept[..kept.len() / 2]).unwrap();
            let (calls, sessions) = (scene.calls(), scene.sessions().len());
            let output = scene.run().await;
            assert_eq!(shown(&output), shown(&whole), "{kind}");
            assert_eq!(scene.calls(), calls + 1, "{kind}");
            assert_eq!(scene.sessions().len(), sessions, "{kind}");
        }
        // What was damaged is written again by the runs made as before.
        scene.primed().await;
        let calls = scene.calls();
        assert_eq!(shown(&scene.run().await), shown(&whole));
        assert_eq!(scene.calls(), calls);
    }

    #[tokio::test]
    async fn a_grant_that_is_over_or_refused_is_dropped_and_the_run_is_made_as_before() {
        // The session is closed with 4002 at the stream: the grant kept is over.
        let scene = Scene::begin(one_grant(), vec![OnSession::Close(4002)]).await;
        scene.primed().await;
        let (calls, kept) = (
            scene.calls(),
            std::fs::read(&scene.kept("grant")[0]).unwrap(),
        );
        let output = scene.run().await;
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert_eq!(output.stdout, b"remote-output");
        assert_eq!((scene.calls(), scene.sessions().len()), (calls + 1, 1));
        // The grant that was over is not the one kept now, if one is.
        assert!(scene
            .kept("grant")
            .iter()
            .all(|path| std::fs::read(path).unwrap() != kept));

        // The service refuses the grant (1008): the run is made as before, and no run after
        // it tries the session or asks for a grant.
        let scene = Scene::begin(one_grant(), vec![OnSession::Refuse]).await;
        scene.primed().await;
        let calls = scene.calls();
        let output = scene.run().await;
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert_eq!(output.stdout, b"remote-output");
        assert_eq!((scene.calls(), scene.sessions().len()), (calls + 1, 1));
        let asked = scene.grants();
        let output = scene.run().await;
        assert_eq!(output.status.code(), Some(23), "{output:?}");
        assert_eq!((scene.calls(), scene.sessions().len()), (calls + 2, 1));
        assert_eq!(scene.grants(), asked);
    }

    #[tokio::test]
    async fn switched_off_a_run_asks_for_no_grant_keeps_nothing_and_is_as_before() {
        let scene = Scene::begin(one_grant(), vec![OnSession::Answer]).await;
        let off = || async {
            let mut command = scene.cli.run(&[]);
            command.env("CONTEXTSTREAM_SESSION_GRANT", "off");
            command.output().await.unwrap()
        };
        let first = off().await;
        assert_eq!(first.status.code(), Some(23), "{first:?}");
        assert_eq!(first.stdout, b"remote-output");
        for _ in 0..2 {
            assert_eq!(shown(&off().await), shown(&first));
        }
        // The catalog once, a call for each run, and nothing else: no grant asked for, nothing
        // kept for one, and every socket a call's own with its token.
        assert_eq!((scene.requests(), scene.calls(), scene.grants()), (4, 3, 0));
        assert!(!scene.cli.hints_dir().join("session-grants").exists());
        let sockets = scene.service.lock().unwrap().sockets.clone();
        let own = ("/v1/run".to_string(), Some("Bearer one-call".to_string()));
        assert_eq!(sockets, vec![own; 3]);
        // And what it shows is what a run on a session shows.
        scene.primed().await;
        let on_session = scene.run().await;
        assert_eq!(scene.sessions().len(), 1);
        assert_eq!(shown(&on_session), shown(&first));
    }

    #[tokio::test]
    async fn a_run_whose_output_began_on_a_session_is_never_made_again() {
        // The service prints, then says it ran nothing. What was shown stays shown once: the
        // command is not sent anywhere a second time.
        let scene = Scene::begin(one_grant(), vec![OnSession::OutputThenDeclined]).await;
        scene.primed().await;
        let (calls, runs) = (scene.calls(), scene.service.lock().unwrap().runs.len());
        let output = scene.run().await;
        assert_eq!(output.stdout, b"remote-output", "{output:?}");
        assert_eq!(scene.calls(), calls);
        assert_eq!(scene.service.lock().unwrap().runs.len(), runs);
        assert_eq!(scene.sessions().len(), 1);
    }

    #[tokio::test]
    async fn a_run_whose_session_closes_with_nothing_back_is_not_sent_again_and_ends_as_before() {
        for code in [1011u16, 4001] {
            let scene = Scene::begin(one_grant(), vec![OnSession::Close(code)]).await;
            scene.primed().await;
            let (calls, runs) = (scene.calls(), scene.service.lock().unwrap().runs.len());
            // The command may have run there: it is not sent again. With nothing shown, it
            // runs here, as it does whenever a call's socket closes before a result.
            let output = scene.run().await;
            assert_local(&output);
            assert_eq!(scene.calls(), calls, "{code}");
            assert_eq!(scene.service.lock().unwrap().runs.len(), runs, "{code}");
            assert_eq!(scene.sessions().len(), 1, "{code}");
            // The note that the workspace's grants are off is kept in the grant's place.
            let kept: Vec<Value> = scene
                .kept("grant")
                .iter()
                .map(|path| serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap())
                .collect();
            assert_eq!(kept.len(), 1, "{code}");
            assert!(
                kept[0]["off_at"].is_u64() && kept[0]["token"].is_null(),
                "{kept:?}"
            );
            // A run sent to the service after it (this machine has timed the command by now,
            // and would keep it here) is made as before: no session, and no grant asked for.
            let asked = scene.grants();
            for _ in 0..2 {
                let mut command = scene.cli.run(&[]);
                command.env("CONTEXTSTREAM_HOSTED_TOOLS", "always");
                let output = command.output().await.unwrap();
                assert_eq!(output.status.code(), Some(23), "{output:?}");
                assert_eq!(output.stdout, b"remote-output");
            }
            assert_eq!(
                (scene.calls(), scene.sessions().len()),
                (calls + 2, 1),
                "{code}"
            );
            assert_eq!(scene.grants(), asked, "{code}");
        }
    }

    /// Not a test of a rule: how long a repeated `run` takes as before and on the grant's
    /// session, against stand-ins whose API takes 300 ms to answer. Run it with
    /// `cargo test -p mcp-server --test hosted_run -- --ignored --nocapture measure`.
    #[tokio::test]
    #[ignore = "a measurement; prints its figures"]
    async fn measure_a_repeated_run_as_before_and_on_the_grants_session() {
        let latency = Duration::from_millis(300);
        let median = |mut times: Vec<Duration>| {
            times.sort();
            times[times.len() / 2]
        };
        // The service asks the API about a call's token before it runs the call; a grant it
        // checks by itself. `redeem` is that ask: none, to see this client's part alone, and
        // one trip to the API.
        for redeem in [Duration::ZERO, latency] {
            let plan = ApiPlan {
                grants: vec![Some(300)],
                latency,
                ..Default::default()
            };
            let scene = Scene::begin_taking(plan, vec![OnSession::Answer], redeem).await;
            let mut before = Vec::new();
            for _ in 0..6 {
                let began = Instant::now();
                let mut command = scene.cli.run(&[]);
                command.env("CONTEXTSTREAM_SESSION_GRANT", "off");
                assert_eq!(command.output().await.unwrap().status.code(), Some(23));
                before.push(began.elapsed());
            }
            // The first of them read the catalog as well.
            before.remove(0);
            scene.primed().await;
            let mut on_session = Vec::new();
            let requests = scene.requests();
            for _ in 0..5 {
                let began = Instant::now();
                assert_eq!(scene.run().await.status.code(), Some(23));
                on_session.push(began.elapsed());
            }
            assert_eq!(scene.requests(), requests);
            println!(
                "api {} ms, token check at the service {} ms: as before {:?} (median of 5: {:?}); on the session {:?} (median of 5: {:?})",
                latency.as_millis(),
                redeem.as_millis(),
                before,
                median(before.clone()),
                on_session,
                median(on_session.clone()),
            );
        }
    }
}

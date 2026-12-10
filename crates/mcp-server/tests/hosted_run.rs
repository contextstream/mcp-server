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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    url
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
    // A command the host declined is not sent to it again for a day: it runs
    // here at once, with no call (the worker has no third answer to give) and
    // nothing to explain.
    let again = cli.run(&["-v"]).output().await.unwrap();
    assert_local(&again);
    assert!(again.stderr.is_empty(), "{again:?}");
    worker.await.unwrap();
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
    use tokio::io::AsyncWriteExt;
    let mut hook = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    hook.args(["hook", "pre-tool-use", "--contextstream-managed-hook=v1"])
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
    let input = json!({
        "hook_event_name": "PreToolUse", "session_id": "queued-check", "tool_use_id": "toolu_queued",
        "cwd": cli.repo.path(), "tool_name": "Bash", "tool_input": {"command": line},
    });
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
        .find_map(|answer| {
            answer
                .pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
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

fn accepted() -> Act {
    json_frame(json!({"type": "info", "text": "accepted"}))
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
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let url = serve(
        Router::new()
            .route(
                CATALOG,
                get(|| async { Json(json!({"success": true, "data": catalog()})) }),
            )
            .route(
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
            ),
    )
    .await;
    (url, calls)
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
    for (name, number) in [("INT", 2), ("TERM", 15)] {
        let (worker_url, opened) =
            scripted_worker(vec![vec![accepted(), kept(), output("one\n")]]).await;
        let (api, calls) = calls_api(worker_url).await;
        let cli = Cli::new(api);
        let mut child = cli
            .run(&["--tool", "check"])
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

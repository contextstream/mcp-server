//! Review scratch, NOT to be landed: a differential report of what the editor hook answers, what
//! `run` sends and what runs here, for a set of lines and values of `CONTEXTSTREAM_QUEUE_WRAPPERS`.
//! The same file is run on main and on the branch, and the printed reports are compared.
#![cfg(unix)]

use axum::{
    routing::{get, post},
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use mcp_client::frames::{encode_frame, FrameBuffer};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "stub-hosted-run";
const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const CATALOG: &str = "/api/v1/mcp/hosted-tools";
const CALL: &str = "/api/v1/mcp/hosted-tools/check/call";
const CALL_ID: &str = "22222222-2222-4222-8222-222222222222";
/// The hint pattern of the client's own unit tests (cargo check/clippy/test, a `cd`, assignments,
/// a `timeout`, a tail).
const PATTERN: &str = r#"^(cd [A-Za-z0-9._/-]+ && )?([A-Z][A-Z0-9_]*=(?:[A-Za-z0-9._:@+,=/-]+|"[A-Za-z0-9._:@+,=/ -]+") )*(timeout [0-9]{1,5}[smh]? )?(cargo (check|clippy|test|fmt)( [A-Za-z0-9=:,._/+-]+)*)( 2>&1)?( ?\| ?tail( -n ?[0-9]+| -[0-9]+)?)?$"#;

async fn serve(api: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    url
}

/// A worker that declines every run it is given: the client runs the line here.
async fn declining_worker() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let mut buffer = FrameBuffer::default();
                let mut received = 0;
                while received < 2 {
                    let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
                        return;
                    };
                    buffer.push(&bytes);
                    while buffer.next_frame().unwrap().is_some() {
                        received += 1;
                    }
                }
                let declined = json!({"type": "result", "ran": false, "exit": 75,
                    "refused": "declined by the review's worker"});
                let _ = socket
                    .send(Message::binary(encode_frame(
                        b'J',
                        declined.to_string().as_bytes(),
                    )))
                    .await;
                while socket.next().await.is_some() {}
            });
        }
    });
    url
}

/// An API whose `check` takes [`PATTERN`]: the commands it was sent.
async fn api(worker_url: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    let url = serve(
        Router::new()
            .route(
                CATALOG,
                get(|| async {
                    Json(json!({"success": true, "data": {"tools": [{
                        "name": "check", "description": "Remote checks", "input_schema": {"type": "object"},
                        "transport": {"kind": "stream"}, "attachments": ["checkout_snapshot"],
                        "command_hints": {"argument": "command", "cwd_argument": "cwd", "patterns": [PATTERN]}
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

struct Box_ {
    url: String,
    home: tempfile::TempDir,
    repo: tempfile::TempDir,
    path: std::ffi::OsString,
}

impl Box_ {
    fn new(url: String) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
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
                .current_dir(repo.path())
                .env("HOME", home.path())
                .status()
                .unwrap()
                .success());
        }
        std::fs::create_dir_all(repo.path().join("sub")).unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // Wrappers that note what they ran, and a cargo that notes its words and where.
        for name in ["pool-heavy", "queue-slot", "nice", "sudo"] {
            let notes = home.path().join("ran.log");
            std::fs::write(
                bin.join(name),
                format!(
                    "#!/bin/sh\nprintf '%s %s\\n' '{name}' \"$*\" >> '{}'\nexec \"$@\"\n",
                    notes.display()
                ),
            )
            .unwrap();
        }
        std::fs::write(
            bin.join("cargo"),
            format!(
                "#!/bin/sh\nprintf 'cargo %s in %s\\n' \"$*\" \"$PWD\" >> '{}'\nprintf local-cargo\nexit 7\n",
                home.path().join("ran.log").display()
            ),
        )
        .unwrap();
        for name in ["pool-heavy", "queue-slot", "nice", "sudo", "cargo"] {
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let path = std::env::join_paths([bin.as_path(), "/usr/bin".as_ref(), "/bin".as_ref()])
            .unwrap();
        Self {
            url,
            home,
            repo,
            path,
        }
    }

    fn base(&self, command: &mut Command, wrappers: Option<&str>, forced: bool) {
        command
            .current_dir(self.repo.path())
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", &self.path)
            .env("CONTEXTSTREAM_API_URL", &self.url)
            .env("CONTEXTSTREAM_API_KEY", KEY)
            .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE)
            .env("CONTEXTSTREAM_REMINDER_ENABLED", "false")
            .env("CONTEXTSTREAM_WATCH", "0")
            .kill_on_drop(true);
        if let Some(wrappers) = wrappers {
            command.env("CONTEXTSTREAM_QUEUE_WRAPPERS", wrappers);
        }
        if forced {
            command.env("CONTEXTSTREAM_HOSTED_TOOLS", "always");
        }
    }

    fn normal(&self, text: &str) -> String {
        text.replace(env!("CARGO_BIN_EXE_contextstream-mcp"), "<BIN>")
            .replace(&self.home.path().display().to_string(), "<HOME>")
            .replace(&self.repo.path().display().to_string(), "<REPO>")
            .replace(&self.url, "<API>")
            .chars()
            .map(|c| if c.is_ascii_digit() { '#' } else { c })
            .collect()
    }

    fn take_ran(&self) -> String {
        let path = self.home.path().join("ran.log");
        let ran = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        self.normal(&ran.trim_end().replace('\n', " / "))
    }

    async fn hook(&self, wrappers: Option<&str>, forced: bool, line: &str) -> String {
        use tokio::io::AsyncWriteExt;
        let mut hook = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        hook.args(["hook", "pre-tool-use", "--contextstream-managed-hook=v1"]);
        self.base(&mut hook, wrappers, forced);
        hook.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut hook = hook.spawn().unwrap();
        let input = json!({
            "hook_event_name": "PreToolUse", "session_id": "parity", "tool_use_id": "toolu_parity",
            "cwd": self.repo.path(), "tool_name": "Bash", "tool_input": {"command": line},
        });
        let mut stdin = hook.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).await.unwrap();
        drop(stdin);
        let output = tokio::time::timeout(Duration::from_secs(60), hook.wait_with_output())
            .await
            .expect("the hook answered")
            .unwrap();
        let answer = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|answer| {
                answer
                    .pointer("/hookSpecificOutput/updatedInput/command")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        format!(
            "exit={:?} rewrite={:?}",
            output.status.code(),
            answer.map(|answer| self.normal(&answer))
        )
    }

    async fn run(
        &self,
        sent: &Mutex<Vec<String>>,
        wrappers: Option<&str>,
        forced: bool,
        options: &[&str],
        line: &str,
    ) -> String {
        sent.lock().unwrap().clear();
        let mut run = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
        run.arg("run").args(options).args(["--", line]);
        self.base(&mut run, wrappers, forced);
        let output = tokio::time::timeout(Duration::from_secs(120), run.output())
            .await
            .expect("run ended")
            .unwrap();
        format!(
            "exit={:?} stdout={:?} sent={:?} ran_here={:?} stderr={:?}",
            output.status.code(),
            self.normal(&String::from_utf8_lossy(&output.stdout)),
            sent.lock()
                .unwrap()
                .iter()
                .map(|sent| self.normal(sent))
                .collect::<Vec<_>>(),
            self.take_ran(),
            self.normal(&String::from_utf8_lossy(&output.stderr)),
        )
    }
}

const LINES: &[&str] = &[
    "cargo test -p api",
    "pool-heavy cargo test -p api",
    "queue-slot cargo test -p api",
    "<BINDIR>/pool-heavy cargo test -p api",
    "FOO=1 pool-heavy cargo test -p api",
    r#"FOO="a pool-heavy b" cargo test -p api"#,
    r#"FOO="a b" pool-heavy cargo test -p api"#,
    "cd sub && pool-heavy cargo test -p api 2>&1 | tail -5",
    "cd sub && cargo test -p api 2>&1 | tail -5",
    "timeout 60 cargo test -p api",
    "pool-heavy timeout 60 cargo test -p api",
    "timeout 60 pool-heavy cargo test -p api",
    "RUSTFLAGS=-Dwarnings pool-heavy cargo clippy --workspace",
    "git status && pool-heavy cargo test -p api",
    "git status && cargo test -p api",
    "pool-heavy 'cargo' test -p api",
    "CONTEXTSTREAM_HOSTED_TOOLS=off pool-heavy cargo test -p api",
    "pool-heavy\ncargo test -p api",
    "pool-heavy cargo fmt --all -- --check",
    "nice cargo test -p api",
    "absent-wrapper cargo test -p api",
];

async fn report(label: &str, wrappers: Option<&str>) {
    let worker = declining_worker().await;
    let (url, sent) = api(worker).await;
    let mut out = Vec::new();
    for forced in [false, true] {
        for template in LINES {
            let one = Box_::new(url.clone());
            let line = template.replace(
                "<BINDIR>",
                &one.home.path().join("bin").display().to_string(),
            );
            // The hints the hook reads, as `run` keeps them.
            let fetched = one.run(&sent, wrappers, false, &["--tool", "none"], "true").await;
            assert!(fetched.starts_with("exit=Some(0)"), "{fetched}");
            let hook = one.hook(wrappers, forced, &line).await;
            let routed = one.run(&sent, wrappers, forced, &[], &line).await;
            let named = one
                .run(&sent, wrappers, forced, &["--tool", "check"], &line)
                .await;
            let line = one.normal(&line);
            out.push(format!(
                "PARITY forced={forced} line={line:?}\n  hook   {hook}\n  run    {routed}\n  run-t  {named}"
            ));
        }
    }
    println!("==== {label} ====\n{}\n==== end {label} ====", out.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_unset() {
    report("unset", None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_empty() {
    report("empty", Some("")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_commas() {
    report("commas", Some(" , ,")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_invalid() {
    report("invalid", Some("/usr/local/bin/pool-heavy,pool heavy,*,'pool-heavy',pool-heavy/")).await;
}

/// What a list that names more than a queue wrapper does: report only, run on the branch.
async fn report_set(label: &str, wrappers: &str, lines: &[&str]) {
    let worker = declining_worker().await;
    let (url, sent) = api(worker).await;
    let mut out = Vec::new();
    for template in lines {
        let one = Box_::new(url.clone());
        let line = template.replace("<BINDIR>", &one.home.path().join("bin").display().to_string());
        let fetched = one.run(&sent, None, false, &["--tool", "none"], "true").await;
        assert!(fetched.starts_with("exit=Some(0)"), "{fetched}");
        let hook = one.hook(Some(wrappers), false, &line).await;
        let routed = one.run(&sent, Some(wrappers), false, &[], &line).await;
        let named = one.run(&sent, Some(wrappers), false, &["--tool", "check"], &line).await;
        let line = one.normal(&line);
        out.push(format!("SET line={line:?}\n  hook   {hook}\n  run    {routed}\n  run-t  {named}"));
    }
    println!("==== set {label} ====\n{}\n==== end set {label} ====", out.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn set_named_entries() {
    report_set("pool-heavy", "pool-heavy", &["pool-heavy cargo test -p api", "RUSTFLAGS=-Dwarnings pool-heavy cargo test -p api"]).await;
    report_set("cargo", "cargo", &["cargo test -p api", "cd sub && cargo test -p api", "pool-heavy cargo test -p api"]).await;
    report_set("timeout", "timeout", &["timeout 60 cargo test -p api", "timeout cargo test -p api"]).await;
    report_set("sudo", "sudo", &["sudo cargo test -p api", "RUSTFLAGS=-Dwarnings sudo cargo test -p api", "sudo -u bob cargo test -p api"]).await;
    report_set("env", "env", &["env cargo test -p api", "env FOO=1 cargo test -p api", "env -i cargo test -p api"]).await;
    report_set("bash", "bash", &["bash cargo test -p api", "bash -c 'cargo test -p api'"]).await;
    report_set("xargs", "xargs", &["xargs cargo test -p api"]).await;
    report_set("exec,time", "exec,time", &["exec cargo test -p api", "time cargo test -p api"]).await;
    report_set("upper", "Pool-Heavy", &["pool-heavy cargo test -p api", "Pool-Heavy cargo test -p api"]).await;
    report_set("twice", "pool-heavy,pool-heavy", &["pool-heavy cargo test -p api", "pool-heavy pool-heavy cargo test -p api"]).await;
    report_set("gap", "queue-slot,,pool-heavy", &["pool-heavy cargo test -p api", "queue-slot cargo test -p api"]).await;
    report_set("unicode", "p\u{f6}ol-heavy,pool-heavy\u{200b}", &["pool-heavy cargo test -p api"]).await;
    let long: String = (0..20000).map(|n| format!("w{n},")).collect::<String>() + "pool-heavy";
    let started = std::time::Instant::now();
    report_set("long", &long, &["pool-heavy cargo test -p api"]).await;
    println!("long list took {:?}", started.elapsed());
    report_set("dot", ".,..,-,--", &[". cargo test -p api", "- cargo test -p api"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_named() {
    report("named", Some("pool-heavy")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn parity_named_among_others() {
    report("named-among", Some(" other-slot ,,pool-heavy,pool-heavy, /x/y ")).await;
}

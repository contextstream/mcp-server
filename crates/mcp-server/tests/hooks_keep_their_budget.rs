//! A hook that runs ahead of the agent's tool call keeps to its budget while
//! another process holds the machine's local index state, or sends an edit
//! of the checkout, or git does not answer; and says what it says without
//! the state held.
#![cfg(unix)]

use axum::{routing::any, Router};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
const SESSION_ID: &str = "budget-session";
const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// A committed checkout bound to the project, as `connect` leaves one. Its
/// canonical root.
fn bound_checkout(repo: &Path) -> PathBuf {
    std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
    git(repo, &["init", "-q"]);
    std::fs::write(repo.join("lib.rs"), "pub fn ready() {}\n").unwrap();
    git(repo, &["add", "lib.rs"]);
    git(repo, &["commit", "-qm", "init"]);
    let marker = repo.join(".git").join("contextstream");
    std::fs::create_dir_all(&marker).unwrap();
    let fingerprint = "git-common-dir-v1:55555555-5555-4555-8555-555555555555";
    std::fs::write(marker.join("repository-id"), fingerprint).unwrap();
    let root = std::fs::canonicalize(repo).unwrap();
    std::fs::write(
        repo.join(".contextstream").join("config.json"),
        serde_json::to_vec(&json!({
            "workspace_id": WORKSPACE_ID,
            "project_id": PROJECT_ID,
            "checkout_root": root,
            "repository_fingerprint": fingerprint,
        }))
        .unwrap(),
    )
    .unwrap();
    root
}

/// A home of its own in which an edit of `lib.rs` waits to be sent, as the
/// edit hook leaves it in the change ledger.
fn home_with_a_queued_edit(home: &Path, root: &Path) {
    let state = home.join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let root_key = root.to_string_lossy().into_owned();
    let edited = root.join("lib.rs").to_string_lossy().into_owned();
    std::fs::write(
        state.join("dirty-files.json"),
        serde_json::to_vec_pretty(&json!({
            "workspaces": {
                root_key: {
                    "updated_at": now,
                    "generation": "66666666-6666-4666-8666-666666666666",
                    "files": {
                        edited: {
                            "version": "77777777-7777-4777-8777-777777777777",
                            "modified_at": now,
                        }
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

/// An API that answers every request at once, with an empty success.
async fn quick_api() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(any(|| async { axum::Json(json!({"data": {}})) }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    url
}

/// Run the `PreToolUse` hook in `home` for a ContextStream search the agent
/// is about to make in the checkout: what it printed, and how long its
/// process ran.
fn pre_search_hook(home: &Path, root: &Path, api_url: &str) -> (Output, Duration) {
    pre_search_hook_with_path(home, root, api_url, None)
}

/// [`pre_search_hook`], with `bin` first on the hook's `PATH`.
fn pre_search_hook_with_path(
    home: &Path,
    root: &Path,
    api_url: &str,
    bin: Option<&Path>,
) -> (Output, Duration) {
    pre_tool_hook(
        home,
        root,
        api_url,
        bin,
        "mcp__contextstream__search",
        json!({"query": "where is ready defined"}),
    )
}

/// Run the `PreToolUse` hook in `home` for the call of `tool_name` with
/// `tool_input` the agent is about to make in the checkout, with `bin` first
/// on its `PATH`: what it printed, and how long its process ran.
fn pre_tool_hook(
    home: &Path,
    root: &Path,
    api_url: &str,
    bin: Option<&Path>,
    tool_name: &str,
    tool_input: Value,
) -> (Output, Duration) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    if let Some(bin) = bin {
        let path = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .unwrap_or_default();
        command.env(
            "PATH",
            std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(path)).unwrap(),
        );
    }
    let mut child = command
        .args(["hook", "pre-tool-use"])
        .current_dir(root)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_API_KEY", "cs_test_budget_key")
        .env("CONTEXTSTREAM_API_URL", api_url)
        .env_remove("CONTEXTSTREAM_PROJECT_ID")
        .env_remove("CONTEXTSTREAM_WORKSPACE_ID")
        .env_remove("CONTEXTSTREAM_HOOK_ENABLED")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = json!({
        "session_id": SESSION_ID,
        "hook_event_name": "PreToolUse",
        "cwd": root,
        "tool_name": tool_name,
        "tool_input": tool_input,
    });
    let started = Instant::now();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    // The output is read beside the process, so a full pipe never holds it
    // up, and the time is the process's own: until it ends.
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let status = child.wait().unwrap();
    let took = started.elapsed();
    let output = Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    };
    (output, took)
}

fn printed(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&output.stdout).into_owned()))
}

/// Before a ContextStream search the hook sends the checkout's waiting edit
/// (budget 1.5 s), and sending it records the checkout in the machine's index
/// registry. Another process holds the registry's lock for the whole hook:
/// the hook returns well within its 5 s timeout, and prints what it prints
/// with the registry free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_search_drain_keeps_the_hooks_budget_while_the_index_registry_is_held() {
    let api_url = quick_api().await;
    let dir = tempfile::tempdir().unwrap();
    let root = bound_checkout(&dir.path().join("repo"));

    let free = dir.path().join("free-home");
    home_with_a_queued_edit(&free, &root);
    let (with_registry_free, _) = pre_search_hook(&free, &root, &api_url);
    assert!(
        with_registry_free.status.success(),
        "{}",
        String::from_utf8_lossy(&with_registry_free.stderr)
    );

    let held_home = dir.path().join("held-home");
    home_with_a_queued_edit(&held_home, &root);
    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(
            held_home
                .join(".contextstream")
                .join(".indexed-projects.json.lock"),
        )
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&held).expect("the other process takes the registry");
    let (with_registry_held, took) = pre_search_hook(&held_home, &root, &api_url);
    drop(held);

    assert!(
        with_registry_held.status.success(),
        "{}",
        String::from_utf8_lossy(&with_registry_held.stderr)
    );
    // A wait for the registry that ignored the hook's budget lasts 10 s;
    // the bound sits far below that, and leaves a busy host room under the
    // 5 s hook timeout.
    assert!(
        took < Duration::from_millis(4500),
        "the hook took {took:?} with the registry held"
    );
    assert_eq!(printed(&with_registry_held), printed(&with_registry_free));
}

/// A home of its own in which another process is sending the checkout's
/// edit of `lib.rs` (its reservation in the change ledger is open, and that
/// process, this test's, lives), and an edit of `other.rs` waits to be sent.
fn home_with_an_upload_on_its_way(home: &Path, root: &Path) {
    let state = home.join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let root_key = root.to_string_lossy().into_owned();
    let sending = root.join("lib.rs").to_string_lossy().into_owned();
    let waiting = root.join("other.rs").to_string_lossy().into_owned();
    let (sending_version, waiting_version) = (
        "77777777-7777-4777-8777-777777777777",
        "88888888-8888-4888-8888-888888888888",
    );
    let files = json!({
        sending.as_str(): {"version": sending_version, "modified_at": now},
        waiting.as_str(): {"version": waiting_version, "modified_at": now},
    });
    let on_its_way = json!({ sending.as_str(): sending_version });
    std::fs::write(
        state.join("dirty-files.json"),
        serde_json::to_vec_pretty(&json!({
            "workspaces": {
                root_key: {
                    "updated_at": now,
                    "generation": "66666666-6666-4666-8666-666666666666",
                    "files": files,
                    "pending_submissions": {
                        "99999999-9999-4999-8999-999999999999": {
                            "project_id": PROJECT_ID,
                            "workspace_id": WORKSPACE_ID,
                            "job_ids": [],
                            "path_versions": on_its_way,
                            "origin": "dirty_drain",
                            "mode": "targeted",
                            "jobs_completed": false,
                            "reserved": true,
                            "owner_pid": std::process::id(),
                            "submitted_at": now,
                        }
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
}

/// Put a stand-in for git in `bin`: each call waits until `gate` exists
/// (two minutes at most), then the machine's git answers.
fn git_that_waits_for(bin: &Path, gate: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let real_git = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git is installed");
    std::fs::create_dir_all(bin).unwrap();
    let stand_in = bin.join("git");
    std::fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done\nexec '{}' \"$@\"\n",
            gate.display(),
            real_git.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Another process is sending an edit of the checkout, a second edit waits,
/// another process holds the machine's index registry, and git does not
/// answer. Before a ContextStream search the hook waits for the upload on
/// its way, then sends what waits, all within one budget: its process ends
/// well within the 5 s a client gives it, whatever the drain is still
/// waiting for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_search_hook_ends_within_its_budget_while_an_upload_is_on_its_way() {
    let api_url = quick_api().await;
    let dir = tempfile::tempdir().unwrap();
    let root = bound_checkout(&dir.path().join("repo"));
    std::fs::write(root.join("other.rs"), "pub fn other() {}\n").unwrap();
    let home = dir.path().join("home");
    home_with_an_upload_on_its_way(&home, &root);
    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(
            home.join(".contextstream")
                .join(".indexed-projects.json.lock"),
        )
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&held).expect("the other process takes the registry");
    let gate = dir.path().join("git-may-answer");
    let bin = dir.path().join("bin");
    git_that_waits_for(&bin, &gate);

    let (output, took) = pre_search_hook_with_path(&home, &root, &api_url, Some(&bin));
    std::fs::write(&gate, b"").unwrap();
    drop(held);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A hook that waited for the upload with a budget of its own, and then
    // drained with another, ran at least 5.5 s (4 s for the wait, 1.5 s for
    // the drain held by the registry and git); one budget for both ends it
    // after about 3.3 s. The bound sits between, with room for a busy host.
    assert!(
        took < Duration::from_millis(4800),
        "the hook's process ran {took:?} with an upload on its way"
    );
}

/// Another process holds this session's state for the notices that reach a
/// session mid-run, for longer than any hook may wait. The hook ahead of an
/// ordinary tool call (reading a file) waits for that state no longer than
/// its budget for it: it shows no notice this time, leaves what waits for
/// the next hook, and its process ends well within the 5 s a client gives it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_tool_hook_ends_within_its_budget_while_the_sessions_notice_state_is_held() {
    use sha2::{Digest, Sha256};
    let api_url = quick_api().await;
    let dir = tempfile::tempdir().unwrap();
    let root = bound_checkout(&dir.path().join("repo"));
    let home = dir.path().join("home");
    let notices = home.join(".contextstream").join("mid-run-notices");
    std::fs::create_dir_all(&notices).unwrap();
    let key = hex::encode(Sha256::digest(format!("session:{SESSION_ID}").as_bytes()));
    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(notices.join(format!("{key}.lock")))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&held).expect("the other process takes the state");
    // The other process lets go after 8 s, or once the hook has ended: a
    // hook that waited for it without a limit ends only then.
    let (ended, hook_ended) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _ = hook_ended.recv_timeout(Duration::from_secs(8));
        drop(held);
    });

    let (output, took) = pre_tool_hook(
        &home,
        &root,
        &api_url,
        None,
        "Read",
        json!({"file_path": root.join("lib.rs")}),
    );
    let _ = ended.send(());
    holder.join().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The hook's wait for the state is 1 s at most; the bound leaves a busy
    // host room over that, and sits far below the 8 s the state is held.
    assert!(
        took < Duration::from_secs(3),
        "the hook's process ran {took:?} with the session's notice state held"
    );
}

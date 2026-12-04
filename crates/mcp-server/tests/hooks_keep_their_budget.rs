//! A hook that runs ahead of the agent's tool call keeps to its budget while
//! another process holds the machine's local index state, and says what it
//! says without the state held.
#![cfg(unix)]

use axum::{routing::any, Router};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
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
/// is about to make in the checkout: what it printed, and how long it took.
fn pre_search_hook(home: &Path, root: &Path, api_url: &str) -> (Output, Duration) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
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
        "session_id": "budget-session",
        "hook_event_name": "PreToolUse",
        "cwd": root,
        "tool_name": "mcp__contextstream__search",
        "tool_input": {"query": "where is ready defined"},
    });
    let started = Instant::now();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (output, started.elapsed())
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

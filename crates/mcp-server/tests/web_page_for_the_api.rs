//! A web page in the API's place (a parked domain, a captive portal) answers
//! every request with 200. The hooks must not take that for a saved message.
#![cfg(unix)]

#[path = "support/transcript_queue.rs"]
mod queue;

use axum::{
    body::Bytes,
    http::{Method, StatusCode, Uri},
    response::{Html, IntoResponse},
    routing::any,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
};

const API: u8 = 0;
const WEB_PAGE: u8 = 1;
const NO_SERVER_BEHIND_THE_GATEWAY: u8 = 2;
const REFUSED_BY_A_PAGE: u8 = 3;
const TRANSCRIPT: &str = "55555555-5555-4555-8555-555555555555";

fn stop(home: &Path, repo: &Path, reply: &str) {
    let mut hook = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["hook", "stop"])
        .current_dir(repo)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CONTEXTSTREAM_TRANSCRIPTS_ENABLED", "true")
        .env("CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED", "true")
        .env_remove("CONTEXTSTREAM_API_KEY")
        .env_remove("CONTEXTSTREAM_API_URL")
        .env_remove("CONTEXTSTREAM_WORKSPACE_ID")
        .env_remove("CONTEXTSTREAM_PROJECT_ID")
        .env_remove("CONTEXTSTREAM_HOOK_ENABLED")
        .env_remove("CONTEXTSTREAM_STOP_ENABLED")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let input = json!({
        "session_id": "sess-page",
        "cwd": repo,
        "reason": "end_turn",
        "last_assistant_message": reply,
    });
    hook.stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    assert!(hook.wait().unwrap().success());
}

fn state(home: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(queue::path(home, "sess-page")).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_wait_while_a_web_page_or_a_gateway_answers_for_the_api() {
    let answers = Arc::new(AtomicU8::new(API));
    let saved: Arc<Mutex<Vec<String>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());
    let (now, taken) = (answers.clone(), saved.clone());
    let app = Router::new().fallback(any(move |method: Method, uri: Uri, body: Bytes| {
        let (now, taken) = (now.clone(), taken.clone());
        async move {
            match now.load(Ordering::SeqCst) {
                WEB_PAGE => {
                    return Html("<!doctype html><title>Parked</title>").into_response();
                }
                NO_SERVER_BEHIND_THE_GATEWAY => {
                    return StatusCode::BAD_GATEWAY.into_response();
                }
                REFUSED_BY_A_PAGE => {
                    let page = Html("<!doctype html><title>Blocked</title>");
                    return (StatusCode::FORBIDDEN, page).into_response();
                }
                _ => {}
            }
            if method == Method::GET && uri.path() == "/api/v1/transcripts" {
                let items = json!([{ "id": TRANSCRIPT, "session_id": "sess-page" }]);
                return Json(json!({ "success": true, "data": { "items": items } }))
                    .into_response();
            }
            if uri.path().ends_with("/messages") {
                let message: Value = serde_json::from_slice(&body).unwrap();
                let text = message["content"].as_str().unwrap().to_owned();
                taken.lock().unwrap().push(text);
            }
            Json(json!({ "success": true, "data": {} })).into_response()
        }
    }));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let temp = tempfile::tempdir().unwrap();
    let (home, repo) = (temp.path().join("home"), temp.path().join("repo"));
    for (folder, file, holds) in [
        (
            &home,
            "credentials.json",
            json!({ "api_key": "cs_mock_page_key", "api_url": api_url }),
        ),
        (
            &repo,
            "config.json",
            json!({
                "workspace_id": "11111111-1111-4111-8111-111111111111",
                "project_id": "33333333-3333-4333-8333-333333333333",
            }),
        ),
    ] {
        let folder = folder.join(".contextstream");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(file), holds.to_string()).unwrap();
    }

    // The conversation is known: from now on each message is one append.
    stop(&home, &repo, "reply 0");
    queue::drained(&home, "sess-page").await;

    // More turns than a message has tries.
    for turn in 1..=14 {
        let instead = if turn <= 7 {
            WEB_PAGE
        } else {
            NO_SERVER_BEHIND_THE_GATEWAY
        };
        answers.store(instead, Ordering::SeqCst);
        stop(&home, &repo, &format!("reply {turn}"));
    }
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let waiting = state(&home);
    let pending = waiting["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 14, "every message waits: {waiting}");
    assert!(pending.iter().all(|message| message["attempts"] == 0));

    // A short moment in which a page refuses everything loses nothing either.
    answers.store(REFUSED_BY_A_PAGE, Ordering::SeqCst);
    stop(&home, &repo, "reply 15");
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let waiting = state(&home);
    assert_eq!(
        waiting["pending"].as_array().unwrap().len(),
        15,
        "{waiting}"
    );

    answers.store(API, Ordering::SeqCst);
    stop(&home, &repo, "reply 16");
    queue::drained(&home, "sess-page").await;
    let all: Vec<String> = (0..=16).map(|turn| format!("reply {turn}")).collect();
    assert_eq!(*saved.lock().unwrap(), all, "each once, in order");
}

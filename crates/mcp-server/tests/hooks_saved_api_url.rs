//! The session-start hook asks the API whose address is saved beside the key
//! in `~/.contextstream/credentials.json`, when nothing else names one. The
//! key is that API's: sent to another address, it is disclosed to a server it
//! was never meant for. Clients that hand a hook no environment of
//! ContextStream's (Copilot CLI, Droid, Qwen Code) have only that file.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// A local API that answers every request with 404 and keeps each request's
/// first line.
fn api() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                if let Some(line) = String::from_utf8_lossy(&head).lines().next() {
                    record.lock().unwrap().push(line.to_string());
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            });
        }
    });
    (url, seen)
}

#[test]
fn the_session_start_hook_asks_the_api_saved_with_the_key() {
    let home = tempfile::tempdir().expect("a home");
    let project = home.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let (url, seen) = api();
    std::fs::create_dir_all(home.path().join(".contextstream")).unwrap();
    std::fs::write(
        home.path().join(".contextstream").join("credentials.json"),
        serde_json::json!({ "api_key": "a-made-up-key", "api_url": url }).to_string(),
    )
    .unwrap();

    // Any other address the hook might ask goes to a bound socket that never
    // listens: the request is refused on this machine.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let held = tokio::net::TcpSocket::new_v4().unwrap();
    held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let refused = format!("http://{}", held.local_addr().unwrap());

    let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(["hook", "session-start", "--contextstream-managed-hook=v1"])
        .current_dir(&project)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("HTTPS_PROXY", &refused)
        .env("https_proxy", &refused)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the hook starts");
    let input = serde_json::json!({
        "session_id": "11111111-2222-4333-8444-555555555555",
        "cwd": project,
        "hook_event_name": "SessionStart",
        "source": "startup"
    });
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("the hook ends");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The API records a request on a thread of its own, which a busy host
    // may run after the hook has given up on the answer and exited: what the
    // hook asked is waited for, a minute at most.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let seen = loop {
        let seen = seen.lock().unwrap().clone();
        if seen.iter().any(|line| line.contains("/api/v1/"))
            || std::time::Instant::now() >= deadline
        {
            break seen;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(
        seen.iter().any(|line| line.contains("/api/v1/")),
        "the hook did not ask the saved API at {url}; it was asked {seen:?}"
    );
}

use super::*;
use std::io::Read;
use std::path::Path;
use std::process::Command as Std;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpListener;

fn git_ok(dir: &Path, args: &[&str]) {
    let out = Std::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(dir: &Path, rel: &str, content: &[u8]) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// A repository with one commit and one local change (`a.txt`), plus `extra`
/// bytes in a new file `big.bin` when there are some.
fn changed_repo(extra: usize) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q"]);
    write(dir, "a.txt", b"alpha\n");
    write(dir, "src/lib.rs", b"pub fn one() {}\n");
    git_ok(dir, &["add", "-A"]);
    git_ok(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "first",
        ],
    );
    write(dir, "a.txt", b"alpha, changed here\n");
    if extra > 0 {
        // Bytes git cannot squeeze: a pack of them stays about as large.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let bytes: Vec<u8> = (0..extra)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect();
        write(dir, "big.bin", &bytes);
    }
    temp
}

fn request() -> Value {
    json!({
        "id": "call-1", "command": "run the thing", "cwd": "src", "env_names": ["TZ", "API_TOKEN"],
        "timeout_s": 120, "wait_s": 60, "pipefail": true, "repo_key": "repo-key",
        "unexpected": "never copied",
    })
}

/// The service's end of a socket.
struct Worker {
    ws: WebSocketStream<DuplexStream>,
    buffer: FrameBuffer,
    /// The size of each message the client sent, in order.
    message_sizes: Vec<usize>,
}

impl Worker {
    async fn recv(&mut self) -> Option<(u8, Vec<u8>)> {
        loop {
            if let Some(frame) = self.buffer.next_frame().unwrap() {
                return Some(frame);
            }
            match self.ws.next().await? {
                Ok(Message::Binary(bytes)) => {
                    self.message_sizes.push(bytes.len());
                    self.buffer.push(&bytes);
                }
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    async fn send(&mut self, kind: u8, payload: &[u8]) {
        let frame = encode_frame(kind, payload);
        self.ws
            .send(Message::binary(frame))
            .await
            .expect("worker send");
    }

    async fn send_json(&mut self, value: Value) {
        self.send(b'J', value.to_string().as_bytes()).await;
    }

    /// Send the run's frames, and say how many bytes of them a client that took each whole holds.
    async fn send_all(&mut self, frames: &[(u8, Vec<u8>)]) -> u64 {
        let mut bytes = 0;
        for (kind, payload) in frames {
            self.send(*kind, payload).await;
            bytes += 5 + payload.len() as u64;
        }
        bytes
    }

    /// How the client ended the socket: the code and word of its closing frame, or `None`
    /// when the socket ended with no closing frame.
    async fn closing(&mut self) -> Option<(u16, String)> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Close(Some(frame)))) => {
                    return Some((u16::from(frame.code), frame.reason.to_string()))
                }
                Some(Ok(Message::Close(None))) => return Some((1005, String::new())),
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return None,
            }
        }
    }
}

fn info(fields: Value) -> (u8, Vec<u8>) {
    let mut frame = json!({"type": "info"});
    for (key, value) in fields.as_object().unwrap() {
        frame[key] = value.clone();
    }
    (b'J', frame.to_string().into_bytes())
}

/// The `info` frame a service that keeps runs sends once it asks its client for nothing more.
fn kept_frame() -> (u8, Vec<u8>) {
    info(json!({"kept": true, "text": "this run is kept for a minute if its stream breaks"}))
}

fn outputs(seen: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) -> Vec<String> {
    let mut got = Vec::new();
    while let Ok(event) = seen.try_recv() {
        if let Event::Output(bytes) = event {
            got.push(String::from_utf8(bytes).unwrap());
        }
    }
    got
}

/// A client socket and the service's end of it.
async fn pair() -> (WebSocketStream<DuplexStream>, Worker) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    (
        client,
        Worker {
            ws: server,
            buffer: FrameBuffer::default(),
            message_sizes: Vec::new(),
        },
    )
}

async fn hello_for(snapshot: &CheckoutSnapshot) -> Value {
    hello(
        &request(),
        snapshot.request_fields(),
        Map::new(),
        Delivery::ToolResult,
    )
    .unwrap()
}

#[test]
fn frames_are_cut_from_a_byte_stream() {
    let mut buffer = FrameBuffer::default();
    let whole = [encode_frame(b'J', b"{}"), encode_frame(b'O', b"hello")].concat();
    // A frame split anywhere comes out whole, once, when its last byte is in.
    for (index, byte) in whole[..whole.len() - 1].iter().enumerate() {
        buffer.push(&[*byte]);
        let got = buffer.next_frame().unwrap();
        if index == 6 {
            assert_eq!(got, Some((b'J', b"{}".to_vec())), "at byte {index}");
        } else {
            assert_eq!(got, None, "at byte {index}");
        }
    }
    buffer.push(&whole[whole.len() - 1..]);
    assert_eq!(
        buffer.next_frame().unwrap(),
        Some((b'O', b"hello".to_vec()))
    );
    assert_eq!(buffer.next_frame().unwrap(), None);
    // A frame too large to be real is refused before it is read.
    let mut huge = vec![b'O'];
    huge.extend_from_slice(&((FRAME_MAX as u32) + 1).to_be_bytes());
    buffer.push(&huge);
    assert!(matches!(
        buffer.next_frame(),
        Err(ExchangeError::Protocol(_))
    ));
}

#[test]
fn a_stream_is_wss_or_this_machine() {
    assert!(stream_url_allowed("wss://example.com/v1/run"));
    assert!(stream_url_allowed("ws://127.0.0.1:9/run"));
    assert!(stream_url_allowed("ws://localhost:9/run"));
    assert!(stream_url_allowed("ws://[::1]:9/run"));
    assert!(!stream_url_allowed("ws://example.com/run"));
    assert!(!stream_url_allowed("https://example.com/run"));
    assert!(!stream_url_allowed("http://127.0.0.1/run"));
    assert!(!stream_url_allowed("file:///etc/passwd"));
    assert!(!stream_url_allowed("wss://"));
    assert!(!stream_url_allowed("not a url"));
}

#[test]
fn the_environment_is_added_to_a_hello_when_there_is_one() {
    let base = hello(&request(), Map::new(), Map::new(), Delivery::Buffered).unwrap();
    let environment = json!({"platform": {"os": "linux", "arch": "x86_64"}, "versions": {}});
    let with = with_environment(base.clone(), Some(environment.clone()));
    assert_eq!(with["environment"], environment);
    assert_eq!(with["buffered"], true);
    let mut without_it = with.clone();
    without_it.as_object_mut().unwrap().remove("environment");
    assert_eq!(without_it, base);
    // Switched off: the hello is what it was.
    assert_eq!(with_environment(base.clone(), None), base);
}

#[test]
fn the_hello_holds_what_the_api_decided_and_nothing_it_did_not() {
    let mut fields = Map::new();
    fields.insert("base_tree".into(), json!("b"));
    fields.insert("target_tree".into(), json!("t"));
    let mut env = Map::new();
    env.insert("TZ".into(), json!("UTC"));
    let hello = hello(&request(), fields, env, Delivery::ToolResult).unwrap();
    assert_eq!(
        hello,
        json!({
            "type": "hello", "v": 1, "id": "call-1", "repo_key": "repo-key", "cwd": "src",
            "command": "run the thing", "timeout_s": 120, "wait_s": 60, "pipefail": true,
            "base_tree": "b", "target_tree": "t", "env": {"TZ": "UTC"}, "tool_result": true,
        })
    );
    let without = super::hello(&request(), Map::new(), Map::new(), Delivery::Streamed).unwrap();
    assert!(without.get("tool_result").is_none());
    assert!(without.get("buffered").is_none());
    // A caller that takes the output at the end says so, and a service-made
    // result is never also called buffered.
    let buffered = super::hello(&request(), Map::new(), Map::new(), Delivery::Buffered).unwrap();
    assert_eq!(buffered["buffered"], true);
    assert!(buffered.get("tool_result").is_none());
    assert!(hello.get("buffered").is_none());
    for missing in ["id", "repo_key", "command", "timeout_s", "wait_s"] {
        let mut request = request();
        request.as_object_mut().unwrap().remove(missing);
        let error = super::hello(&request, Map::new(), Map::new(), Delivery::Streamed).unwrap_err();
        assert!(error.contains(missing), "{error}");
    }
    // A cwd the API leaves out is the root of the repository.
    let mut request = request();
    request.as_object_mut().unwrap().remove("cwd");
    let root = super::hello(&request, Map::new(), Map::new(), Delivery::Streamed).unwrap();
    assert_eq!(root["cwd"], "");
}

/// Without it the host answers with what it kept for the same command and files.
#[test]
fn a_check_asked_for_anew_tells_the_host_so() {
    for asked in [true, false] {
        let mut request = request();
        request["fresh"] = json!(asked);
        let hello = hello(&request, Map::new(), Map::new(), Delivery::ToolResult).unwrap();
        assert_eq!(hello["fresh"], asked);
    }
    for other in [json!("yes"), json!(1), Value::Null] {
        let mut request = request();
        request["fresh"] = other;
        let hello = hello(&request, Map::new(), Map::new(), Delivery::ToolResult).unwrap();
        assert!(hello.get("fresh").is_none());
    }
}

#[test]
fn only_plain_names_that_hold_no_credentials_are_forwarded() {
    for ok in ["TZ", "LANG", "NODE_OPTIONS", "RUST_LOG", "_X1"] {
        assert!(env_name_forwardable(ok), "{ok}");
    }
    for bad in [
        "",
        "1X",
        "A-B",
        "A B",
        "AWS_SECRET_ACCESS_KEY",
        "API_TOKEN",
        "GITHUB_TOKEN",
        "DB_PASSWORD",
        "SSH_AUTH_SOCK",
        "CONTEXTSTREAM_API_KEY",
        "contextstream_url",
        "NPM_AUTH",
        "x".repeat(65).as_str(),
    ] {
        assert!(!env_name_forwardable(bad), "{bad}");
    }
    let values = |name: &str| match name {
        "TZ" => Some("UTC".to_string()),
        "API_TOKEN" => Some("not-sent".to_string()),
        "PROXY" => Some("http://user:pw@proxy.example:8080".to_string()),
        "BIG" => Some("x".repeat(5000)),
        "NUL" => Some("a\0b".to_string()),
        "PLAIN_URL" => Some("https://example.com/a?b=c@d".to_string()),
        _ => None,
    };
    let request =
        json!({"env_names": ["TZ", "API_TOKEN", "PROXY", "BIG", "NUL", "PLAIN_URL", "UNSET", 7]});
    let env = forwarded_env(&request, values);
    let mut names: Vec<_> = env.keys().cloned().collect();
    names.sort();
    assert_eq!(names, ["PLAIN_URL", "TZ"]);
    // At most 32 are sent.
    let many: Vec<String> = (0..50).map(|i| format!("V{i}")).collect();
    let env = forwarded_env(&json!({ "env_names": many }), |_| Some("1".to_string()));
    assert_eq!(env.len(), 32);
}

#[test]
fn a_variable_the_call_marks_local_keeps_it_here() {
    let request = json!({"local_if_set": ["MAVEN_OPTS", "bad name", "", 7, "BUNDLE_GEMFILE", "COMPOSER_AUTH"]});
    assert_eq!(set_here(&request, |_| false), None);
    assert_eq!(
        set_here(&request, |name| name == "BUNDLE_GEMFILE"),
        Some("BUNDLE_GEMFILE".to_string())
    );
    // A name that looks like a credential is still looked up: nothing of it is sent.
    assert_eq!(
        set_here(&request, |name| name == "COMPOSER_AUTH"),
        Some("COMPOSER_AUTH".to_string())
    );
    // A name that is not a plain one is never looked up, and a call that names none is made.
    assert_eq!(
        set_here(&request, |name| name == "bad name" || name.is_empty()),
        None
    );
    assert_eq!(set_here(&json!({}), |_| true), None);
    assert_eq!(
        set_here(&json!({"local_if_set": "MAVEN_OPTS"}), |_| true),
        None
    );
    // Only the first 64 names are looked up.
    let many: Vec<String> = (0..80).map(|i| format!("V{i}")).collect();
    assert_eq!(
        set_here(&json!({ "local_if_set": many }), |name| name == "V70"),
        None
    );
    assert_eq!(
        set_here(&json!({ "local_if_set": many }), |name| name == "V63"),
        Some("V63".to_string())
    );
}

#[test]
fn a_call_is_given_its_limits_plus_slack() {
    assert_eq!(
        deadline_of(&json!({"timeout_s": 100, "wait_s": 20})),
        Duration::from_secs(120) + DEADLINE_SLACK
    );
    assert_eq!(deadline_of(&json!({})), DEADLINE_SLACK);
    assert_eq!(
        deadline_of(&json!({"timeout_s": -5, "wait_s": "x"})),
        DEADLINE_SLACK
    );
}

#[test]
fn hello_forwards_optional_prepare_and_languages_fields() {
    let request = json!({
        "id": "mc-1234",
        "repo_key": "repo-12345678",
        "cwd": "",
        "command": ":prepare",
        "timeout_s": 600,
        "wait_s": 5,
        "prepare": true,
        "languages": ["rust", "typescript"],
    });
    let frame = hello(&request, Map::new(), Map::new(), Delivery::ToolResult).unwrap();
    assert_eq!(frame["prepare"], json!(true));
    assert_eq!(frame["languages"], json!(["rust", "typescript"]));

    let without = json!({
        "id": "mc-1234",
        "repo_key": "repo-12345678",
        "cwd": "",
        "command": "cargo test",
        "timeout_s": 600,
        "wait_s": 60,
    });
    let plain = hello(&without, Map::new(), Map::new(), Delivery::ToolResult).unwrap();
    assert!(plain.get("prepare").is_none());
    assert!(plain.get("languages").is_none());
}

#[tokio::test]
async fn a_call_sends_its_hello_and_pack_answers_needs_and_returns_the_result() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();

    let service = tokio::spawn(async move {
        let (kind, payload) = worker.recv().await.unwrap();
        assert_eq!(kind, b'J');
        let hello: Value = serde_json::from_slice(&payload).unwrap();
        let (kind, pack) = worker.recv().await.unwrap();
        assert_eq!(kind, b'D');
        assert_eq!(&pack[..4], b"PACK", "the first pack is a git pack");
        worker
            .send_json(json!({"type": "info", "text": "accepted by host-1", "accepted": true}))
            .await;
        // It asks for the base listing, then for the blob of a file it lacks.
        worker
            .send_json(json!({"type": "need", "listing": true}))
            .await;
        let (kind, listing) = worker.recv().await.unwrap();
        assert_eq!(kind, b'D');
        let mut text = String::new();
        flate2::read::ZlibDecoder::new(&listing[..])
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.contains("src/lib.rs"), "{text:?}");
        let blob = hello["overlay"][0][1].as_str().unwrap().to_string();
        worker
            .send_json(json!({"type": "need", "blobs": [blob]}))
            .await;
        let (kind, blobs) = worker.recv().await.unwrap();
        assert_eq!(kind, b'D');
        assert_eq!(&blobs[..4], b"PACK");
        worker.send(b'O', b"some output").await;
        worker
            .send_json(
                json!({"type": "result", "ran": true, "exit": 0, "tool_result": {"content": []}}),
            )
            .await;
        hello
    });

    let result = exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    assert_eq!(result["ran"], true);
    assert_eq!(result["exit"], 0);
    let sent = service.await.unwrap();
    assert_eq!(sent["type"], "hello");
    assert_eq!(sent["tool_result"], true);
    assert_eq!(sent["base_tree"], snapshot.request_fields()["base_tree"]);
    assert_eq!(sent["overlay"][0][2], "a.txt");
    let mut got = Vec::new();
    while let Ok(event) = seen.try_recv() {
        got.push(event);
    }
    assert_eq!(
        got,
        vec![Event::Heartbeat, Event::Output(b"some output".to_vec())]
    );
}

#[tokio::test]
async fn a_big_pack_goes_in_messages_of_a_mebibyte_at_most() {
    let repo = changed_repo(2_500_000);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        let (kind, pack) = worker.recv().await.unwrap();
        assert_eq!(kind, b'D');
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
        (pack.len(), worker.message_sizes)
    });
    exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    let (pack_len, sizes) = service.await.unwrap();
    assert!(pack_len > 2_000_000, "{pack_len}");
    assert!(sizes.len() >= 4, "{sizes:?}");
    assert!(sizes.iter().all(|size| *size <= MESSAGE_MAX), "{sizes:?}");
}

#[tokio::test(start_paused = true)]
async fn a_service_that_never_speaks_is_given_up_on() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, _worker) = pair().await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let started = tokio::time::Instant::now();
    let error = exchange(client, &hello, &snapshot, Duration::from_secs(600), events)
        .await
        .unwrap_err();
    assert!(matches!(error, ExchangeError::Silent(_)), "{error}");
    assert_eq!(started.elapsed(), FIRST_FRAME_WAIT);
}

#[tokio::test(start_paused = true)]
async fn a_call_that_runs_past_its_limits_is_ended() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        // One heartbeat, then silence for good.
        worker.send_json(json!({"type": "info"})).await;
        std::future::pending::<()>().await;
    });
    let error = exchange(client, &hello, &snapshot, Duration::from_secs(90), events)
        .await
        .unwrap_err();
    assert!(matches!(error, ExchangeError::Deadline), "{error}");
    assert_eq!(seen.try_recv().ok(), Some(Event::Heartbeat));
    service.abort();
}

#[tokio::test]
async fn a_connection_that_ends_early_is_reported() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.send_json(json!({"type": "info"})).await;
        drop(worker);
    });
    let error = exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ExchangeError::Ended | ExchangeError::Wire(_)),
        "{error}"
    );
    service.await.unwrap();
}

#[tokio::test]
async fn a_request_for_something_not_in_the_checkout_ends_the_call() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        // A well-formed id that names nothing this checkout holds.
        worker
            .send_json(
                json!({"type": "need", "blobs": ["0123456789abcdef0123456789abcdef01234567"]}),
            )
            .await;
        std::future::pending::<()>().await;
    });
    let error = exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap_err();
    assert!(matches!(error, ExchangeError::Snapshot(_)), "{error}");
    service.abort();
}

#[tokio::test]
async fn frame_types_it_does_not_know_are_skipped() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        worker.send(b'A', b"an artifact").await;
        worker.send(b'Z', b"from a newer service").await;
        worker.send_json(json!({"type": "future-kind"})).await;
        worker
            .send_json(json!({"type": "result", "ran": false, "exit": 75}))
            .await;
    });
    let result = exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    assert_eq!(result["ran"], false);
    assert_eq!(result["exit"], 75);
    assert_eq!(declined_reason(&result), None);
    service.await.unwrap();
}

#[test]
fn declined_reasons_use_the_workers_explanation_for_exit_75() {
    let frame = json!({
        "type": "result", "ran": false, "exit": 75,
        "refused": "the session runs Node 26 and this host runs Node 22, so it runs in the session",
        "refused_code": "node_version_mismatch", "refused_class": "session",
        "detail": "the session runs node 26; the host runs node 22"
    });
    let reason = declined_reason(&frame).unwrap();
    assert_eq!(reason, frame["refused"].as_str().unwrap());
    assert_eq!(
        decline_explanation(&reason),
        "the session runs Node 26 and this host runs Node 22"
    );
    assert_eq!(
        declined_reason(&json!({"ran": false, "exit": 75, "reason": "busy"})).as_deref(),
        Some("busy")
    );
    for frame in [
        json!({"ran": true, "exit": 75, "reason": "a command's own exit code"}),
        json!({"ran": true, "exit": 2, "refused": "a command's own exit code"}),
        json!({"ran": false, "exit": 1, "refused": "neither 2 nor 75"}),
        json!({"ran": false, "refused": "no exit"}),
        json!({"ran": false, "exit": 75, "refused_code": "busy", "detail": "cause only"}),
        json!({"ran": false, "exit": 75, "refused": ["busy"]}),
        json!({"ran": false, "exit": 75, "refused": " \u{1b}\n \u{7f} "}),
    ] {
        assert_eq!(declined_reason(&frame), None, "{frame}");
    }
}

/// Only ", so it runs in the session" was left out. A machine has more ways to say it, and with `--remote-only` the
/// command runs nowhere.
#[test]
fn an_ending_that_says_where_the_command_runs_is_left_out() {
    for (reason, ending) in [
        (
            "under 12 GB free on the host",
            ", so it runs in the session",
        ),
        (
            "bun.lock is from a newer bun",
            ", so this runs in the session",
        ),
        (
            "the worker did not take the call",
            ", so the check runs in the session",
        ),
        (
            "Node 20.11.1 is not there yet; it is being fetched",
            ", so this check runs in the session",
        ),
        (
            "those tests need a network of their own",
            ", so this one runs in the session",
        ),
        (
            "the browser suite has no browser there",
            ", so the suite runs in the session",
        ),
        (
            "devEngines.runtime is not understood",
            ", so a Playwright suite runs in the session",
        ),
        (
            "command not found on the check host (exit 127)",
            "; the session runs it itself",
        ),
        (
            "a command with a pipe reads differently in bash",
            "; it runs in the session",
        ),
        (
            "so much is open, so little is known",
            ", so it runs in the session",
        ),
        (
            "this tree's Cargo.lock takes crates from crates.example.test, which an install there does not reach",
            ": it runs in the session",
        ),
        (
            "python and python3 report different versions in the session",
            ", so this check runs there",
        ),
        (
            "the session has a server on port 3000 that the suite would reuse",
            ", so it runs there",
        ),
        (
            "no Gemfile.lock in the tree: the session's own bundle decides the gems",
            ", so this runs in the session",
        ),
        ("the executable api-1 could not be sent", "; run it here"),
    ] {
        let whole = format!("{reason}{ending}");
        assert_eq!(decline_explanation(&whole), reason, "{whole}");
        assert_eq!(decline_explanation(reason), reason);
    }
    // What is no such ending stays, and a reason is never left empty.
    for whole in [
        "the session runs Node 26 and this host runs Node 22",
        "the session runs as root: needs passwordless sudo here",
        "no Node 26 on the check host; the session runs its own",
        "the run writes files, so its writes would stay in the session's own checkout",
        "checks that began earlier need the account's remaining credits; add credits at https://example.test/billing",
        ", so it runs in the session",
        "; the session runs it itself",
        ": it runs in the session",
        "it runs in the session",
        "the tree's build needs its postinstall: a script of it runs in the session",
        "the run reads a folder of this machine: what it needs runs there",
        "",
    ] {
        assert_eq!(decline_explanation(whole), whole);
    }
}

/// The line of a run whose stream broke after output ends with why the run was not joined again. Nothing runs here then, so
/// that reason does not say that the session runs it.
#[test]
fn a_run_that_is_not_joined_says_why_and_not_where_it_runs() {
    let said = |frame: Value| not_joined_reason(b'J', &serde_json::to_vec(&frame).unwrap());
    for (frame, why) in [
        (
            json!({"type": "result", "ran": false, "exit": 75, "refused": "the worker is full, so it runs in the session"}),
            "the worker is full",
        ),
        (
            json!({"type": "result", "ran": false, "exit": 75, "detail": "the tree changed"}),
            "the tree changed",
        ),
        (
            json!({"type": "result", "ran": false, "exit": 75}),
            "the service no longer had it",
        ),
        (json!({"type": "info"}), "the service no longer had it"),
    ] {
        assert_eq!(said(frame.clone()), why, "{frame}");
    }
    assert_eq!(
        not_joined_reason(b'O', b"output"),
        "the service no longer had it"
    );
}

/// Exit 70 read "the service declined to run it", and not why: an error there is no refusal. Whose fault it is stays open,
/// as some of these are about what the machine was sent.
#[test]
fn a_machine_that_stopped_on_an_error_is_said_to_have_done_so() {
    let fault = "the remote machine stopped on an error";
    let words = "git fetch failed: the store is not there";
    for (frame, said) in [
        (
            json!({"ran": false, "exit": 70, "refused": words}),
            Some(format!("{fault} ({words})")),
        ),
        (
            json!({"exit": 70, "reason": words}),
            Some(format!("{fault} ({words})")),
        ),
        (json!({"ran": false, "exit": 70}), Some(fault.to_string())),
        (json!({"ran": true, "exit": 70, "refused": words}), None),
        (json!({"ran": false, "exit": 75, "refused": words}), None),
        (json!({"ran": false, "exit": 2, "refused": words}), None),
        (json!({"ran": false}), None),
    ] {
        assert_eq!(error_there(&frame), said, "{frame}");
        assert!(said.is_none() || declined_reason(&frame).is_none());
        assert!(!refused_for_the_command(&frame));
    }
}

/// The gateway's refusal of a command's shape (exit 2) said only "the service
/// declined to run it": its own words are the reason, as for exit 75.
#[test]
fn declined_reasons_use_the_gateways_explanation_for_exit_2() {
    let frame = json!({
        "type": "result", "ran": false, "exit": 2,
        "refused": "this gateway does not run that command (a quoted argument it does not take)"
    });
    assert_eq!(
        declined_reason(&frame).as_deref(),
        Some("this gateway does not run that command (a quoted argument it does not take)")
    );
    assert_eq!(
        declined_reason(&json!({"exit": 2, "reason": "not that shape"})).as_deref(),
        Some("not that shape")
    );
}

/// A machine's result has the machine's name as its host.
#[test]
fn only_a_result_with_the_gateway_as_its_host_is_the_services_own() {
    let from =
        |host: Value| from_the_service_itself(&json!({"ran": false, "exit": 75, "host": host}));
    assert!(from(json!("gateway")));
    for host in [
        json!("mc-0123456789ab"),
        json!("my-gateway"),
        json!(""),
        json!(null),
        json!(["gateway"]),
    ] {
        assert!(!from(host.clone()), "{host}");
    }
    assert!(!from_the_service_itself(&json!({"ran": false, "exit": 75})));
}

/// Only a refusal about the command itself is given again on the next call: its shape (`command_not_run`), or class
/// `repo`. Exit 2 alone kept a command on this machine for a day, also where only its call was not taken.
#[test]
fn a_refusal_is_for_the_command_only_for_its_shape_or_its_tree() {
    for frame in [
        json!({"ran": false, "exit": 2, "refused": "this gateway does not run that command",
            "refused_class": "host", "refused_code": "command_not_run"}),
        json!({"ran": false, "exit": 75, "refused_class": "repo", "refused_code": "run_wrote_tree"}),
        json!({"ran": false, "exit": 75, "refused_class": "repo", "refused_code": "command_missing"}),
    ] {
        assert!(refused_for_the_command(&frame), "{frame}");
    }
    for frame in [
        json!({"ran": false, "exit": 75, "refused": "the repo-fddfdca1 workspace is busy"}),
        json!({"ran": false, "exit": 2, "refused": "the call token is not valid",
            "refused_class": "host", "refused_code": "gateway_refusal"}),
        json!({"ran": false, "exit": 2, "refused": "the ticket is not current"}),
        json!({"ran": false, "exit": 2}),
        json!({"ran": false, "exit": 75, "refused_class": "host", "refused_code": "host_disk"}),
        json!({"ran": false, "exit": 75, "refused_class": "session", "refused": "Node 26 here"}),
        json!({"ran": false, "exit": 75}),
        json!({"ran": false}),
        json!({"ran": true, "exit": 2}),
        json!({"ran": true, "exit": 1, "refused_class": "repo"}),
    ] {
        assert!(!refused_for_the_command(&frame), "{frame}");
    }
}

/// A run that did not count would not count the next time either where its cause is what the command
/// needs and the host lacks, or the network, which a run there never has. The host's own trouble passes.
#[test]
fn a_doubted_run_is_doubted_again_only_for_what_the_command_needs() {
    for cause in [
        json!({"refused_class": "repo", "refused_code": "service_needed", "detail": "the run needs a service at localhost:5432"}),
        json!({"refused_class": "repo", "refused_code": "env_var_needed"}),
        json!({"refused_class": "session", "refused_code": "node_api_unavailable"}),
        json!({"refused_class": "transient", "refused_code": "network_failed", "stage": "after the run"}),
    ] {
        assert!(doubted_for_the_command(&cause), "{cause}");
    }
    for cause in [
        json!({"refused_class": "host", "refused_code": "host_resources", "detail": "the host ran out of memory"}),
        json!({"refused_class": "transient", "refused_code": "host_contended"}),
        json!({"refused_class": "transient", "refused_code": "shared_tmp"}),
        json!({"refused_class": 1, "refused_code": ["network_failed"]}),
        json!({"detail": "repo"}),
        json!({}),
        json!("repo"),
        Value::Null,
    ] {
        assert!(!doubted_for_the_command(&cause), "{cause}");
    }
}

#[test]
fn a_worker_reason_is_plain_and_bounded_in_unicode_characters() {
    let frame = json!({"ran": false, "exit": 75, "refused": format!(
        " \0 Node\t26\r\nneeds\u{2028} \u{202e}résumé\u{009b} {}", "é".repeat(400)
    )});
    let reason = declined_reason(&frame).unwrap();
    assert!(reason.starts_with("Node 26 needs résumé "));
    assert_eq!(reason.chars().count(), 300);
    assert!(reason.ends_with('é'));
    assert!(!reason.chars().any(char::is_control));
    assert!(!reason.contains(['\u{2028}', '\u{202e}']));
}

/// A one-connection HTTP server on this machine: calls `serve` with the raw
/// request head and the stream.
async fn serve_once<F, Fut>(serve: F) -> String
where
    F: FnOnce(String, tokio::net::TcpStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap() == 0 {
                return;
            }
            head.push(byte[0]);
        }
        serve(String::from_utf8_lossy(&head).into_owned(), stream).await;
    });
    format!("ws://{address}/v1/run")
}

#[tokio::test]
async fn the_socket_is_opened_with_the_call_token_and_nothing_else() {
    let (checked, server_checked) = tokio::sync::oneshot::channel::<()>();
    let url = serve_once(move |head, stream| async move {
        let lower = head.to_ascii_lowercase();
        assert!(lower.starts_with("get /v1/run http/1.1"), "{head}");
        assert!(lower.contains("authorization: bearer call-token\r\n"), "{head}");
        assert!(lower.contains("upgrade: websocket\r\n"), "{head}");
        assert!(lower.contains("sec-websocket-version: 13\r\n"), "{head}");
        // The head carries no cookie and no other credential.
        assert!(!lower.contains("cookie"), "{head}");
        assert_eq!(lower.matches("authorization").count(), 1, "{head}");
        let key = head
            .lines()
            .find_map(|line| line.strip_prefix("sec-websocket-key: ").or_else(|| line.strip_prefix("Sec-WebSocket-Key: ")))
            .unwrap()
            .trim()
            .to_string();
        let accept = derive_accept_key(key.as_bytes());
        let mut stream = stream;
        stream
            .write_all(
                format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        ws.send(Message::binary(encode_frame(b'O', b"hi"))).await.unwrap();
        // The client sends one message back.
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply.into_data().as_ref(), b"pong");
        let _ = checked.send(());
    })
    .await;
    let mut ws = connect(&url, "call-token").await.unwrap();
    let message = ws.next().await.unwrap().unwrap();
    assert_eq!(message.into_data().as_ref(), encode_frame(b'O', b"hi"));
    ws.send(Message::binary(b"pong".to_vec())).await.unwrap();
    // The server has seen the reply when it says so, however long a busy
    // host takes; its checks failing drops the sender. The bound only
    // catches a hang.
    tokio::time::timeout(Duration::from_secs(60), server_checked)
        .await
        .expect("the server never saw the reply")
        .expect("the server's checks of the call failed");
}

#[tokio::test]
async fn an_answer_that_is_not_an_upgrade_is_an_error_and_a_redirect_is_not_followed() {
    for (status, expect) in [
        ("401 Unauthorized", "401"),
        ("302 Found", "302"),
        ("409 Conflict", "409"),
    ] {
        let url = serve_once(move |_, mut stream| async move {
            stream
                .write_all(
                    format!("HTTP/1.1 {status}\r\nLocation: http://127.0.0.1:1/elsewhere\r\nContent-Length: 0\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
        })
        .await;
        let error = connect(&url, "call-token").await.err().unwrap();
        let ExchangeError::Wire(text) = &error else {
            panic!("{error}");
        };
        assert!(text.contains(expect), "{text}");
        assert!(!text.contains("call-token"));
    }
}

#[tokio::test]
async fn an_upgrade_answer_that_does_not_match_the_request_is_refused() {
    let url = serve_once(|_, mut stream| async move {
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: AAAAAAAAAAAAAAAAAAAAAAAAAAA=\r\n\r\n",
            )
            .await
            .unwrap();
    })
    .await;
    let error = connect(&url, "call-token").await.err().unwrap();
    assert!(matches!(error, ExchangeError::Protocol(_)), "{error}");
}

#[tokio::test]
async fn an_address_that_is_not_wss_is_not_connected_to() {
    for url in ["http://127.0.0.1:1/run", "ws://example.com/run", "garbage"] {
        let error = connect(url, "call-token").await.err().unwrap();
        assert!(
            matches!(error, ExchangeError::Protocol(_)),
            "{url}: {error}"
        );
    }
}

#[tokio::test]
async fn stage_progress_info_frames_parse_into_stage_progress_events() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();

    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        worker
            .send_json(json!({"type": "info", "text": "accepted by host-1", "accepted": true}))
            .await;
        worker
            .send_json(json!({
                "type": "info",
                "stage": "pnpm\u{1b} lint",
                "step": 1,
                "total": 3,
                "message": "Running\0 stage 1/3: pnpm lint"
            }))
            .await;
        worker
            .send_json(json!({
                "type": "info",
                "stage": "pnpm test",
                "step": 3,
                "total": 3
            }))
            .await;
        // Invalid stage numbers fall back to plain Heartbeat.
        worker
            .send_json(json!({"type": "info", "stage": "bad", "step": 0, "total": 2}))
            .await;
        worker
            .send_json(json!({"type": "info", "stage": "bad", "step": 3, "total": 2}))
            .await;
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
    });

    exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    service.await.unwrap();

    let mut got = Vec::new();
    while let Ok(event) = seen.try_recv() {
        got.push(event);
    }
    assert_eq!(
        got,
        vec![
            Event::Heartbeat,
            Event::StageProgress {
                stage: "pnpm lint".to_string(),
                step: 1,
                total: 3,
                message: Some("Running stage 1/3: pnpm lint".to_string()),
            },
            Event::StageProgress {
                stage: "pnpm test".to_string(),
                step: 3,
                total: 3,
                message: None,
            },
            Event::Heartbeat,
            Event::Heartbeat,
        ]
    );
}

/// An `info` frame that is only its text is the service's word for the person, and is passed
/// on as one plain line. One that carries anything besides is its word to this client: a
/// heartbeat or a stage as before, whatever its text.
#[tokio::test]
async fn an_info_frame_that_is_only_its_text_is_passed_on_and_no_other() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        for frame in [
            // For this client, as the service sends them.
            json!({"text": "gateway timings", "gateway_timings_ms": {"admission": 3}}),
            json!({"text": "accepted by host-1", "accepted": true}),
            json!({"text": "this run is kept for a minute if its stream breaks", "kept": true}),
            json!({"text": "still working (20 s)", "beat": true}),
            json!({"text": "joined the run in progress", "joined": true, "have": 0}),
            json!({"text": "a field of a newer service", "level": "debug"}),
            json!({"stage": "cargo test", "step": 1, "total": 2, "message": "Step 1/2",
                "text": "a stage is a stage"}),
            // For the person.
            json!({"text": "this machine lacks libpq.so.5, which the tests need"}),
            json!({"text": " the install failed (exit 1):\n\u{1b}[31mnpm\tERR!\u{202e} \0E404\r\n"}),
            json!({"text": "é".repeat(INFO_TEXT_MAX + 100)}),
            // Nothing to say: a text that is not one, and one with nothing to show.
            json!({"text": 7}),
            json!({"text": " \u{1b}\n"}),
            json!({}),
        ] {
            let (kind, payload) = info(frame);
            worker.send(kind, &payload).await;
        }
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
    });
    exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    service.await.unwrap();
    let mut got = Vec::new();
    while let Ok(event) = seen.try_recv() {
        got.push(event);
    }
    let stage = Event::StageProgress {
        stage: "cargo test".to_string(),
        step: 1,
        total: 2,
        message: Some("Step 1/2".to_string()),
    };
    let beat = || Event::Heartbeat;
    assert_eq!(
        got,
        vec![
            beat(),
            beat(),
            beat(),
            beat(),
            beat(),
            beat(),
            stage,
            Event::Info("this machine lacks libpq.so.5, which the tests need".to_string()),
            Event::Info("the install failed (exit 1): [31mnpm ERR! E404".to_string()),
            Event::Info("é".repeat(INFO_TEXT_MAX)),
            beat(),
            beat(),
            beat(),
        ]
    );
    // The text every other caller bounds is bounded as it was.
    assert_eq!(
        display_text(&"é".repeat(INFO_TEXT_MAX)).map(|text| text.chars().count()),
        Some(300)
    );
}

#[tokio::test]
async fn hello_forwards_optional_speculative_bool() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let mut req = json!({
        "id": "call-spec",
        "repo_key": "repo-key",
        "cwd": "",
        "command": "cargo check",
        "timeout_s": 60,
        "wait_s": 1,
        "speculative": true,
    });
    let with_spec = hello(
        &req,
        snapshot.request_fields(),
        Map::new(),
        Delivery::ToolResult,
    )
    .unwrap();
    assert_eq!(with_spec["speculative"], true);

    req.as_object_mut().unwrap().remove("speculative");
    let without_spec = hello(
        &req,
        snapshot.request_fields(),
        Map::new(),
        Delivery::ToolResult,
    )
    .unwrap();
    assert!(without_spec.get("speculative").is_none());

    req["speculative"] = json!("not-a-bool");
    let non_bool = hello(
        &req,
        snapshot.request_fields(),
        Map::new(),
        Delivery::ToolResult,
    )
    .unwrap();
    assert!(non_bool.get("speculative").is_none());
}

// ---- A run with a key: kept when its stream breaks, joined again by the call that comes back ----

#[test]
fn a_run_key_is_128_random_bits_in_the_form_the_service_takes() {
    let key = run_key();
    let digits = key.strip_prefix("r-").expect("r- and the digits");
    assert_eq!(digits.len(), 32, "{key}");
    assert!(
        digits.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
        "{key}"
    );
    // The service takes 1 to 80 of A-Z, a-z, 0-9, ':', '_' and '-'.
    assert!(
        key.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-')),
        "{key}"
    );
    let many: std::collections::HashSet<String> = (0..64).map(|_| run_key()).collect();
    assert_eq!(many.len(), 64, "every run has its own key");
}

#[test]
fn a_hello_says_what_is_held_only_when_the_call_comes_back() {
    let base = json!({"type": "hello", "v": 1, "id": "call-1"});
    let first = with_run_key(base.clone(), "r-00", None);
    assert_eq!(first["run_key"], "r-00");
    assert!(first.get("have").is_none(), "{first}");
    let back = with_run_key(base.clone(), "r-00", Some(4096));
    assert_eq!(
        (&back["run_key"], &back["have"]),
        (&json!("r-00"), &json!(4096))
    );
    // Nothing else of the hello changes.
    assert_eq!(back["id"], base["id"]);
    assert_eq!(back.as_object().unwrap().len(), 5);
}

#[tokio::test]
async fn a_call_without_a_key_sends_none_and_a_run_with_one_counts_what_it_holds() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;

    // A call that is not a run a person waits on: its hello is what it always was.
    let (client, mut worker) = pair().await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        let (_, payload) = worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
        serde_json::from_slice::<Value>(&payload).unwrap()
    });
    exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    let plain = service.await.unwrap();
    assert!(
        plain.get("run_key").is_none() && plain.get("have").is_none(),
        "{plain}"
    );

    // A run with a key: the same frames, the same events, the same result.
    let (client, mut worker) = pair().await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        let (_, payload) = worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        // The gateway's own frame comes before the run's and is not one of them.
        worker
            .send_json(json!({"type": "info", "text": "gateway timings", "gateway_timings_ms": {"admission": 3}}))
            .await;
        let run = [
            info(json!({"text": "accepted by host-1", "accepted": true})),
            kept_frame(),
            (b'O', b"some output".to_vec()),
            (b'A', b"an artifact".to_vec()),
            (
                b'J',
                json!({"type": "result", "ran": true, "exit": 0})
                    .to_string()
                    .into_bytes(),
            ),
        ];
        let bytes = worker.send_all(&run).await;
        (serde_json::from_slice::<Value>(&payload).unwrap(), bytes)
    });
    let mut run = Run::new(Stop::never());
    let pack = snapshot.initial_pack().await.unwrap();
    let result = exchange_run(
        client,
        &hello,
        pack,
        &snapshot,
        Duration::from_secs(30),
        events,
        &mut run,
    )
    .await
    .unwrap();
    assert_eq!((&result["ran"], &result["exit"]), (&json!(true), &json!(0)));
    let (sent, bytes) = service.await.unwrap();
    assert_eq!(sent["run_key"], run.key());
    assert!(
        sent.get("have").is_none(),
        "a first call holds nothing: {sent}"
    );
    // Without the key the hello is the plain one.
    let mut without = sent.clone();
    without.as_object_mut().unwrap().remove("run_key");
    assert_eq!(without, plain);
    assert!(run.kept());
    assert_eq!(
        run.have(),
        bytes,
        "five bytes and the payload of every frame of the run"
    );
    assert_eq!(run.end(), None);
    let mut got = Vec::new();
    while let Ok(event) = seen.try_recv() {
        got.push(event);
    }
    assert_eq!(
        got,
        vec![
            Event::Heartbeat,
            Event::Heartbeat,
            Event::Heartbeat,
            Event::Output(b"some output".to_vec()),
            Event::ArtifactData(b"an artifact".to_vec())
        ]
    );
}

/// A run that takes files back (`contextstream-mcp run --tests-here`): the
/// `artifact` and `artifact_end` frames, and the `A` frames of the file
/// between them, are passed on as they came, in order with the output.
#[tokio::test]
async fn the_files_a_run_sends_back_are_passed_on_in_order() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let artifact = json!({"type": "artifact", "take": true, "path": "target/debug/deps/api-1",
        "name": "api-1", "package": "", "target": "api", "kind": "lib", "bytes": 7,
        "sha256": "00", "encoding": "zstd"});
    let end = json!({"type": "artifact_end", "path": "target/debug/deps/api-1", "compressed": 7});
    let service = tokio::spawn({
        let (artifact, end) = (artifact.clone(), end.clone());
        async move {
            worker.recv().await.unwrap();
            worker.recv().await.unwrap();
            worker.send(b'O', b"   Compiling api\n").await;
            worker.send_json(artifact).await;
            worker.send(b'A', b"abc").await;
            worker.send(b'A', b"defg").await;
            worker.send_json(end).await;
            worker
                .send_json(json!({"type": "result", "ran": true, "exit": 0}))
                .await;
        }
    });
    let result = exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    assert_eq!(result["exit"], 0);
    service.await.unwrap();
    let mut got = Vec::new();
    while let Ok(event) = seen.try_recv() {
        got.push(event);
    }
    assert_eq!(
        got,
        vec![
            Event::Output(b"   Compiling api\n".to_vec()),
            Event::Artifact(artifact),
            Event::ArtifactData(b"abc".to_vec()),
            Event::ArtifactData(b"defg".to_vec()),
            Event::Artifact(end),
        ]
    );
}

/// Where the service has the checkout comes before the output of what it
/// builds there, as the service said it. It is this client's to act on: no
/// line for the person. A `tree_at` that is no text says nothing.
#[tokio::test]
async fn where_the_service_has_the_checkout_is_passed_on_as_it_said_it() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (client, mut worker) = pair().await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        for said in [
            json!({"type": "info", "tree_at": "/srv/at/family/tree"}),
            json!({"type": "info", "tree_at": "/srv/other", "text": "building"}),
            json!({"type": "info", "tree_at": 7}),
            json!({"type": "info", "text": "a word for you"}),
        ] {
            worker.send_json(said).await;
        }
        worker.send(b'O', b"   Compiling api\n").await;
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
    });
    exchange(client, &hello, &snapshot, Duration::from_secs(30), events)
        .await
        .unwrap();
    service.await.unwrap();
    let mut got = Vec::new();
    while let Ok(event) = seen.try_recv() {
        got.push(event);
    }
    assert_eq!(
        got,
        vec![
            Event::TreeAt("/srv/at/family/tree".to_string()),
            Event::TreeAt("/srv/other".to_string()),
            Event::Heartbeat,
            Event::Info("a word for you".to_string()),
            Event::Output(b"   Compiling api\n".to_vec()),
        ]
    );
}

/// The client puts what a call asks to take back into the request it was
/// given (`take`); the hello carries it as it is, and only as an object.
#[test]
fn the_hello_carries_what_the_call_asks_to_take_back() {
    let take = json!({"kind": "cargo-test-executables",
        "host": {"triple": "x86_64-unknown-linux-gnu", "glibc": "2.39"},
        "have": {"api-1": "ab"}});
    let mut asking = request();
    asking["take"] = take.clone();
    let asked = hello(&asking, Map::new(), Map::new(), Delivery::Streamed).unwrap();
    assert_eq!(asked["take"], take);
    asking["take"] = json!("cargo-test-executables");
    let odd = hello(&asking, Map::new(), Map::new(), Delivery::Streamed).unwrap();
    assert!(odd.get("take").is_none(), "{odd}");
    let plain = hello(&request(), Map::new(), Map::new(), Delivery::Streamed).unwrap();
    assert!(plain.get("take").is_none(), "{plain}");
}

/// A run that takes files back says what it has taken of them, and the service is told as it
/// is said, on the call's own socket: a `take_ack` frame for each count larger than the last,
/// and one more for a count said at the end of a file. A call that comes back for the run
/// goes on telling it.
#[tokio::test]
async fn what_a_run_says_it_has_taken_is_sent_to_the_service_as_it_is_said() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let (acknowledger, acknowledged) = acknowledgements();
    let mut run = Run::new(Stop::never());
    run.acknowledge(acknowledged);
    let ack = |received: u64| json!({"type": "take_ack", "received": received});
    async fn told(worker: &mut Worker, frames: usize) -> Vec<Value> {
        let mut got = Vec::new();
        for _ in 0..frames {
            let (kind, payload) = worker.recv().await.expect("an acknowledgement");
            assert_eq!(kind, b'J');
            got.push(serde_json::from_slice(&payload).unwrap());
        }
        got
    }

    // The first call: after the hello and the pack, each count as it is said. One that is no
    // larger than the last is not sent again, unless it is said at the end of a file.
    let (client, mut worker) = pair().await;
    let service = tokio::spawn({
        let acknowledger = acknowledger.clone();
        async move {
            let (kind, _) = worker.recv().await.unwrap();
            assert_eq!(kind, b'J');
            let (kind, _) = worker.recv().await.unwrap();
            assert_eq!(kind, b'D');
            worker.send_all(&[kept_frame()]).await;
            acknowledger.taken(5);
            acknowledger.taken(5);
            acknowledger.taken(3);
            acknowledger.taken_at_end(5);
            acknowledger.taken(9);
            let got = told(&mut worker, 3).await;
            // The stream is cut.
            drop(worker);
            got
        }
    });
    let pack = snapshot.initial_pack().await.unwrap();
    let error = exchange_run(
        client,
        &hello,
        pack.clone(),
        &snapshot,
        Duration::from_secs(30),
        events.clone(),
        &mut run,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ExchangeError::Ended), "{error}");
    assert_eq!(service.await.unwrap(), [ack(5), ack(5), ack(9)]);

    // The call that comes back: the last count the run said is said again first (the service
    // may never have had it), then what is said from here on, and the socket ends with nothing
    // else sent.
    run.join_next();
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        let (_, payload) = worker.recv().await.unwrap();
        let back: Value = serde_json::from_slice(&payload).unwrap();
        worker.recv().await.unwrap();
        worker
            .send_json(json!({"type": "info", "joined": true, "have": back["have"],
                "text": "joined the run in progress"}))
            .await;
        acknowledger.taken(12);
        acknowledger.taken_at_end(12);
        let got = told(&mut worker, 3).await;
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
        (got, worker.recv().await)
    });
    let result = exchange_run(
        client,
        &hello,
        pack,
        &snapshot,
        Duration::from_secs(30),
        events,
        &mut run,
    )
    .await
    .unwrap();
    assert_eq!(result["exit"], 0);
    assert_eq!(
        service.await.unwrap(),
        (vec![ack(9), ack(12), ack(12)], None)
    );
}

/// A count the run's last call took from the caller and sent, but that never reached the
/// service (the socket broke under it, or the gateway's did), is said again first by the call
/// that comes back for the run. A caller that has taken all it was sent has nothing new to say,
/// and a service whose window that count would open would otherwise wait for it until its own
/// wait ran out, and end the run.
#[tokio::test]
async fn a_call_that_comes_back_for_the_run_says_again_the_last_count_before_anything_new() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (events, _seen) = tokio::sync::mpsc::unbounded_channel();
    let (acknowledger, acknowledged) = acknowledgements();
    let mut run = Run::new(Stop::never());
    run.acknowledge(acknowledged);

    // The first call: the caller says 7, the client sends it, and the stream is cut with it.
    let (client, mut worker) = pair().await;
    let service = tokio::spawn({
        let acknowledger = acknowledger.clone();
        async move {
            worker.recv().await.unwrap();
            worker.recv().await.unwrap();
            worker.send_all(&[kept_frame()]).await;
            acknowledger.taken(7);
            let sent = worker.recv().await.expect("the count went");
            drop(worker);
            sent
        }
    });
    let pack = snapshot.initial_pack().await.unwrap();
    let error = exchange_run(
        client,
        &hello,
        pack.clone(),
        &snapshot,
        Duration::from_secs(30),
        events.clone(),
        &mut run,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ExchangeError::Ended), "{error}");
    let (kind, payload) = service.await.unwrap();
    assert_eq!(kind, b'J');
    let ack = |received: u64| json!({"type": "take_ack", "received": received});
    assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap(), ack(7));

    // The call that comes back: the caller says nothing new, and the service is told 7 again.
    run.join_next();
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        let (_, payload) = worker.recv().await.unwrap();
        let back: Value = serde_json::from_slice(&payload).unwrap();
        worker.recv().await.unwrap();
        worker
            .send_json(json!({"type": "info", "joined": true, "have": back["have"],
                "text": "joined the run in progress"}))
            .await;
        let again = tokio::time::timeout(Duration::from_secs(5), worker.recv()).await;
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
        again.ok().flatten()
    });
    let result = exchange_run(
        client,
        &hello,
        pack,
        &snapshot,
        Duration::from_secs(30),
        events,
        &mut run,
    )
    .await
    .unwrap();
    assert_eq!(result["exit"], 0);
    let again = service
        .await
        .unwrap()
        .map(|(kind, payload)| (kind, serde_json::from_slice::<Value>(&payload).unwrap()));
    assert_eq!(again, Some((b'J', ack(7))), "the last count, said again");
    drop(acknowledger);
}

#[tokio::test]
async fn a_stream_cut_mid_output_is_joined_and_every_byte_comes_once_in_order() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let mut run = Run::new(Stop::never());

    // The first call: the stream is cut in the middle of a frame.
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        let (_, payload) = worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        let whole = [
            info(json!({"text": "accepted"})),
            kept_frame(),
            (b'O', b"one\n".to_vec()),
        ];
        let bytes = worker.send_all(&whole).await;
        let cut_short = encode_frame(b'O', b"two\n");
        worker
            .ws
            .send(Message::binary(cut_short[..7].to_vec()))
            .await
            .unwrap();
        drop(worker);
        (serde_json::from_slice::<Value>(&payload).unwrap(), bytes)
    });
    let pack = snapshot.initial_pack().await.unwrap();
    let error = exchange_run(
        client,
        &hello,
        pack.clone(),
        &snapshot,
        Duration::from_secs(30),
        events.clone(),
        &mut run,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ExchangeError::Ended), "{error}");
    let (first, bytes) = service.await.unwrap();
    assert!(run.kept());
    assert_eq!(run.have(), bytes, "the frame the cut took is not held");
    let end = run.end().expect("how the stream ended").clone();
    assert_eq!(
        (end.close_code, &end.close_reason, &end.error),
        (None, &None, &None)
    );
    assert_eq!(
        end.words(),
        format!(
            "the stream was cut {} s into the call, with no closing exchange",
            end.after.as_secs()
        )
    );

    // The call that comes back: the same key, what is held, and the pack as always.
    run.join_next();
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        let (_, payload) = worker.recv().await.unwrap();
        let back: Value = serde_json::from_slice(&payload).unwrap();
        let (kind, pack) = worker.recv().await.unwrap();
        assert_eq!((kind, &pack[..4]), (b'D', &b"PACK"[..]));
        worker
            .send_json(json!({"type": "info", "joined": true, "have": back["have"],
                "text": "joined the run in progress"}))
            .await;
        worker.send(b'O', b"two\n").await;
        worker.send(b'O', b"three\n").await;
        worker
            .send_json(json!({"type": "result", "ran": true, "exit": 0}))
            .await;
        back
    });
    let result = exchange_run(
        client,
        &hello,
        pack,
        &snapshot,
        Duration::from_secs(30),
        events,
        &mut run,
    )
    .await
    .unwrap();
    assert_eq!((&result["ran"], &result["exit"]), (&json!(true), &json!(0)));
    let back = service.await.unwrap();
    assert_eq!(back["run_key"], first["run_key"]);
    assert_eq!(back["have"], json!(bytes));
    assert!(run.joined());
    assert_eq!(outputs(&mut seen), ["one\n", "two\n", "three\n"]);
}

#[tokio::test]
async fn a_call_that_comes_back_for_a_run_that_is_gone_is_closed_and_says_so() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let pack = snapshot.initial_pack().await.unwrap();
    for (first_frame, gone, expect) in [
        // The service started the run again: its first word is not `joined`.
        (
            json!({"type": "info", "text": "accepted"}),
            true,
            "the service no longer had it",
        ),
        // The service refused the call for good.
        (
            json!({"type": "result", "ran": false, "exit": 2, "refused": "the hello has no command"}),
            true,
            "the hello has no command",
        ),
        // The call ran as one of its own.
        (
            json!({"type": "result", "ran": true, "exit": 75}),
            true,
            "the service no longer had it",
        ),
        // The call was turned away for now: that says nothing of the run.
        (
            json!({"type": "result", "ran": false, "exit": 75, "refused": "the worker answered 504"}),
            false,
            "the worker answered 504",
        ),
    ] {
        let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let mut run = Run::new(Stop::never());
        run.join_next();
        let (client, mut worker) = pair().await;
        let service = tokio::spawn(async move {
            worker.recv().await.unwrap();
            worker.send_json(first_frame).await;
            // The run it started prints from the start again: none of it is shown.
            worker.send(b'O', b"one\n").await;
            worker.closing().await
        });
        let error = exchange_run(
            client,
            &hello,
            pack.clone(),
            &snapshot,
            Duration::from_secs(30),
            events,
            &mut run,
        )
        .await
        .unwrap_err();
        let (said_gone, reason) = match &error {
            ExchangeError::NotJoined(reason) => (true, reason),
            ExchangeError::NotReached(reason) => (false, reason),
            _ => panic!("{error}"),
        };
        assert_eq!((said_gone, reason.as_str()), (gone, expect));
        assert!(!run.joined());
        assert_eq!(run.have(), 0, "nothing of another run is counted");
        assert!(outputs(&mut seen).is_empty());
        // Closed with a closing frame, so the service stops what it started at once.
        assert_eq!(service.await.unwrap(), Some((1000, "stopped".to_string())));
    }
}

#[tokio::test]
async fn a_run_joined_at_another_place_than_is_held_is_not_gone_on_with() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let pack = snapshot.initial_pack().await.unwrap();
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let mut run = Run::new(Stop::never());
    run.join_next();
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker
            .send_json(json!({"type": "info", "joined": true, "have": 77}))
            .await;
        worker.send(b'O', b"from somewhere else").await;
        worker.closing().await
    });
    let error = exchange_run(
        client,
        &hello,
        pack,
        &snapshot,
        Duration::from_secs(30),
        events,
        &mut run,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ExchangeError::Protocol(_)), "{error}");
    assert!(outputs(&mut seen).is_empty());
    assert_eq!(service.await.unwrap(), Some((1000, "stopped".to_string())));
}

#[tokio::test]
async fn a_stop_closes_the_socket_with_a_closing_frame() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let pack = snapshot.initial_pack().await.unwrap();
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let (stopper, stop) = stop_switch();
    let mut run = Run::new(stop);
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        worker
            .send_all(&[kept_frame(), (b'O', b"one\n".to_vec())])
            .await;
        worker.closing().await
    });
    // The person stops the run once its first output is on the screen.
    let person = async {
        while let Some(event) = seen.recv().await {
            if matches!(event, Event::Output(_)) {
                break;
            }
        }
        stopper.stop();
    };
    let call = exchange_run(
        client,
        &hello,
        pack,
        &snapshot,
        Duration::from_secs(30),
        events,
        &mut run,
    );
    let (result, ()) = tokio::join!(call, person);
    let error = result.unwrap_err();
    assert!(matches!(error, ExchangeError::Stopped), "{error}");
    // A normal close: the service reads it as a stop, never as a stream that broke.
    assert_eq!(service.await.unwrap(), Some((1000, "stopped".to_string())));
    assert!(run.kept());
    assert_eq!(run.end(), None, "the stream did not end by itself");
}

#[tokio::test]
async fn a_call_its_caller_drops_closes_the_socket_with_a_closing_frame() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let pack = snapshot.initial_pack().await.unwrap();
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let mut run = Run::new(Stop::never());
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        worker
            .send_all(&[kept_frame(), (b'O', b"one\n".to_vec())])
            .await;
        worker.closing().await
    });
    let first_output = async {
        while let Some(event) = seen.recv().await {
            if matches!(event, Event::Output(_)) {
                break;
            }
        }
    };
    tokio::select! {
        result = exchange_run(client, &hello, pack, &snapshot, Duration::from_secs(30), events, &mut run) => {
            panic!("the call was to be dropped: {result:?}")
        }
        () = first_output => {}
    }
    assert_eq!(service.await.unwrap(), Some((1000, "stopped".to_string())));
}

#[tokio::test]
async fn a_service_that_says_nothing_of_kept_runs_ends_a_call_as_before() {
    let repo = changed_repo(0);
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let hello = hello_for(&snapshot).await;
    let pack = snapshot.initial_pack().await.unwrap();
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let mut run = Run::new(Stop::never());
    let (client, mut worker) = pair().await;
    let service = tokio::spawn(async move {
        // It reads the hello it knows and ignores the key.
        worker.recv().await.unwrap();
        worker.recv().await.unwrap();
        worker
            .send_all(&[info(json!({"text": "accepted"})), (b'O', b"one\n".to_vec())])
            .await;
        // The service ends the call itself, with a closing frame and a word.
        worker
            .ws
            .close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "done".into(),
            }))
            .await
            .unwrap();
    });
    let error = exchange_run(
        client,
        &hello,
        pack,
        &snapshot,
        Duration::from_secs(30),
        events,
        &mut run,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ExchangeError::Ended), "{error}");
    service.await.unwrap();
    assert!(
        !run.kept(),
        "nothing says the run is kept: no call comes back for it"
    );
    assert_eq!(outputs(&mut seen), ["one\n"]);
    let end = run.end().expect("how the stream ended");
    assert_eq!(end.close_code, Some(1000));
    assert_eq!(end.close_reason.as_deref(), Some("done"));
    assert_eq!(
        end.words(),
        format!(
            "the service closed the stream {} s into the call with close code 1000, \"done\"",
            end.after.as_secs()
        )
    );
}

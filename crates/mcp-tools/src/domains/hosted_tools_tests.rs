use super::*;
use crate::testing::TestFixtures;
use serde_json::json;
use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    query: String,
    body: Value,
}

type Respond = dyn Fn(&str, &str, &Value) -> (u16, String) + Send + Sync;

/// A stand-in API's address, and the path every request to it starts with.
///
/// The address is this stub's alone, not just its port. The product keeps a
/// caller's remote-check state per caller and API address (a credit refusal,
/// a settings change, an unreachable catalog: files under `~/.contextstream`
/// that later processes read for three minutes), the tests here call as one
/// account, and the system hands a finished test's port to the next server
/// that asks. At a bare `http://127.0.0.1:<port>` a stub could inherit an
/// earlier test's credit refusal, in this run or in the one before.
fn stub_address(listener: &tokio::net::TcpListener) -> (String, String) {
    let base = format!("/stub-{}", uuid::Uuid::new_v4().simple());
    let url = format!("http://{}{base}", listener.local_addr().unwrap());
    (url, base)
}

/// A stand-in server: each request is answered with `respond(method, path, body)`.
async fn stub(respond: Arc<Respond>) -> (String, Arc<StdMutex<Vec<Seen>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (url, base) = stub_address(&listener);
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let respond = respond.clone();
            let log = log.clone();
            let base = base.clone();
            tokio::spawn(async move {
                let Some(request) = read_request(&mut socket, &base).await else {
                    return;
                };
                let (status, body) = respond(&request.method, &request.path, &request.body);
                log.lock().unwrap().push(request);
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (url, seen)
}

/// The request on `socket`, when it is for the stub at `base` (see
/// [`stub_address`]); anything else is not this test's and gets no answer.
async fn read_request(socket: &mut tokio::net::TcpStream, base: &str) -> Option<Seen> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let header = |name: &str| {
        head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    let length = header("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let mut parts = head.lines().next()?.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let path = target.split('?').next().unwrap_or("").strip_prefix(base)?;
    let query = target
        .split_once('?')
        .map(|(_, q)| q.to_string())
        .unwrap_or_default();
    Some(Seen {
        method,
        path: path.strip_prefix("/api/v1").unwrap_or(path).to_string(),
        query,
        body: serde_json::from_slice(&buffer[header_end..]).unwrap_or(Value::Null),
    })
}

fn client(url: &str) -> ContextStreamClient {
    let mut config = TestFixtures::test_config();
    config.api_url = url.to_string();
    config.api_key = Some("hosted-tools-test-key".to_string());
    ContextStreamClient::new(config)
}

fn session_for(client: &ContextStreamClient) -> SessionManager {
    SessionManager::new(client.clone(), TestFixtures::test_config())
}

/// What a test gives a read of its stub's listing. The product's own budget
/// (`LISTING_BUDGET`, two and a half seconds) is for a person waiting on
/// tools/list; on a busy host a round trip to the stub can take longer, and a
/// test that expects the listing must not fail for that. A minute only
/// catches a read that hangs.
const LISTING_WAIT: Duration = Duration::from_secs(60);

const WORKSPACE: &str = "550e8400-e29b-41d4-a716-446655440000";

/// A client for `url` whose caller works in `WORKSPACE`.
fn client_in_workspace(url: &str) -> ContextStreamClient {
    let mut config = TestFixtures::test_config();
    config.api_url = url.to_string();
    config.api_key = Some("hosted-tools-test-key".to_string());
    config.default_workspace_id = Some(uuid::Uuid::parse_str(WORKSPACE).unwrap());
    ContextStreamClient::new(config)
}

fn git_here(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn echo_definition(transport: &str) -> Value {
    json!({
        "name": "echo",
        "title": "Echo",
        "description": "Answer with the text it is given.",
        "input_schema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        },
        "transport": {"kind": transport}
    })
}

fn text_of(result: &ToolResult) -> Vec<String> {
    result
        .content
        .iter()
        .map(|item| match item {
            ContentItem::Text { text } => text.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The fields of an answer that has no outcome: they say so, and why in the words of its text.
/// Without those two.
fn beside_why(result: &ToolResult) -> Value {
    let mut fields = result.structured_content.clone().unwrap_or_default();
    let fields = fields.as_object_mut().expect("fields");
    assert_eq!(fields.remove("ran"), Some(json!(false)));
    assert_eq!(fields.remove("reason"), Some(json!(text_of(result)[0])));
    assert!(result.is_error);
    json!(fields)
}

/// An answer about the checkout `repo` without what names it: its last text, and a field.
fn unnamed(repo: &tempfile::TempDir, mut result: ToolResult) -> ToolResult {
    let top = mcp_client::checkouts::real(repo.path()).unwrap();
    let named = match result.content.pop() {
        Some(ContentItem::Text { text }) => text,
        other => panic!("{other:?}"),
    };
    let line = format!("[checkout: {}", top.display());
    assert!(
        named == format!("{line}]") || named.starts_with(&format!("{line}, in ")),
        "{named}"
    );
    if let Some(Value::Object(fields)) = &mut result.structured_content {
        assert_eq!(fields.remove("checkout"), Some(json!(top)));
    }
    result
}

#[test]
fn the_catalog_keeps_only_usable_definitions() {
    let tools = parse_catalog(&json!({"tools": [
        echo_definition("api"),
        echo_definition("api"),
        {"name": "Bad-Name", "description": "x", "input_schema": {"type": "object"}},
        {"name": "no_description", "input_schema": {"type": "object"}},
        {"name": "no_schema", "description": "x"},
        {"name": "string_schema", "description": "x", "input_schema": {"type": "string"}},
        {"name": "other_transport", "description": "x", "input_schema": {"type": "object"}, "transport": {"kind": "carrier-pigeon"}},
        {"name": "streamed", "description": "x", "inputSchema": {"type": "object"}, "transport": {"kind": "stream"}},
    ]}));
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["echo", "streamed"]);
    assert_eq!(tools[0].transport, Transport::Api);
    assert_eq!(tools[1].transport, Transport::Stream);
    assert_eq!(
        tools[0].list_entry()["inputSchema"]["required"],
        json!(["text"])
    );
    assert_eq!(tools[0].list_entry()["title"], "Echo");

    let many: Vec<Value> = (0..40)
        .map(|n| json!({"name": format!("tool_{n}"), "description": "x", "input_schema": {"type": "object"}}))
        .collect();
    assert_eq!(parse_catalog(&json!({"tools": many})).len(), MAX_TOOLS);
    assert!(parse_catalog(&json!({"something": "else"})).is_empty());
}

#[test]
fn a_blip_keeps_the_tools_known_before() {
    let gate = HostedToolsGate::new();
    let known = Read::Known {
        tools: Arc::new(parse_catalog(&json!({"tools": [echo_definition("api")]}))),
        speculative_checks: None,
        account_wide: false,
    };
    assert_eq!(gate.record("me", known, None).len(), 1);
    assert_eq!(gate.record("me", Read::Unreachable, None).len(), 1);
    assert_eq!(gate.fresh("me", None).map(|tools| tools.len()), Some(1));
    assert!(gate.record("new", Read::Unreachable, None).is_empty());
    assert!(gate
        .record(
            "me",
            Read::Known {
                tools: Arc::new(Vec::new()),
                speculative_checks: None,
                account_wide: false,
            },
            None,
        )
        .is_empty());
}

/// 2026-12-21: after the API's restart a host's hints held no tools for five minutes and its sessions
/// ran their cargo locally. A refusal (401, 403) is no list unless one was read before, which stands
/// as it does through an API that cannot be reached; a 404 is still an API with no hosted tools.
#[test]
fn a_catalog_answer_is_read_as_it_means() {
    let answer = |status: u16, data: Value| HostedToolsAnswer {
        status,
        data: data.clone(),
        body: data,
    };
    match Read::from_answer(&answer(200, json!({"tools": [echo_definition("api")]}))) {
        Read::Known { tools, .. } => assert_eq!(tools.len(), 1),
        other => panic!("{other:?}"),
    }
    for status in [401, 403] {
        assert!(
            matches!(Read::from_answer(&answer(status, json!({}))), Read::Refused),
            "{status}"
        );
    }
    assert!(matches!(
        Read::from_answer(&answer(404, json!({}))),
        Read::Known { ref tools, .. } if tools.is_empty()
    ));
    for status in [500, 502, 503] {
        assert!(
            matches!(
                Read::from_answer(&answer(status, json!({}))),
                Read::Unreachable
            ),
            "{status}"
        );
    }
    // What is no list of tools is not the API's word, whatever its status.
    let page = json!("<!DOCTYPE html><title>Parked</title>");
    for (status, data) in [
        (200, page.clone()),
        (404, page),
        (200, json!({})),
        (200, json!({"tools": "none"})),
        (204, Value::Null),
    ] {
        assert!(
            matches!(
                Read::from_answer(&answer(status, data.clone())),
                Read::Unreachable
            ),
            "{status} {data}"
        );
    }
}

/// An empty list is the caller's own, whatever workspace the read named, when it names a tool the
/// caller may turn on for itself or the API has no catalog. Otherwise it may be one workspace's.
#[test]
fn an_answer_says_whether_an_empty_list_is_the_accounts_own() {
    let answer = |status: u16, data: Value| HostedToolsAnswer {
        status,
        data: data.clone(),
        body: data,
    };
    let account_wide = |read: Read| match read {
        Read::Known { account_wide, .. } => account_wide,
        other => panic!("{other:?}"),
    };
    let offered = json!({"tools": [], "available": ["check"]});
    assert!(account_wide(Read::from_answer(&answer(200, offered))));
    assert!(account_wide(Read::from_answer(&answer(404, json!({})))));
    let nothing = json!({"tools": []});
    assert!(!account_wide(Read::from_answer(&answer(200, nothing))));
    let none_offered = json!({"tools": [], "available": []});
    assert!(!account_wide(Read::from_answer(&answer(200, none_offered))));
}

fn check_with_hints() -> Value {
    json!({"name": "check", "description": "Remote checks", "input_schema": {"type": "object"},
        "command_hints": {"argument": "command", "patterns": ["^cargo check$"]}})
}

/// A stand-in catalog whose first read lists nothing and whose later reads list `check`.
async fn empty_then_check() -> (String, Arc<StdMutex<Vec<Seen>>>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let reads = AtomicUsize::new(0);
    stub(Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") if reads.fetch_add(1, Ordering::SeqCst) == 0 => {
            (200, json!({"tools": []}).to_string())
        }
        ("GET", "/mcp/hosted-tools") => (200, json!({"tools": [check_with_hints()]}).to_string()),
        _ => (404, "{}".into()),
    }))
    .await
}

/// A caller of its own (a fresh key, so a hints file of its own) that works in `WORKSPACE`.
async fn caller_in_workspace(url: &str) -> (ContextStreamClient, SessionManager, String) {
    let config = mcp_types::Config {
        api_url: url.to_string(),
        api_key: Some(uuid::Uuid::new_v4().to_string()),
        default_workspace_id: Some(WORKSPACE.parse().unwrap()),
        ..TestFixtures::test_config()
    };
    let client = ContextStreamClient::new(config.clone());
    let session = SessionManager::new(client.clone(), config);
    let identity = crate::domains::slipstream::caller_identity(&client)
        .await
        .unwrap();
    (client, session, identity)
}

/// The catalog reads `seen` holds: whether each named the caller's workspace.
fn named_workspace(seen: &StdMutex<Vec<Seen>>) -> Vec<bool> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|request| request.method == "GET" && request.path == "/mcp/hosted-tools")
        .map(|request| request.query.contains(WORKSPACE))
        .collect()
}

/// 2026-12-21: on one host a folder bound to a workspace the host's key could not read listed no
/// tools, and the one hints file every folder of the caller reads held none, so every remote check
/// on the host ran locally until it was read again. The run goes by the answer for its own
/// workspace; the file keeps the caller's answer with no workspace named.
#[tokio::test]
async fn an_empty_list_for_one_workspace_never_empties_the_hints_of_every_folder() {
    let (url, seen) = empty_then_check().await;
    let (client, session, identity) = caller_in_workspace(&url).await;
    let this_run = command_hints_for_run(&client, &session, &identity, LISTING_WAIT)
        .await
        .unwrap();
    assert!(this_run.tool_for("cargo check").is_none());
    let kept = command_hints::read(&identity, &url).unwrap();
    assert!(kept.tool_for("cargo check").is_some());
    assert_eq!(named_workspace(&seen), [true, false]);
}

/// The same for a listing: the caller's tools/list goes by its workspace's answer, and the hints
/// file keeps the answer with no workspace named.
#[tokio::test]
async fn a_listing_keeps_the_callers_own_list_in_the_hints_file() {
    let (url, seen) = empty_then_check().await;
    let (client, session, identity) = caller_in_workspace(&url).await;
    let gate = HostedToolsGate::new();
    let listing = listing_entries(&gate, &client, &session, LISTING_WAIT, |_| false).await;
    assert!(listing.is_empty(), "{listing:?}");
    let kept = command_hints::read(&identity, &url).unwrap();
    assert!(kept.tool_for("cargo check").is_some());
    assert_eq!(named_workspace(&seen), [true, false]);
}

/// An empty list that is the account's own (it names a tool to turn on) is kept as it is, with no
/// second read: a check the account has not turned on is never offered in any folder.
#[tokio::test]
async fn an_accounts_own_empty_list_is_kept_without_a_second_read() {
    let (url, seen) = stub(Arc::new(|method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (
            200,
            json!({"tools": [], "available": ["check"]}).to_string(),
        ),
        _ => (404, "{}".into()),
    }))
    .await;
    let (client, session, identity) = caller_in_workspace(&url).await;
    let this_run = command_hints_for_run(&client, &session, &identity, LISTING_WAIT)
        .await
        .unwrap();
    assert!(this_run.tools.is_empty());
    let kept = command_hints::read(&identity, &url).unwrap();
    assert!(kept.tools.is_empty());
    assert_eq!(named_workspace(&seen), [true]);
}

/// When a web page answers every request with a 200, the hints of a host that asks would hold no tools,
/// and its checks would run locally until they are read again. What answers in the API's place takes no
/// tool away.
#[tokio::test]
async fn a_web_page_in_the_apis_place_never_empties_the_hints() {
    let (url, seen) = stub(Arc::new(|_, _, _| {
        (200, "<!DOCTYPE html><title>Parked</title>".into())
    }))
    .await;
    let (client, session, identity) = caller_in_workspace(&url).await;
    let tools = parse_catalog(&json!({"tools": [check_with_hints()]}));
    let mut before = hints_cache(&identity, &url, &tools, None, None);
    before.written_at -= KNOWN_TTL.as_secs() + 1;
    assert!(command_hints::write(&before).unwrap());
    let this_run = command_hints_for_run(&client, &session, &identity, LISTING_WAIT)
        .await
        .unwrap();
    assert!(this_run.tool_for("cargo check").is_some());
    let gate = HostedToolsGate::new();
    listing_entries(&gate, &client, &session, LISTING_WAIT, |_| false).await;
    assert_eq!(command_hints::read(&identity, &url), Some(before));
    assert_eq!(named_workspace(&seen).len(), 2, "both asked");
}

#[test]
fn a_refusal_keeps_the_tools_known_before() {
    let gate = HostedToolsGate::new();
    let known = Read::Known {
        tools: Arc::new(parse_catalog(&json!({"tools": [echo_definition("api")]}))),
        speculative_checks: None,
        account_wide: false,
    };
    assert_eq!(gate.record("me", known, None).len(), 1);
    assert_eq!(gate.record("me", Read::Refused, None).len(), 1);
    assert_eq!(gate.fresh("me", None).map(|tools| tools.len()), Some(1));
    // With no list before, a refusal is no tools, kept as a read is.
    assert!(gate.record("new", Read::Refused, None).is_empty());
    assert_eq!(gate.fresh("new", None).map(|tools| tools.len()), Some(0));
}

#[test]
fn the_last_good_hints_stand_only_under_the_same_settings_and_with_a_tool() {
    let cache = |tools: Value, changed: Option<SystemTime>| -> command_hints::Cache {
        serde_json::from_value(json!({
            "version": 1,
            "identity": "local:me",
            "api_url": "https://api.example",
            "written_at": 1,
            "settings_changed": changed,
            "tools": tools,
        }))
        .unwrap()
    };
    let check = json!([{
        "name": "check",
        "transport": "stream",
        "hints": {"argument": "command", "patterns": ["^cargo test$"]},
    }]);
    let then = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10));
    assert!(last_good_hints(Some(cache(check.clone(), None)), None).is_some());
    assert!(last_good_hints(Some(cache(check.clone(), then)), then).is_some());
    // Settings changed since (a check turned off): never offered again from the old list.
    assert!(last_good_hints(Some(cache(check, None)), then).is_none());
    assert!(last_good_hints(Some(cache(json!([]), None)), None).is_none());
    assert!(last_good_hints(None, None).is_none());
}

/// Today: the API has no such route, so nothing is listed and nothing runs.
#[tokio::test]
async fn an_api_that_defines_no_hosted_tools_lists_none() {
    let (url, seen) = stub(Arc::new(|_, _, _| {
        (
            404,
            r#"{"success":false,"error":{"code":"NOT_FOUND","message":"Not found"}}"#.to_string(),
        )
    }))
    .await;
    let client = client(&url);
    let gate = HostedToolsGate::new();
    assert!(
        listing_entries(&gate, &client, &session_for(&client), LISTING_WAIT, |_| {
            false
        })
        .await
        .is_empty()
    );
    assert!(find(&gate, &client, &session_for(&client), "echo")
        .await
        .is_none());
    assert!(!listing_changed(&gate, &client, &session_for(&client), |_| false).await);
    // One read, cached: the second lookup asked nothing.
    let reads: Vec<Seen> = seen.lock().unwrap().clone();
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert_eq!(reads[0].method, "GET");
    assert_eq!(reads[0].path, "/mcp/hosted-tools");
}

#[tokio::test]
async fn a_hosted_echo_tool_is_listed_and_runs_through_the_api() {
    let (url, seen) = stub(Arc::new(|method, path, body| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (
            200,
            json!({"success": true, "data": {"tools": [echo_definition("api")]}}).to_string(),
        ),
        ("POST", "/mcp/hosted-tools/echo/call") => (
            200,
            json!({"success": true, "data": {
                "content": [{"type": "text", "text": body["arguments"]["text"]}],
                "structuredContent": {"echoed": body["arguments"]["text"]}
            }})
            .to_string(),
        ),
        _ => (404, "{}".to_string()),
    }))
    .await;
    let client = client(&url);
    let gate = HostedToolsGate::new();

    let entries = listing_entries(&gate, &client, &session_for(&client), LISTING_WAIT, |_| {
        false
    })
    .await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "echo");
    assert_eq!(
        entries[0]["inputSchema"]["properties"]["text"]["type"],
        "string"
    );
    // A name the registry already has is never shadowed.
    assert!(listing_entries(
        &gate,
        &client,
        &session_for(&client),
        LISTING_WAIT,
        |name| name == "echo"
    )
    .await
    .is_empty());

    let tool = find(&gate, &client, &session_for(&client), "echo")
        .await
        .expect("echo is defined");
    let result = run(
        &client,
        &session_for(&client),
        &tool,
        json!({"text": "hello"}),
    )
    .await;
    assert!(!result.is_error, "{result:?}");
    assert_eq!(text_of(&result), ["hello"]);
    assert_eq!(result.structured_content, Some(json!({"echoed": "hello"})));
    let calls: Vec<Seen> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.method == "POST")
        .cloned()
        .collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["arguments"], json!({"text": "hello"}));
}

#[tokio::test]
async fn a_failed_call_is_a_tool_error_with_the_apis_message() {
    let (url, _) = stub(Arc::new(|method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (200, json!({"tools": [echo_definition("api")]}).to_string()),
        ("POST", "/mcp/hosted-tools/echo/call") => (
            403,
            json!({"success": false, "error": {"code": "FORBIDDEN", "message": "Not enabled for this workspace"}}).to_string(),
        ),
        _ => (404, "{}".to_string()),
    }))
    .await;
    let client = client(&url);
    let tool = defined(&client, &session_for(&client), "echo").await;
    let result = run(&client, &session_for(&client), &tool, json!({"text": "x"})).await;
    assert!(result.is_error);
    assert_eq!(text_of(&result), ["Not enabled for this workspace"]);
}

#[tokio::test]
async fn a_new_definition_after_a_listing_is_a_change() {
    let (url, _) = stub(Arc::new(|_, _, _| (404, "{}".to_string()))).await;
    let client = client(&url);
    let gate = HostedToolsGate::new();
    // Before any listing, nothing counts as a change.
    assert!(!listing_changed(&gate, &client, &session_for(&client), |_| false).await);
    assert!(
        listing_entries(&gate, &client, &session_for(&client), LISTING_WAIT, |_| {
            false
        })
        .await
        .is_empty()
    );
    assert!(!listing_changed(&gate, &client, &session_for(&client), |_| false).await);
    let identity = crate::domains::slipstream::caller_identity(&client)
        .await
        .unwrap();
    gate.record(
        &identity,
        Read::Known {
            tools: Arc::new(parse_catalog(&json!({"tools": [echo_definition("api")]}))),
            speculative_checks: None,
            account_wide: false,
        },
        None,
    );
    assert!(listing_changed(&gate, &client, &session_for(&client), |_| false).await);
    assert_eq!(
        listing_entries(&gate, &client, &session_for(&client), LISTING_WAIT, |_| {
            false
        })
        .await
        .len(),
        1
    );
    assert!(!listing_changed(&gate, &client, &session_for(&client), |_| false).await);
}

/// A tool whose definition asks for a checkout snapshot, and a stand-in API for it.
async fn snapshot_tool_api() -> (String, Arc<StdMutex<Vec<Seen>>>) {
    let mut definition = echo_definition("api");
    definition["attachments"] = json!(["checkout_snapshot", "something_unknown"]);
    stub(Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (
            200,
            json!({"tools": [definition.clone(), echo_definition("api")]}).to_string(),
        ),
        ("POST", p) if p.ends_with("/call") => (
            200,
            json!({"content": [{"type": "text", "text": "ok"}]}).to_string(),
        ),
        _ => (404, "{}".to_string()),
    }))
    .await
}

#[test]
fn the_off_switch_reads_like_the_snapshots() {
    for off in ["off", "OFF", " 0 ", "false", "no", "disabled"] {
        assert!(off_by(Some(off)), "{off}");
    }
    for on in ["on", "1", "", "yes"] {
        assert!(!off_by(Some(on)), "{on}");
    }
    assert!(!off_by(None));
}

#[test]
fn a_definition_may_ask_for_a_checkout_snapshot() {
    let tools = parse_catalog(&json!({"tools": [
        {"name": "wants_one", "description": "x", "input_schema": {"type": "object"},
         "attachments": ["checkout_snapshot", "unknown", 7]},
        {"name": "wants_none", "description": "x", "input_schema": {"type": "object"}},
    ]}));
    assert_eq!(tools[0].attachments, vec![Attachment::CheckoutSnapshot]);
    assert!(tools[1].attachments.is_empty());
}

#[tokio::test]
async fn a_call_names_the_workspace_and_carries_a_snapshot_only_when_asked() {
    let (url, seen) = snapshot_tool_api().await;
    let client = client_in_workspace(&url);
    let session = session_for(&client);
    let repo = tempfile::tempdir().unwrap();
    git_here(repo.path(), &["init", "-q"]);
    std::fs::write(repo.path().join("a.txt"), "hello\n").unwrap();
    git_here(repo.path(), &["add", "-A"]);
    git_here(
        repo.path(),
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
    std::fs::write(repo.path().join("a.txt"), "hello, changed\n").unwrap();
    std::fs::write(repo.path().join(".env"), "TOKEN=abc\n").unwrap();
    session
        .initialize(
            Some(uuid::Uuid::parse_str(WORKSPACE).unwrap()),
            None,
            Some(repo.path().to_string_lossy().to_string()),
            None,
        )
        .await;

    let gate = HostedToolsGate::new();
    let entries = listing_entries(&gate, &client, &session, LISTING_WAIT, |name| {
        name == "check"
    })
    .await;
    assert_eq!(
        entries.len(),
        1,
        "the repeated name is listed once: {entries:?}"
    );
    let mut tools = parse_catalog(&json!({"tools": [
        {"name": "wants_one", "description": "x", "input_schema": {"type": "object"},
         "attachments": ["checkout_snapshot"]},
        {"name": "wants_none", "description": "x", "input_schema": {"type": "object"}},
    ]}));
    let wants_none = tools.pop().unwrap();
    let wants_one = tools.pop().unwrap();

    let result = run(&client, &session, &wants_one, json!({"text": "x"})).await;
    assert!(!result.is_error, "{result:?}");
    let result = run(&client, &session, &wants_none, json!({"text": "y"})).await;
    assert!(!result.is_error, "{result:?}");

    let seen = seen.lock().unwrap().clone();
    let catalog = seen.iter().find(|s| s.method == "GET").unwrap();
    assert_eq!(catalog.query, format!("workspace_id={WORKSPACE}"));
    let calls: Vec<&Seen> = seen.iter().filter(|s| s.method == "POST").collect();
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(call.body["workspace_id"], WORKSPACE);
    }
    let asked = &calls[0].body;
    assert_eq!(asked["arguments"], json!({"text": "x"}));
    let checkout = &asked["checkout"];
    assert_eq!(checkout["changed"], 1);
    assert_eq!(
        checkout["repo"]["origin_sha256"].as_str().unwrap().len(),
        64
    );
    assert_eq!(
        checkout["repo"]["name"],
        repo.path().file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(checkout["withheld"][0]["path"], ".env");
    assert!(checkout["base_tree"].as_str().unwrap().len() == 40);
    assert_ne!(checkout["base_tree"], checkout["target_tree"]);
    // No content, no path of a change and no URL is in it.
    let text = checkout.to_string();
    assert!(!text.contains("hello, changed") && !text.contains("TOKEN=abc"));
    assert!(calls[1].body.get("checkout").is_none());
}

#[tokio::test]
async fn a_tool_that_needs_a_snapshot_is_not_called_without_one() {
    let (url, seen) = snapshot_tool_api().await;
    let client = client_in_workspace(&url);
    let session = session_for(&client);
    let not_a_repo = tempfile::tempdir().unwrap();
    session
        .initialize(
            None,
            None,
            Some(not_a_repo.path().to_string_lossy().to_string()),
            None,
        )
        .await;
    let tools = parse_catalog(&json!({"tools": [
        {"name": "wants_one", "description": "x", "input_schema": {"type": "object"},
         "attachments": ["checkout_snapshot"]},
    ]}));
    let result = run(&client, &session, &tools[0], json!({})).await;
    assert!(result.is_error);
    let message = text_of(&result).join(" ");
    assert!(message.contains("not inside a git repository"), "{message}");
    assert!(message.contains("yourself"), "{message}");
    assert!(
        seen.lock().unwrap().iter().all(|s| s.method != "POST"),
        "the API was called without the snapshot it needs"
    );
}

/// The answer to a check in `folder`, from a client that calls itself `name`, when the API answers
/// its call with `status` and `body`.
async fn checked(status: u16, body: Value, folder: &Path, name: Option<&str>) -> ToolResult {
    let mut definition = echo_definition("stream");
    definition["name"] = json!("check");
    definition["attachments"] = json!(["checkout_snapshot"]);
    let (url, _) = stub(Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (200, json!({"tools": [definition]}).to_string()),
        ("POST", "/mcp/hosted-tools/check/call") => (status, body.to_string()),
        _ => (404, "{}".to_string()),
    }))
    .await;
    let client = client_in_workspace(&url);
    let session = session_for(&client);
    let folder = Some(folder.to_string_lossy().to_string());
    session.initialize(None, None, folder, None).await;
    let tool = check_tool(&client, &session).await;
    let arguments = json!({"command": "run the thing"});
    let call = run(&client, &session, &tool, arguments);
    crate::client_identity::run_with_client_name(name.map(str::to_string), call).await
}

/// `verify` goes by the field `ran`: it took a refusal of the API for a check that had failed.
#[tokio::test]
async fn a_check_that_never_ran_says_so_and_why_in_both_parts() {
    let refusal = |code: &str, message: &str| json!({"success": false, "error": {"code": code, "message": message}});
    let (repo, _) = changed_checkout(&client("http://127.0.0.1:9")).await;
    let loose = tempfile::tempdir().unwrap();
    for (status, body, folder, name, why) in [
        (
            403,
            refusal("FORBIDDEN", "Not enabled for this workspace"),
            &repo,
            None,
            "Not enabled for this workspace",
        ),
        (
            429,
            refusal("RATE_LIMITED", "Too many checks in this minute"),
            &repo,
            None,
            "Too many checks in this minute",
        ),
        (502, Value::Null, &repo, None, "check failed (HTTP 502)"),
        (
            402,
            refusal("INSUFFICIENT_CREDITS", "20 more are needed"),
            &repo,
            None,
            CREDIT_MESSAGE,
        ),
        (
            200,
            json!({"call": {}}),
            &repo,
            None,
            "check: the API named no stream for this call",
        ),
        (200, json!({}), &loose, None, "check was not run remotely: "),
        (
            200,
            json!({}),
            &repo,
            Some("claude-code"),
            "check was not run: the call does not say which checkout it is about",
        ),
    ] {
        let result = checked(status, body, folder.path(), name).await;
        let text = text_of(&result).remove(0);
        assert!(text.starts_with(why), "{text}");
        let mut beside = beside_why(&result);
        if name.is_none() {
            beside.as_object_mut().unwrap().remove("checkout").unwrap();
        }
        assert_eq!(beside, json!({}), "{why}");
        assert!(
            crate::domains::remote_checks::is_for_here(&result),
            "{result:?}"
        );
    }
}

/// A coding agent's client may show its model the fields alone, and the output is in the text.
#[tokio::test]
async fn a_coding_agent_gets_the_text_of_a_check_alone_and_a_program_both_parts() {
    let (repo, _) = changed_checkout(&client("http://127.0.0.1:9")).await;
    for (name, is_an_agents) in [
        (Some("claude-code"), true),
        (Some("codex-mcp-client"), true),
        (Some("Visual Studio Code"), true),
        (Some("a-program"), false),
        (None, false),
    ] {
        let answer = checked(403, json!({}), repo.path(), name).await;
        assert_eq!(answer.text_is_the_answer(), is_an_agents, "{name:?}");
        assert!(answer.structured_content.is_some(), "{name:?}");
    }
}

// ---- Streams: a call answered over frames ------------------------------------------------------

use futures::{SinkExt, StreamExt};
use mcp_client::frames::{encode_frame, FrameBuffer};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;

/// What a stand-in service saw of one socket.
#[derive(Debug, Clone)]
struct SocketSeen {
    path: String,
    authorization: Option<String>,
    headers: Vec<(String, String)>,
    hello: Value,
    pack_start: Vec<u8>,
    /// The code and word of the closing frame the client ended the socket with, once it has.
    closed: Arc<StdMutex<Option<(u16, String)>>>,
}

/// What a stand-in service does after it has read the hello and the first pack.
#[derive(Clone)]
enum Step {
    Json(Value),
    Pause(u64),
    Output(&'static str),
    /// End the connection, with no closing frame.
    Close,
    /// Bytes as they are: a frame the end of the connection cuts short.
    Raw(Vec<u8>),
    /// What a call that comes back for its run is answered first: joined, from the bytes its
    /// hello says it holds.
    Joined,
}

/// The bytes of the run's frames a client holds after `steps`, when it took each one whole.
fn held(steps: &[Step]) -> u64 {
    steps
        .iter()
        .map(|step| match step {
            Step::Json(value) => 5 + value.to_string().len() as u64,
            Step::Output(text) => 5 + text.len() as u64,
            _ => 0,
        })
        .sum()
}

/// A stand-in service on this machine: each socket gets `steps` after its hello and pack.
/// Returns its address and what the sockets showed.
async fn frames_service(steps: Vec<Step>) -> (String, Arc<StdMutex<Vec<SocketSeen>>>) {
    scripted_service(vec![steps]).await
}

/// [`frames_service`] with steps of its own for each socket, in the order they are opened;
/// sockets past the last get the last's.
#[allow(clippy::result_large_err)]
async fn scripted_service(scripts: Vec<Vec<Step>>) -> (String, Arc<StdMutex<Vec<SocketSeen>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v1/run", listener.local_addr().unwrap());
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let mut opened = 0;
        while let Ok((stream, _)) = listener.accept().await {
            let steps = scripts[opened.min(scripts.len() - 1)].clone();
            opened += 1;
            let log = log.clone();
            tokio::spawn(async move {
                let head = Arc::new(StdMutex::new(None));
                let capture = head.clone();
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(
                    stream,
                    move |request: &Request, response: Response| {
                        let headers: Vec<(String, String)> = request
                            .headers()
                            .iter()
                            .map(|(name, value)| {
                                (
                                    name.as_str().to_lowercase(),
                                    value.to_str().unwrap_or("").to_string(),
                                )
                            })
                            .collect();
                        *capture.lock().unwrap() =
                            Some((request.uri().path().to_string(), headers));
                        Ok(response)
                    },
                )
                .await
                else {
                    return;
                };
                let (path, headers) = head.lock().unwrap().take().unwrap();
                let mut buffer = FrameBuffer::default();
                let mut frames: Vec<(u8, Vec<u8>)> = Vec::new();
                while frames.len() < 2 {
                    match ws.next().await {
                        Some(Ok(Message::Binary(bytes))) => {
                            buffer.push(&bytes);
                            while let Some(frame) = buffer.next_frame().unwrap() {
                                frames.push(frame);
                            }
                        }
                        _ => return,
                    }
                }
                let authorization = headers
                    .iter()
                    .find(|(name, _)| name == "authorization")
                    .map(|(_, value)| value.clone());
                let hello: Value = serde_json::from_slice(&frames[0].1).unwrap();
                let closed = Arc::new(StdMutex::new(None));
                log.lock().unwrap().push(SocketSeen {
                    path,
                    authorization,
                    headers,
                    hello: hello.clone(),
                    pack_start: frames[1].1.iter().take(4).copied().collect(),
                    closed: closed.clone(),
                });
                for step in steps {
                    match step {
                        Step::Json(value) => {
                            let frame = encode_frame(b'J', value.to_string().as_bytes());
                            if ws.send(Message::binary(frame)).await.is_err() {
                                return;
                            }
                        }
                        Step::Output(text) => {
                            let frame = encode_frame(b'O', text.as_bytes());
                            let _ = ws.send(Message::binary(frame)).await;
                        }
                        Step::Pause(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                        Step::Close => return,
                        Step::Raw(bytes) => {
                            let _ = ws.send(Message::binary(bytes)).await;
                        }
                        Step::Joined => {
                            let joined = json!({"type": "info", "joined": true,
                                "have": hello.get("have").cloned().unwrap_or(json!(0)),
                                "text": "joined the run in progress"});
                            let frame = encode_frame(b'J', joined.to_string().as_bytes());
                            let _ = ws.send(Message::binary(frame)).await;
                        }
                    }
                }
                // Hold the socket until the client closes it.
                while let Some(message) = ws.next().await {
                    if let Ok(Message::Close(frame)) = message {
                        *closed.lock().unwrap() = Some(match frame {
                            Some(frame) => (u16::from(frame.code), frame.reason.to_string()),
                            None => (1005, String::new()),
                        });
                    }
                }
            });
        }
    });
    (url, seen)
}

/// The API's answer to a call: a stream at `url`, described by `request`.
fn stream_answer(url: &str, protocol: &str) -> Value {
    json!({
        "stream": {
            "url": url, "token": "call-token-1", "protocol": protocol,
            "request": {
                "id": "call-1", "command": "run the thing", "cwd": "pkg", "env_names": ["API_TOKEN"],
                "timeout_s": 60, "wait_s": 30, "pipefail": true, "repo_key": "repo-key-1",
            },
        },
        "call": {"id": "c1"},
    })
}

/// An API that defines a streamed tool `check`, which wants a snapshot, and answers its calls
/// with `answer`.
async fn stream_api(answer: Value) -> (String, Arc<StdMutex<Vec<Seen>>>) {
    let mut definition = echo_definition("stream");
    definition["name"] = json!("check");
    definition["attachments"] = json!(["checkout_snapshot"]);
    stub(Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (200, json!({"tools": [definition.clone()]}).to_string()),
        ("POST", "/mcp/hosted-tools/check/call") => (200, answer.to_string()),
        _ => (404, "{}".to_string()),
    }))
    .await
}

/// A repository with one local change and a credentials file, and a session working in it.
async fn changed_checkout(client: &ContextStreamClient) -> (tempfile::TempDir, SessionManager) {
    let repo = tempfile::tempdir().unwrap();
    git_here(repo.path(), &["init", "-q"]);
    std::fs::write(repo.path().join("a.txt"), "hello\n").unwrap();
    git_here(repo.path(), &["add", "-A"]);
    git_here(
        repo.path(),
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
    std::fs::write(repo.path().join("a.txt"), "hello, changed\n").unwrap();
    std::fs::write(repo.path().join(".env"), "TOKEN=abc\n").unwrap();
    let session = session_for(client);
    session
        .initialize(
            Some(uuid::Uuid::parse_str(WORKSPACE).unwrap()),
            None,
            Some(repo.path().to_string_lossy().to_string()),
            None,
        )
        .await;
    (repo, session)
}

/// A tool that is about no checkout says in its text alone that it was refused, and one whose
/// definition has no `cwd` is told none.
#[tokio::test]
async fn a_tool_is_told_and_answers_only_what_its_definition_has() {
    let mut about_files = echo_definition("api");
    about_files["name"] = json!("count");
    about_files["attachments"] = json!(["checkout_snapshot"]);
    let mut with_folder = about_files.clone();
    with_folder["name"] = json!("list");
    with_folder["input_schema"]["properties"]["cwd"] = json!({"type": "string"});
    let definitions = [echo_definition("api"), about_files, with_folder];
    let (url, seen) = stub(Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (200, json!({"tools": definitions}).to_string()),
        _ => (403, "{}".to_string()),
    }))
    .await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    std::fs::create_dir(repo.path().join("web")).unwrap();
    let arguments = json!({"text": "hello", "cwd": repo.path().join("web")});
    for (name, told) in [
        ("echo", arguments.clone()),
        ("count", json!({"text": "hello"})),
        ("list", json!({"text": "hello", "cwd": "web"})),
    ] {
        let tool = defined(&client, &session, name).await;
        let result = run(&client, &session, &tool, arguments.clone()).await;
        assert_eq!(text_of(&result)[0], format!("{name} failed (HTTP 403)"));
        assert!(result.is_error);
        let fields = result.structured_content;
        assert_eq!(fields.is_some(), name != "echo", "{name}: {fields:?}");
        let sent = seen.lock().unwrap().pop().unwrap();
        assert_eq!(sent.body["arguments"], told, "{name}");
    }
}

#[tokio::test]
async fn a_call_about_another_repository_has_the_scope_of_that_one() {
    let client = client_in_workspace("http://127.0.0.1:9");
    let session = session_for(&client);
    let id = |text: &str| Some(uuid::Uuid::parse_str(text).unwrap());
    let ours = "33333333-3333-4333-8333-333333333333";
    let theirs = "44444444-4444-4444-8444-444444444444";
    session
        .initialize(id(WORKSPACE), id(ours), None, None)
        .await;
    let whose = || async {
        let workspace = workspace_of(&client, &session).await;
        (workspace, project_of(&client, &session).await)
    };
    let said = |text: &str| Some(text.to_string());
    assert_eq!(whose().await, (said(WORKSPACE), said(ours)));
    for project in [None, id(ours)] {
        let workspace = id(theirs);
        let scope = Scope { workspace, project };
        let project = project.map(|id| id.to_string());
        assert_eq!(SCOPE.scope(scope, whose()).await, (said(theirs), project));
    }
}

/// The snapshot of the session's folder, begun.
async fn begun(session: &SessionManager, tool: &HostedTool) -> PendingSnapshot {
    let folder = session.state().await.folder_path.unwrap();
    let begun = begin_snapshot(tool, Path::new(&folder)).await;
    begun.unwrap().unwrap()
}

async fn check_tool(client: &ContextStreamClient, session: &SessionManager) -> HostedTool {
    defined(client, session, "check").await
}

/// The tool `name` the stub defines. `find` reads the listing within the
/// product's `LISTING_BUDGET`, and on a busy host a round trip to the stub can
/// take longer, which finds nothing; so it is read again, by a new gate each
/// time, for a minute at most, which only catches a stub that never defines
/// it.
async fn defined(client: &ContextStreamClient, session: &SessionManager, name: &str) -> HostedTool {
    let deadline = std::time::Instant::now() + LISTING_WAIT;
    loop {
        if let Some(tool) = find(&HostedToolsGate::new(), client, session, name).await {
            return tool;
        }
        assert!(std::time::Instant::now() < deadline, "{name} is defined");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn made_result() -> Value {
    json!({
        "type": "result", "ran": true, "exit": 1, "seconds": 4.5, "host": "a-host-name",
        "tool_result": {
            "content": [{"type": "text", "text": "1 test failed"}],
            "structuredContent": {"exit": 1, "ran": true, "cache": "miss"},
            "isError": true,
        },
    })
}

#[tokio::test]
async fn a_stream_call_runs_over_frames_and_returns_what_the_service_made() {
    let (ws_url, sockets) = frames_service(vec![
        Step::Json(json!({"type": "info", "text": "accepted"})),
        // Output the service was not asked for is not part of the result.
        Step::Output("noise the result does not hold"),
        Step::Json(made_result()),
    ])
    .await;
    let (url, api_seen) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    assert_eq!(tool.transport, Transport::Stream);

    let result = run(
        &client,
        &session,
        &tool,
        json!({"command": "run the thing"}),
    )
    .await;
    let result = unnamed(&repo, result);
    // The command's own result is returned as the service made it.
    assert!(result.is_error, "{result:?}");
    assert_eq!(text_of(&result), ["1 test failed"]);
    assert_eq!(
        result.structured_content,
        Some(json!({"exit": 1, "ran": true, "cache": "miss"}))
    );

    let call = api_seen
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.method == "POST" && s.path == "/mcp/hosted-tools/check/call")
        .cloned()
        .unwrap();
    assert_eq!(call.body["arguments"], json!({"command": "run the thing"}));
    // The call to a stream tool carries who the repository is and nothing more of the snapshot.
    let checkout = call.body["checkout"].as_object().unwrap();
    assert_eq!(
        checkout.keys().collect::<Vec<_>>(),
        ["repo"],
        "{checkout:?}"
    );
    assert_eq!(checkout["repo"].as_object().unwrap().len(), 2);

    let sockets = sockets.lock().unwrap().clone();
    assert_eq!(sockets.len(), 1);
    let socket = &sockets[0];
    assert_eq!(socket.path, "/v1/run");
    // The socket gets the call's token, never the API key.
    assert_eq!(socket.authorization.as_deref(), Some("Bearer call-token-1"));
    assert!(
        socket
            .headers
            .iter()
            .all(|(_, value)| !value.contains("hosted-tools-test-key")),
        "{:?}",
        socket.headers
    );
    assert_eq!(socket.pack_start, b"PACK");
    // The hello: what the API decided, the checkout, nothing else.
    let hello = &socket.hello;
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["v"], 1);
    assert_eq!(hello["id"], "call-1");
    assert_eq!(hello["repo_key"], "repo-key-1");
    assert_eq!(hello["cwd"], "pkg");
    assert_eq!(hello["command"], "run the thing");
    assert_eq!(hello["timeout_s"], 60);
    assert_eq!(hello["wait_s"], 30);
    assert_eq!(hello["tool_result"], true);
    assert_eq!(hello["target_tree"].as_str().unwrap().len(), 40);
    assert_ne!(hello["target_tree"], hello["base_tree"]);
    assert_eq!(hello["overlay"].as_array().unwrap().len(), 1);
    assert_eq!(hello["overlay"][0][2], "a.txt");
    // A variable whose name looks like a credential is not forwarded, set or not.
    assert_eq!(hello["env"], json!({}));
    let text = hello.to_string();
    assert!(!text.contains("TOKEN=abc") && !text.contains("hello, changed"));
    assert!(hello["root"].as_str().unwrap().len() > 1);
}

#[tokio::test]
async fn a_run_the_service_declines_is_handed_back_to_the_caller() {
    let (ws_url, _) = frames_service(vec![Step::Json(json!({
        "type": "result", "ran": false, "exit": 75, "host": "gateway"
    }))])
    .await;
    let (url, _) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let result = run(
        &client,
        &session,
        &tool,
        json!({"command": "run the thing"}),
    )
    .await;
    let result = unnamed(&repo, result);
    assert!(result.is_error);
    assert_eq!(
        text_of(&result),
        ["check was not run remotely: the service declined to run it. Run it yourself: run the thing (from the folder pkg)"]
    );
    assert_eq!(beside_why(&result), json!({}));
}

#[tokio::test]
async fn a_declined_run_includes_the_workers_reason_in_text_and_structured_content() {
    let reason = "the session runs Node 26 and this host runs Node 22 or 24 or 20, so it runs in the session";
    let (ws_url, _) = frames_service(vec![Step::Json(json!({
        "type": "result", "ran": false, "exit": 75, "refused": format!("\0{reason}\n"),
        "refused_code": "node_version_mismatch", "refused_class": "session", "host": "mc-0123456789ab"
    }))])
    .await;
    let mut answer = stream_answer(&ws_url, "frames/1");
    answer["stream"]["request"]["command"] = json!("npx tsc --noEmit");
    answer["stream"]["request"]["cwd"] = json!("");
    let (url, _) = stream_api(answer).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let result = run(
        &client,
        &session,
        &tool,
        json!({"command": "npx tsc --noEmit"}),
    )
    .await;
    let result = unnamed(&repo, result);
    assert!(result.is_error);
    assert_eq!(
        text_of(&result),
        ["check has no remote result: the remote machine can't stand in for this one (the session runs Node 26 and this host runs Node 22 or 24 or 20). Run it yourself: npx tsc --noEmit"]
    );
    assert_eq!(
        beside_why(&result),
        json!({"declined_reason": reason, "refused_code": "node_version_mismatch", "refused_class": "session"})
    );
}

#[tokio::test]
async fn a_service_that_cannot_be_reached_or_ends_early_is_handed_back_the_same_way() {
    // Nothing listens at the first address; the second service ends the call without a result.
    // The first is a bound socket that never listens, held to the end: connections to it are
    // refused, and no parallel test's server is given its port, as a dropped listener's can be.
    let held = tokio::net::TcpSocket::new_v4().unwrap();
    held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let closed = format!("ws://{}/v1/run", held.local_addr().unwrap());
    let (ends, _) = frames_service(vec![Step::Json(json!({"type": "info"})), Step::Close]).await;
    for (address, expect) in [
        (closed, "could not be reached"),
        (ends, "ended before a result"),
    ] {
        let answer = stream_answer(&address, "frames/1");
        let (url, _) = stream_api(answer).await;
        let client = client_in_workspace(&url);
        let (_repo, session) = changed_checkout(&client).await;
        let tool = check_tool(&client, &session).await;
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run(
                &client,
                &session,
                &tool,
                json!({"command": "run the thing"}),
            ),
        )
        .await
        .expect("the call ends");
        assert!(result.is_error);
        let message = text_of(&result).join(" ");
        // Nobody here knows whether the run there began: it isn't said to have been left out.
        assert!(
            message.starts_with("check has no remote result: "),
            "{message}"
        );
        assert!(message.contains(expect), "{message}");
        assert!(
            message.contains("Run it yourself: run the thing"),
            "{message}"
        );
    }
    drop(held);
}

#[tokio::test]
async fn a_stream_of_a_kind_this_client_does_not_know_is_not_connected_to() {
    let (ws_url, sockets) = frames_service(vec![Step::Json(made_result())]).await;
    let (url, _) = stream_api(stream_answer(&ws_url, "ndjson/9")).await;
    let client = client_in_workspace(&url);
    let (_repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let result = run(
        &client,
        &session,
        &tool,
        json!({"command": "run the thing"}),
    )
    .await;
    assert!(result.is_error);
    assert!(
        text_of(&result)
            .join(" ")
            .contains("Run it yourself: run the thing"),
        "{result:?}"
    );
    assert!(sockets.lock().unwrap().is_empty());
    // An answer with no stream at all is an error the caller reads.
    let (url, _) = stream_api(json!({"call": {"id": "c1"}})).await;
    let client = client_in_workspace(&url);
    let (_repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let result = run(&client, &session, &tool, json!({})).await;
    assert!(result.is_error);
    assert!(text_of(&result)[0].contains("named no stream"));
}

/// A client that records what is sent to it.
#[derive(Default)]
struct Recording {
    sent: StdMutex<Vec<(String, Value)>>,
}

#[async_trait::async_trait]
impl crate::peer::PeerChannel for Recording {
    async fn notify(&self, method: &str, params: Value) {
        self.sent.lock().unwrap().push((method.to_string(), params));
    }

    async fn request(
        &self,
        _method: &str,
        _params: Value,
        _timeout: Duration,
    ) -> std::result::Result<Value, String> {
        Err("not asked".to_string())
    }
}

#[tokio::test]
async fn heartbeats_become_progress_and_pass_on_nothing_the_service_said() {
    let (ws_url, _) = frames_service(vec![
        Step::Json(json!({"type": "info", "text": "accepted by host-7"})),
        Step::Pause(30),
        Step::Json(json!({"type": "info", "text": "still going on host-7"})),
        Step::Pause(30),
        Step::Json(json!({"type": "info", "text": "again"})),
        Step::Json(made_result()),
    ])
    .await;
    let (url, _) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let channel = Arc::new(Recording::default());
    let peer = crate::peer::CallPeer::new(channel.clone(), Some(json!("progress-1")), false);
    let result = crate::peer::run_with_call_peer(
        peer,
        run(
            &client,
            &session,
            &tool,
            json!({"command": "run the thing"}),
        ),
    )
    .await;
    let result = unnamed(&repo, result);
    assert_eq!(text_of(&result), ["1 test failed"]);
    let sent = channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "{sent:?}");
    let mut last = 0.0;
    for (method, params) in &sent {
        assert_eq!(method, "notifications/progress");
        assert_eq!(params["progressToken"], "progress-1");
        let progress = params["progress"].as_f64().unwrap();
        assert!(progress > last, "{sent:?}");
        last = progress;
        assert_eq!(params["message"], "still running");
        assert!(!params.to_string().contains("host-7"));
    }
}

#[tokio::test]
async fn stage_progress_frames_forward_step_total_and_message_with_progress_token() {
    let (ws_url, _) = frames_service(vec![
        Step::Json(json!({"type": "info", "text": "accepted by host-9"})),
        Step::Json(json!({
            "type": "info",
            "stage": "pnpm lint",
            "step": 1,
            "total": 3,
            "message": "[1/3] pnpm lint"
        })),
        Step::Json(json!({"type": "info", "beat": true, "text": "still working (20 s)"})),
        Step::Json(json!({
            "type": "info",
            "stage": "pnpm typecheck",
            "step": 2,
            "total": 3,
            "message": "[2/3] pnpm typecheck"
        })),
        Step::Json(json!({
            "type": "info",
            "stage": "pnpm test",
            "step": 3,
            "total": 3
        })),
        Step::Json(made_result()),
    ])
    .await;
    let (url, _) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let channel = Arc::new(Recording::default());
    let peer = crate::peer::CallPeer::new(channel.clone(), Some(json!("chain-tok-42")), false);
    let result = crate::peer::run_with_call_peer(
        peer,
        run(
            &client,
            &session,
            &tool,
            json!({"command": "pnpm lint && pnpm typecheck && pnpm test"}),
        ),
    )
    .await;
    let result = unnamed(&repo, result);
    assert_eq!(text_of(&result), ["1 test failed"]);
    let sent = channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 5, "{sent:?}");
    let mut last = 0.0;
    for (method, params) in &sent {
        assert_eq!(method, "notifications/progress");
        assert_eq!(params["progressToken"], "chain-tok-42");
        let progress = params["progress"].as_f64().unwrap();
        assert!(progress > last, "progress must increase: {sent:?}");
        last = progress;
        assert!(!params.to_string().contains("host-9"));
    }
    assert_eq!(sent[0].1["message"], "still running");
    assert_eq!(sent[1].1["progress"], 1.0);
    assert_eq!(sent[1].1["total"], 3.0);
    assert_eq!(sent[1].1["message"], "[1/3] pnpm lint");
    assert_eq!(sent[2].1["total"], 3.0);
    assert_eq!(sent[2].1["message"], "still running");
    assert_eq!(sent[3].1["progress"], 2.0);
    assert_eq!(sent[3].1["total"], 3.0);
    assert_eq!(sent[3].1["message"], "[2/3] pnpm typecheck");
    assert_eq!(sent[4].1["progress"], 3.0);
    assert_eq!(sent[4].1["total"], 3.0);
    assert_eq!(sent[4].1["message"], "[3/3] pnpm test");
}

#[tokio::test]
async fn a_call_given_up_on_is_picked_up_by_the_same_call_asked_again() {
    let (ws_url, sockets) = frames_service(vec![Step::Json(made_result())]).await;
    let (url, api_seen) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let arguments = json!({"command": "run the thing", "note": "given-up"});

    // The client cancelled request 4101 while the run went on; its result is kept.
    crate::peer::note_cancelled(&json!(4101));
    let channel = Arc::new(Recording::default());
    let peer = crate::peer::CallPeer::new(channel, None, false).with_request_id(Some(&json!(4101)));
    let first =
        crate::peer::run_with_call_peer(peer, run(&client, &session, &tool, arguments.clone()))
            .await;
    let first = unnamed(&repo, first);
    assert_eq!(text_of(&first), ["1 test failed"]);

    // Asked again, it is the same result at once: no second run, no second call to the API.
    let again = run(&client, &session, &tool, arguments.clone()).await;
    let again = unnamed(&repo, again);
    assert_eq!(text_of(&again), ["1 test failed"]);
    assert_eq!(again.structured_content, first.structured_content);
    assert_eq!(sockets.lock().unwrap().len(), 1);
    // Calls of the tool: a call the API described before also asks it once whether the
    // workspace has a session grant, which this API does not know of.
    let posts = |seen: &Arc<StdMutex<Vec<Seen>>>| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|s| s.method == "POST" && s.path == "/mcp/hosted-tools/check/call")
            .count()
    };
    assert_eq!(posts(&api_seen), 1);

    // It is handed out once: a third ask runs again.
    let third = run(&client, &session, &tool, arguments).await;
    let third = unnamed(&repo, third);
    assert_eq!(text_of(&third), ["1 test failed"]);
    assert_eq!(sockets.lock().unwrap().len(), 2);
    assert_eq!(posts(&api_seen), 2);
}

#[tokio::test]
async fn a_call_nobody_gave_up_on_is_run_each_time_and_a_changed_checkout_is_a_new_call() {
    let (ws_url, sockets) = frames_service(vec![Step::Json(made_result())]).await;
    let (url, _) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let arguments = json!({"command": "run the thing", "note": "not-given-up"});

    run(&client, &session, &tool, arguments.clone()).await;
    run(&client, &session, &tool, arguments.clone()).await;
    assert_eq!(sockets.lock().unwrap().len(), 2, "each ask is its own run");

    // Given up on, kept: but only for the checkout it was run on.
    crate::peer::note_cancelled(&json!(4102));
    let peer = crate::peer::CallPeer::new(Arc::new(Recording::default()), None, false)
        .with_request_id(Some(&json!(4102)));
    crate::peer::run_with_call_peer(peer, run(&client, &session, &tool, arguments.clone())).await;
    assert_eq!(sockets.lock().unwrap().len(), 3);
    // The same files in another checkout are another one.
    let copy = tempfile::tempdir().unwrap();
    git_here(copy.path(), &["init", "-q"]);
    let from = repo.path().to_str().unwrap();
    git_here(copy.path(), &["pull", "-q", from, "HEAD"]);
    std::fs::copy(repo.path().join("a.txt"), copy.path().join("a.txt")).unwrap();
    let mut there = arguments.clone();
    there["cwd"] = json!(copy.path());
    unnamed(&copy, run(&client, &session, &tool, there).await);
    assert_eq!(sockets.lock().unwrap().len(), 4);
    std::fs::write(repo.path().join("a.txt"), "changed once more\n").unwrap();
    run(&client, &session, &tool, arguments).await;
    assert_eq!(sockets.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn a_run_without_a_made_result_streams_its_output_and_ends_with_its_status() {
    let (ws_url, sockets) = frames_service(vec![
        Step::Output("line one\n"),
        Step::Pause(20),
        Step::Output("line two\n"),
        Step::Json(json!({"type": "result", "ran": true, "exit": 3, "seconds": 1.5})),
    ])
    .await;
    let (url, _) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (_repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let pending = begun(&session, &tool).await;
    let arguments = json!({"command": "run the thing"});
    let data = call_api(
        &client,
        &session,
        &tool,
        &arguments,
        Some(pending.identity.clone()),
    )
    .await
    .unwrap();
    let snapshot = pending.finish().await.unwrap();
    let call = stream_call(&data).unwrap();
    assert_eq!((call.command, call.cwd), ("run the thing", "pkg"));

    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let frame = drive_stream(&call, &snapshot, Delivery::Streamed, events)
        .await
        .unwrap();
    assert_eq!(
        (frame["ran"].clone(), frame["exit"].clone()),
        (json!(true), json!(3))
    );
    let mut output = Vec::new();
    while let Ok(event) = inbox.try_recv() {
        if let Event::Output(bytes) = event {
            output.extend(bytes);
        }
    }
    assert_eq!(String::from_utf8(output).unwrap(), "line one\nline two\n");
    // Asked for no made result: the hello does not say `tool_result`.
    let sockets = sockets.lock().unwrap().clone();
    assert_eq!(sockets.len(), 1);
    assert!(
        sockets[0].hello.get("tool_result").is_none(),
        "{:?}",
        sockets[0].hello
    );
}

#[tokio::test]
async fn the_hello_names_how_the_output_is_taken_and_describes_the_environment() {
    let (ws_url, sockets) = frames_service(vec![Step::Json(
        json!({"type": "result", "ran": true, "exit": 0}),
    )])
    .await;
    let mut answer = stream_answer(&ws_url, "frames/1");
    // Names the API lists are asked about; anything that is not a name is not.
    answer["stream"]["request"]["versions"] =
        json!(["no-such-tool-4f2c1", "Not A Name", "no-such-tool-4f2c1"]);
    let (url, _) = stream_api(answer).await;
    let client = client_in_workspace(&url);
    let (_repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let pending = begun(&session, &tool).await;
    let data = call_api(
        &client,
        &session,
        &tool,
        &json!({"command": "run the thing"}),
        Some(pending.identity.clone()),
    )
    .await
    .unwrap();
    let snapshot = pending.finish().await.unwrap();
    let call = stream_call(&data).unwrap();
    let (events, _inbox) = tokio::sync::mpsc::unbounded_channel();
    drive_stream(&call, &snapshot, Delivery::Buffered, events)
        .await
        .unwrap();

    let sockets = sockets.lock().unwrap().clone();
    assert_eq!(sockets.len(), 1);
    let hello = &sockets[0].hello;
    assert_eq!(hello["buffered"], true);
    assert!(hello.get("tool_result").is_none(), "{hello:?}");
    let environment = &hello["environment"];
    assert_eq!(environment["platform"]["os"], std::env::consts::OS);
    assert_eq!(environment["platform"]["arch"], std::env::consts::ARCH);
    assert!(environment["cpus"].as_u64().unwrap() >= 1);
    assert!(environment["root"].is_boolean());
    assert!(environment["tz"].is_string());
    assert_eq!(environment["versions"], json!({"no-such-tool-4f2c1": null}));
    // Machine facts and tool versions only. The limit on open files is one of them, named where it is above a
    // desktop's, which depends on where this test runs (mcp-client's environment tests hold both cases).
    let mut keys: Vec<_> = environment.as_object().unwrap().keys().cloned().collect();
    if let Some(files) = environment.get("nofile") {
        assert!(files.as_u64().unwrap() > 1_024, "{environment}");
        keys.retain(|key| key != "nofile");
    }
    keys.sort();
    assert_eq!(keys, ["cpus", "platform", "root", "tz", "versions"]);
}

#[tokio::test]
async fn a_stream_that_cannot_be_used_says_why_before_any_socket_is_opened() {
    assert!(stream_call(&json!({})).unwrap_err().contains("no stream"));
    assert!(
        stream_call(&json!({"stream": {"url": "wss://x/y", "token": "t"}}))
            .unwrap_err()
            .contains("described no run")
    );
    let (ws_url, sockets) = frames_service(vec![Step::Json(made_result())]).await;
    let (url, _) = stream_api(stream_answer(&ws_url, "ndjson/9")).await;
    let client = client_in_workspace(&url);
    let (_repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let pending = begun(&session, &tool).await;
    let data = call_api(
        &client,
        &session,
        &tool,
        &json!({"command": "x"}),
        Some(pending.identity.clone()),
    )
    .await
    .unwrap();
    let snapshot = pending.finish().await.unwrap();
    let call = stream_call(&data).unwrap();
    let (events, _inbox) = tokio::sync::mpsc::unbounded_channel();
    let reason = drive_stream(&call, &snapshot, Delivery::Streamed, events)
        .await
        .unwrap_err();
    assert!(
        reason.contains("kind this client does not know"),
        "{reason}"
    );
    assert!(sockets.lock().unwrap().is_empty());
    // A tool that asks for no snapshot takes none.
    let plain = parse_catalog(&json!({"tools": [
        {"name": "plain", "description": "x", "input_schema": {"type": "object"}},
    ]}));
    let nowhere = begin_snapshot(&plain[0], Path::new("/nowhere")).await;
    assert!(nowhere.unwrap().is_none());
}

#[test]
fn a_definition_carries_its_command_hints() {
    let tools = parse_catalog(&json!({"tools": [
        {"name": "takes", "description": "x", "input_schema": {"type": "object"},
         "command_hints": {"argument": "command", "patterns": ["^cargo test$"]}},
        {"name": "takes_none", "description": "x", "input_schema": {"type": "object"}},
        {"name": "too_broad", "description": "x", "input_schema": {"type": "object"},
         "command_hints": {"argument": "command", "patterns": [".*"]}},
    ]}));
    assert!(tools[0]
        .command_hints
        .as_ref()
        .unwrap()
        .matches("cargo test"));
    assert!(tools[1].command_hints.is_none());
    assert!(tools[2].command_hints.is_none());
}

#[tokio::test]
async fn a_snapshot_that_cannot_be_finished_ends_the_call_though_it_may_already_have_been_made() {
    let (ws_url, sockets) = frames_service(vec![Step::Json(made_result())]).await;
    let (url, api_seen) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    // A change over the per-file limit: the snapshot begins, then cannot be finished.
    std::fs::write(repo.path().join("huge.bin"), vec![0u8; 17 << 20]).unwrap();
    let tool = check_tool(&client, &session).await;
    let result = run(
        &client,
        &session,
        &tool,
        json!({"command": "run the thing"}),
    )
    .await;
    assert!(result.is_error);
    let message = text_of(&result).join(" ");
    assert!(
        message.contains("huge.bin") && message.contains("limit"),
        "{message}"
    );
    assert!(message.contains("yourself"), "{message}");
    // Nothing was sent over a socket, and the API was asked for the call at most once (the
    // workspace's session grant is asked for beside a call, and is no call).
    assert!(sockets.lock().unwrap().is_empty());
    let posts = api_seen
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.method == "POST" && s.path == "/mcp/hosted-tools/check/call")
        .count();
    assert!(posts <= 1, "{posts}");
}

/// Puts a repository of its own into `repo`, in the folder `lib`: as a submodule, or as a clone that
/// this one does not track.
fn put_another_repository(repo: &Path, submodule: bool) -> tempfile::TempDir {
    let library = tempfile::tempdir().unwrap();
    let from = library.path().to_str().unwrap();
    git_here(library.path(), &["init", "-q"]);
    std::fs::write(library.path().join("x.txt"), "x\n").unwrap();
    git_here(library.path(), &["add", "-A"]);
    let me = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    git_here(
        library.path(),
        &[&me[..], &["commit", "-q", "-m", "first"]].concat(),
    );
    if submodule {
        // Git takes no submodule from a folder of the disk by itself.
        let allowed = ["-c", "protocol.file.allow=always"];
        let add = ["submodule", "add", "-q", from, "lib"];
        git_here(repo, &[&allowed[..], &add].concat());
    } else {
        git_here(repo, &["clone", "-q", from, "lib"]);
    }
    library
}

/// How often the API was asked for a call of `check`.
fn calls_of_check(seen: &StdMutex<Vec<Seen>>) -> usize {
    let is_a_call = |s: &&Seen| s.method == "POST" && s.path == "/mcp/hosted-tools/check/call";
    seen.lock().unwrap().iter().filter(is_a_call).count()
}

/// The caller reads which folder it is, and nothing of the checkout goes anywhere. A submodule is
/// seen before the API is asked; a clone is found while it is asked, as whatever changed is.
#[tokio::test]
async fn a_checkout_with_another_repositorys_files_is_left_to_the_caller() {
    for (submodule, most_calls) in [(true, 0), (false, 1)] {
        let (ws_url, sockets) = frames_service(vec![Step::Json(made_result())]).await;
        let (url, api_seen) = stream_api(stream_answer(&ws_url, "frames/1")).await;
        let client = client_in_workspace(&url);
        let (repo, session) = changed_checkout(&client).await;
        let _library = put_another_repository(repo.path(), submodule);
        let tool = check_tool(&client, &session).await;
        let arguments = json!({"command": "run the thing"});
        let result = run(&client, &session, &tool, arguments).await;
        let result = unnamed(&repo, result);
        assert_eq!(beside_why(&result), json!({}), "{submodule}");
        assert_eq!(
            text_of(&result),
            [
                "check was not run remotely: lib is a git repository of its own, and its files \
                 are not sent. Run it yourself: run the thing"
            ],
            "{submodule}"
        );
        assert!(sockets.lock().unwrap().is_empty(), "{submodule}");
        assert!(calls_of_check(&api_seen) <= most_calls, "{submodule}");
    }
}

/// An agent that reads why its check did not run reads what to run instead, and where. A tool that
/// runs no command of the caller's has nothing to name.
#[test]
fn what_to_do_when_a_checkout_is_not_sent() {
    let said = |arguments: Value| text_of(&snapshot_refusal("check", &arguments, "a reason"));
    for (arguments, wanted) in [
        (
            json!({"command": "npm test"}),
            "check was not run remotely: a reason. Run it yourself: npm test",
        ),
        (
            json!({"command": "npm test", "cwd": "web"}),
            "check was not run remotely: a reason. Run it yourself: npm test (from the folder web)",
        ),
        (
            json!({"cwd": "web"}),
            "check was not run: it needs a snapshot of this checkout and none was taken (a \
             reason). Do what it was for yourself.",
        ),
    ] {
        assert_eq!(said(arguments.clone()), [wanted], "{arguments}");
    }
}

/// A machine that is warmed up for such a checkout would wait for checks that never come.
#[tokio::test]
async fn a_checkout_with_another_repositorys_files_is_not_warmed_up() {
    let answer = |ws_url: &str| {
        json!({
            "stream": {
                "url": ws_url, "token": "call-token-prep", "protocol": "frames/1",
                "request": {
                    "id": "call-prep-1", "repo_key": "repo-key-1", "cwd": "", "command": ":prepare",
                    "prepare": true, "timeout_s": 600, "wait_s": 5,
                }
            },
            "call": {"id": "call-prep-1"}
        })
    };
    for submodule in [None, Some(true), Some(false)] {
        let done = json!({"type": "result", "ran": true, "prepared": true, "exit": 0});
        let (ws_url, sockets) = frames_service(vec![Step::Json(done)]).await;
        let (url, api_seen) = prepare_stream_api(answer(&ws_url)).await;
        let client = client_in_workspace(&url);
        let (repo, session) = changed_checkout(&client).await;
        let _library = submodule.map(|submodule| put_another_repository(repo.path(), submodule));
        let _ = check_tool(&client, &session).await;
        let ttl = Duration::from_secs(600);
        let warmed = fire_and_forget_prepare_with(&client, &session, repo.path(), None, ttl).await;
        assert_eq!(warmed, submodule.is_none(), "{submodule:?}");
        let asked = usize::from(submodule.is_none());
        assert_eq!(calls_of_check(&api_seen), asked, "{submodule:?}");
        assert_eq!(sockets.lock().unwrap().len(), asked, "{submodule:?}");
    }
}

#[tokio::test]
async fn remote_checks_setting_refreshes_the_callers_listing_and_hook_hints() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let enabled = AtomicBool::new(false);
    let (url, seen) = stub(Arc::new(move |method, path, body| {
        let value = match (method, path) {
            ("PUT", "/mcp/hosted-tools/enabled") => {
                let on = body["enabled"].as_bool().unwrap();
                enabled.store(on, Ordering::SeqCst);
                json!({"tool":"check", "enabled":on, "available":true, "more_engines":true})
            }
            ("GET", "/mcp/hosted-tools") if enabled.load(Ordering::SeqCst) => {
                json!({"tools":[{"name":"check","description":"Remote checks","input_schema":{"type":"object"},
                    "command_hints":{"argument":"command","patterns":["^cargo check$"]}}]})
            }
            ("GET", "/mcp/hosted-tools") => json!({"tools":[]}),
            _ => return (404, "{}".into())
        };
        (200, value.to_string())
    })).await;
    let config = mcp_types::Config {
        api_url: url.clone(),
        api_key: Some(uuid::Uuid::new_v4().to_string()),
        default_workspace_id: Some(WORKSPACE.parse().unwrap()),
        ..TestFixtures::test_config()
    };
    let client = ContextStreamClient::new(config.clone());
    let session = SessionManager::new(client.clone(), config);
    let gate = HostedToolsGate::global();
    let identity = crate::domains::slipstream::caller_identity(&client)
        .await
        .unwrap();
    let listing = || listing_entries(&gate, &client, &session, LISTING_WAIT, |_| false);
    assert!(listing().await.is_empty());
    for on in [true, false] {
        let result = crate::domains::remote_checks::session_action(
            &client,
            &session,
            None,
            Some(on),
            Some(true),
        )
        .await
        .unwrap();
        assert!(!result.is_error);
        assert!(listing_changed(&gate, &client, &session, |_| false).await);
        assert_eq!(
            listing().await.iter().any(|tool| tool["name"] == "check"),
            on
        );
        assert!(!listing_changed(&gate, &client, &session, |_| false).await);
        let hints = command_hints::read(&identity, &url).unwrap();
        assert_eq!(hints.tool_for("cargo check").is_some(), on);
        let mut stale = hints;
        stale.settings_changed = None;
        assert!(!command_hints::write(&stale).unwrap());
    }
    let requests = seen.lock().unwrap();
    let changes: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "PUT")
        .map(|r| &r.body)
        .collect();
    assert_eq!(
        changes,
        [
            &json!({"enabled":true,"more_engines":true}),
            &json!({"enabled":false,"more_engines":true})
        ]
    );
}

#[tokio::test]
async fn remote_checks_credit_refusal_is_cached_for_only_that_caller_and_endpoint() {
    let (url, seen) = stub(Arc::new(|_, _, _| (402, json!({"error":{"code":"INSUFFICIENT_CREDITS","details":{"available":2,"required":20}}}).to_string()))).await;
    let client = client_in_workspace(&url);
    let session = session_for(&client);
    let mut check = parse_catalog(&json!({"tools":[echo_definition("api")]})).remove(0);
    check.name = "check".into();
    for _ in 0..2 {
        let result = run(&client, &session, &check, json!({})).await;
        assert!(result.is_error);
        assert_eq!(text_of(&result), ["Your account is out of Context Credits for remote checks. Run the command locally. Add credits at https://contextstream.io/account/billing"]);
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
    let mut config = client.config().await;
    config.api_key = Some(uuid::Uuid::new_v4().to_string());
    let other = ContextStreamClient::new(config);
    assert!(
        run(&other, &session_for(&other), &check, json!({}))
            .await
            .is_error
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
    let (url2, others) = stub(Arc::new(|_, _, _| {
        (
            402,
            json!({"error":{"code":"PAYMENT_REQUIRED","message":"Payment required"}}).to_string(),
        )
    }))
    .await;
    let same_account = client_in_workspace(&url2);
    let result = run(
        &same_account,
        &session_for(&same_account),
        &check,
        json!({}),
    )
    .await;
    assert_eq!(text_of(&result), ["Payment required"]);
    assert_eq!(others.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn remote_checks_legacy_settings_use_the_separate_engine_route() {
    let (url, seen) = stub(Arc::new(|method, path, body| {
        let value = match (method, path) {
            ("GET" | "PUT", "/mcp/hosted-tools/enabled") => {
                json!({"tool":"check","enabled":true,"available":true})
            }
            ("GET", "/mcp/hosted-tools/more-engines") => json!({"enabled":false}),
            ("PUT", "/mcp/hosted-tools/more-engines") => json!({"enabled":body["enabled"]}),
            ("GET", "/mcp/hosted-tools") => json!({"tools":[]}),
            _ => return (404, "{}".into()),
        };
        (200, value.to_string())
    }))
    .await;
    let client = client_in_workspace(&url);
    let read = crate::domains::remote_checks::settings(&client, None, None, None)
        .await
        .unwrap();
    assert_eq!(read.more_engines, Some(false));
    let changed = crate::domains::remote_checks::settings(&client, None, Some(true), Some(true))
        .await
        .unwrap();
    assert_eq!(changed.more_engines, Some(true));
    let engine_only = crate::domains::remote_checks::settings(&client, None, None, Some(false))
        .await
        .unwrap();
    assert!(engine_only.enabled);
    assert_eq!(engine_only.more_engines, Some(false));
    let seen = seen.lock().unwrap();
    let puts: Vec<_> = seen
        .iter()
        .filter(|r| r.method == "PUT")
        .map(|r| (r.path.as_str(), &r.body))
        .collect();
    assert_eq!(
        puts,
        [
            (
                "/mcp/hosted-tools/enabled",
                &json!({"enabled":true,"more_engines":true})
            ),
            ("/mcp/hosted-tools/more-engines", &json!({"enabled":true})),
            ("/mcp/hosted-tools/more-engines", &json!({"enabled":false})),
        ]
    );
}

#[tokio::test]
async fn remote_checks_hosted_status_uses_the_projects_indexed_markers() {
    let id = uuid::Uuid::new_v4();
    let (url, _) = stub(Arc::new(move |_, path, _| {
        let data = if path == "/mcp/hosted-tools/enabled" {
            json!({"tool":"check","enabled":true,"available":true,"more_engines":false})
        } else if path == format!("/projects/{id}/files") {
            json!({"files":[{"path":"package.json"},{"path":"pkg/Pod.csproj"},{"path":"vendor/Gemfile"}],"total":3})
        } else { return (404,"{}".into()); };
        (200,data.to_string())
    })).await;
    let mut config = client_in_workspace(&url).config().await;
    config.is_http_transport = true;
    let client = ContextStreamClient::new(config);
    let result = crate::domains::remote_checks::session_action(
        &client,
        &session_for(&client),
        Some(id),
        None,
        None,
    )
    .await
    .unwrap();
    let text = text_of(&result).join("\n");
    assert!(
        text.contains(
            "This project: TypeScript and JavaScript (runs remotely) · .NET (runs remotely with extra engines)"
        ),
        "{text}"
    );
}

#[test]
fn diagnostic_header_orders_new_failures_first_cites_context_and_cuts_bytes_by_at_least_50_percent()
{
    let mut raw_lines = Vec::new();
    for i in 0..30 {
        raw_lines.push(format!(
            "   Compiling crate-{i} v0.1.0 (/work/repo/crates/c{i})"
        ));
    }
    for i in 0..20 {
        raw_lines.push(format!("test module::passing_case_{i} ... ok"));
    }
    for i in 0..8 {
        raw_lines.push(format!(
            "error[E0425]: cannot find value `old_var_{i}` in src/legacy_{i}.rs:10:5"
        ));
    }
    raw_lines
        .push("error[E0308]: mismatched types at src/auth.rs:42:9 in verify_token".to_string());
    raw_lines.push("[exit 101, 4.2 s]".to_string());
    let raw_stderr = raw_lines.join("\n");

    let old_failures: Vec<Value> = (0..8)
        .map(|i| {
            json!({
                "file": format!("src/legacy_{i}.rs"),
                "line": 10,
                "col": 5,
                "error_code": "E0425",
                "message": format!("cannot find value `old_var_{i}`"),
            })
        })
        .collect();
    let new_failure = json!({
        "file": "src/auth.rs",
        "line": 42,
        "col": 9,
        "symbol": "verify_token",
        "error_code": "E0308",
        "message": "mismatched types",
        "callers": ["routes::login"],
        "definitions": ["JwtClaims"],
    });
    let frame = json!({
        "type": "result",
        "ran": true,
        "exit": 101,
        "tool_result": {
            "content": [{"type": "text", "text": raw_stderr}],
            "structuredContent": {
                "exit": 101,
                "ran": true,
                "failures": [new_failure],
                "failing_on_base": {
                    "known": true,
                    "base_exit": 101,
                    "old": old_failures,
                    "new": [new_failure],
                },
                "diagnostics": {
                    "new_failures_count": 1,
                    "base_failures_suppressed": 8,
                    "new_failures": [new_failure],
                    "commits": [{"sha": "abc1234", "message": "refactor verify_token", "matched_by": "symbol"}],
                    "decisions": [{"id": "00000000-0000-0000-0000-000000000001", "summary": "Require typed claims in auth"}],
                    "lessons": [{"id": "00000000-0000-0000-0000-000000000002", "title": "Avoid E0308 in auth", "prevention": "Borrow &str"}],
                }
            },
            "isError": true
        }
    });

    let Streamed::Ran(result) = interpret("check", "cargo test", "", &frame) else {
        panic!("expected Streamed::Ran");
    };
    let text = text_of(&result).join("\n");
    assert!(
        text.starts_with("[diagnostics: 1 new failure(s), 8 base failure(s) suppressed]"),
        "{text}"
    );
    assert!(
        text.contains("commits: abc1234 refactor verify_token"),
        "{text}"
    );
    assert!(
        text.contains("decisions: Require typed claims in auth"),
        "{text}"
    );
    assert!(
        text.contains("lessons: Avoid E0308 in auth: Borrow &str"),
        "{text}"
    );
    assert!(
        text.contains("src/auth.rs:42:9 [E0308] (verify_token)"),
        "{text}"
    );
    assert!(
        !text.contains("old_var_0"),
        "base failures must be suppressed: {text}"
    );
    assert!(
        !text.contains("Compiling crate-0"),
        "passing build noise must be omitted: {text}"
    );
    assert!(
        text.len() * 2 <= raw_stderr.len(),
        "expected >=50% reduction: formatted={} bytes vs raw={} bytes\n{text}",
        text.len(),
        raw_stderr.len()
    );
}

#[test]
fn a_build_that_ran_there_says_that_its_files_are_there() {
    let made = || {
        result_from(
            "check",
            &json!({"content": [{"type": "text", "text": "its output"}],
                "structuredContent": {"ran": true}}),
            String::new(),
        )
    };
    let folder = Path::new("/no/such/folder");
    let files = "the files it built are there, not in this checkout";
    let report = "the files of its report are there, not in this checkout";
    for (command, passed, said) in [
        ("npm run build", true, Some(files)),
        ("npm run build", false, None),
        ("npx playwright test", true, Some(report)),
        ("npx playwright test", false, Some(report)),
        ("npm test", true, None),
    ] {
        let result = with_what_stays_there(made(), command, folder, passed);
        let text = text_of(&result);
        let fields = result.structured_content.unwrap();
        assert_eq!(
            (text[0].as_str(), &fields["ran"]),
            ("its output", &json!(true))
        );
        match said {
            Some(said) => {
                assert!(text[1].contains(said), "{command}: {text:?}");
                assert_eq!(fields["note"], text[1], "{command}");
            }
            None => {
                assert_eq!(text.len(), 1, "{command}: {text:?}");
                assert_eq!(fields.get("note"), None, "{command}");
            }
        }
    }
}

#[tokio::test]
async fn a_whole_call_says_what_its_command_left_there() {
    // The suite is told by what the script runs in the call's own folder of the checkout, which is
    // not the folder this process runs in.
    for (command, exit, left) in [
        ("npm run e2e", 1, Some("the files of its report")),
        ("npm run build", 0, Some("the files it built")),
        ("npm run build", 1, None),
    ] {
        let mut frame = made_result();
        frame["exit"] = json!(exit);
        frame["tool_result"]["isError"] = json!(exit != 0);
        let (ws_url, _) = frames_service(vec![Step::Json(frame)]).await;
        let mut answer = stream_answer(&ws_url, "frames/1");
        answer["stream"]["request"]["command"] = json!(command);
        let (url, _) = stream_api(answer).await;
        let client = client_in_workspace(&url);
        let (repo, session) = changed_checkout(&client).await;
        std::fs::create_dir(repo.path().join("pkg")).unwrap();
        std::fs::write(
            repo.path().join("pkg/package.json"),
            r#"{"scripts": {"e2e": "playwright test", "build": "vite build"}}"#,
        )
        .unwrap();
        let tool = check_tool(&client, &session).await;
        let arguments = json!({"command": command, "cwd": "pkg"});
        let result = run(&client, &session, &tool, arguments).await;
        let result = unnamed(&repo, result);
        let text = text_of(&result);
        assert_eq!(
            (text[0].as_str(), result.is_error),
            ("1 test failed", exit != 0)
        );
        let note = result.structured_content.unwrap().get("note").cloned();
        assert_eq!(
            note,
            text.get(1).map(|said| json!(said)),
            "{command}: {text:?}"
        );
        match left {
            Some(left) => assert!(text[1].contains(left), "{command}: {text:?}"),
            None => assert_eq!(text.len(), 1, "{command}: {text:?}"),
        }
    }
}

#[test]
fn interpret_preserves_exit_75_cause_metadata_on_declined_frame() {
    let frame = json!({
        "type": "result",
        "ran": false,
        "exit": 75,
        "refused": "no such engine here",
        "refused_code": "engine_unavailable",
        "refused_class": "host",
        "detail": "no such engine here (ruby)",
    });
    let Streamed::NotRun(result) = interpret("check", "bundle exec rspec", "", &frame) else {
        panic!("expected Streamed::NotRun");
    };
    let sc = result.structured_content.expect("structured_content");
    assert_eq!(sc["refused_code"], "engine_unavailable");
    assert_eq!(sc["refused_class"], "host");
    assert_eq!(sc["detail"], "no such engine here (ruby)");
}

/// The gateway's refusal of a command's shape (exit 2) used to read "the service declined to run it" with its reason
/// dropped; its reason is given now, and not as a machine that cannot match this one.
#[test]
fn interpret_gives_the_gateways_reason_for_a_command_it_does_not_run() {
    let reason = "this gateway does not run that command (a quoted argument it does not take)";
    let frame = json!({"type": "result", "ran": false, "exit": 2, "refused": reason});
    let Streamed::NotRun(result) = interpret("check", "cargo test -- 'a b'", "", &frame) else {
        panic!("expected Streamed::NotRun");
    };
    assert_eq!(
        text_of(&result),
        [format!("check was not run remotely: the service declined to run it ({reason}). Run it yourself: cargo test -- 'a b'")]
    );
    assert_eq!(beside_why(&result), json!({"declined_reason": reason}));
}

/// What an agent reads of a check without a remote result, word for word. "Was not run remotely: the remote machine can't
/// match this one" stood before every reason, also where no machine was to blame and where the run had begun.
#[test]
fn the_remote_machine_is_blamed_only_for_what_it_said_itself() {
    const NOT_RUN: &str = "was not run remotely";
    const NO_RESULT: &str = "has no remote result";
    let credits = "add credits at https://contextstream.io/account/billing";
    let needed = format!(
        "checks that began earlier need the account's remaining credits; {credits} or start it again when they are done"
    );
    let few = format!(
        "the account has too few credits left to start a check; {credits} to run it remotely"
    );
    // (who gave the result, its exit, class and code), its reason, and what is said of it
    for (host, exit, class, code, reason, what, said) in [
        // Of a run that it ended the service says the same as of one that it did not start.
        (Some("gateway"), 75, Some("host"), "credits_held", needed.as_str(), NO_RESULT, needed.as_str()),
        (Some("gateway"), 75, Some("host"), "credits_ran_out", &few, NO_RESULT, &few),
        (
            Some("gateway"), 75, Some("host"), "deadline_exceeded",
            "the call passed its deadline (600 s)",
            NO_RESULT, "the call passed its deadline (600 s)",
        ),
        (
            Some("gateway"), 2, Some("host"), "command_not_run",
            "this gateway does not run that command",
            NOT_RUN, "the service declined to run it (this gateway does not run that command)",
        ),
        (
            Some("mc-0123456789ab"), 2, None, "",
            "the ticket is not current",
            NOT_RUN, "the service declined to run it (the ticket is not current)",
        ),
        (
            Some("mc-0123456789ab"), 75, Some("session"), "node_version_mismatch",
            "the session runs Node 26 and this host runs Node 22, so it runs in the session",
            NO_RESULT, "the remote machine can't stand in for this one (the session runs Node 26 and this host runs Node 22)",
        ),
        (
            Some("mc-0123456789ab"), 75, Some("repo"), "run_wrote_tree",
            "the run changed 0 tracked and created 2 new files, which only the session's own run would keep",
            NO_RESULT, "the remote machine can't stand in for this one (the run changed 0 tracked and created 2 new files, which only the session's own run would keep)",
        ),
        (
            Some("mc-0123456789ab"), 75, Some("host"), "disk_low",
            "under 12 GB free on the host, so this check runs in the session",
            NO_RESULT, "the remote machine gave none (under 12 GB free on the host)",
        ),
        (
            None, 75, None, "busy",
            "the workspace is busy",
            NO_RESULT, "the remote machine gave none (the workspace is busy)",
        ),
    ] {
        let mut frame = json!({"type": "result", "ran": false, "exit": exit, "refused": reason, "refused_code": code});
        for (key, value) in [("host", host), ("refused_class", class)] {
            if let Some(value) = value {
                frame[key] = json!(value);
            }
        }
        let Streamed::NotRun(result) = interpret("check", "npm test", "", &frame) else {
            panic!("it did not run: {frame}");
        };
        let whole = format!("check {what}: {said}. Run it yourself: npm test");
        assert_eq!(text_of(&result), [whole], "{frame}");
        assert_eq!(beside_why(&result)["declined_reason"], reason);
    }
    // A fault of the machine's own is no refusal.
    let fault = json!({"type": "result", "ran": false, "exit": 70, "host": "mc-0123456789ab",
        "refused": "git fetch failed: the store is not there"});
    let Streamed::NotRun(result) = interpret("check", "npm test", "web", &fault) else {
        panic!("it has no result: {fault}");
    };
    assert_eq!(
        text_of(&result),
        ["check has no remote result: the remote machine had a fault of its own (git fetch failed: the store is not there). Run it yourself: npm test (from the folder web)"]
    );
}

/// A result that says the command ran, and not how it ended, was reported as "exited with status 0": a pass nobody saw.
#[test]
fn a_run_that_does_not_say_how_it_ended_is_never_a_pass() {
    for frame in [
        json!({"type": "result", "ran": true}),
        json!({"type": "result", "ran": true, "exit": null, "seconds": 12.5}),
        json!({"type": "result", "ran": true, "exit": "0"}),
        json!({"type": "result", "ran": true, "tool_result": {"content": [{"type": "text", "text": "12 passed"}]}}),
    ] {
        let Streamed::NotRun(result) = interpret("check", "cargo test", "pkg", &frame) else {
            panic!("taken for a result: {frame}");
        };
        assert_eq!(beside_why(&result), json!({}), "{frame}");
        assert_eq!(
            text_of(&result),
            ["check: the result did not arrive (the service said that it ran, and not how it ended). It has neither passed nor failed. Run it again, or yourself: cargo test (from the folder pkg)"]
        );
    }
}

/// What does say how it ended still counts: the status alone, the status inside the made result, or its `isError`.
#[test]
fn a_run_that_says_how_it_ended_in_any_of_its_places_counts() {
    let made = |error: Value, exit: Value| {
        json!({"type": "result", "ran": true, "tool_result": {
            "content": [{"type": "text", "text": "done"}],
            "isError": error,
            "structuredContent": {"ran": true, "exit": exit},
        }})
    };
    for (frame, is_error) in [
        (json!({"type": "result", "ran": true, "exit": 0}), false),
        (json!({"type": "result", "ran": true, "exit": 3}), true),
        (made(json!(false), json!(0)), false),
        (made(json!(true), json!(1)), true),
        (made(json!(false), Value::Null), false),
    ] {
        let Streamed::Ran(result) = interpret("check", "cargo test", "", &frame) else {
            panic!("not taken for a result: {frame}");
        };
        assert_eq!(result.is_error, is_error, "{frame}");
    }
}

#[derive(Debug, Clone)]
struct StubReq {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

type StubResponder = Arc<
    dyn Fn(&StubReq) -> std::pin::Pin<Box<dyn std::future::Future<Output = (u16, String)> + Send>>
        + Send
        + Sync,
>;

async fn stub_with_headers(respond: StubResponder) -> (String, Arc<StdMutex<Vec<StubReq>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (url, base) = stub_address(&listener);
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let respond = respond.clone();
            let log = log.clone();
            let base = base.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 8192];
                let header_end = loop {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        break position + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let headers: Vec<(String, String)> = head
                    .lines()
                    .skip(1)
                    .filter_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    })
                    .collect();
                let length = headers
                    .iter()
                    .find(|(k, _)| k == "content-length")
                    .and_then(|(_, v)| v.parse::<usize>().ok())
                    .unwrap_or(0);
                while buffer.len() < header_end + length {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let mut parts = head.lines().next().unwrap_or("").split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let Some(path) = target.split('?').next().unwrap_or("").strip_prefix(&base) else {
                    return;
                };
                let req = StubReq {
                    method,
                    path: path.strip_prefix("/api/v1").unwrap_or(path).to_string(),
                    headers,
                    body: serde_json::from_slice(&buffer[header_end..]).unwrap_or(Value::Null),
                };
                let (status, body) = respond(&req).await;
                log.lock().unwrap().push(req);
                let response = format!(
                    "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (url, seen)
}

#[tokio::test]
async fn run_enriches_failing_stream_from_diagnose_endpoint_without_prestuffed_frame_diagnostics() {
    let mut raw_lines = Vec::new();
    for i in 0..30 {
        raw_lines.push(format!(
            "   Compiling crate-{i} v0.1.0 (/work/repo/crates/c{i})"
        ));
    }
    for i in 0..8 {
        raw_lines.push(format!(
            "error[E0425]: cannot find value `old_var_{i}` in src/legacy_{i}.rs:10:5"
        ));
    }
    raw_lines
        .push("error[E0308]: mismatched types at src/auth.rs:42:9 in verify_token".to_string());
    raw_lines.push("[exit 101, 4.2 s]".to_string());
    let raw_stderr = raw_lines.join("\n");

    let old_failures: Vec<Value> = (0..8)
        .map(|i| {
            json!({
                "file": format!("src/legacy_{i}.rs"),
                "line": 10,
                "col": 5,
                "error_code": "E0425",
                "message": format!("cannot find value `old_var_{i}`"),
            })
        })
        .collect();
    let new_failure = json!({
        "file": "src/auth.rs",
        "line": 42,
        "col": 9,
        "symbol": "verify_token",
        "error_code": "E0308",
        "message": "mismatched types",
    });

    // J frame emitted by mcd.py/worker.ts has NO "diagnostics" key!
    let j_frame = json!({
        "type": "result",
        "ran": true,
        "exit": 101,
        "failures": [new_failure],
        "failing_on_base": {
            "known": true,
            "base_exit": 101,
            "old": old_failures,
            "new": [new_failure],
        },
        "tool_result": {
            "content": [{"type": "text", "text": raw_stderr}],
            "structuredContent": {
                "exit": 101,
                "ran": true,
                "failures": [new_failure],
                "failing_on_base": {
                    "known": true,
                    "base_exit": 101,
                    "old": old_failures,
                    "new": [new_failure],
                },
            },
            "isError": true,
        }
    });
    assert!(j_frame.get("diagnostics").is_none());
    assert!(j_frame
        .pointer("/tool_result/structuredContent/diagnostics")
        .is_none());

    let (ws_url, _) = frames_service(vec![Step::Json(j_frame)]).await;
    let mut def = echo_definition("stream");
    def["name"] = json!("check");
    def["attachments"] = json!(["checkout_snapshot"]);
    let mut answer = stream_answer(&ws_url, "frames/1");
    answer["call"]["id"] = json!("call-diag-1");

    let (url, seen) = stub_with_headers(Arc::new(move |req| {
        let def = def.clone();
        let answer = answer.clone();
        let method = req.method.clone();
        let path = req.path.clone();
        let headers = req.headers.clone();
        let body = req.body.clone();
        Box::pin(async move {
            match (method.as_str(), path.as_str()) {
                ("GET", "/mcp/hosted-tools") => {
                    (200, json!({"tools": [def]}).to_string())
                }
                ("POST", "/mcp/hosted-tools/check/call") => (200, answer.to_string()),
                ("POST", "/mcp/hosted-tools/calls/call-diag-1/diagnose") => {
                    let has_key = headers
                        .iter()
                        .any(|(k, v)| k == "x-api-key" && v == "hosted-tools-test-key");
                    assert!(has_key, "missing X-API-Key header: {headers:?}");
                    assert_eq!(body["workspace_id"], WORKSPACE);
                    assert_eq!(body["budget_ms"], 65);
                    assert!(body["failures"].is_array());
                    assert!(body["failing_on_base"].is_object());
                    (
                        200,
                        json!({
                            "success": true,
                            "data": {
                                "call_id": "00000000-0000-0000-0000-000000000001",
                                "new_failures_count": 1,
                                "base_failures_suppressed": 8,
                                "new_failures": [{
                                    "file": "src/auth.rs",
                                    "line": 42,
                                    "col": 9,
                                    "symbol": "verify_token",
                                    "error_code": "E0308",
                                    "message": "mismatched types",
                                    "callers": ["routes::login"],
                                    "definitions": ["JwtClaims"]
                                }],
                                "commits": [{"sha": "abc1234", "message": "refactor verify_token", "matched_by": "symbol"}],
                                "decisions": [{"id": "00000000-0000-0000-0000-000000000002", "summary": "Require typed claims in auth"}],
                                "lessons": [{"id": "00000000-0000-0000-0000-000000000003", "title": "Avoid E0308 in auth", "prevention": "Borrow &str"}],
                                "elapsed_ms": 14,
                                "timed_out": false
                            }
                        })
                        .to_string(),
                    )
                }
                _ => (404, "{}".to_string()),
            }
        })
    }))
    .await;

    let client = client_in_workspace(&url);
    let (_repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    // `run` waits for /diagnose at most `DIAGNOSE_TIMEOUT` (95 ms) of the
    // runtime's clock, and a busy host cannot promise a round trip to the stub
    // within that. The clock is stopped for the call, so the answer lands
    // however slow the host is; that bound has a test of its own
    // (`run_fails_open_when_diagnose_endpoint_fails_or_times_out`). The real
    // minute only stops a call that never ends from hanging the test.
    let clock = crate::testing::FrozenClock::stop();
    let result = crate::testing::within_real_time(
        Duration::from_secs(60),
        "the check",
        run(&client, &session, &tool, json!({"command": "cargo test"})),
    )
    .await;
    drop(clock);
    assert!(result.is_error);

    let text = text_of(&result).join("\n");
    assert!(
        text.starts_with("[diagnostics: 1 new failure(s), 8 base failure(s) suppressed]"),
        "{text}"
    );
    assert!(
        text.contains("commits: abc1234 refactor verify_token"),
        "{text}"
    );
    assert!(
        text.contains("decisions: Require typed claims in auth"),
        "{text}"
    );
    assert!(
        text.contains("lessons: Avoid E0308 in auth: Borrow &str"),
        "{text}"
    );
    assert!(text.contains("callers: routes::login"), "{text}");
    assert!(text.contains("defs: JwtClaims"), "{text}");
    assert!(!text.contains("old_var_0"), "{text}");
    assert!(!text.contains("Compiling crate-0"), "{text}");
    assert!(
        text.len() * 2 <= raw_stderr.len(),
        "expected >=50% reduction: {} vs {}",
        text.len(),
        raw_stderr.len()
    );

    let seen = seen.lock().unwrap();
    assert!(seen
        .iter()
        .any(|r| r.method == "POST" && r.path == "/mcp/hosted-tools/calls/call-diag-1/diagnose"));
}

/// What a `/diagnose` stub saw, for a test that measures how long `run` went on
/// waiting for its answer.
#[derive(Default)]
struct DiagnoseAsked {
    /// When the request reached the stub. The runtime's clock is frozen from
    /// then on, so time passes only as far as the timers waited on.
    at: Option<tokio::time::Instant>,
    /// `run` is back. A request that only reaches the stub now (the caller gave
    /// up before it arrived) must leave the clock alone.
    run_returned: bool,
}

#[tokio::test]
async fn run_fails_open_when_diagnose_endpoint_fails_or_times_out() {
    // What `run` may go on waiting once /diagnose has the request: the "<100 ms"
    // of `DIAGNOSE_TIMEOUT`.
    const FAIL_OPEN_BOUND: Duration = Duration::from_millis(100);
    // How long the slow endpoint holds its answer: 300 times the bound, so
    // "did not wait for it" cannot be confused with anything else.
    const HELD_ANSWER: Duration = Duration::from_secs(30);

    for mode in ["http_500", "answer_held_30s"] {
        let j_frame = json!({
            "type": "result",
            "ran": true,
            "exit": 101,
            "tool_result": {
                "content": [{"type": "text", "text": "error[E0308]: mismatched types at src/auth.rs:42:9\nerror[E0425]: cannot find `old` in src/old.rs:1:1"}],
                "structuredContent": {
                    "exit": 101,
                    "ran": true,
                    "failures": [{"file": "src/auth.rs", "line": 42, "error_code": "E0308"}],
                    "failing_on_base": {
                        "known": true,
                        "old": [{"file": "src/old.rs", "line": 1, "error_code": "E0425"}],
                        "new": [{"file": "src/auth.rs", "line": 42, "error_code": "E0308"}]
                    }
                },
                "isError": true,
            }
        });
        let (ws_url, _) = frames_service(vec![Step::Json(j_frame)]).await;
        let mut def = echo_definition("stream");
        def["name"] = json!("check");
        def["attachments"] = json!(["checkout_snapshot"]);
        let mut answer = stream_answer(&ws_url, "frames/1");
        answer["call"]["id"] = json!("call-failopen-1");

        let asked = Arc::new(StdMutex::new(DiagnoseAsked::default()));
        let stub_asked = asked.clone();
        let (url, _) = stub_with_headers(Arc::new(move |req| {
            let def = def.clone();
            let answer = answer.clone();
            let method = req.method.clone();
            let path = req.path.clone();
            let asked = stub_asked.clone();
            Box::pin(async move {
                match (method.as_str(), path.as_str()) {
                    ("GET", "/mcp/hosted-tools") => (200, json!({"tools": [def]}).to_string()),
                    ("POST", "/mcp/hosted-tools/check/call") => (200, answer.to_string()),
                    ("POST", "/mcp/hosted-tools/calls/call-failopen-1/diagnose") => {
                        // The snapshot, the stream and this request crossed real
                        // sockets on the host's clock, however slow the host is.
                        // All that is left is the wait for this answer, so it is
                        // measured on a frozen clock: an idle runtime moves it
                        // straight to the next timer, and a busy host adds nothing.
                        let freeze = {
                            let mut asked = asked.lock().unwrap();
                            let first = asked.at.is_none() && !asked.run_returned;
                            if first {
                                asked.at = Some(tokio::time::Instant::now());
                            }
                            first
                        };
                        if freeze {
                            tokio::time::pause();
                        }
                        if mode == "answer_held_30s" {
                            tokio::time::sleep(HELD_ANSWER).await;
                        }
                        (500, json!({"error": "boom"}).to_string())
                    }
                    _ => (404, "{}".to_string()),
                }
            })
        }))
        .await;

        let client = client_in_workspace(&url);
        let (_repo, session) = changed_checkout(&client).await;
        let tool = check_tool(&client, &session).await;

        let result = run(&client, &session, &tool, json!({"command": "cargo test"})).await;
        let waited = {
            let mut asked = asked.lock().unwrap();
            asked.run_returned = true;
            asked.at.map(|at| at.elapsed())
        };
        if waited.is_some() {
            tokio::time::resume();
        }

        assert!(result.is_error, "{mode}: expected is_error");
        // No `waited`: the caller's own bound ran out on a stalled host before
        // the request reached the stub, so `run` did not wait for an answer at
        // all. Without that bound the request always arrives and is measured.
        if let Some(waited) = waited {
            assert!(
                waited < FAIL_OPEN_BOUND,
                "{mode}: run went on waiting {waited:?} for /diagnose, it did not fail open within <100ms"
            );
        }
        let text = text_of(&result).join("\n");
        assert!(
            text.contains("[diagnostics: 1 new failure(s), 1 base failure(s) suppressed]"),
            "{mode}: {text}"
        );
        assert!(text.contains("src/auth.rs:42 [E0308]"), "{mode}: {text}");
        assert!(!text.contains("src/old.rs"), "{mode}: {text}");
    }
}

#[test]
fn a_shortened_failure_still_says_how_the_command_ended() {
    let failure = json!({"file": "test/sum.test.js", "test": "sums", "depth": 0});
    let noise: String = (0..400)
        .map(|n| format!("error: detail number {n} of the failure\n"))
        .collect();
    let raw = format!("not ok 1 - sums\n{noise}[exit 1, 0.5 s, warm]");
    for (new, old) in [(json!([failure]), json!([])), (json!([]), json!([failure]))] {
        let run = json!({"failures": [failure], "failing_on_base": {"new": new, "old": old}});
        let text = format_diagnostic_report(&run, &raw).unwrap();
        assert_eq!(text.lines().last(), Some("[exit 1, 0.5 s, warm]"), "{text}");
        assert_eq!(text.matches("[exit 1").count(), 1);
        assert!(
            text.len() * 2 < raw.len(),
            "{} of {}",
            text.len(),
            raw.len()
        );
    }
    // It takes its room from the other lines, down to none.
    let items = [failure];
    for most in [22, 40, 512, 4096] {
        let slice = trim_diagnostic_slice(&raw, &items, &[], most);
        assert!(slice.ends_with("[exit 1, 0.5 s, warm]"), "{most}: {slice}");
        assert!(slice.len() <= most, "{most}: {}", slice.len());
    }
    // It stands there once, also where the failed test has a name like it.
    let exits = [json!({"file": "test/exit.test.js", "test": "exit 1", "depth": 0})];
    let short = "not ok 1 - exit 1\n[exit 1, 0.5 s]";
    assert_eq!(trim_diagnostic_slice(short, &exits, &[], 512), short);
    // Only the last line is that line, and an output without one stays without.
    let slice = trim_diagnostic_slice("[exit 1, 0.5 s]\nerror: it broke", &items, &[], 512);
    assert_eq!(slice, "error: it broke");
}

#[test]
fn trim_diagnostic_slice_suppresses_shared_error_code_and_multiline_pytest_base_failures() {
    // Shared E0308 in both old and new (single-line and multi-line rustc)
    let new_items = vec![json!({
        "file": "src/new.rs",
        "line": 20,
        "error_code": "E0308",
    })];
    let old_items = vec![json!({
        "file": "src/old.rs",
        "line": 10,
        "error_code": "E0308",
    })];
    let rustc_raw = "\
error[E0308]: mismatched types at src/old.rs:10:5
error[E0308]: mismatched types
 --> src/old.rs:10:5
  |
10|     let x: i32 = \"old\";
  |                  ^^^^^ expected `i32`, found `&str`

error[E0308]: mismatched types at src/new.rs:20:5
";
    let sliced = trim_diagnostic_slice(rustc_raw, &new_items, &old_items, 4096);
    assert!(!sliced.contains("src/old.rs"), "{sliced}");
    assert!(!sliced.contains("let x: i32"), "{sliced}");
    assert_eq!(sliced.matches("error[E0308]").count(), 1, "{sliced}");
    assert!(sliced.contains("src/new.rs:20:5"), "{sliced}");

    // Multi-line pytest base failure trace
    let py_new = vec![json!({
        "file": "tests/new.py",
        "test": "test_new",
    })];
    let py_old = vec![json!({
        "file": "tests/old.py",
        "test": "test_old",
    })];
    let pytest_raw = "\
FAILED tests/old.py::test_old
E       AssertionError: base failure detail
E       assert 1 == 2

FAILED tests/new.py::test_new
E       AssertionError: new failure detail
";
    let py_sliced = trim_diagnostic_slice(pytest_raw, &py_new, &py_old, 4096);
    assert!(!py_sliced.contains("test_old"), "{py_sliced}");
    assert!(!py_sliced.contains("base failure detail"), "{py_sliced}");
    assert!(!py_sliced.contains("assert 1 == 2"), "{py_sliced}");
    assert!(py_sliced.contains("test_new"), "{py_sliced}");
    assert!(py_sliced.contains("new failure detail"), "{py_sliced}");
}

#[test]
fn trim_diagnostic_slice_suppresses_pytest_tb_auto_vitest_and_cargo_test_base_failures() {
    // (a) pytest --tb=auto parametrized blank-line trace
    let py_auto_new = vec![json!({
        "file": "tests/test_new.py",
        "test": "test_new_param[case2]",
    })];
    let py_auto_old = vec![json!({
        "file": "tests/test_old.py",
        "test": "test_old_param[case1]",
    })];
    let pytest_auto_raw = "\
____ test_old_param[case1] ____

x = 1

    def test_old_param(x):
>       assert x == 2
E       AssertionError: old_param_base_detail

tests/test_old.py:10: AssertionError
____ test_new_param[case2] ____

    def test_new_param(x):
>       assert x == 4
E       AssertionError: new_param_detail

tests/test_new.py:20: AssertionError
";
    let py_auto_sliced = trim_diagnostic_slice(pytest_auto_raw, &py_auto_new, &py_auto_old, 4096);
    assert!(
        !py_auto_sliced.contains("old_param_base_detail"),
        "{py_auto_sliced}"
    );
    assert!(
        !py_auto_sliced.contains("test_old_param"),
        "{py_auto_sliced}"
    );
    assert!(
        py_auto_sliced.contains("test_new_param[case2]"),
        "{py_auto_sliced}"
    );
    assert!(
        py_auto_sliced.contains("new_param_detail"),
        "{py_auto_sliced}"
    );

    // (b) vitest / jest column-0 AssertionError / Error / TypeError / ReferenceError
    let vitest_new = vec![json!({
        "file": "tests/new.test.ts",
        "test": "new case",
    })];
    let vitest_old = vec![json!({
        "file": "tests/old.test.ts",
        "test": "old case",
    })];
    let vitest_raw = "\
 FAIL  tests/old.test.ts > suite > old case
AssertionError: old_vitest_base_detail
Error: old_vitest_error_detail
TypeError: old_vitest_type_detail
ReferenceError: old_vitest_ref_detail
 ❯ tests/old.test.ts:10:5

 FAIL  tests/new.test.ts > suite > new case
AssertionError: new_vitest_detail
 ❯ tests/new.test.ts:25:5
";
    let vitest_sliced = trim_diagnostic_slice(vitest_raw, &vitest_new, &vitest_old, 4096);
    assert!(
        !vitest_sliced.contains("old_vitest_base_detail"),
        "{vitest_sliced}"
    );
    assert!(
        !vitest_sliced.contains("old_vitest_error_detail"),
        "{vitest_sliced}"
    );
    assert!(
        !vitest_sliced.contains("old_vitest_type_detail"),
        "{vitest_sliced}"
    );
    assert!(
        !vitest_sliced.contains("old_vitest_ref_detail"),
        "{vitest_sliced}"
    );
    assert!(
        vitest_sliced.contains("new_vitest_detail"),
        "{vitest_sliced}"
    );

    // (c) cargo test column-0 assertion failed panic trace (including shared file)
    let cargo_new = vec![json!({
        "file": "src/lib.rs",
        "test": "tests::test_new_panic",
    })];
    let cargo_old = vec![json!({
        "file": "src/lib.rs",
        "test": "tests::test_old_panic",
    })];
    let cargo_raw = "\
---- tests::test_old_panic stdout ----
thread 'tests::test_old_panic' panicked at src/lib.rs:10:5:
assertion `left == right` failed: old_panic_base_detail
  left: 1
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
help: old_panic_help_detail

---- tests::test_new_panic stdout ----
thread 'tests::test_new_panic' panicked at src/lib.rs:25:5:
assertion `left == right` failed: new_panic_detail
  left: 3
 right: 4
";
    let cargo_sliced = trim_diagnostic_slice(cargo_raw, &cargo_new, &cargo_old, 4096);
    assert!(
        !cargo_sliced.contains("old_panic_base_detail"),
        "{cargo_sliced}"
    );
    assert!(!cargo_sliced.contains("left: 1"), "{cargo_sliced}");
    assert!(
        !cargo_sliced.contains("old_panic_help_detail"),
        "{cargo_sliced}"
    );
    assert!(
        cargo_sliced.contains("tests::test_new_panic"),
        "{cargo_sliced}"
    );
    assert!(cargo_sliced.contains("new_panic_detail"), "{cargo_sliced}");
    assert!(cargo_sliced.contains("left: 3"), "{cargo_sliced}");
}

#[test]
fn trim_diagnostic_slice_blocks_unshared_error_code_leak_and_pytest_captured_sections() {
    // Challenge 1: new_items has error_code "AssertionError", old_items omits error_code,
    // both on disjoint files and on shared file (tests/helpers.py).
    for (new_file, old_file) in [
        ("tests/test_new.py", "tests/helpers.py"),
        ("tests/helpers.py", "tests/helpers.py"),
    ] {
        let new_items = vec![json!({
            "file": new_file,
            "test": "test_new_param[case2]",
            "error_code": "AssertionError",
        })];
        let old_items = vec![json!({
            "file": old_file,
            "test": "test_old_param[case1]",
        })];
        let raw = format!(
            "\
____ test_old_param[case1] ____

x = 1

    def test_old_param(x):
>       assert x == 2
E       AssertionError: old_param_base_detail

{old_file}:10: AssertionError
____ test_new_param[case2] ____

    def test_new_param(x):
>       assert x == 4
E       AssertionError: new_param_detail

{new_file}:20: AssertionError
"
        );
        let sliced = trim_diagnostic_slice(&raw, &new_items, &old_items, 4096);
        assert!(
            !sliced.contains("old_param_base_detail"),
            "{new_file}/{old_file}: {sliced}"
        );
        assert!(
            !sliced.contains("test_old_param"),
            "{new_file}/{old_file}: {sliced}"
        );
        if new_file != old_file {
            assert!(
                !sliced.contains("tests/helpers.py"),
                "{new_file}/{old_file}: {sliced}"
            );
        }
        assert!(
            sliced.contains("test_new_param[case2]"),
            "{new_file}/{old_file}: {sliced}"
        );
        assert!(
            sliced.contains("new_param_detail"),
            "{new_file}/{old_file}: {sliced}"
        );
    }

    // Challenge 1b + Edge case: vitest col-0 AssertionError / Error: with unshared error_code on shared & disjoint files
    for (new_file, old_file) in [
        ("tests/new.test.ts", "tests/old.test.ts"),
        ("tests/shared.test.ts", "tests/shared.test.ts"),
    ] {
        let new_items = vec![json!({
            "file": new_file,
            "test": "new case",
            "error_code": "AssertionError",
        })];
        let old_items = vec![json!({
            "file": old_file,
            "test": "old case",
        })];
        let raw = format!(
            "\
 FAIL  {old_file} > suite > old case
AssertionError: old_vitest_base_detail
Error: old_vitest_error_detail
 ❯ {old_file}:10:5

 FAIL  {new_file} > suite > new case
AssertionError: new_vitest_detail
Error: new_vitest_error_detail
 ❯ {new_file}:25:5
"
        );
        let sliced = trim_diagnostic_slice(&raw, &new_items, &old_items, 4096);
        assert!(
            !sliced.contains("old_vitest_base_detail"),
            "{new_file}/{old_file}: {sliced}"
        );
        assert!(
            !sliced.contains("old_vitest_error_detail"),
            "{new_file}/{old_file}: {sliced}"
        );
        assert!(
            sliced.contains("new_vitest_detail"),
            "{new_file}/{old_file}: {sliced}"
        );
        assert!(
            sliced.contains("new_vitest_error_detail"),
            "{new_file}/{old_file}: {sliced}"
        );
    }

    // Challenge 2: pytest Captured stderr call / stdout setup / log teardown + transition to cargo test
    let mixed_new = vec![
        json!({
            "file": "tests/test_new.py",
            "test": "test_new_param[case2]",
            "error_code": "AssertionError",
        }),
        json!({
            "file": "src/lib.rs",
            "test": "tests::test_new",
        }),
    ];
    let mixed_old = vec![json!({
        "file": "tests/test_old.py",
        "test": "test_old_param[case1]",
    })];
    let mixed_raw = "\
____ test_old_param[case1] ____

    def test_old_param(x):
>       assert x == 2
E       AssertionError: old_param_base_detail

----------------------------- Captured stderr call -----------------------------
ERROR: old_test_captured_stderr_leak
----------------------------- Captured stdout setup ----------------------------
ERROR: old_test_captured_stdout_leak
------------------------------ Captured log teardown ---------------------------
ERROR: old_test_captured_log_leak

tests/test_old.py:10: AssertionError
____ test_new_param[case2] ____

    def test_new_param(x):
>       assert x == 4
E       AssertionError: new_param_detail

tests/test_new.py:20: AssertionError
---- tests::test_new stdout ----
thread 'tests::test_new' panicked at src/lib.rs:25:5:
assertion `left == right` failed: new_rust_after_pytest
";
    let mixed_sliced = trim_diagnostic_slice(mixed_raw, &mixed_new, &mixed_old, 4096);
    assert!(
        !mixed_sliced.contains("old_test_captured_stderr_leak"),
        "{mixed_sliced}"
    );
    assert!(
        !mixed_sliced.contains("old_test_captured_stdout_leak"),
        "{mixed_sliced}"
    );
    assert!(
        !mixed_sliced.contains("old_test_captured_log_leak"),
        "{mixed_sliced}"
    );
    assert!(
        !mixed_sliced.contains("old_param_base_detail"),
        "{mixed_sliced}"
    );
    assert!(mixed_sliced.contains("new_param_detail"), "{mixed_sliced}");
    assert!(
        mixed_sliced.contains("new_rust_after_pytest"),
        "{mixed_sliced}"
    );
}

#[test]
fn format_diagnostic_report_monotonic_budget_preserves_short_cargo_and_bounds_large() {
    // Challenge 3: ~494B unpadded cargo test with prefix-overlapping test name (test_old_panic vs test_old_panic_v2)
    let raw_494 = "\
---- tests::test_old_panic stdout ----
thread 'tests::test_old_panic' panicked at src/lib.rs:10:5:
assertion `left == right` failed: old_panic_base_detail
  left: 1
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- tests::test_old_panic_v2 stdout ----
thread 'tests::test_old_panic_v2' panicked at src/lib.rs:25:5:
assertion `left == right` failed: new_panic_detail
  left: 3
 right: 4

failures:
    tests::test_old_panic
    tests::test_old_panic_v2

test result: FAILED. 0 passed; 2 failed; 0 ignored
";
    let structured = json!({
        "failures": [{
            "file": "src/lib.rs",
            "line": 25,
            "test": "tests::test_old_panic_v2",
            "message": "new_panic_detail",
        }],
        "failing_on_base": {
            "known": true,
            "old": [{
                "file": "src/lib.rs",
                "line": 10,
                "test": "tests::test_old_panic",
                "message": "old_panic_base_detail",
            }],
            "new": [{
                "file": "src/lib.rs",
                "line": 25,
                "test": "tests::test_old_panic_v2",
                "message": "new_panic_detail",
            }],
        }
    });
    let report = format_diagnostic_report(&structured, raw_494).expect("formatted report");
    assert!(
        !report.contains("old_panic_base_detail"),
        "base panic leaked:\n{report}"
    );
    assert!(!report.contains("left: 1"), "base left leaked:\n{report}");
    assert!(
        !report.contains("tests::test_old_panic\n"),
        "old summary leaked:\n{report}"
    );
    assert!(
        report.contains("tests::test_old_panic_v2"),
        "new test missing:\n{report}"
    );
    assert!(
        report.contains("new_panic_detail"),
        "new panic detail missing:\n{report}"
    );
    assert!(report.contains("left: 3"), "new left missing:\n{report}");

    // Monotonicity check across 300B..14.7KB + >=50% reduction on >=2048B and 14.7KB outputs
    let mut prev_len = 0usize;
    let short_raw = "\
---- tests::test_old_panic_v2 stdout ----
thread 'tests::test_old_panic_v2' panicked at src/lib.rs:25:5:
assertion `left == right` failed: new_panic_detail
  left: 3
 right: 4
";
    let short_out = format_diagnostic_report(&structured, short_raw).expect("short report");
    assert!(short_out.contains("new_panic_detail"), "{short_out}");
    assert!(short_out.contains("left: 3"), "{short_out}");

    let filler_line = "   Compiling padding-crate v0.1.0 (/work/repo/crates/pad)\n";
    let padded_new = "thread 'tests::test_old_panic_v2' panicked at src/lib.rs:25:5:\n";
    for target_len in [550usize, 700, 1200, 2048, 3072, 4096, 14700] {
        let mut raw = raw_494.to_string();
        while raw.len() < target_len {
            if raw.len().is_multiple_of(3) {
                raw.push_str(padded_new);
            } else {
                raw.push_str(filler_line);
            }
        }
        let out = format_diagnostic_report(&structured, &raw).expect("report");
        assert!(
            out.len() >= prev_len,
            "output shrank at {target_len} (raw {}): {} < {prev_len}",
            raw.len(),
            out.len()
        );
        prev_len = out.len();
        if target_len >= 2048 {
            assert!(
                out.len() * 2 <= raw.len(),
                "expected >=50% reduction at {target_len} (raw {}): {} vs {}",
                raw.len(),
                out.len(),
                raw.len()
            );
        }
    }

    // Large 14.7KB noisy multi-runner output check
    let mut big_lines = Vec::new();
    for i in 0..180 {
        big_lines.push(format!(
            "   Compiling noisy-crate-{i} v0.1.0 (/work/repo/crates/n{i})"
        ));
    }
    for i in 0..40 {
        big_lines.push(format!(
            "____ test_old_param_{i} ____\nE       AssertionError: old_base_{i}\ntests/old.py:{i}: AssertionError"
        ));
    }
    big_lines.push(raw_494.to_string());
    let big_raw = big_lines.join("\n");
    assert!(big_raw.len() >= 14_000, "got {}", big_raw.len());
    let big_report = format_diagnostic_report(&structured, &big_raw).expect("big report");
    assert!(
        big_report.len() * 2 <= big_raw.len(),
        "expected >=50% reduction on 14.7KB: {} vs {}",
        big_report.len(),
        big_raw.len()
    );
    assert!(big_report.contains("new_panic_detail"), "{big_report}");
}

#[test]
fn contains_token_handles_boundaries_and_utf8_safely() {
    assert!(contains_token("error[e0308]: mismatched", "e0308"));
    assert!(contains_token(
        "tests::test_old_panic stdout",
        "tests::test_old_panic"
    ));
    assert!(!contains_token(
        "---- tests::test_old_panic_v2 stdout ----",
        "tests::test_old_panic"
    ));
    assert!(!contains_token("assertionerror: x", "error"));
    assert!(!contains_token("old_vitest_error_detail", "error"));
    assert!(contains_token(
        "✓ ❯ tests/old.test.ts:10:5 ●",
        "tests/old.test.ts"
    ));
    assert!(contains_token("❯foo ❯ bar", "❯"));
    assert!(!contains_token("✓_foo", "✓"));
}

#[test]
fn trim_diagnostic_slice_and_report_remediate_r4_adversarial_leaks_and_parity() {
    // 1. vitest arbitrary <Name>Error: / <Name>Exception: on shared file with unshared error_code
    let vitest_new = vec![json!({
        "file": "tests/shared.test.ts",
        "test": "new case",
        "error_code": "AssertionError",
    })];
    let vitest_old = vec![json!({
        "file": "tests/shared.test.ts",
        "test": "old case",
    })];
    let vitest_raw = "\
 FAIL  tests/shared.test.ts > suite > old case
SyntaxError: old_vitest_syntax_leak
RangeError: old_vitest_range_leak
EvalError: old_vitest_eval_leak
URIError: old_vitest_uri_leak
AggregateError: old_vitest_agg_leak
ZodError: old_vitest_zod_leak
CustomException: old_vitest_custom_exception_leak
pkg.CustomError: old_vitest_dotted_error_leak

SyntaxError: old_vitest_after_blank_leak
 ❯ tests/shared.test.ts:10:5

 FAIL  tests/shared.test.ts > suite > new case
AssertionError: new_vitest_detail
 ❯ tests/shared.test.ts:25:5
";
    let vitest_sliced = trim_diagnostic_slice(vitest_raw, &vitest_new, &vitest_old, 4096);
    for leak in [
        "old_vitest_syntax_leak",
        "old_vitest_range_leak",
        "old_vitest_eval_leak",
        "old_vitest_uri_leak",
        "old_vitest_agg_leak",
        "old_vitest_zod_leak",
        "old_vitest_custom_exception_leak",
        "old_vitest_dotted_error_leak",
        "old_vitest_after_blank_leak",
    ] {
        assert!(!vitest_sliced.contains(leak), "{leak}: {vitest_sliced}");
    }
    assert!(
        vitest_sliced.contains("new_vitest_detail"),
        "{vitest_sliced}"
    );

    // 2. Go --- FAIL: blank line before goroutine N [running]:, stack frames, and panic:
    let go_new = vec![json!({
        "file": "pkg/a_test.go",
        "test": "TestNewPanic",
    })];
    let go_old = vec![json!({
        "file": "pkg/a_test.go",
        "test": "TestOldPanic",
    })];
    let go_raw = "\
--- FAIL: TestOldPanic (0.00s)
panic: old_go_panic_leak [recovered]
\tpanic: old_go_panic_leak

goroutine 19 [running]:
testing.tRunner.func1.2({0x100, 0x200})
\t/usr/local/go/src/testing/testing.go:1632 +0x230
panic: old_secondary_panic_leak

panic: old_tertiary_panic_after_blank_leak
--- FAIL: TestNewPanic (0.00s)
panic: new_go_panic_detail
";
    let go_sliced = trim_diagnostic_slice(go_raw, &go_new, &go_old, 4096);
    for leak in [
        "TestOldPanic",
        "old_go_panic_leak",
        "old_secondary_panic_leak",
        "old_tertiary_panic_after_blank_leak",
    ] {
        assert!(!go_sliced.contains(leak), "{leak}: {go_sliced}");
    }
    assert!(go_sliced.contains("TestNewPanic"), "{go_sliced}");
    assert!(go_sliced.contains("new_go_panic_detail"), "{go_sliced}");

    // 3. pytest Captured stderr/stdout/log containing FAILED / FAIL / --- FAIL: / error[
    let py_new = vec![json!({
        "file": "tests/test_new.py",
        "test": "test_new_param[case2]",
        "error_code": "AssertionError",
    })];
    let py_old = vec![json!({
        "file": "tests/test_old.py",
        "test": "test_old_param[case1]",
    })];
    let py_raw = "\
____ test_old_param[case1] ____
----------------------------- Captured stderr call -----------------------------
FAILED subprocess check: old_captured_subproc_leak
FAIL old_captured_fail_leak
--- FAIL: OldCapturedGoLeak
error[E0308]: old_captured_rustc_leak
____ test_new_param[case2] ____
E       AssertionError: new_param_detail
";
    let py_sliced = trim_diagnostic_slice(py_raw, &py_new, &py_old, 4096);
    for leak in [
        "old_captured_subproc_leak",
        "old_captured_fail_leak",
        "OldCapturedGoLeak",
        "old_captured_rustc_leak",
    ] {
        assert!(!py_sliced.contains(leak), "{leak}: {py_sliced}");
    }
    assert!(py_sliced.contains("test_new_param[case2]"), "{py_sliced}");
    assert!(py_sliced.contains("new_param_detail"), "{py_sliced}");

    // 4. CRLF interior line normalization & 5. explicit base_failures_suppressed: 0
    let mut crlf_lines = vec!["error[E0425]: old_crlf_leak at src/old.rs:1:1".to_string()];
    let mut diag_new = Vec::new();
    for i in 0..12 {
        crlf_lines.push(format!("error[E0308]: msg_{i} at src/f{i}.rs:1:1"));
        crlf_lines.push(format!(" --> src/f{i}.rs:1:1"));
        diag_new.push(json!({
            "file": format!("src/f{i}.rs"),
            "line": 1,
            "error_code": "E0308",
            "message": format!("msg_{i}"),
        }));
    }
    let crlf_raw = crlf_lines.join("\r\n") + "\r\n";
    let structured_zero = json!({
        "failing_on_base": {
            "known": true,
            "old": [{"file": "src/old.rs", "line": 1, "error_code": "E0425"}],
            "new": diag_new,
        },
        "diagnostics": {
            "new_failures_count": 12,
            "base_failures_suppressed": 0,
            "new_failures": diag_new,
            "commits": [{"sha": "abc1234", "message": "update f0"}],
            "decisions": [{"id": "d1", "summary": "keep strict"}],
            "lessons": [{"id": "l1", "title": "check E0308"}],
        }
    });
    let report = format_diagnostic_report(&structured_zero, &crlf_raw).expect("report");
    assert!(!report.contains('\r'), "CR leaked in report: {report:?}");
    assert!(!report.contains("old_crlf_leak"), "{report}");
    assert!(
        report.starts_with("[diagnostics: 12 new failure(s), 0 base failure(s) suppressed]"),
        "{report}"
    );
}

#[test]
fn trim_diagnostic_slice_and_report_remediate_r5_adversarial_leaks_and_parity() {
    // 1. a5_go_standalone_panic_goroutine: standalone panic + blank + goroutine N [running]: + stack + secondary panic
    let a5_new = vec![json!({
        "file": "pkg/new_test.go",
        "symbol": "NewFn",
    })];
    let a5_old = vec![json!({
        "file": "pkg/old_test.go",
        "symbol": "OldFn",
    })];
    let a5_raw = "\
panic: old_standalone_panic

goroutine 19 [running]:
pkg.OldFn()
\t/work/pkg/old_test.go:10 +0x20
panic: old_secondary_leak

panic: new_standalone_panic
goroutine 21 [running]:
pkg.NewFn()
\t/work/pkg/new_test.go:30 +0x10
";
    let a5_sliced = trim_diagnostic_slice(a5_raw, &a5_new, &a5_old, 4096);
    assert!(
        !a5_sliced.contains("old_standalone_panic"),
        "a5 old standalone panic leaked:\n{a5_sliced}"
    );
    assert!(
        !a5_sliced.contains("old_secondary_leak"),
        "a5 old secondary panic leaked:\n{a5_sliced}"
    );
    assert!(
        a5_sliced.contains("new_standalone_panic"),
        "a5 missing new standalone panic:\n{a5_sliced}"
    );
    assert!(
        a5_sliced.contains("pkg.NewFn()"),
        "a5 missing new goroutine stack:\n{a5_sliced}"
    );

    // 2. a1_standalone_named_errors_no_blank: consecutive standalone SyntaxError + TypeError with no blank line
    let a1_new = vec![json!({
        "file": "tests/new.ts",
        "error_code": "TypeError",
    })];
    let a1_old = vec![json!({
        "file": "tests/old.ts",
        "error_code": "SyntaxError",
    })];
    let a1_raw = "\
SyntaxError: old_syntax_err in tests/old.ts:5
TypeError: new_type_err in tests/new.ts:10
";
    let a1_sliced = trim_diagnostic_slice(a1_raw, &a1_new, &a1_old, 4096);
    assert!(
        !a1_sliced.contains("old_syntax_err"),
        "a1 old SyntaxError leaked:\n{a1_sliced}"
    );
    assert!(
        a1_sliced.contains("new_type_err"),
        "a1 new TypeError was suppressed:\n{a1_sliced}"
    );

    // 3. a6_vitest_caused_by_and_serialized_error: Caused by: and Serialized Error: inside FAIL block,
    //    and plain Caused by: / Serialized Error: outside a failure block do not swallow subsequent failures
    let a6_new = vec![json!({
        "file": "tests/shared.test.ts",
        "test": "new case",
        "error_code": "AssertionError",
    })];
    let a6_old = vec![json!({
        "file": "tests/shared.test.ts",
        "test": "old case",
    })];
    let a6_raw = "\
 FAIL  tests/shared.test.ts > suite > old case
SyntaxError: old_top_err
Caused by: TypeError: old_caused_by_leak
Serialized Error: { code: 'OLD_ERR' }

 FAIL  tests/shared.test.ts > suite > new case
AssertionError: new_vitest_ok
";
    let a6_sliced = trim_diagnostic_slice(a6_raw, &a6_new, &a6_old, 4096);
    assert!(
        !a6_sliced.contains("old_top_err"),
        "a6 old_top_err leaked:\n{a6_sliced}"
    );
    assert!(
        !a6_sliced.contains("old_caused_by_leak"),
        "a6 old_caused_by_leak leaked:\n{a6_sliced}"
    );
    assert!(
        !a6_sliced.contains("OLD_ERR"),
        "a6 OLD_ERR leaked:\n{a6_sliced}"
    );
    assert!(
        a6_sliced.contains("new_vitest_ok"),
        "a6 missing new_vitest_ok:\n{a6_sliced}"
    );

    let a6_outside_raw = "\
Caused by: note mentioning tests/shared.test.ts old case
Serialized Error: context mentioning tests/shared.test.ts old case
TypeError: new_standalone_after_caused_by in tests/other.ts:12
";
    let a6_outside_new = vec![json!({
        "file": "tests/other.ts",
        "error_code": "TypeError",
    })];
    let a6_outside_sliced = trim_diagnostic_slice(a6_outside_raw, &a6_outside_new, &a6_old, 4096);
    assert!(
        a6_outside_sliced.contains("new_standalone_after_caused_by"),
        "plain Caused by / Serialized Error outside failure block swallowed next line:\n{a6_outside_sliced}"
    );

    // 4. a9_fob_missing_new_key_with_failures: omitted `new` or `new: null` falls back to `failures`,
    //    while `new: []` reports 0 new failures
    for fob_val in [
        json!({"known": true, "old": [{"file": "src/old.rs"}]}),
        json!({"known": true, "old": [{"file": "src/old.rs"}], "new": null}),
    ] {
        let structured_a9 = json!({
            "failing_on_base": fob_val,
            "failures": [{
                "file": "src/new.rs",
                "line": 10,
                "error_code": "E0308",
                "message": "type mismatch"
            }]
        });
        let report_a9 = format_diagnostic_report(
            &structured_a9,
            "error[E0308]: type mismatch at src/new.rs:10:1\n",
        )
        .expect("a9 report");
        assert!(
            report_a9.starts_with("[diagnostics: 1 new failure(s), 1 base failure(s) suppressed]"),
            "a9 expected 1 new failure:\n{report_a9}"
        );
        assert!(
            report_a9.contains("src/new.rs:10 [E0308] type mismatch"),
            "a9 missing fallback failure label:\n{report_a9}"
        );
    }
    let structured_a9_empty = json!({
        "failing_on_base": {"known": true, "old": [{"file": "src/old.rs"}], "new": []},
        "failures": [{"file": "src/new.rs", "line": 10, "error_code": "E0308", "message": "type mismatch"}]
    });
    let report_a9_empty = format_diagnostic_report(
        &structured_a9_empty,
        "error[E0308]: type mismatch at src/new.rs:10:1\n",
    )
    .expect("a9 empty report");
    assert!(
        report_a9_empty
            .starts_with("[diagnostics: 0 new failure(s), 1 base failure(s) suppressed]"),
        "a9 empty new array should report 0 new:\n{report_a9_empty}"
    );

    // 5. fp_lowercase_ident_error: camelCase/lowercase final segment like `lastError:` or `pkg.lastError:`
    //    does NOT match is_named_error_or_exception_line and must not be swallowed into an old FAIL block
    assert!(!is_named_error_or_exception_line("lastError: x"));
    assert!(!is_named_error_or_exception_line("pkg.lastError: x"));
    assert!(!is_named_error_or_exception_line("_CustomError: x"));
    assert!(is_named_error_or_exception_line("SyntaxError: x"));
    assert!(is_named_error_or_exception_line("pkg.CustomError: x"));

    let fp_new = vec![json!({
        "file": "tests/new.test.ts",
        "test": "new case",
    })];
    let fp_old = vec![json!({
        "file": "tests/old.test.ts",
        "test": "old case",
    })];
    let fp_raw = "\
 FAIL  tests/old.test.ts > suite > old case
SyntaxError: old_leak
lastError: new_failure_in_tests/new.test.ts new case
";
    let fp_sliced = trim_diagnostic_slice(fp_raw, &fp_new, &fp_old, 4096);
    assert!(
        !fp_sliced.contains("old_leak"),
        "fp old_leak leaked:\n{fp_sliced}"
    );
    assert!(
        fp_sliced.contains("lastError: new_failure_in_tests/new.test.ts new case"),
        "fp lowercase ident error was swallowed:\n{fp_sliced}"
    );
}

async fn prepare_stream_api(answer: Value) -> (String, Arc<StdMutex<Vec<Seen>>>) {
    let mut definition = echo_definition("stream");
    definition["name"] = json!("check");
    definition["attachments"] = json!(["checkout_snapshot"]);
    definition["command_hints"] = json!({"argument": "command", "patterns": ["^cargo check$"]});
    stub(Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => (200, json!({"tools": [definition.clone()]}).to_string()),
        ("POST", "/mcp/hosted-tools/check/call") => (200, answer.to_string()),
        _ => (404, "{}".to_string()),
    }))
    .await
}

#[tokio::test]
async fn fire_and_forget_prepare_sends_languages_dedups_by_repo_and_base_tree_and_swallows_errors()
{
    let (ws_url, sockets) = frames_service(vec![Step::Json(json!({
        "type": "result", "ran": true, "prepared": true, "exit": 0, "warm": false
    }))])
    .await;
    let (url, api_seen) = prepare_stream_api(json!({
        "stream": {
            "url": ws_url,
            "token": "call-token-prep",
            "protocol": "frames/1",
            "request": {
                "id": "call-prep-1",
                "repo_key": "repo-key-1",
                "cwd": "",
                "command": ":prepare",
                "prepare": true,
                "languages": ["rust", "typescript"],
                "timeout_s": 600,
                "wait_s": 5,
            }
        },
        "call": {"id": "call-prep-1"}
    }))
    .await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    std::fs::write(repo.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    std::fs::write(repo.path().join("package.json"), "{\"name\":\"x\"}\n").unwrap();
    let dedup = tempfile::tempdir().unwrap();

    // Prime command_hints cache via listing so command_hints_for_run knows `check` is enabled.
    let _ = check_tool(&client, &session).await;

    // 1) First :prepare triggers POST + WS with prepare=true & detected languages.
    assert!(
        fire_and_forget_prepare_with(
            &client,
            &session,
            repo.path(),
            Some(dedup.path()),
            Duration::from_secs(600),
        )
        .await,
        "a :prepare that ran and succeeded says so"
    );
    let calls_after_first: Vec<Seen> = api_seen
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.method == "POST")
        .cloned()
        .collect();
    assert_eq!(calls_after_first.len(), 1);
    assert_eq!(
        calls_after_first[0].body["arguments"]["command"],
        ":prepare"
    );
    assert_eq!(calls_after_first[0].body["arguments"]["prepare"], true);
    assert_eq!(calls_after_first[0].body["arguments"]["wait_seconds"], 5);
    assert_eq!(
        calls_after_first[0].body["arguments"]["languages"],
        json!(["rust", "typescript"])
    );
    {
        let sock = sockets.lock().unwrap();
        assert_eq!(sock.len(), 1);
        assert_eq!(sock[0].hello["prepare"], json!(true));
        assert_eq!(sock[0].hello["languages"], json!(["rust", "typescript"]));
    }

    // 2) Second :prepare on same (repo_key, base_tree) within 10m TTL is deduplicated.
    assert!(
        !fire_and_forget_prepare_with(
            &client,
            &session,
            repo.path(),
            Some(dedup.path()),
            Duration::from_secs(600),
        )
        .await,
        "a deduplicated :prepare did not run"
    );
    assert_eq!(
        api_seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.method == "POST")
            .count(),
        1
    );
    assert_eq!(sockets.lock().unwrap().len(), 1);

    // 3) Changing base_tree (a new commit) invalidates dedup and triggers a new :prepare.
    std::fs::write(repo.path().join("new.txt"), "commit\n").unwrap();
    git_here(repo.path(), &["add", "new.txt"]);
    git_here(
        repo.path(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "second",
        ],
    );
    assert!(
        fire_and_forget_prepare_with(
            &client,
            &session,
            repo.path(),
            Some(dedup.path()),
            Duration::from_secs(600),
        )
        .await,
        "a new base tree runs :prepare again"
    );
    assert_eq!(
        api_seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.method == "POST")
            .count(),
        2
    );
    assert_eq!(sockets.lock().unwrap().len(), 2);

    // 4) Silent error swallowing across 402, 429, 500, and worker exit-75 / closed WS.
    for status in [402u16, 429, 500] {
        let (err_url, err_seen) = stub(Arc::new(move |method, path, _| {
            if method == "GET" && path == "/mcp/hosted-tools" {
                (
                    200,
                    json!({"tools": [{
                        "name": "check",
                        "description": "Remote checks",
                        "input_schema": {"type": "object"},
                        "transport": {"kind": "stream"},
                        "attachments": ["checkout_snapshot"],
                        "command_hints": {"argument": "command", "patterns": ["^cargo check$"]}
                    }]})
                    .to_string(),
                )
            } else {
                (status, json!({"error": {"message": "ignored"}}).to_string())
            }
        }))
        .await;
        let err_client = client_in_workspace(&err_url);
        let (err_repo, err_session) = changed_checkout(&err_client).await;
        let _ = check_tool(&err_client, &err_session).await;
        assert!(
            !fire_and_forget_prepare_with(
                &err_client,
                &err_session,
                err_repo.path(),
                Some(dedup.path()),
                Duration::from_secs(600),
            )
            .await,
            "a :prepare the API refused ({status}) did not run"
        );
        assert_eq!(
            err_seen
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.method == "POST")
                .count(),
            1
        );
    }
    let (busy_ws, busy_sockets) = frames_service(vec![Step::Json(json!({
        "type": "result", "ran": false, "exit": 75
    }))])
    .await;
    let (busy_url, busy_seen) = prepare_stream_api(stream_answer(&busy_ws, "frames/1")).await;
    let busy_client = client_in_workspace(&busy_url);
    let (busy_repo, busy_session) = changed_checkout(&busy_client).await;
    let _ = check_tool(&busy_client, &busy_session).await;
    assert!(
        !fire_and_forget_prepare_with(
            &busy_client,
            &busy_session,
            busy_repo.path(),
            Some(dedup.path()),
            Duration::from_secs(600),
        )
        .await,
        "a :prepare a busy worker did not run is not reported as run"
    );
    assert_eq!(
        busy_seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.method == "POST")
            .count(),
        1
    );
    assert_eq!(busy_sockets.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fire_and_forget_prepare_dedups_concurrent_inflight_calls() {
    let (ws_url, sockets) = frames_service(vec![Step::Json(json!({
        "type": "result",
        "ran": true,
        "exit": 0,
        "seconds": 0.2
    }))])
    .await;
    let answer = stream_answer(&ws_url, "frames/1");
    let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let posts_clone = posts.clone();
    let (url, _seen) = stub(Arc::new(move |method, path, _| {
        if method == "GET" && path == "/mcp/hosted-tools" {
            (
                200,
                json!({"tools": [{
                    "name": "check",
                    "description": "Remote checks",
                    "input_schema": {"type": "object"},
                    "transport": {"kind": "stream"},
                    "attachments": ["checkout_snapshot"],
                    "command_hints": {"argument": "command", "patterns": ["^cargo check$"]}
                }]})
                .to_string(),
            )
        } else if method == "POST" && path == "/mcp/hosted-tools/check/call" {
            posts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            (200, answer.to_string())
        } else {
            (404, "{}".to_string())
        }
    }))
    .await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let _ = check_tool(&client, &session).await;
    let dedup = tempfile::tempdir().unwrap();

    // Two overlapping spawns (like SessionStart + PostToolUse) must only run ONE `:prepare`.
    let (first, second) = tokio::join!(
        fire_and_forget_prepare_with(
            &client,
            &session,
            repo.path(),
            Some(dedup.path()),
            Duration::from_secs(600),
        ),
        fire_and_forget_prepare_with(
            &client,
            &session,
            repo.path(),
            Some(dedup.path()),
            Duration::from_secs(600),
        ),
    );
    assert_eq!(
        posts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "concurrent :prepare calls must deduplicate before hitting the API/workspace lock"
    );
    assert!(
        first ^ second,
        "exactly one of two overlapping :prepare calls ran: {first} {second}"
    );
    assert_eq!(sockets.lock().unwrap().len(), 1);
}

/// Two workers for one checkout at the same moment: the first has created
/// its claim and not yet written its time when the second looks. The second
/// must count that claim as held, not as an expired stamp to remove, or both
/// send `:prepare`. A claim left empty or cut short for longer than a write
/// takes was abandoned, and an expired stamp is not held however recent.
#[test]
fn a_prewarm_claim_still_being_written_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let stamp = dir.path().join("checkout.stamp");
    let inflight = Duration::from_secs(120);
    let set_changed = |at: SystemTime| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stamp)
            .unwrap()
            .set_modified(at)
            .unwrap();
    };

    // Created, nothing written yet.
    std::fs::write(&stamp, "").unwrap();
    assert!(!claim_prewarm_inflight(&stamp, inflight));
    assert_eq!(std::fs::read_to_string(&stamp).unwrap(), "");

    // Part of a time written.
    std::fs::write(&stamp, "17").unwrap();
    assert!(!claim_prewarm_inflight(&stamp, inflight));
    assert_eq!(std::fs::read_to_string(&stamp).unwrap(), "17");

    // The same, untouched for longer than a write takes: abandoned.
    set_changed(SystemTime::now() - Duration::from_secs(30));
    assert!(claim_prewarm_inflight(&stamp, inflight));
    let until: u64 = std::fs::read_to_string(&stamp).unwrap().parse().unwrap();
    assert!(until > now_unix_secs());

    // A complete time that has just passed, written a second before it.
    let now = now_unix_secs();
    std::fs::write(&stamp, now.to_string()).unwrap();
    set_changed(std::time::UNIX_EPOCH + Duration::from_secs(now - 1));
    assert!(claim_prewarm_inflight(&stamp, inflight));
}

/// Two workers can look at the stamp a moment apart: the first look finds a
/// claim another worker has created but not yet written, and by the second
/// that claim is complete and live. The second look holds it, so only one
/// worker sends `:prepare`. A stamp may go only once its time has passed.
#[test]
fn a_prewarm_claim_finished_between_two_looks_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let stamp = dir.path().join("checkout.stamp");
    let meta = |path: &std::path::Path| std::fs::symlink_metadata(path).unwrap();

    // Complete and live at the second look, written just now.
    std::fs::write(&stamp, (now_unix_secs() + 120).to_string()).unwrap();
    assert!(!prewarm_stamp_may_go(&stamp, &meta(&stamp)));

    // Complete and live, but written long ago: still held.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stamp)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(30))
        .unwrap();
    assert!(!prewarm_stamp_may_go(&stamp, &meta(&stamp)));

    // Complete and passed, written a second before its time: it may go.
    let now = now_unix_secs();
    std::fs::write(&stamp, now.to_string()).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stamp)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(now - 1))
        .unwrap();
    assert!(prewarm_stamp_may_go(&stamp, &meta(&stamp)));

    // Not a regular file: never removed.
    #[cfg(unix)]
    {
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "0").unwrap();
        let link = dir.path().join("linked.stamp");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert!(!prewarm_stamp_may_go(&link, &meta(&link)));
    }
}

#[tokio::test]
async fn speculative_check_forwards_flag_and_429_does_not_poison_explicit_credit_cooldown() {
    let top_level = json!({ "tools": [], "speculative_checks": true });
    assert_eq!(parse_speculative_checks(&top_level), Some(true));
    let nested = json!({
        "tools": [{
            "name": "check",
            "command_hints": { "argument": "command", "patterns": ["^cargo check$"], "speculative_checks": false }
        }]
    });
    assert_eq!(parse_speculative_checks(&nested), Some(false));

    let (ws_url, sockets) = frames_service(vec![Step::Json(json!({
        "type": "result", "ran": true, "exit": 0, "cache": "miss"
    }))])
    .await;
    let call_answer = json!({
        "stream": {
            "url": ws_url,
            "token": "call-token-spec",
            "protocol": frames::PROTOCOL,
            "request": {
                "id": "call-spec-1",
                "command": "cargo check",
                "cwd": "",
                "env_names": [],
                "timeout_s": 60,
                "wait_s": 1,
                "pipefail": false,
                "repo_key": "repo-key-1",
                "speculative": true,
            },
        },
        "call": {"id": "c-spec-1", "speculative_credit_limit": 3, "credits_per_10s": 1},
    });
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_count_srv = call_count.clone();
    let (api_url, seen) = stub(Arc::new(move |method, path, _| match (method, path) {
        ("GET", "/mcp/hosted-tools") => {
            let mut def = echo_definition("stream");
            def["name"] = json!("check");
            def["attachments"] = json!(["checkout_snapshot"]);
            def["command_hints"]["speculative_checks"] = json!(true);
            (200, json!({"tools": [def]}).to_string())
        }
        ("POST", "/mcp/hosted-tools/check/call") => {
            let idx = call_count_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if idx == 0 {
                (200, call_answer.to_string())
            } else if idx == 1 {
                (
                    429,
                    json!({"error": {"message": "speculative cap reached"}}).to_string(),
                )
            } else {
                (200, call_answer.to_string())
            }
        }
        _ => (404, "{}".to_string()),
    }))
    .await;

    let client = client_in_workspace(&api_url);
    let (repo, session) = changed_checkout(&client).await;
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();

    // 1. Speculative call succeeds and forwards speculative: true in both API & hello.
    let status =
        run_speculative_check_with_snapshot(&client, &session, &snapshot, "", "cargo check", 3)
            .await;
    assert!(
        matches!(
            status,
            SpeculativeCallStatus::Completed {
                ran: true,
                exit: Some(0),
                ..
            }
        ),
        "{status:?}"
    );
    let post_body = seen
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.method == "POST")
        .unwrap()
        .body
        .clone();
    assert_eq!(post_body["arguments"]["speculative"], true);
    assert_eq!(post_body["arguments"]["wait_seconds"], 1);
    assert_eq!(sockets.lock().unwrap()[0].hello["speculative"], true);

    // 2. Speculative 429 returns RateLimited and does NOT trip explicit credit_cooldown.
    let limited =
        run_speculative_check_with_snapshot(&client, &session, &snapshot, "", "cargo check", 3)
            .await;
    assert!(
        matches!(
            limited,
            SpeculativeCallStatus::RateLimited { status: 429, .. }
        ),
        "{limited:?}"
    );

    // 3. Explicit call_api still goes through cleanly (never blocked by speculative 429).
    let tool = check_tool(&client, &session).await;
    let explicit = call_api(
        &client,
        &session,
        &tool,
        &json!({"command": "cargo check"}),
        Some(snapshot.identity()),
    )
    .await;
    assert!(
        explicit.is_ok(),
        "explicit check must not be blocked: {explicit:?}"
    );
}

// ---- A run with a key: joined again when its stream breaks ------------------------------------

/// The `info` frame a service that keeps runs sends once it asks its client for nothing more.
fn kept_frame() -> Step {
    Step::Json(
        json!({"type": "info", "kept": true, "text": "this run is kept for a minute if its stream breaks"}),
    )
}

fn accepted() -> Step {
    Step::Json(json!({"type": "info", "text": "accepted"}))
}

/// How many times the API was asked for a call of `check`. A request for the workspace's
/// session grant, made beside a check's first call, is not one.
fn posts(seen: &Arc<StdMutex<Vec<Seen>>>) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|s| s.method == "POST" && s.path == "/mcp/hosted-tools/check/call")
        .count()
}

/// What a run on a stream showed its caller, in order: its output, and this client's own lines.
fn shown(inbox: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Ok(event) = inbox.try_recv() {
        match event {
            Event::Output(bytes) => lines.push(String::from_utf8(bytes).unwrap()),
            Event::Notice(text) => lines.push(format!("[{text}]")),
            _ => {}
        }
    }
    lines
}

/// A run of `check` on a stand-in API and service, driven as `contextstream-mcp run` drives it.
struct KeptRun {
    client: ContextStreamClient,
    session: SessionManager,
    tool: HostedTool,
    checkout: Value,
    data: Value,
    snapshot: CheckoutSnapshot,
    api_seen: Arc<StdMutex<Vec<Seen>>>,
    sockets: Arc<StdMutex<Vec<SocketSeen>>>,
    _repo: tempfile::TempDir,
}

impl KeptRun {
    async fn begin(scripts: Vec<Vec<Step>>) -> Self {
        let (ws_url, sockets) = scripted_service(scripts).await;
        let (url, api_seen) = stream_api(stream_answer(&ws_url, "frames/1")).await;
        let client = client_in_workspace(&url);
        let (repo, session) = changed_checkout(&client).await;
        let tool = check_tool(&client, &session).await;
        let pending = begun(&session, &tool).await;
        let checkout = pending.identity.clone();
        let data = call_api(
            &client,
            &session,
            &tool,
            &json!({"command": "run the thing"}),
            Some(checkout.clone()),
        )
        .await
        .unwrap();
        let snapshot = pending.finish().await.unwrap();
        Self {
            client,
            session,
            tool,
            checkout,
            data,
            snapshot,
            api_seen,
            sockets,
            _repo: repo,
        }
    }

    /// Drive the run to its end; `stop` is given by whoever holds its other end.
    async fn drive(
        &self,
        stop: frames::Stop,
        events: tokio::sync::mpsc::UnboundedSender<Event>,
    ) -> Result<Driven, NoResult> {
        let call = stream_call(&self.data).unwrap();
        let arguments = json!({"command": "run the thing"});
        drive_run(
            &call,
            &self.snapshot,
            Delivery::Streamed,
            events,
            stop,
            || async {
                call_api(
                    &self.client,
                    &self.session,
                    &self.tool,
                    &arguments,
                    Some(self.checkout.clone()),
                )
                .await
                .map_err(|refusal| refusal.reason())
            },
        )
        .await
    }

    fn sockets(&self) -> Vec<SocketSeen> {
        self.sockets.lock().unwrap().clone()
    }

    /// The closing frame the service read on socket `index`, once it has read
    /// one. The client gives the service two seconds of its own to answer its
    /// closing frame and then goes on, so on a busy host the service can read
    /// that frame after the call is over. It is waited for, a minute at most,
    /// which only catches a closing frame that was never sent.
    async fn closed(&self, index: usize) -> Option<(u16, String)> {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let closed = self.sockets()[index].closed.lock().unwrap().clone();
            if closed.is_some() || std::time::Instant::now() >= deadline {
                return closed;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[tokio::test]
async fn a_clean_run_has_a_key_in_its_hello_and_is_one_call_as_before() {
    let run = KeptRun::begin(vec![vec![
        accepted(),
        kept_frame(),
        Step::Output("one\n"),
        Step::Output("two\n"),
        Step::Json(json!({"type": "result", "ran": true, "exit": 3, "seconds": 1.5})),
    ]])
    .await;
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let driven = run.drive(frames::Stop::never(), events).await.unwrap();
    assert_eq!(
        (driven.frame["ran"].clone(), driven.frame["exit"].clone()),
        (json!(true), json!(3))
    );
    assert_eq!(driven.joined_call, None, "the first call got the result");
    assert_eq!(shown(&mut inbox), ["one\n", "two\n"]);
    let sockets = run.sockets();
    assert_eq!(sockets.len(), 1);
    let key = sockets[0].hello["run_key"].as_str().expect("a key");
    assert!(key.starts_with("r-") && key.len() == 34, "{key}");
    assert!(sockets[0].hello.get("have").is_none());
    assert_eq!(posts(&run.api_seen), 1);
}

#[tokio::test]
async fn a_stream_cut_mid_output_is_joined_by_a_new_call_and_the_output_is_whole_and_in_order() {
    let first = vec![accepted(), kept_frame(), Step::Output("one\n")];
    let holds = held(&first);
    let cut_short = encode_frame(b'O', b"two\n")[..6].to_vec();
    let run = KeptRun::begin(vec![
        [first, vec![Step::Raw(cut_short), Step::Close]].concat(),
        vec![
            Step::Joined,
            Step::Output("two\n"),
            Step::Output("three\n"),
            Step::Json(json!({"type": "result", "ran": true, "exit": 0, "seconds": 9.0})),
        ],
    ])
    .await;
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let driven = run.drive(frames::Stop::never(), events).await.unwrap();
    assert_eq!(
        (driven.frame["ran"].clone(), driven.frame["exit"].clone()),
        (json!(true), json!(0))
    );
    // Nothing twice, nothing lost, and one line where the stream broke.
    assert_eq!(
        shown(&mut inbox),
        [
            "one\n".to_string(),
            format!("[{REJOIN_NOTICE}]"),
            "two\n".to_string(),
            "three\n".to_string()
        ]
    );
    // The call that came back: a new call of the API, the same key, and what was held.
    assert_eq!(posts(&run.api_seen), 2);
    assert!(driven.joined_call.is_some());
    let sockets = run.sockets();
    assert_eq!(sockets.len(), 2);
    assert_eq!(sockets[1].hello["run_key"], sockets[0].hello["run_key"]);
    assert!(sockets[0].hello.get("have").is_none());
    assert_eq!(sockets[1].hello["have"], json!(holds));
    assert_eq!(sockets[1].pack_start, b"PACK", "the pack is sent as always");
    // Apart from the key and what is held, the two hellos are the same.
    let mut back = sockets[1].hello.clone();
    back.as_object_mut().unwrap().remove("have");
    assert_eq!(back, sockets[0].hello);
}

#[tokio::test]
async fn a_cut_after_which_the_run_is_gone_ends_with_the_reason() {
    let run = KeptRun::begin(vec![
        vec![accepted(), kept_frame(), Step::Output("one\n"), Step::Close],
        // The service no longer has the run: it starts it again, from its first frame.
        vec![accepted(), kept_frame(), Step::Output("one\n")],
    ])
    .await;
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let failure = run.drive(frames::Stop::never(), events).await.unwrap_err();
    assert_eq!(failure.reason, "the connection ended before a result");
    let ended = failure.ended.clone().expect("how the stream ended");
    assert!(
        ended.starts_with("the stream was cut ")
            && ended.ends_with(" s into the call, with no closing exchange"),
        "{ended}"
    );
    assert_eq!(
        failure.not_joined.as_deref(),
        Some("the service no longer had it")
    );
    assert!(!failure.stopped);
    assert_eq!(
        failure.how(),
        format!("{ended}; the run could not be joined again: the service no longer had it")
    );
    assert_eq!(
        failure.words(),
        format!("the connection ended before a result: {}", failure.how())
    );
    // The output is not shown a second time.
    assert_eq!(
        shown(&mut inbox),
        ["one\n".to_string(), format!("[{REJOIN_NOTICE}]")]
    );
    // One call came back and was closed with a closing frame, so what the service started
    // stops at once; no further call is made for a run that is gone.
    let sockets = run.sockets();
    assert_eq!(sockets.len(), 2);
    assert_eq!(posts(&run.api_seen), 2);
    assert_eq!(run.closed(1).await, Some((1000, "stopped".to_string())));
}

#[tokio::test]
async fn a_stop_by_the_person_closes_cleanly_and_no_call_comes_back() {
    let run = KeptRun::begin(vec![vec![accepted(), kept_frame(), Step::Output("one\n")]]).await;
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let (stopper, stop) = frames::stop_switch();
    let person = async {
        while let Some(event) = inbox.recv().await {
            if matches!(event, Event::Output(_)) {
                break;
            }
        }
        stopper.stop();
    };
    let (result, ()) = tokio::join!(run.drive(stop, events), person);
    let failure = result.unwrap_err();
    assert!(failure.stopped, "{failure:?}");
    assert_eq!(failure.not_joined, None);
    // The service is told with a normal close, which it never takes for a stream that broke.
    let sockets = run.sockets();
    assert_eq!(sockets.len(), 1);
    assert_eq!(run.closed(0).await, Some((1000, "stopped".to_string())));
    assert_eq!(posts(&run.api_seen), 1);
    assert!(
        shown(&mut inbox).is_empty(),
        "no line says it is joined again"
    );
}

#[tokio::test]
async fn a_service_that_knows_nothing_of_kept_runs_ends_as_before_with_how_the_stream_ended() {
    // It reads the hello it knows, ignores the key, and never says `kept`.
    let run = KeptRun::begin(vec![vec![accepted(), Step::Output("one\n"), Step::Close]]).await;
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let failure = run.drive(frames::Stop::never(), events).await.unwrap_err();
    assert_eq!(failure.reason, "the connection ended before a result");
    assert!(failure.ended.is_some());
    assert_eq!(failure.not_joined, None, "no call came back");
    assert_eq!(shown(&mut inbox), ["one\n"]);
    assert_eq!(run.sockets().len(), 1);
    assert_eq!(posts(&run.api_seen), 1);
}

#[tokio::test]
async fn a_run_whose_machine_does_not_answer_at_first_is_joined_at_a_later_try() {
    // Ticket c965d86d: the machine's door answered 502 for a while after the stream was closed,
    // and the run went on there.
    let run = KeptRun::begin(vec![
        vec![accepted(), kept_frame(), Step::Output("one\n"), Step::Close],
        vec![
            Step::Joined,
            Step::Output("two\n"),
            Step::Json(json!({"type": "result", "ran": true, "exit": 0, "seconds": 9.0})),
        ],
    ])
    .await;
    let call = stream_call(&run.data).unwrap();
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let asked = std::cell::Cell::new(0);
    let arguments = json!({"command": "run the thing"});
    let (held, arguments) = (&run, &arguments);
    let started = Instant::now();
    let driven = drive_run(
        &call,
        &run.snapshot,
        Delivery::Streamed,
        events,
        frames::Stop::never(),
        || {
            asked.set(asked.get() + 1);
            let refused = asked.get() <= 3;
            async move {
                if refused {
                    return Err("the worker answered 502".to_string());
                }
                call_api(
                    &held.client,
                    &held.session,
                    &held.tool,
                    arguments,
                    Some(held.checkout.clone()),
                )
                .await
                .map_err(|refusal| refusal.reason())
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (driven.frame["ran"].clone(), driven.frame["exit"].clone()),
        (json!(true), json!(0))
    );
    assert!(driven.joined_call.is_some());
    assert_eq!(asked.get(), 4, "three answered 502, the fourth joined");
    assert!(
        started.elapsed() >= REJOIN_UNIT * REJOIN_AT[3],
        "the fourth try at its own time"
    );
    assert_eq!(
        shown(&mut inbox),
        [
            "one\n".to_string(),
            format!("[{REJOIN_NOTICE}]"),
            "two\n".to_string()
        ],
        "one line for the break, not one for each try"
    );
    let sockets = run.sockets();
    assert_eq!(sockets.len(), 2);
    assert_eq!(sockets[1].hello["run_key"], sockets[0].hello["run_key"]);
}

/// The gateway's answer on the stream of a call whose machine's door did not open.
fn door_answered(status: u16) -> Step {
    Step::Json(json!({"type": "result", "ran": false, "exit": 75,
        "refused": format!("the worker answered {status}")}))
}

#[tokio::test]
async fn a_run_whose_machines_door_does_not_open_at_first_is_joined_at_a_later_try() {
    // Production, 2026-12-22 12:19Z: a cargo test's stream was cut 668 s into the call. The call that
    // came back was answered 504 by the machine's door, on its own stream, and the run was given up
    // on and started again, while it went on where it was.
    let run = KeptRun::begin(vec![
        vec![accepted(), kept_frame(), Step::Output("one\n"), Step::Close],
        vec![door_answered(504)],
        vec![door_answered(502)],
        vec![
            Step::Joined,
            Step::Output("two\n"),
            Step::Json(json!({"type": "result", "ran": true, "exit": 0, "seconds": 9.0})),
        ],
    ])
    .await;
    let call = stream_call(&run.data).unwrap();
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let arguments = json!({"command": "run the thing"});
    let (held, arguments) = (&run, &arguments);
    let started = Instant::now();
    let driven = drive_run(
        &call,
        &run.snapshot,
        Delivery::Streamed,
        events,
        frames::Stop::never(),
        || async move {
            call_api(
                &held.client,
                &held.session,
                &held.tool,
                arguments,
                Some(held.checkout.clone()),
            )
            .await
            .map_err(|refusal| refusal.reason())
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (driven.frame["ran"].clone(), driven.frame["exit"].clone()),
        (json!(true), json!(0)),
        "the run's own result, not the door's answer"
    );
    assert!(driven.joined_call.is_some());
    assert!(
        started.elapsed() >= REJOIN_UNIT * REJOIN_AT[2],
        "the third try at its own time"
    );
    assert_eq!(
        shown(&mut inbox),
        [
            "one\n".to_string(),
            format!("[{REJOIN_NOTICE}]"),
            "two\n".to_string()
        ],
        "every byte once, and one line for the break"
    );
    let sockets = run.sockets();
    assert_eq!(sockets.len(), 4);
    for back in &sockets[1..] {
        assert_eq!(back.hello["run_key"], sockets[0].hello["run_key"]);
        assert_eq!(
            back.hello["have"], sockets[1].hello["have"],
            "a door's answer is no part of the run"
        );
    }
}

#[tokio::test]
async fn a_run_whose_machines_door_stays_shut_is_given_up_on_with_the_doors_answer() {
    let mut calls = vec![vec![
        accepted(),
        kept_frame(),
        Step::Output("one\n"),
        Step::Close,
    ]];
    calls.extend(REJOIN_AT.iter().map(|_| vec![door_answered(504)]));
    let run = KeptRun::begin(calls).await;
    let call = stream_call(&run.data).unwrap();
    let (events, _inbox) = tokio::sync::mpsc::unbounded_channel();
    let arguments = json!({"command": "run the thing"});
    let (held, arguments) = (&run, &arguments);
    let failure = drive_run(
        &call,
        &run.snapshot,
        Delivery::Streamed,
        events,
        frames::Stop::never(),
        || async move {
            call_api(
                &held.client,
                &held.session,
                &held.tool,
                arguments,
                Some(held.checkout.clone()),
            )
            .await
            .map_err(|refusal| refusal.reason())
        },
    )
    .await
    .unwrap_err();
    let not_joined = failure.not_joined.clone().unwrap();
    assert!(
        not_joined.starts_with("the worker answered 504 (") && not_joined.contains(" tries in "),
        "{not_joined}"
    );
    assert!(run.sockets().len() > 2, "tried more than once");
}

#[tokio::test]
async fn a_run_that_cannot_be_asked_for_again_is_tried_through_the_window_and_then_given_up_on() {
    let run = KeptRun::begin(vec![vec![
        accepted(),
        kept_frame(),
        Step::Output("one\n"),
        Step::Close,
    ]])
    .await;
    let call = stream_call(&run.data).unwrap();
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let asked = std::cell::Cell::new(0);
    let started = Instant::now();
    let failure = drive_run(
        &call,
        &run.snapshot,
        Delivery::Streamed,
        events,
        frames::Stop::never(),
        || {
            asked.set(asked.get() + 1);
            async { Err("the call was not taken".to_string()) }
        },
    )
    .await
    .unwrap_err();
    // Ticket c965d86d: two tries two seconds apart met a machine that could not answer for longer.
    assert_eq!(
        asked.get(),
        REJOIN_AT.len(),
        "once at each time of the window"
    );
    assert!(
        started.elapsed() >= REJOIN_UNIT * REJOIN_AT[REJOIN_AT.len() - 1],
        "spread over the window, not at once"
    );
    assert!(started.elapsed() < REJOIN_UNIT * REJOIN_WINDOW + Duration::from_secs(5));
    let not_joined = failure.not_joined.clone().unwrap();
    assert!(
        not_joined.starts_with("the call was not taken (8 tries in ")
            && not_joined.ends_with(" s)"),
        "{not_joined}"
    );
    assert_eq!(
        shown(&mut inbox),
        ["one\n".to_string(), format!("[{REJOIN_NOTICE}]")],
        "one line for the break, not one for each try"
    );
    assert_eq!(run.sockets().len(), 1);
}

#[tokio::test]
async fn a_check_whose_stream_is_cut_is_joined_and_returns_what_the_run_made() {
    let first = vec![accepted(), kept_frame()];
    let holds = held(&first);
    let (ws_url, sockets) = scripted_service(vec![
        [first, vec![Step::Close]].concat(),
        vec![Step::Joined, Step::Json(made_result())],
    ])
    .await;
    let (url, api_seen) = stream_api(stream_answer(&ws_url, "frames/1")).await;
    let client = client_in_workspace(&url);
    let (repo, session) = changed_checkout(&client).await;
    let tool = check_tool(&client, &session).await;
    let channel = Arc::new(Recording::default());
    let peer = crate::peer::CallPeer::new(channel.clone(), Some(json!("progress-9")), false);
    let result = crate::peer::run_with_call_peer(
        peer,
        run(
            &client,
            &session,
            &tool,
            json!({"command": "run the thing"}),
        ),
    )
    .await;
    let result = unnamed(&repo, result);
    assert_eq!(text_of(&result), ["1 test failed"]);
    assert_eq!(posts(&api_seen), 2);
    let sockets = sockets.lock().unwrap().clone();
    assert_eq!(sockets.len(), 2);
    assert_eq!(sockets[1].hello["run_key"], sockets[0].hello["run_key"]);
    assert_eq!(sockets[1].hello["have"], json!(holds));
    // The caller is told as progress, in this client's own words.
    let sent = channel.sent.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|(_, params)| params["message"] == REJOIN_NOTICE),
        "{sent:?}"
    );
}

// ---- The session grant: calls on one kept session ----------------------------------------------

#[path = "hosted_tools_grant_tests.rs"]
mod grant;

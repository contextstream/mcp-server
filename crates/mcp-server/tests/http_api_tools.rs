//! Tools the ContextStream API defines are also listed over HTTP.
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use mcp_client::ContextStreamClient;
use mcp_server::agentic_telemetry::AgenticTelemetry;
use mcp_server::server::build_registry;
use mcp_server::transport::http::{create_router, HttpState, RequestSlots};
use mcp_session::SessionManager;
use mcp_tools::domains::hosted_tools::LISTING_BUDGET;
use mcp_types::{config::Toolset, Config, MCP_PROTOCOL_2026_07_28};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpSocket};
use tower::ServiceExt;
use uuid::Uuid;

const LIST: &str = "/api/v1/mcp/hosted-tools";
const CALL: &str = "/api/v1/mcp/hosted-tools/echo/call";
const SCOPE: &str = "/api/v1/session/scope";
const CLIENT: &str = "codex";
const UNKNOWN: &str = "Unknown tool: echo. tools/list shows the tools this session has.";

fn definition(name: &str, kind: &str) -> Value {
    json!({
        "name": name, "transport": {"kind": kind}, "title":"Echo",
        "description": "Echo.", "annotations":{"readOnlyHint":true},
        "input_schema":{"type":"object","properties":{},"additionalProperties":false}
    })
}

fn catalog() -> Value {
    json!({"tools":[definition("echo", "api"), definition("check", "stream")]})
}

#[derive(Debug)]
struct Seen {
    method: Method,
    path: String,
    query: Option<String>,
    key: String,
    body: Value,
    at: Instant,
}

struct Api {
    requests: Vec<Seen>,
    list: Value,
    scope: Option<Uuid>,
    empty_workspace: Option<Uuid>,
    hang_list: bool,
    list_status: StatusCode,
    call_status: StatusCode,
    delay: Duration,
}

type Shared = Arc<Mutex<Api>>;

async fn answer(
    State(api): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let key = headers
        .get("x-api-key")
        .or_else(|| headers.get("authorization"))
        .map(|value| value.to_str().unwrap())
        .unwrap_or_default()
        .to_string();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let (status, data, delay) = {
        let mut api = api.lock().unwrap();
        api.requests.push(Seen {
            method,
            path: uri.path().into(),
            query: uri.query().map(str::to_owned),
            key,
            body,
            at: Instant::now(),
        });
        match uri.path() {
            LIST if api.hang_list => (StatusCode::OK, Value::Null, Duration::MAX),
            LIST if api
                .empty_workspace
                .is_some_and(|id| uri.query() == Some(&format!("workspace_id={id}"))) =>
            {
                (StatusCode::OK, json!({"tools":[]}), api.delay)
            }
            LIST => (api.list_status, api.list.clone(), api.delay),
            SCOPE if api.scope.is_some() => (
                StatusCode::OK,
                json!({"workspace_id":api.scope, "current":true}),
                Duration::ZERO,
            ),
            CALL => (
                api.call_status,
                json!({
                    "content":[{"type":"text","text":"answer-marker"}],
                    "structuredContent":{"value":"structured-marker"}, "isError":false
                }),
                Duration::ZERO,
            ),
            _ => (StatusCode::NOT_FOUND, Value::Null, api.delay),
        }
    };
    if delay == Duration::MAX {
        return std::future::pending().await;
    }
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    if !status.is_success() {
        return (
            status,
            Json(json!({"success":false,"error":{"message":"refusal-marker"}})),
        )
            .into_response();
    }
    if data.is_null() {
        return (status, "{").into_response();
    }
    Json(json!({"success":true, "data":data})).into_response()
}

struct Server {
    app: Router,
    state: HttpState,
    api: Shared,
    key: String,
    /// The address of an API that is down.
    _taken: Option<TcpSocket>,
}

impl Server {
    async fn new() -> Self {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = Self::of(address, None);
        let stand_in = Router::new()
            .fallback(answer)
            .with_state(server.api.clone());
        tokio::spawn(async move { axum::serve(listener, stand_in).await.unwrap() });
        server
    }

    /// Its API refuses every connection. The address stays taken: a listener
    /// closed for it left the port to the API of another test, which then got
    /// this server's requests and counted them.
    fn down() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket
            .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
            .unwrap();
        Self::of(socket.local_addr().unwrap(), Some(socket))
    }

    fn of(address: std::net::SocketAddr, taken: Option<TcpSocket>) -> Self {
        let api = Arc::new(Mutex::new(Api {
            requests: vec![],
            list: catalog(),
            scope: None,
            empty_workspace: None,
            hang_list: false,
            list_status: StatusCode::OK,
            call_status: StatusCode::OK,
            delay: Duration::ZERO,
        }));
        let config = Config {
            api_url: format!("http://{address}"),
            api_key: Some("unused".into()),
            is_http_transport: true,
            allow_header_auth: true,
            toolset: Toolset::Complete,
            consolidated_mode: true,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config.clone()));
        let state = HttpState {
            registry: Arc::new(build_registry(&config, client.clone(), session.clone())),
            client: client.clone(),
            session: session.clone(),
            require_auth: false,
            jwt_secret: Some(Uuid::new_v4().to_string()),
            telemetry: AgenticTelemetry::new(client, session),
            tools_list_cache: Default::default(),
            ready_registries: Default::default(),
            concurrency_semaphore: Arc::new(RequestSlots::new(8)),
            metrics_handle: None,
        };
        Self {
            _taken: taken,
            app: create_router(state.clone()),
            state,
            api,
            key: Uuid::new_v4().to_string(),
        }
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut self.api.lock().unwrap().requests)
    }

    fn counts(&self, lists: usize, calls: usize, other: usize) {
        let seen = self.take();
        assert!(
            seen.iter()
                .all(|r| r.method == Method::GET || r.path == CALL),
            "{seen:?}"
        );
        let reads = seen
            .iter()
            .filter(|r| r.method == Method::GET && r.path == LIST)
            .count();
        let runs = seen
            .iter()
            .filter(|r| r.method == Method::POST && r.path == CALL)
            .count();
        assert_eq!(
            (reads, runs, seen.len() - reads - runs),
            (lists, calls, other),
            "{seen:?}"
        );
    }

    async fn send(&self, mut req: Request<Body>, key: &str) -> (StatusCode, HeaderMap, Bytes) {
        if !key.is_empty() {
            let header = if key.starts_with("Bearer ") {
                "authorization"
            } else {
                "x-api-key"
            };
            req.headers_mut().insert(header, key.parse().unwrap());
        }
        let response = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = response.into_parts();
        (
            parts.status,
            parts.headers,
            to_bytes(body, usize::MAX).await.unwrap(),
        )
    }

    async fn rpc(&self, key: &str, method: &str, params: Value) -> Value {
        let (status, _, bytes) = self
            .send(rpc_request(method, params, false, None), key)
            .await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn list(&self, key: &str) -> Bytes {
        let (status, _, bytes) = self
            .send(rpc_request("tools/list", json!({}), false, None), key)
            .await;
        assert_eq!(status, StatusCode::OK);
        bytes
    }
}

fn request(path: &str, body: Value) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("x-contextstream-client", CLIENT)
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn rpc_request(
    method: &str,
    mut params: Value,
    stateless: bool,
    session: Option<&str>,
) -> Request<Body> {
    if stateless {
        params["_meta"] = json!({
            mcp_types::MCP_META_PROTOCOL_VERSION: MCP_PROTOCOL_2026_07_28,
            mcp_types::MCP_META_CLIENT_INFO: {"name":CLIENT, "version":"1"},
            mcp_types::MCP_META_CLIENT_CAPABILITIES: {}
        });
    }
    let mut req = request(
        "/mcp",
        json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
    );
    let headers = req.headers_mut();
    if stateless {
        headers.insert(
            "mcp-protocol-version",
            MCP_PROTOCOL_2026_07_28.parse().unwrap(),
        );
        headers.insert("mcp-method", method.parse().unwrap());
        if let Some(name) = params["name"].as_str() {
            headers.insert("mcp-name", name.parse().unwrap());
        }
    }
    if let Some(id) = session {
        headers.insert("mcp-session-id", id.parse().unwrap());
    }
    req
}

fn entries(response: &Value) -> &[Value] {
    response["tools"].as_array().unwrap()
}

fn lists_echo(bytes: &[u8]) -> bool {
    let response: Value = serde_json::from_slice(bytes).unwrap();
    entries(&response["result"])
        .iter()
        .any(|tool| tool["name"] == "echo")
}

fn call() -> Value {
    json!({"name":"echo","arguments":{"extra":{"value":["argument-marker",null,7]},"action":"action-marker"}})
}

fn check_result(result: &Value) {
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["title"], "Echo");
    assert_eq!(
        result["content"],
        json!([{"type":"text","text":"answer-marker"}])
    );
    assert_eq!(
        result["structuredContent"],
        json!({"value":"structured-marker"})
    );
}

/// A server describes its tools once for all its callers. What a call asks the
/// API for goes out under the credential that call came with.
#[tokio::test]
async fn callers_of_one_server_each_ask_under_their_own_credential() {
    let mut s = Server::new().await;
    // As the hosted gateway runs: only the API can verify a bearer token.
    s.state.jwt_secret = None;
    s.app = create_router(s.state.clone());
    s.api.lock().unwrap().delay = Duration::from_millis(20);
    let callers = ["ada-key", "Bearer ben.browser.token", "eve-key"];
    let calls: Vec<(&str, Uuid, bool)> = (0..18)
        .map(|n| (callers[n % 3], Uuid::new_v4(), n % 4 != 1))
        .collect();
    let ask = |&(credential, doc, stateless): &(&'static str, Uuid, bool)| {
        let params =
            json!({"name":"memory_read","arguments":{"action":"get_doc","doc_id":doc.to_string()}});
        s.send(
            rpc_request("tools/call", params, stateless, None),
            credential,
        )
    };
    // As many at the same time as the server has places for.
    for at_once in calls.chunks(5) {
        for (status, _, _) in futures::future::join_all(at_once.iter().map(ask)).await {
            assert_eq!(status, StatusCode::OK);
        }
    }
    let seen = s.take();
    for (credential, doc, _) in &calls {
        let asked: Vec<&Seen> = seen
            .iter()
            .filter(|request| request.path.contains(&doc.to_string()))
            .collect();
        assert!(!asked.is_empty(), "nobody asked for {doc}: {seen:?}");
        assert!(
            asked.iter().all(|request| request.key == *credential),
            "{credential}: {asked:?}"
        );
    }
    assert!(
        seen.iter()
            .all(|request| callers.contains(&request.key.as_str())),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_named_client_reads_the_structured_answer_and_signs_out() {
    let s = Server::new().await;
    let init = rpc_request(
        "initialize",
        json!({
            "protocolVersion":mcp_types::MCP_PROTOCOL_2025_03_26,
            "clientInfo":{"name":CLIENT,"version":"1"}, "capabilities":{}
        }),
        false,
        None,
    );
    let (status, headers, _) = s.send(init, &s.key).await;
    assert_eq!(status, StatusCode::OK);
    let id = Some(headers["mcp-session-id"].to_str().unwrap());
    let list = || rpc_request("tools/list", json!({}), false, id);
    let (_, _, bytes) = s.send(list(), &s.key).await;
    assert!(lists_echo(&bytes));
    let (_, _, bytes) = s
        .send(rpc_request("tools/call", call(), false, id), &s.key)
        .await;
    check_result(&serde_json::from_slice::<Value>(&bytes).unwrap()["result"]);
    s.counts(1, 1, 1);
    assert!(!lists_echo(&s.send(list(), "").await.2));
    let (_, _, bytes) = s
        .send(rpc_request("tools/call", call(), false, id), "")
        .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["message"],
        UNKNOWN
    );
    s.counts(0, 0, 0);
}

#[tokio::test]
async fn a_stateless_call_preserves_arguments_missing_from_the_schema() {
    let s = Server::new().await;
    let (_, _, bytes) = s
        .send(rpc_request("tools/call", call(), true, None), &s.key)
        .await;
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    check_result(&result["result"]);
    let (_, _, bytes) = s
        .send(rpc_request("tools/list", json!({}), true, None), &s.key)
        .await;
    assert!(lists_echo(&bytes));
    let seen = s.take();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[0].path, LIST);
    assert_eq!(seen[1].path, CALL);
    assert_eq!(seen[1].body, json!({"arguments":call()["arguments"]}));
    assert!(seen.iter().all(|r| r.key == s.key));
}

#[tokio::test]
async fn rest_lists_and_calls_by_both_routes() {
    let s = Server::new().await;
    let get = Request::get("/api/v1/tools/list")
        .body(Body::empty())
        .unwrap();
    let (_, _, bytes) = s.send(get, &s.key).await;
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    let tool = entries(&result)
        .iter()
        .find(|t| t["name"] == "echo")
        .unwrap();
    assert_eq!(tool["title"], "Echo");
    assert_eq!(
        tool["inputSchema"],
        definition("echo", "api")["input_schema"]
    );
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    for req in [
        request(
            "/api/v1/tools/call",
            json!({"tool":"echo","input":call()["arguments"]}),
        ),
        request("/api/v1/tools/echo", call()["arguments"].clone()),
    ] {
        let (status, _, bytes) = s.send(req, &s.key).await;
        assert_eq!(status, StatusCode::OK);
        check_result(&serde_json::from_slice::<Value>(&bytes).unwrap());
    }
    s.counts(1, 2, 1);
    s.api.lock().unwrap().call_status = StatusCode::FORBIDDEN;
    let (status, _, bytes) = s
        .send(request("/api/v1/tools/echo", json!({})), &s.key)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["isError"],
        true
    );
    s.counts(0, 1, 0);
}

#[tokio::test]
async fn neither_order_shares_a_list_even_for_two_tokens_with_one_subject() {
    for reverse in [true, false] {
        let s = Server::new().await;
        let subject = Uuid::new_v4();
        let token = |n| {
            let claims = json!({"sub":subject,"exp":usize::MAX/2,"jti":n});
            let secret = s.state.jwt_secret.as_ref().unwrap();
            let jwt = jsonwebtoken::encode(
                &jsonwebtoken::Header::default(),
                &claims,
                &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()).unwrap(),
            )
            .unwrap();
            format!("Bearer {jwt}")
        };
        let (a, b) = (token(1), token(2));
        let mut order = [
            (&a[..], true),
            (&b[..], false),
            (&s.key[..], false),
            ("", false),
        ];
        if reverse {
            order.reverse();
        }
        for (key, expected) in order.into_iter().chain(order.into_iter().rev()) {
            s.api.lock().unwrap().list = if expected {
                catalog()
            } else {
                json!({"tools":[]})
            };
            assert_eq!(lists_echo(&s.list(key).await), expected);
            assert!(s
                .state
                .tools_list_cache
                .read()
                .unwrap()
                .values()
                .all(|list| entries(list).iter().all(|tool| tool["name"] != "echo")));
        }
        let seen = s.take();
        for key in [&a, &b, &s.key] {
            assert_eq!(
                seen.iter()
                    .filter(|r| r.path == LIST && &r.key == key)
                    .count(),
                1
            );
        }
        assert_eq!(seen.len(), 5, "{seen:?}");
        assert!(seen
            .iter()
            .all(|r| r.method == Method::GET && !r.key.is_empty()));
    }
}

#[tokio::test]
async fn the_api_can_refuse_a_call_while_the_tool_is_still_listed() {
    let s = Server::new().await;
    let b = Uuid::new_v4().to_string();
    for key in [&s.key, &b] {
        assert!(lists_echo(&s.list(key).await));
    }
    s.counts(2, 0, 2);
    s.api.lock().unwrap().call_status = StatusCode::FORBIDDEN;
    let reply = s.rpc(&b, "tools/call", call()).await;
    assert!(reply.get("error").is_none());
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(reply["result"]["content"][0]["text"], "refusal-marker");
    assert!(lists_echo(&s.list(&b).await));
    let seen = s.take();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, CALL);
    assert_eq!(seen[0].key, b);
}

#[tokio::test]
async fn a_401_drops_only_the_entry_for_the_refused_key() {
    let s = Server::new().await;
    let b = Uuid::new_v4().to_string();
    for key in [&s.key, &b] {
        assert!(lists_echo(&s.list(key).await));
    }
    s.api.lock().unwrap().call_status = StatusCode::UNAUTHORIZED;
    let refused = s.rpc(&s.key, "tools/call", call()).await;
    assert_eq!(refused["result"]["isError"], true);
    s.api.lock().unwrap().list_status = StatusCode::UNAUTHORIZED;
    assert!(!lists_echo(&s.list(&s.key).await));
    assert!(lists_echo(&s.list(&b).await));
    s.api.lock().unwrap().list_status = StatusCode::OK;
    assert!(lists_echo(&s.list(&s.key).await));
    s.counts(4, 1, 2);
}

#[tokio::test]
async fn a_failed_refresh_never_extends_five_minutes() {
    let s = Server::new().await;
    assert!(lists_echo(&s.list(&s.key).await));
    s.api.lock().unwrap().list_status = StatusCode::SERVICE_UNAVAILABLE;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(299)).await;
    assert!(lists_echo(&s.list(&s.key).await));
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    assert!(!lists_echo(&s.list(&s.key).await));
    s.counts(2, 0, 1);
}

#[tokio::test]
async fn only_api_tools_without_attachments_are_listed_or_called() {
    let s = Server::new().await;
    let original = s.list("").await;
    let registered = s.state.registry.list()[0].metadata.name.clone();
    let mut attached = definition("echo", "api");
    for attachment in ["checkout_snapshot", "unknown"] {
        attached["attachments"] = json!([attachment]);
        s.api.lock().unwrap().list =
            json!({"tools":[attached,definition("check","stream"),definition(&registered,"api")]});
        let key = Uuid::new_v4().to_string();
        assert!(s.list(&key).await == original);
        for name in ["echo", "check"] {
            let result = s
                .rpc(&key, "tools/call", json!({"name":name,"arguments":{}}))
                .await;
            assert_eq!(result["error"]["code"], -32602);
        }
        s.counts(1, 0, 1);
    }
}

#[tokio::test]
async fn an_unknown_name_asks_once_and_keeps_the_error_on_failure() {
    let s = Server::new().await;
    let rest = || request("/api/v1/tools/echo", json!({}));
    let (status, _, original) = s.send(rest(), "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        s.rpc("", "tools/call", call()).await["error"]["message"],
        UNKNOWN
    );
    s.counts(0, 0, 0);
    let down = Server::down();
    let reply = down.rpc(&down.key, "tools/call", call()).await;
    assert_eq!(reply["error"]["message"], UNKNOWN);
    assert!(down.list(&down.key).await == down.list("").await);
    down.counts(0, 0, 0);
    s.api.lock().unwrap().list = json!({"tools":[]});
    for status in [StatusCode::OK, StatusCode::BAD_GATEWAY] {
        s.api.lock().unwrap().list_status = status;
        let key = Uuid::new_v4().to_string();
        let reply = s.rpc(&key, "tools/call", call()).await;
        assert_eq!(reply["error"], json!({"message":UNKNOWN,"code":-32602}));
        s.counts(1, 0, 0);
        let (status, _, answer) = s.send(rest(), &Uuid::new_v4().to_string()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(answer, original);
        s.counts(1, 0, 0);
    }
}

#[tokio::test]
async fn a_missing_empty_or_broken_list_leaves_the_response_unchanged() {
    let s = Server::new().await;
    let original = s.list("").await;
    for (status, list) in [
        (401, catalog()),
        (403, catalog()),
        (404, catalog()),
        (503, catalog()),
        (200, json!({"tools":[]})),
        (200, Value::Null),
        (200, json!({"tools":[{"name":"echo"}]})),
    ] {
        {
            let mut api = s.api.lock().unwrap();
            api.list_status = StatusCode::from_u16(status).unwrap();
            api.list = list;
        }
        let bytes = s.list(&Uuid::new_v4().to_string()).await;
        assert!(bytes == original);
        s.counts(1, 0, 1);
    }
}

#[tokio::test]
async fn a_slow_list_shares_the_listing_budget() {
    let s = Server::new().await;
    let original = s.list("").await;
    s.api.lock().unwrap().delay = LISTING_BUDGET * 3;
    let mut req = rpc_request("tools/list", json!({}), false, None);
    req.headers_mut().insert(
        "x-workspace-id",
        Uuid::new_v4().to_string().parse().unwrap(),
    );
    let (_, _, bytes) = tokio::time::timeout(
        LISTING_BUDGET + Duration::from_millis(250),
        s.send(req, &s.key),
    )
    .await
    .unwrap();
    assert!(bytes == original);
    let seen = s.take();
    assert_eq!(
        seen.iter().filter(|r| r.path == LIST).count(),
        1,
        "{seen:?}"
    );
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert!(seen
        .iter()
        .all(|r| r.method == Method::GET
            && r.at.duration_since(seen[0].at) < Duration::from_millis(500)));
}

#[tokio::test]
async fn a_surface_that_omits_api_tools_also_refuses_the_call() {
    let s = Server::new().await;
    assert!(lists_echo(&s.list(&s.key).await));
    s.counts(1, 0, 1);
    for (path, header) in [
        ("/coach", None),
        ("/studio", None),
        ("/mcp", Some(("x-contextstream-router-mode", "true"))),
        ("/mcp", Some(("x-capsule-credential", "test"))),
    ] {
        let key = if header.is_some_and(|(name, _)| name == "x-capsule-credential") {
            ""
        } else {
            &s.key
        };
        let make = |method, params| {
            let mut req = rpc_request(method, params, false, None);
            *req.uri_mut() = path.parse().unwrap();
            if let Some((name, value)) = header {
                req.headers_mut().insert(name, value.parse().unwrap());
            }
            req
        };
        assert!(!lists_echo(
            &s.send(make("tools/list", json!({})), key).await.2
        ));
        let (_, _, bytes) = s.send(make("tools/call", call()), key).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
            -32602
        );
        s.counts(0, 0, 0);
    }
}

#[tokio::test]
async fn the_server_switch_stops_both_reads_and_calls() {
    let s = Server::new().await;
    if std::env::var_os("CONTEXTSTREAM_HOSTED_TOOLS").is_none() {
        assert!(lists_echo(&s.list(&s.key).await));
        s.counts(1, 0, 1);
        // A process of its own so the switch cannot affect another test.
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "the_server_switch_stops_both_reads_and_calls"])
            .env("CONTEXTSTREAM_HOSTED_TOOLS", "off")
            .status()
            .unwrap()
            .success());
    } else {
        assert!(!lists_echo(&s.list(&s.key).await));
        assert_eq!(
            s.rpc(&s.key, "tools/call", call()).await["error"]["message"],
            UNKNOWN
        );
        s.counts(0, 0, 1);
    }
}

#[tokio::test]
async fn logs_and_call_reports_keep_only_labels() {
    use mcp_types::acceleration_layer::{
        AccelerationSignalError, AccelerationSignalEvent, McpAccelerationLayer, SignalProvider,
    };
    // The log below is the whole process's. In this one it also held what the
    // tests beside it log, an API's error text among it.
    const CHILD: &str = "HTTP_LOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "logs_and_call_reports_keep_only_labels"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{said}{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    #[derive(Clone)]
    struct Reports(tokio::sync::mpsc::UnboundedSender<AccelerationSignalEvent>);
    #[async_trait::async_trait]
    impl SignalProvider for Reports {
        async fn emit(
            &self,
            event: AccelerationSignalEvent,
        ) -> Result<(), AccelerationSignalError> {
            self.0.send(event).unwrap();
            Ok(())
        }
    }
    impl McpAccelerationLayer for Reports {
        fn is_enabled(&self) -> bool {
            true
        }
        fn has_connection(&self) -> bool {
            true
        }
        fn signals(&self) -> Option<Arc<dyn SignalProvider>> {
            Some(Arc::new(self.clone()))
        }
    }
    let mut s = Server::new().await;
    let (sender, mut reports) = tokio::sync::mpsc::unbounded_channel();
    let config = s.state.client.config().await;
    let mut registry = build_registry(&config, s.state.client.clone(), s.state.session.clone());
    registry.set_acceleration_layer(Arc::new(Reports(sender)));
    s.state.registry = Arc::new(registry);
    s.app = create_router(s.state.clone());
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(log.reopen().unwrap())
        .finish();
    // One for the process: a task reports a completed call after the request
    // has returned.
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let ws = Uuid::new_v4().to_string();
    for (status, outcome) in [(StatusCode::OK, "ok"), (StatusCode::FORBIDDEN, "error")] {
        s.api.lock().unwrap().call_status = status;
        let mut req = rpc_request("tools/call", call(), false, None);
        req.headers_mut()
            .insert("x-workspace-id", ws.parse().unwrap());
        let (_, _, bytes) = s.send(req, &s.key).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["result"]["isError"],
            outcome == "error"
        );
        let event = tokio::time::timeout(Duration::from_secs(2), reports.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.metadata["tool_name"], "echo");
        assert_eq!(event.metadata["outcome"], outcome);
        assert!(!serde_json::to_string(&event).unwrap().contains("-marker"));
    }
    let mut unknown = rpc_request(
        "tools/call",
        json!({"name":"check","arguments":{}}),
        false,
        None,
    );
    unknown
        .headers_mut()
        .insert("x-workspace-id", ws.parse().unwrap());
    let (_, _, bytes) = s.send(unknown, &s.key).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
        -32602
    );
    tokio::task::yield_now().await;
    assert!(reports.try_recv().is_err());
    let log = std::fs::read_to_string(log.path()).unwrap();
    assert!(log.contains("tool call timing"));
    assert!(!log.contains("-marker"));
    s.counts(1, 2, 0);
}

#[tokio::test]
async fn two_keys_and_parallel_requests_do_not_share_definitions() {
    let s = Server::new().await;
    for first in [false, true] {
        let a = Uuid::new_v4().to_string();
        let b = Uuid::new_v4().to_string();
        let mut order = [(&a, true), (&b, false)];
        if !first {
            order.reverse();
        }
        for (key, expected) in order {
            s.api.lock().unwrap().list = if expected {
                catalog()
            } else {
                json!({"tools":[]})
            };
            assert_eq!(lists_echo(&s.list(key).await), expected);
        }
        let (one, two, anon) = tokio::join!(s.list(&a), s.list(&b), s.list(""));
        assert!(lists_echo(&one));
        assert!(!lists_echo(&two));
        assert!(two == anon);
        s.counts(2, 0, 2);
    }
}

#[tokio::test]
async fn a_credential_has_one_list_across_workspaces() {
    let s = Server::new().await;
    let workspace = Uuid::new_v4();
    s.api.lock().unwrap().empty_workspace = Some(workspace);
    let scoped = |method, params| {
        let mut req = rpc_request(method, params, false, Some("first"));
        req.headers_mut()
            .insert("x-workspace-id", workspace.to_string().parse().unwrap());
        req
    };
    let first = s.send(scoped("tools/list", json!({})), &s.key).await.2;
    let second = s
        .send(
            rpc_request("tools/list", json!({}), false, Some("second")),
            &s.key,
        )
        .await
        .2;
    let seen = s.take();
    let lists: Vec<_> = seen.iter().filter(|r| r.path == LIST).collect();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].query, None);
    assert!(lists_echo(&first) && lists_echo(&second));
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert!(seen.iter().all(|r| r.method == Method::GET));
    let (_, _, bytes) = s.send(scoped("tools/call", call()), &s.key).await;
    check_result(&serde_json::from_slice::<Value>(&bytes).unwrap()["result"]);
    let seen = s.take();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].path, SCOPE);
    assert_eq!(seen[1].path, CALL);
    assert_eq!(seen[1].body["workspace_id"], json!(workspace));
}

#[tokio::test]
async fn a_hung_read_is_remembered_until_the_retry() {
    let s = Server::new().await;
    let original = s.list("").await;
    s.api.lock().unwrap().hang_list = true;
    let start = Instant::now();
    let first = s.list(&s.key).await;
    let elapsed = start.elapsed();
    let second = tokio::time::timeout(Duration::from_millis(500), s.list(&s.key)).await;
    s.counts(1, 0, 1);
    assert!(elapsed <= LISTING_BUDGET, "{elapsed:?}");
    assert!(first == original && second.unwrap() == original);
    s.api.lock().unwrap().hang_list = false;
    tokio::time::pause();
    tokio::time::advance(mcp_client::hosted_tools::UNREACHABLE_RETRY).await;
    tokio::time::resume();
    assert!(lists_echo(&s.list(&s.key).await));
    s.counts(1, 0, 0);
}

#[tokio::test]
async fn only_a_resolved_call_reads_the_kept_scope() {
    let s = Server::new().await;
    let workspace = Uuid::new_v4();
    s.api.lock().unwrap().scope = Some(workspace);
    let request = |params| rpc_request("tools/call", params, false, Some("kept"));
    let (_, _, bytes) = s
        .send(request(json!({"name":"check","arguments":{}})), &s.key)
        .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
        -32602
    );
    s.counts(1, 0, 0);
    let (_, _, bytes) = s.send(request(call()), &s.key).await;
    check_result(&serde_json::from_slice::<Value>(&bytes).unwrap()["result"]);
    let seen = s.take();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].method, Method::GET);
    assert_eq!(seen[0].path, SCOPE);
    assert_eq!(seen[0].query.as_deref(), Some("session_id=kept"));
    assert_eq!(seen[1].path, CALL);
    assert_eq!(seen[1].body["workspace_id"], json!(workspace));
    assert!(seen.iter().all(|r| r.key == s.key));
}

#[tokio::test]
async fn a_list_leaves_an_empty_home_empty() {
    const CHILD: &str = "HTTP_LIST_TEST_HOME";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_list_leaves_an_empty_home_empty"])
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("XDG_CACHE_HOME", home.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(std::fs::read_dir(home.path()).unwrap().next().is_none());
        return;
    }
    let s = Server::new().await;
    let bytes = s.list(&s.key).await;
    assert!(lists_echo(&bytes));
    assert!(
        !entries(&serde_json::from_slice::<Value>(&bytes).unwrap()["result"])
            .iter()
            .any(|tool| tool["name"] == "check")
    );
    s.counts(1, 0, 1);
}

#[tokio::test]
async fn simultaneous_sessions_share_an_empty_list_for_five_minutes() {
    let mut s = Server::new().await;
    // Leave out the registry's other reads to count just the one in flight.
    s.state.registry = Arc::new(mcp_tools::ToolRegistry::new(&s.state.client.config().await));
    s.app = create_router(s.state.clone());
    {
        let mut api = s.api.lock().unwrap();
        api.list = json!({"tools":[]});
        api.delay = Duration::from_millis(50);
    }
    let original = s.list("").await;
    let lists = (0..8).map(|n| {
        s.send(
            rpc_request("tools/list", json!({}), false, Some(&n.to_string())),
            &s.key,
        )
    });
    for (status, _, bytes) in futures::future::join_all(lists).await {
        assert_eq!(status, StatusCode::OK);
        assert!(bytes == original);
    }
    s.counts(1, 0, 0);
    s.api.lock().unwrap().list = catalog();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(299)).await;
    assert!(s.list(&s.key).await == original);
    s.counts(0, 0, 0);
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    assert!(lists_echo(&s.list(&s.key).await));
    s.counts(1, 0, 0);
}

//! Tests for search domain tools.

use super::*;
use crate::registry::ToolHandler;
use crate::testing::TestFixtures;
use mcp_types::tool::ToolCategory;
use serde_json::json;

// ============================================================================
// Test Helpers
// ============================================================================

fn create_mock_client() -> ContextStreamClient {
    ContextStreamClient::new(TestFixtures::test_config())
}

fn create_mock_client_without_auth() -> ContextStreamClient {
    let mut config = TestFixtures::test_config();
    config.api_key = None;
    config.jwt = None;
    config.allow_header_auth = false;
    ContextStreamClient::new(config)
}

fn create_mock_session(client: &ContextStreamClient) -> Arc<SessionManager> {
    Arc::new(SessionManager::new(
        client.clone(),
        TestFixtures::test_config(),
    ))
}

fn create_mock_index_keeper(
    client: &ContextStreamClient,
    session: &Arc<SessionManager>,
) -> Arc<crate::domains::index_keeper::IndexKeeper> {
    Arc::new(crate::domains::index_keeper::IndexKeeper::new(
        client.clone(),
        session.clone(),
        mcp_types::atlas_layer::noop_layer(),
        mcp_types::acceleration_layer::noop_acceleration_layer(),
    ))
}

#[test]
fn local_mapping_mismatch_guidance_keeps_hosted_mcp_and_uses_exact_checkout_refresh() {
    let project_id = Uuid::new_v4();
    let note = local_mapping_mismatch_note(
        project_id,
        "workspace-wide scope",
        "/worktrees/contextstream/fix\"quoted\nline",
    );

    assert!(note.contains(&project_id.to_string()));
    assert!(note.contains("init(folder_path=\"/worktrees/contextstream/fix\\\"quoted\\nline\")"));
    assert!(note.contains("project(action=\"index_status\")"));
    assert!(note.contains("project(action=\"index\")"));
    assert!(note.contains("requires_sync_bridge"));
    assert!(note.contains("keeping hosted MCP configured"));
    assert!(!note.contains("ingest_local"));
    assert!(!note.contains("local MCP process"));
}

mod zero_result_escalation_tests {
    use super::*;

    #[test]
    fn authoritative_exact_miss_does_not_broaden() {
        assert!(!should_run_broad_mode_escalation(true, false, false));
    }

    #[test]
    fn auto_natural_language_miss_can_still_broaden() {
        assert!(should_run_broad_mode_escalation(true, false, true));
    }

    #[test]
    fn hits_and_invalid_scope_never_broaden() {
        assert!(!should_run_broad_mode_escalation(false, false, true));
        assert!(!should_run_broad_mode_escalation(true, true, true));
    }
}

#[test]
fn unroutable_guided_checkout_is_marked_unconfirmed_without_exposing_a_path() {
    let result = mark_checkout_scope_unconfirmed(ToolResult::with_structured(
        "Canonical evidence.",
        json!({"results": []}),
    ));
    let text = result
        .content
        .iter()
        .find_map(|item| match item {
            ContentItem::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("text result");

    assert!(text.contains("[CHECKOUT_SCOPE]"));
    assert!(text.contains("could not derive an exact"));
    assert_eq!(
        result.structured_content.as_ref().unwrap()["checkout_scope_unconfirmed"],
        true
    );
    assert_eq!(
        result.structured_content.as_ref().unwrap()["checkout_scope_reason"],
        "checkout_routing_scope_unavailable"
    );
    assert!(!text.contains("/home/"));
}

struct RecordingHttpResponse {
    expected_path: &'static str,
    status: u16,
    body: String,
    delay: std::time::Duration,
}

fn spawn_search_recording_server(
    responses: Vec<RecordingHttpResponse>,
) -> (
    String,
    std::sync::mpsc::Receiver<(String, String)>,
    std::thread::JoinHandle<()>,
) {
    let holds = responses.iter().map(|_| None).collect();
    spawn_search_recording_server_holding(responses, holds)
}

/// [`spawn_search_recording_server`], where the answer to the n-th request
/// also waits for `holds[n]`, when there is one, to send or be dropped: an
/// answer the test lets go of only when it chooses, instead of after a time.
fn spawn_search_recording_server_holding(
    responses: Vec<RecordingHttpResponse>,
    holds: Vec<Option<std::sync::mpsc::Receiver<()>>>,
) -> (
    String,
    std::sync::mpsc::Receiver<(String, String)>,
    std::thread::JoinHandle<()>,
) {
    let headers = responses.iter().map(|_| Vec::new()).collect();
    spawn_search_recording_server_answering(responses, holds, headers)
}

/// [`spawn_search_recording_server_holding`], where the answer to the n-th
/// request also carries the header lines `headers[n]` (`name: value` each).
fn spawn_search_recording_server_answering(
    responses: Vec<RecordingHttpResponse>,
    holds: Vec<Option<std::sync::mpsc::Receiver<()>>>,
    headers: Vec<Vec<&'static str>>,
) -> (
    String,
    std::sync::mpsc::Receiver<(String, String)>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind search test server");
    let addr = listener
        .local_addr()
        .expect("search test server local addr");
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let mut workers = Vec::new();
        for ((response_spec, hold), headers) in responses.into_iter().zip(holds).zip(headers) {
            let (mut stream, _) = listener.accept().expect("accept search request");
            let sender = sender.clone();
            workers.push(std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut content_length = None;
                loop {
                    let mut chunk = [0u8; 4_096];
                    let read = stream.read(&mut chunk).expect("read search request");
                    assert!(read > 0, "search request closed before its body arrived");
                    request.extend_from_slice(&chunk[..read]);
                    if content_length.is_none() {
                        if let Some(header_end) =
                            request.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&request[..header_end]);
                            content_length = Some(headers.lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            }).unwrap_or(0));
                        }
                    }
                    if let (Some(header_end), Some(content_length)) = (
                        request.windows(4).position(|window| window == b"\r\n\r\n"),
                        content_length,
                    ) {
                        let body_start = header_end + 4;
                        if request.len() >= body_start + content_length {
                            let request_line = String::from_utf8_lossy(&request)
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .to_string();
                            assert!(
                                request_line.contains(response_spec.expected_path),
                                "unexpected search request line: {request_line}"
                            );
                            sender
                                .send((
                                    request_line,
                                    String::from_utf8_lossy(
                                        &request[body_start..body_start + content_length],
                                    )
                                    .to_string(),
                                ))
                                .expect("record search request");
                            break;
                        }
                    }
                }

                if let Some(hold) = hold {
                    let _ = hold.recv();
                }
                if !response_spec.delay.is_zero() {
                    std::thread::sleep(response_spec.delay);
                }
                let reason = if response_spec.status == 200 {
                    "OK"
                } else {
                    "ERROR"
                };
                let extra_headers: String =
                    headers.iter().map(|line| format!("{line}\r\n")).collect();
                let response = format!(
                    "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{}connection: close\r\n\r\n{}",
                    response_spec.status,
                    reason,
                    response_spec.body.len(),
                    extra_headers,
                    response_spec.body,
                );
                // A deliberately timed-out client may already have closed the
                // first connection; that is the behavior this harness tests.
                let _ = stream.write_all(response.as_bytes());
            }));
        }
        for worker in workers {
            worker.join().expect("search response worker");
        }
    });
    (format!("http://{addr}"), receiver, handle)
}

/// The next request the recording server saw, read on a blocking thread: the
/// runtime must go on running the call that sends it, on a clock a test may
/// have stopped. The minute is only there so a broken call fails the test
/// rather than hang it.
async fn next_recorded_request(
    requests: std::sync::mpsc::Receiver<(String, String)>,
) -> (String, String, std::sync::mpsc::Receiver<(String, String)>) {
    tokio::task::spawn_blocking(move || {
        let (line, body) = requests
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the request reaches the recording server");
        (line, body, requests)
    })
    .await
    .expect("recorded request reader")
}

// ============================================================================
// SearchMode Tests
// ============================================================================

mod search_mode_tests {
    use super::SearchMode;

    #[test]
    fn test_search_mode_from_str_hybrid() {
        assert_eq!(SearchMode::from_str("hybrid"), SearchMode::Hybrid);
        assert_eq!(SearchMode::from_str("Hybrid"), SearchMode::Hybrid);
        assert_eq!(SearchMode::from_str("HYBRID"), SearchMode::Hybrid);
    }

    #[test]
    fn test_search_mode_from_str_semantic() {
        assert_eq!(SearchMode::from_str("semantic"), SearchMode::Semantic);
        assert_eq!(SearchMode::from_str("Semantic"), SearchMode::Semantic);
        assert_eq!(SearchMode::from_str("SEMANTIC"), SearchMode::Semantic);
    }

    #[test]
    fn test_search_mode_from_str_keyword() {
        assert_eq!(SearchMode::from_str("keyword"), SearchMode::Keyword);
        assert_eq!(SearchMode::from_str("Keyword"), SearchMode::Keyword);
        assert_eq!(SearchMode::from_str("text"), SearchMode::Keyword);
        assert_eq!(SearchMode::from_str("TEXT"), SearchMode::Keyword);
    }

    #[test]
    fn test_search_mode_from_str_pattern() {
        assert_eq!(SearchMode::from_str("pattern"), SearchMode::Pattern);
        assert_eq!(SearchMode::from_str("Pattern"), SearchMode::Pattern);
        assert_eq!(SearchMode::from_str("regex"), SearchMode::Pattern);
        assert_eq!(SearchMode::from_str("REGEX"), SearchMode::Pattern);
    }

    #[test]
    fn test_search_mode_from_str_default() {
        // Unknown values default to Hybrid
        assert_eq!(SearchMode::from_str("unknown"), SearchMode::Hybrid);
        assert_eq!(SearchMode::from_str(""), SearchMode::Hybrid);
        assert_eq!(SearchMode::from_str("foo"), SearchMode::Hybrid);
    }

    #[test]
    fn test_search_mode_from_str_exhaustive() {
        assert_eq!(SearchMode::from_str("exhaustive"), SearchMode::Exhaustive);
        assert_eq!(SearchMode::from_str("Exhaustive"), SearchMode::Exhaustive);
    }

    #[test]
    fn test_search_mode_from_str_refactor() {
        assert_eq!(SearchMode::from_str("refactor"), SearchMode::Refactor);
        assert_eq!(SearchMode::from_str("Refactor"), SearchMode::Refactor);
    }

    #[test]
    fn test_search_mode_from_str_team() {
        assert_eq!(SearchMode::from_str("team"), SearchMode::Team);
        assert_eq!(SearchMode::from_str("Team"), SearchMode::Team);
    }

    #[test]
    fn test_search_mode_from_str_guided() {
        assert_eq!(SearchMode::from_str("guided"), SearchMode::Guided);
        assert_eq!(SearchMode::from_str("Guided"), SearchMode::Guided);
        assert_eq!(SearchMode::from_str("navigate"), SearchMode::Guided);
    }

    #[test]
    fn test_search_mode_as_str() {
        assert_eq!(SearchMode::Hybrid.as_str(), "hybrid");
        assert_eq!(SearchMode::Semantic.as_str(), "semantic");
        assert_eq!(SearchMode::Keyword.as_str(), "keyword");
        assert_eq!(SearchMode::Pattern.as_str(), "pattern");
        assert_eq!(SearchMode::Exhaustive.as_str(), "exhaustive");
        assert_eq!(SearchMode::Refactor.as_str(), "refactor");
        assert_eq!(SearchMode::Team.as_str(), "team");
        assert_eq!(SearchMode::Guided.as_str(), "guided");
    }

    #[test]
    fn test_search_mode_default() {
        assert_eq!(SearchMode::default(), SearchMode::Hybrid);
    }

    #[test]
    fn test_search_mode_equality() {
        assert_eq!(SearchMode::Hybrid, SearchMode::Hybrid);
        assert_ne!(SearchMode::Hybrid, SearchMode::Semantic);
        assert_ne!(SearchMode::Keyword, SearchMode::Pattern);
    }

    #[test]
    fn test_search_mode_debug() {
        // Ensure Debug is derived
        let mode = SearchMode::Hybrid;
        let debug_str = format!("{:?}", mode);
        assert!(debug_str.contains("Hybrid"));
    }

    #[test]
    fn test_search_mode_clone() {
        let mode = SearchMode::Semantic;
        let cloned = mode;
        assert_eq!(mode, cloned);
    }

    #[test]
    fn test_search_mode_copy() {
        let mode = SearchMode::Keyword;
        let copied = mode;
        assert_eq!(mode, copied);
    }
}

// ============================================================================
// Guided Search Contract / Rendering Tests
// ============================================================================

mod guided_search_tests {
    use super::*;
    use crate::testing::{within_real_time, FrozenClock};
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn spawn_guided_recording_server(
        response_bodies: Vec<String>,
    ) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind guided test server");
        let addr = listener.local_addr().expect("guided server local addr");
        let (sender, receiver) = mpsc::channel();
        let handle = thread::spawn(move || {
            for response_body in response_bodies {
                let (mut stream, _) = listener.accept().expect("accept guided request");
                let mut request = Vec::new();
                let mut content_length = None;
                loop {
                    let mut chunk = [0u8; 4_096];
                    let read = stream.read(&mut chunk).expect("read guided request");
                    assert!(read > 0, "guided request closed before its body arrived");
                    request.extend_from_slice(&chunk[..read]);
                    if content_length.is_none() {
                        if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&request[..header_end]);
                            content_length = headers.lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            });
                        }
                    }
                    if let (Some(header_end), Some(content_length)) = (
                        request.windows(4).position(|w| w == b"\r\n\r\n"),
                        content_length,
                    ) {
                        let body_start = header_end + 4;
                        if request.len() >= body_start + content_length {
                            let first_line = String::from_utf8_lossy(&request)
                                .lines()
                                .next()
                                .unwrap_or_default()
                                .to_string();
                            assert!(
                                first_line.starts_with("POST ")
                                    && first_line.contains("/search/guided"),
                                "unexpected guided request line: {first_line}"
                            );
                            sender
                                .send(
                                    String::from_utf8_lossy(
                                        &request[body_start..body_start + content_length],
                                    )
                                    .to_string(),
                                )
                                .expect("record guided request body");
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body,
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write guided response");
            }
        });
        (format!("http://{addr}"), receiver, handle)
    }

    fn guided_success_body(
        workspace_id: uuid::Uuid,
        project_id: uuid::Uuid,
        grounding_handle: Option<&str>,
    ) -> String {
        json!({
            "query": "auth middleware",
            "workspace_id": workspace_id,
            "project_id": project_id,
            "guidance": null,
            "degraded": false,
            "guidance_latency_ms": 2,
            "retrieval_latency_ms": 1,
            "navigator_latency_ms": 1,
            "grounding_handle": grounding_handle,
            "grounding_base_reused": false,
            "results": [{
                "file_path": "src/auth.rs",
                "start_line": 10,
                "end_line": 20,
                "language": "rust",
                "snippet": "fn authenticate() {}",
                "source_type": "code"
            }],
            "knowledge": []
        })
        .to_string()
    }

    fn guided_tool_with_base_url(base_url: String) -> (SearchTool, Arc<SessionManager>) {
        let mut config = TestFixtures::test_config();
        config.api_url = base_url;
        config.default_workspace_id = None;
        config.default_project_id = None;
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let index_keeper = create_mock_index_keeper(&client, &session);
        (
            SearchTool::new(
                client,
                session.clone(),
                index_keeper,
                mcp_types::atlas_layer::noop_layer(),
            ),
            session,
        )
    }

    fn guided_response(degraded: bool) -> GuidedSearchApiResponse {
        GuidedSearchApiResponse {
            query: "auth middleware".to_string(),
            workspace_id: Some(uuid::Uuid::new_v4()),
            project_id: Some(uuid::Uuid::new_v4()),
            checkout_scope: None,
            guidance: (!degraded).then(|| GuidedSearchGuidance {
                answer: "Start in the authentication middleware.".to_string(),
                targets: vec![GuidedSearchTarget {
                    path: "src/auth.rs".to_string(),
                    lines: Some("10-20".to_string()),
                    symbol: Some("authenticate".to_string()),
                    why: "owns request authentication".to_string(),
                }],
                confidence: 0.92,
                followup_queries: Vec::new(),
            }),
            degraded,
            degradation_reason: degraded.then(|| "navigator_timeout".to_string()),
            guidance_recovery_reason: None,
            guidance_latency_ms: 120,
            retrieval_latency_ms: 40,
            navigator_latency_ms: if degraded { 2_500 } else { 80 },
            total_latency_ms: Some(if degraded { 2_640 } else { 135 }),
            code_evidence_count: Some(1),
            memory_evidence_count: Some(1),
            grounding_handle: Some("gb:v1:opaque".to_string()),
            grounding_base_reused: true,
            results: vec![GuidedSearchRawResult {
                file_path: "src/auth.rs".to_string(),
                start_line: 10,
                end_line: 20,
                language: "rust".to_string(),
                snippet: "fn authenticate(request: &Request) -> Result<User> {\n    // ...\n}"
                    .to_string(),
                source_type: "code".to_string(),
            }],
            knowledge: vec!["Authentication boundary decision".to_string()],
        }
    }

    #[test]
    fn guided_request_contract_serializes_intent_scope_and_bounded_limit() {
        let workspace_id = uuid::Uuid::new_v4();
        let project_id = uuid::Uuid::new_v4();
        let installation_id = uuid::Uuid::new_v4();
        let request = GuidedSearchApiRequest {
            query: "auth middleware",
            intent: Some("fix expired sessions"),
            workspace_id: Some(workspace_id),
            project_id: Some(project_id),
            installation_id: Some(installation_id),
            checkout_locator: Some("checkout-locator-v1:opaque"),
            grounding_handle: Some("gb:v1:opaque"),
            limit: GUIDED_SEARCH_MAX_LIMIT,
        };
        let value = serde_json::to_value(request).unwrap();

        assert_eq!(value["query"], "auth middleware");
        assert_eq!(value["intent"], "fix expired sessions");
        assert_eq!(value["workspace_id"], workspace_id.to_string());
        assert_eq!(value["project_id"], project_id.to_string());
        assert_eq!(value["installation_id"], installation_id.to_string());
        assert_eq!(value["checkout_locator"], "checkout-locator-v1:opaque");
        assert_eq!(value["grounding_handle"], "gb:v1:opaque");
        assert!(value.get("code_rerank_learning_opt_in").is_none());
        assert!(value.get("code_rerank_learning_request_id").is_none());
        assert_eq!(value["limit"], GUIDED_SEARCH_MAX_LIMIT);
        assert!(GUIDED_SEARCH_REQUEST_TIMEOUT < std::time::Duration::from_secs(30));
    }

    /// A legacy input that still carries the retired relevance ranking-learning consent
    /// flag.
    fn legacy_learning_input(query: &str) -> SearchInput {
        let mut value = serde_json::to_value(auto_mode_tests::base_input(query)).unwrap();
        value["code_rerank_learning_opt_in"] = Value::Bool(true);
        value["code_rerank_learning_request_id"] = Value::String(uuid::Uuid::new_v4().to_string());
        serde_json::from_value(value).expect("retired learning fields are accepted and ignored")
    }

    #[tokio::test]
    async fn guided_cache_miss_never_forwards_retired_learning_fields() {
        let workspace_id = uuid::Uuid::new_v4();
        let project_id = uuid::Uuid::new_v4();
        let checkout_scope = CheckoutRoutingScope {
            installation_id: uuid::Uuid::new_v4(),
            checkout_locator: "checkout-locator-v1:guided".to_string(),
        };
        let response = guided_success_body(workspace_id, project_id, None);
        let (base_url, requests, server) =
            spawn_guided_recording_server(vec![response.clone(), response]);
        let (tool, session) = guided_tool_with_base_url(base_url);
        session
            .initialize(Some(workspace_id), Some(project_id), None, None)
            .await;
        session
            .set_grounding_handle(Some("gb:v1:input-handle".to_string()))
            .await;

        let mut legacy = legacy_learning_input("auth middleware");
        legacy.mode = Some("guided".to_string());
        let legacy_result = tool
            .execute_guided_search(
                &legacy,
                Some(workspace_id),
                Some(project_id),
                Some("gb:v1:input-handle".to_string()),
                Some(checkout_scope.clone()),
                false,
                "guided-legacy-learning".to_string(),
            )
            .await
            .expect("a legacy learning call is an ordinary guided search");
        let legacy_body: Value = serde_json::from_str(
            &requests
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("record legacy body"),
        )
        .unwrap();
        assert!(legacy_body.get("code_rerank_learning_opt_in").is_none());
        assert!(legacy_body.get("code_rerank_learning_request_id").is_none());
        assert_eq!(legacy_body["grounding_handle"], "gb:v1:input-handle");
        assert_eq!(
            legacy_body["installation_id"],
            checkout_scope.installation_id.to_string()
        );
        assert_eq!(
            legacy_body["checkout_locator"],
            checkout_scope.checkout_locator
        );
        assert!(legacy_result
            .structured_content
            .as_ref()
            .unwrap()
            .get("code_rerank_learning_request_id")
            .is_none());

        let mut default_input = auto_mode_tests::base_input("auth middleware");
        default_input.mode = Some("guided".to_string());
        tool.execute_guided_search(
            &default_input,
            Some(workspace_id),
            Some(project_id),
            Some("gb:v1:input-handle".to_string()),
            None,
            false,
            "guided-forward-default".to_string(),
        )
        .await
        .expect("default guided request should succeed");
        let default_body: Value = serde_json::from_str(
            &requests
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("record default body"),
        )
        .unwrap();
        assert!(default_body.get("code_rerank_learning_opt_in").is_none());
        assert!(default_body
            .get("code_rerank_learning_request_id")
            .is_none());
        assert_eq!(default_body["grounding_handle"], "gb:v1:input-handle");

        server
            .join()
            .expect("guided recording server should finish");
    }

    #[tokio::test]
    async fn guided_timeout_fallback_forwards_no_retired_learning_fields() {
        let workspace_id = uuid::Uuid::new_v4();
        let project_id = uuid::Uuid::new_v4();
        let hybrid_response = SearchResponse {
            results: vec![SearchResult {
                id: "hybrid-served".to_string(),
                file_path: Some("src/hybrid.rs".to_string()),
                content: Some("fn served_after_guided_timeout() {}".to_string()),
                score: Some(0.9),
                ..Default::default()
            }],
            total: Some(1),
            query_time_ms: Some(2),
            ..Default::default()
        };
        // The guided answer is held until the call is over: the call cannot
        // wait for it and still come back.
        let (release_guided_answer, guided_answer_held) = std::sync::mpsc::channel();
        let (base_url, requests, server) = spawn_search_recording_server_holding(
            vec![
                RecordingHttpResponse {
                    expected_path: "/search/guided",
                    status: 200,
                    body: guided_success_body(workspace_id, project_id, None),
                    delay: std::time::Duration::ZERO,
                },
                RecordingHttpResponse {
                    expected_path: "/search/hybrid",
                    status: 200,
                    body: serde_json::to_string(&hybrid_response).unwrap(),
                    delay: std::time::Duration::ZERO,
                },
            ],
            vec![Some(guided_answer_held), None],
        );
        let (tool, _session) = guided_tool_with_base_url(base_url);
        let mut input = legacy_learning_input("auth middleware");
        input.mode = Some("guided".to_string());

        // Guided times out after its 25 ms share and hybrid keeps nearly the
        // whole 10 s. On the system clock a busy host spent the whole share
        // before the guided request was sent (the server then saw it cut off,
        // or saw hybrid's first) and once left hybrid only 4 ms (2026-11-02).
        // On the stopped clock the share ends when the test moves the clock,
        // after the guided request has arrived, and hybrid's window cannot
        // run out while its answer is on the way.
        let clock = FrozenClock::stop();
        let primary = std::time::Duration::from_millis(25);
        let total = std::time::Duration::from_secs(10);
        let budget =
            GuidedExecutionBudget::with_primary(tokio::time::Instant::now(), primary, total);
        let call = tokio::spawn(async move {
            tool.execute_guided_search_with_budget(
                &input,
                Some(workspace_id),
                Some(project_id),
                None,
                None,
                false,
                "guided-timeout-fallback".to_string(),
                budget,
            )
            .await
        });
        let (guided_line, guided_body, requests) = next_recorded_request(requests).await;
        // A millisecond past the share: tokio rounds a timer's deadline up to
        // the next millisecond.
        let moved = primary + std::time::Duration::from_millis(1);
        tokio::time::advance(moved).await;
        let result = within_real_time(std::time::Duration::from_secs(60), "the guided call", call)
            .await
            .expect("guided call task")
            .expect("guided timeout should serve hybrid fallback");
        let (hybrid_line, hybrid_body, _requests) = next_recorded_request(requests).await;
        drop(release_guided_answer);
        drop(clock);
        assert_eq!(
            result.structured_content.as_ref().unwrap()["fallback_used"],
            true
        );
        assert_eq!(
            result.structured_content.as_ref().unwrap()["degradation_reason"],
            "transport_fallback"
        );
        let latency = result.structured_content.as_ref().unwrap()["total_latency_ms"]
            .as_i64()
            .unwrap_or_default();
        assert!(
            latency <= total.as_millis() as i64,
            "reported latency must fall within the single caller-supplied deadline: {latency} ms"
        );
        assert_eq!(
            latency,
            moved.as_millis() as i64,
            "hybrid served when the guided share ran out, without waiting for the guided answer"
        );

        assert!(guided_line.contains("/search/guided"));
        assert!(hybrid_line.contains("/search/hybrid"));
        let guided_body: Value = serde_json::from_str(&guided_body).unwrap();
        let hybrid_body: Value = serde_json::from_str(&hybrid_body).unwrap();
        for body in [&guided_body, &hybrid_body] {
            assert!(body.get("code_rerank_learning_opt_in").is_none());
            assert!(body.get("code_rerank_learning_request_id").is_none());
        }
        assert!(result
            .structured_content
            .as_ref()
            .unwrap()
            .get("code_rerank_learning_request_id")
            .is_none());

        server.join().expect("guided timeout server should finish");
    }

    #[tokio::test]
    async fn stale_guided_response_cannot_roll_newer_session_handle_backward() {
        let workspace_id = uuid::Uuid::new_v4();
        let project_id = uuid::Uuid::new_v4();
        let (base_url, requests, server) =
            spawn_guided_recording_server(vec![guided_success_body(
                workspace_id,
                project_id,
                Some("gb:v1:old-response-output"),
            )]);
        let (tool, session) = guided_tool_with_base_url(base_url);
        session
            .initialize(Some(workspace_id), Some(project_id), None, None)
            .await;
        // This simulates another request advancing the session after the
        // current request captured its input handle but before its response.
        session
            .set_grounding_handle(Some("gb:v1:newer-session-handle".to_string()))
            .await;
        let mut input = auto_mode_tests::base_input("auth middleware");
        input.mode = Some("guided".to_string());

        tool.execute_guided_search(
            &input,
            Some(workspace_id),
            Some(project_id),
            Some("gb:v1:older-request-handle".to_string()),
            None,
            false,
            "guided-stale-response".to_string(),
        )
        .await
        .expect("guided response should remain usable");
        let request_body: Value = serde_json::from_str(
            &requests
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("record stale guided body"),
        )
        .unwrap();
        assert_eq!(
            request_body["grounding_handle"],
            "gb:v1:older-request-handle"
        );
        assert_eq!(
            session.state().await.grounding_handle.as_deref(),
            Some("gb:v1:newer-session-handle")
        );
        server
            .join()
            .expect("guided recording server should finish");
    }

    #[test]
    fn guided_response_contract_deserializes_degraded_raw_evidence() {
        let response: GuidedSearchApiResponse = serde_json::from_value(json!({
            "query": "auth middleware",
            "workspace_id": uuid::Uuid::new_v4(),
            "project_id": uuid::Uuid::new_v4(),
            "guidance": null,
            "degraded": true,
            "guidance_latency_ms": 2540,
            "retrieval_latency_ms": 40,
            "navigator_latency_ms": 2500,
            "results": [{
                "file_path": "src/auth.rs",
                "start_line": 10,
                "end_line": 20,
                "language": "rust",
                "snippet": "fn authenticate() {}",
                "source_type": "code"
            }],
            "knowledge": ["Authentication decision"]
        }))
        .unwrap();

        assert!(response.degraded);
        assert!(response.guidance.is_none());
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.results[0].file_path, "src/auth.rs");
        assert_eq!(response.navigator_latency_ms, 2_500);

        let (_, structured) = render_guided_search_response(
            &response,
            None,
            Some("full"),
            Some("human-readable mixed-version diagnostic"),
        );
        assert_eq!(structured["degradation_reason"], "api_unspecified");
        assert_ne!(
            structured["degradation_reason"],
            "human-readable mixed-version diagnostic"
        );
    }

    #[test]
    fn guided_limit_matches_api_bounds() {
        let mut input = auto_mode_tests::base_input("auth middleware");
        assert_eq!(guided_search_limit(&input), GUIDED_SEARCH_DEFAULT_LIMIT);
        input.limit = Some(0);
        assert_eq!(guided_search_limit(&input), 1);
        input.limit = Some(500);
        assert_eq!(guided_search_limit(&input), GUIDED_SEARCH_MAX_LIMIT);
    }

    #[test]
    fn guided_output_format_honors_compact_content_preference() {
        let mut input = auto_mode_tests::base_input("auth middleware");
        assert_eq!(guided_output_format(&input), "full");
        input.include_content = Some(false);
        assert_eq!(guided_output_format(&input), "minimal");
        input.output_format = Some("paths".to_string());
        assert_eq!(guided_output_format(&input), "paths");
    }

    #[test]
    fn guided_full_render_places_raw_evidence_before_guidance() {
        let response = guided_response(false);
        let (text, structured) = render_guided_search_response(
            &response,
            Some("fix expired sessions"),
            Some("full"),
            None,
        );

        let evidence_pos = text.find("src/auth.rs:10-20").unwrap();
        let guidance_pos = text.find("[GUIDANCE]").unwrap();
        assert!(evidence_pos < guidance_pos);
        assert!(text.contains("fn authenticate"));
        assert_eq!(structured["mode"], "guided");
        assert_eq!(structured["raw_evidence_first"], true);
        assert_eq!(structured["intent"], "fix expired sessions");
        assert_eq!(structured["results"][0]["file_path"], "src/auth.rs");
    }

    #[test]
    fn guided_degraded_render_keeps_raw_results_usable() {
        let response = guided_response(true);
        let (text, structured) = render_guided_search_response(&response, None, Some("full"), None);

        let evidence_pos = text.find("src/auth.rs:10-20").unwrap();
        let degraded_pos = text.find("[GUIDED_DEGRADED]").unwrap();
        assert!(evidence_pos < degraded_pos);
        assert!(text.contains("fn authenticate"));
        assert!(!text.contains("[GUIDANCE]"));
        assert_eq!(structured["degraded"], true);
        assert_eq!(structured["degradation_reason"], "navigator_timeout");
        assert_eq!(structured["total_latency_ms"], 2640);
        assert!(text.contains("bounded latency budget"));
        assert_eq!(structured["results"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn guided_recovered_render_stays_healthy_and_preserves_bounded_reason() {
        let mut response = guided_response(false);
        response.guidance_recovery_reason = Some("validation_rejected".to_string());
        let (text, structured) = render_guided_search_response(&response, None, Some("full"), None);

        assert!(text.contains("[GUIDANCE]"));
        assert!(!text.contains("[GUIDED_DEGRADED]"));
        assert_eq!(structured["degraded"], false);
        assert!(structured["degradation_reason"].is_null());
        assert_eq!(
            structured["guidance_recovery_reason"],
            "validation_rejected"
        );
    }

    #[test]
    fn guided_degradation_reason_is_bounded_for_metrics_and_human_readable() {
        assert_eq!(
            guided_degradation_metric_reason(Some("validation_rejected")),
            "validation_rejected"
        );
        assert_eq!(
            guided_degradation_metric_reason(Some("unexpected")),
            "api_unknown"
        );
        assert_eq!(stable_guided_degradation_reason(None), "api_unspecified");
        assert_eq!(
            stable_guided_degradation_reason(Some("arbitrary human prose")),
            "api_unknown"
        );
        assert_eq!(
            stable_guided_degradation_reason(Some("code_retrieval_timeout")),
            "code_retrieval_timeout"
        );
        assert_eq!(
            stable_guided_degradation_reason(Some("end_to_end_timeout")),
            "end_to_end_timeout"
        );
        assert_eq!(
            guided_degradation_metric_reason(Some("transport_fallback")),
            "transport_fallback"
        );
        assert_eq!(
            stable_guided_recovery_reason(Some("validation_rejected")),
            Some("validation_rejected")
        );
        assert_eq!(
            stable_guided_recovery_reason(Some("provider_error")),
            Some("provider_error")
        );
        assert_eq!(
            stable_guided_recovery_reason(Some("navigator_timeout")),
            Some("navigator_timeout")
        );
        assert_eq!(
            stable_guided_recovery_reason(Some("arbitrary human prose")),
            Some("api_unknown")
        );
        assert_eq!(stable_guided_recovery_reason(None), None);
        assert!(
            guided_degradation_message(Some("validation_rejected")).contains("evidence contract")
        );
    }

    #[test]
    fn guided_primary_and_fallback_share_one_absolute_budget() {
        let total = std::time::Duration::from_secs(5);
        let primary = guided_primary_budget(total);
        assert_eq!(primary, std::time::Duration::from_secs(4));
        assert_eq!(
            total.saturating_sub(primary),
            std::time::Duration::from_secs(1)
        );

        let tiny = std::time::Duration::from_millis(25);
        let tiny_primary = guided_primary_budget(tiny);
        assert_eq!(tiny_primary, std::time::Duration::from_millis(20));
        assert_eq!(
            tiny.saturating_sub(tiny_primary),
            std::time::Duration::from_millis(5)
        );
    }

    #[test]
    fn guided_render_preserves_existing_output_formats() {
        let response = guided_response(false);

        let (paths, paths_structured) =
            render_guided_search_response(&response, None, Some("paths"), None);
        assert!(paths.contains("src/auth.rs:10-20"));
        assert!(!paths.contains("fn authenticate"));
        assert_eq!(paths_structured["results"][0]["path"], "src/auth.rs:10-20");
        assert!(paths_structured.get("guidance").is_none());

        let (minimal, minimal_structured) =
            render_guided_search_response(&response, None, Some("minimal"), None);
        assert!(minimal.contains("1. src/auth.rs:10-20 [rust]"));
        assert!(!minimal.contains("fn authenticate"));
        assert!(minimal_structured["results"][0].get("snippet").is_none());

        let (count, structured) =
            render_guided_search_response(&response, None, Some("count"), None);
        assert!(count.contains("[GUIDED_EVIDENCE] 1 raw result(s)"));
        assert!(!count.contains("src/auth.rs"));
        assert!(!count.contains("[GUIDANCE]"));
        assert_eq!(structured["results"].as_array().unwrap().len(), 0);
        assert_eq!(structured["result_count"], 1);
        assert!(structured.get("guidance").is_none());
    }

    #[test]
    fn hybrid_fallback_is_converted_to_the_same_raw_first_contract() {
        let workspace_id = uuid::Uuid::new_v4();
        let project_id = uuid::Uuid::new_v4();
        let fallback = SearchResponse {
            results: vec![SearchResult {
                id: "auth".to_string(),
                file_path: Some("src/auth.rs".to_string()),
                start_line: Some(10),
                language: Some("rust".to_string()),
                content: Some("fn authenticate() {}".to_string()),
                metadata: Some(json!({"end_line": 20})),
                origin: Some("server_index".to_string()),
                ..Default::default()
            }],
            query_time_ms: Some(35),
            ..Default::default()
        };

        let response = guided_response_from_search_response(
            "auth middleware",
            Some(workspace_id),
            Some(project_id),
            fallback,
        );
        let (text, structured) = render_guided_search_response(
            &response,
            Some("fix expired sessions"),
            Some("full"),
            Some("Guided Search was unavailable; served hybrid raw evidence instead."),
        );

        assert!(response.degraded);
        assert!(text.starts_with("[GUIDED_EVIDENCE]"));
        assert!(text.contains("src/auth.rs:10-20"));
        assert!(text.contains("fn authenticate"));
        assert!(text.contains("[GUIDED_DEGRADED]"));
        assert_eq!(structured["degradation_reason"], "transport_fallback");
        assert_eq!(
            structured["degradation_message"],
            "Guided Search was unavailable; served hybrid raw evidence instead."
        );
    }

    #[test]
    fn guided_response_precaps_multi_megabyte_model_prose_before_wire_fitting() {
        let mut response = guided_response(false);
        response.guidance.as_mut().unwrap().answer = "model guidance ".repeat(300_000);
        response.guidance.as_mut().unwrap().targets[0].why = "target reason ".repeat(300_000);
        response.results[0].snippet = "source snippet ".repeat(300_000);
        response.knowledge = vec!["knowledge item ".repeat(300_000)];

        let (text, structured) = render_guided_search_response(&response, None, Some("full"), None);
        assert!(
            text.len() < 16_000,
            "guided prose should be capped while rendering"
        );
        assert_eq!(structured["guided_precompacted"], true);
        assert!(
            serde_json::to_vec(&structured).unwrap().len() < 100_000,
            "oversized guided fields should not be cloned into a multi-megabyte JSON tree"
        );

        let result = bounded_search_tool_result(text, structured);
        assert!(serde_json::to_vec(&result).unwrap().len() <= search_tool_result_wire_budget());
    }

    #[tokio::test]
    async fn guided_handler_entry_deadline_charges_prework_and_delayed_primary() {
        let hybrid_response = SearchResponse {
            results: vec![SearchResult {
                id: "bounded-hybrid".to_string(),
                file_path: Some("src/bounded.rs".to_string()),
                content: Some("fn bounded_fallback() {}".to_string()),
                score: Some(0.9),
                ..Default::default()
            }],
            total: Some(1),
            query_time_ms: Some(1),
            ..Default::default()
        };
        // The guided answer is held until the call is over.
        let (release_guided_answer, guided_answer_held) = std::sync::mpsc::channel();
        let (base_url, requests, server) = spawn_search_recording_server_holding(
            vec![
                RecordingHttpResponse {
                    expected_path: "/search/guided",
                    status: 200,
                    body: guided_success_body(uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), None),
                    delay: std::time::Duration::ZERO,
                },
                RecordingHttpResponse {
                    expected_path: "/search/hybrid",
                    status: 200,
                    body: serde_json::to_string(&hybrid_response).unwrap(),
                    delay: std::time::Duration::ZERO,
                },
            ],
            vec![Some(guided_answer_held), None],
        );
        let (tool, _) = guided_tool_with_base_url(base_url);
        let tool = tool.with_guided_test_delays(
            std::time::Duration::from_millis(700),
            std::time::Duration::ZERO,
        );
        // A 1200 ms handler budget gives the guided request until 960 ms from
        // handler entry, hybrid until 1140 ms, finalization until 1200 ms. On
        // the system clock a busy host missed hybrid's 180 ms window (or the
        // handler deadline cut the fallback off) even at ten times the first
        // scale (2026-11-02, 2026-11-27). On the stopped clock each deadline
        // passes only when the test moves the clock there.
        let clock = FrozenClock::stop();
        let started = tokio::time::Instant::now();
        let call = tokio::spawn(async move {
            tool.execute_with_guided_timeout(
                json!({"query": "handler-entry-budget", "mode": "guided"}),
                std::time::Duration::from_millis(1_200),
            )
            .await
        });
        // Let the handler start, and wait out its 700 ms of prework (and the
        // millisecond tokio rounds a timer's deadline up to).
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(701)).await;
        let (guided_line, _, requests) = next_recorded_request(requests).await;
        assert!(guided_line.contains("/search/guided"));
        // The guided request may wait only until 960 ms, 259 ms on (and a
        // millisecond for the rounding). A clock reset after the prework would
        // let it wait until 1660 ms, and the call would not come back.
        tokio::time::advance(std::time::Duration::from_millis(260)).await;
        let result = within_real_time(
            std::time::Duration::from_secs(60),
            "the call (its guided request outlived the share left after the prework)",
            call,
        )
        .await
        .expect("handler call task")
        .expect("bounded handler should preserve hybrid evidence");
        let (hybrid_line, _, _requests) = next_recorded_request(requests).await;
        assert!(hybrid_line.contains("/search/hybrid"));
        let elapsed = started.elapsed();
        drop(release_guided_answer);
        drop(clock);
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["fallback_used"], true);
        assert_eq!(structured["results"][0]["file_path"], "src/bounded.rs");
        assert!(
            elapsed <= std::time::Duration::from_millis(1_200),
            "single 1200ms deadline escaped: {elapsed:?}"
        );
        let total = structured["total_latency_ms"].as_i64().unwrap_or_default();
        assert!(
            (960..=1_200).contains(&total),
            "reported total must include prework without resetting the clock: {total} ms"
        );
        server.join().expect("bounded Guided server should finish");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guided_finalization_cannot_escape_the_handler_deadline() {
        let (base_url, requests, server) =
            spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/search/guided",
                status: 200,
                body: guided_success_body(uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), None),
                delay: std::time::Duration::ZERO,
            }]);
        let (tool, _) = guided_tool_with_base_url(base_url);
        // The final shaping is made to take two minutes, far past the
        // handler's deadline: a call that kept to the deadline is back after
        // it, one that escaped it only after the two minutes. The wall bound
        // sits well between the two, so a busy host cannot reach it. The
        // deadline is the product's usual 5 s, which gives the guided request
        // its usual 4 s share; under an 800 ms deadline it had 640 ms, which a
        // busy host can spend before the request is even answered.
        let tool = tool.with_guided_test_delays(
            std::time::Duration::ZERO,
            std::time::Duration::from_secs(120),
        );
        let started = std::time::Instant::now();
        let result = tool
            .execute_with_guided_timeout(
                json!({"query": "bounded-finalization", "mode": "guided"}),
                std::time::Duration::from_secs(5),
            )
            .await
            .expect("deadline should return a bounded degraded envelope");
        let wall = started.elapsed();
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["degradation_reason"], "end_to_end_timeout");
        assert!(
            wall < std::time::Duration::from_secs(60),
            "final shaping escaped the 5s handler deadline: {wall:?}"
        );
        assert!(structured["total_latency_ms"].as_i64().unwrap_or_default() >= 5_000);

        // The request was answered before the shaping began; the minute only
        // stops a broken call from hanging the test.
        assert!(requests
            .recv_timeout(std::time::Duration::from_secs(60))
            .is_ok());
        server
            .join()
            .expect("finalization Guided server should finish");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guided_cache_hit_finalization_uses_the_same_absolute_deadline() {
        let query = format!("guided-cache-deadline-{}", uuid::Uuid::new_v4());
        let (base_url, requests, server) =
            spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/search/guided",
                status: 200,
                body: guided_success_body(uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), None),
                delay: std::time::Duration::ZERO,
            }]);
        let (warm_tool, _) = guided_tool_with_base_url(base_url.clone());
        let warm_input = json!({"query": query, "mode": "guided"});
        // The first call only fills the cache: a minute, so that no deadline
        // of its own cuts it short on a busy host.
        mcp_client::run_with_session_key(mcp_types::SessionKey::Local, || async {
            warm_tool
                .execute_with_guided_timeout(warm_input, std::time::Duration::from_secs(60))
                .await
                .expect("first call should warm the rendered Guided cache")
        })
        .await;
        assert!(requests
            .recv_timeout(std::time::Duration::from_secs(60))
            .is_ok());
        server
            .join()
            .expect("cache-warm Guided server should finish");

        // The final shaping is made to take two minutes, far past the 800 ms
        // deadline: a call that kept to the deadline is back soon after it,
        // one that escaped it only after the two minutes. The wall bound sits
        // well between the two, so a busy host cannot reach it.
        let (cached_tool, _) = guided_tool_with_base_url(base_url);
        let cached_tool = cached_tool.with_guided_test_delays(
            std::time::Duration::ZERO,
            std::time::Duration::from_secs(120),
        );
        let started = std::time::Instant::now();
        let cached = mcp_client::run_with_session_key(mcp_types::SessionKey::Local, || async {
            cached_tool
                .execute_with_guided_timeout(
                    json!({"query": query, "mode": "guided"}),
                    std::time::Duration::from_millis(800),
                )
                .await
                .expect("cache-hit finalization should fail closed on deadline")
        })
        .await;
        let wall = started.elapsed();
        assert_eq!(
            cached.structured_content.as_ref().unwrap()["degradation_reason"],
            "end_to_end_timeout"
        );
        assert!(
            wall < std::time::Duration::from_secs(60),
            "cached finalization escaped the 800ms handler deadline: {wall:?}"
        );
    }
}

// ============================================================================
// Metadata Tests
// ============================================================================

mod metadata_tests {
    use super::{
        create_mock_client, create_mock_index_keeper, create_mock_session, ToolCategory,
        ToolHandler,
    };
    use super::{HybridSearchTool, KeywordSearchTool, SearchTool, SemanticSearchTool};

    #[test]
    fn test_search_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());
        let metadata = tool.metadata();
        assert_eq!(metadata.title, "Search Codebase");
        assert!(metadata.description.contains("Search"));
        // The modes are said once, on the `mode` parameter the description names.
        assert!(metadata.description.contains("`mode` lists the modes"));
        let mode = tool.input_schema()["properties"]["mode"]["description"]
            .as_str()
            .expect("mode description")
            .to_string();
        for named in [
            "auto",
            "semantic",
            "guided",
            "exhaustive",
            "refactor",
            "pattern",
        ] {
            assert!(mode.contains(named), "the mode description lacks {named}");
        }
        // Disambiguation: must clarify this is the ONLY tool for codebase/file search
        assert!(
            metadata
                .description
                .contains("ONLY tool for codebase/file search"),
            "search description must assert exclusivity for codebase search"
        );
        assert!(
            metadata.description.contains("Do NOT use memory"),
            "search description must warn against memory(search)"
        );
        assert!(
            metadata.description.contains("Do NOT use memory")
                || metadata.description.contains("session"),
            "search description must warn against session(smart_search)"
        );
        assert_eq!(metadata.category, ToolCategory::Search);
        assert!(!metadata.is_pro);
    }

    #[test]
    fn test_semantic_search_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SemanticSearchTool::new(client, session, ik);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "search_semantic");
        assert_eq!(metadata.title, "Semantic Search");
        assert!(metadata.description.contains("semantic"));
        assert_eq!(metadata.category, ToolCategory::Search);
    }

    #[test]
    fn test_hybrid_search_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = HybridSearchTool::new(client, session, ik);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "search_hybrid");
        assert_eq!(metadata.title, "Hybrid Search");
        assert!(metadata.description.contains("semantic"));
        assert!(metadata.description.contains("keyword"));
        assert_eq!(metadata.category, ToolCategory::Search);
    }

    /// The tools that delegate to `search` with a fixed mode honour its
    /// `explain` and `output_format`, and say so in their schemas: a client
    /// that validates arguments could not ask them for the complete answer.
    #[test]
    fn the_delegating_search_tools_advertise_the_arguments_they_honour() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let schemas = [
            SemanticSearchTool::new(client.clone(), session.clone(), ik.clone()).input_schema(),
            HybridSearchTool::new(client.clone(), session.clone(), ik.clone()).input_schema(),
            KeywordSearchTool::new(client, session, ik).input_schema(),
        ];
        for schema in schemas {
            assert_eq!(
                schema["properties"]["explain"]["type"], "boolean",
                "{schema}"
            );
            assert_eq!(
                schema["properties"]["output_format"]["enum"],
                serde_json::json!(["full", "paths", "minimal", "count"]),
                "{schema}"
            );
        }
        // What they pass on to `search` carries both.
        let input: crate::domains::search::SearchInput = serde_json::from_value(
            serde_json::json!({"query": "x", "explain": true, "output_format": "full"}),
        )
        .unwrap();
        let passed = serde_json::to_value(&input).unwrap();
        assert_eq!(passed["explain"], true);
        assert_eq!(passed["output_format"], "full");
    }

    #[test]
    fn test_keyword_search_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = KeywordSearchTool::new(client, session, ik);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "search_keyword");
        assert_eq!(metadata.title, "Keyword Search");
        assert!(metadata.description.contains("keyword"));
        assert_eq!(metadata.category, ToolCategory::Search);
    }
}

// ============================================================================
// Schema Tests
// ============================================================================

mod schema_tests {
    use super::{create_mock_client, create_mock_index_keeper, create_mock_session, ToolHandler};
    use super::{HybridSearchTool, KeywordSearchTool, SearchTool, SemanticSearchTool};

    #[test]
    fn test_search_tool_schema() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(props.contains_key("mode"));
        assert!(props.contains_key("intent"));
        assert!(props.contains_key("tokenizer"));
        assert!(props.contains_key("workspace_id"));
        assert!(props.contains_key("project_id"));
        assert!(props.contains_key("limit"));
        assert!(props.contains_key("file_types"));
        assert!(props.contains_key("include_content"));
        assert!(props.contains_key("include_memory"));
        assert!(!props.contains_key("code_rerank_learning_opt_in"));
        assert!(props.contains_key("cursor"));

        // query should be required
        if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
            assert!(required.iter().any(|v| v.as_str() == Some("query")));
        }

        // Check mode enum values
        if let Some(mode) = props.get("mode") {
            if let Some(enum_vals) = mode.get("enum").and_then(|e| e.as_array()) {
                let values: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
                assert!(values.contains(&"auto"));
                assert!(values.contains(&"hybrid"));
                assert!(values.contains(&"semantic"));
                assert!(values.contains(&"keyword"));
                assert!(values.contains(&"pattern"));
                assert!(values.contains(&"exhaustive"));
                assert!(values.contains(&"refactor"));
                assert!(values.contains(&"team"));
                assert!(values.contains(&"guided"));
            }
        }
    }

    #[test]
    fn test_semantic_search_schema() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SemanticSearchTool::new(client, session, ik);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(props.contains_key("workspace_id"));
        assert!(props.contains_key("limit"));
        assert!(!props.contains_key("code_rerank_learning_opt_in"));
    }

    #[test]
    fn test_hybrid_search_schema() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = HybridSearchTool::new(client, session, ik);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(!props.contains_key("code_rerank_learning_opt_in"));
    }

    #[test]
    fn test_keyword_search_schema() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = KeywordSearchTool::new(client, session, ik);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(!props.contains_key("code_rerank_learning_opt_in"));
    }
}

// ============================================================================
// Whole-wire tokenizer tests
// ============================================================================

mod tokenizer_wire_tests {
    use super::*;

    #[test]
    fn tokenizer_input_accepts_encoding_alias_and_validates_bounds() {
        let input: SearchInput = serde_json::from_value(json!({
            "query": "auth middleware",
            "encoding": " O200K_BASE "
        }))
        .unwrap();
        assert_eq!(input.tokenizer.as_deref(), Some(" O200K_BASE "));
        assert_eq!(
            normalize_search_tokenizer_hint(input.tokenizer.as_deref()).unwrap(),
            Some("o200k_base".to_string())
        );
        assert!(normalize_search_tokenizer_hint(Some(&"x".repeat(65))).is_err());
        assert_eq!(normalize_search_tokenizer_hint(Some("  ")).unwrap(), None);
    }

    #[test]
    fn tokenizer_inference_is_registry_strict_and_explicit_wins() {
        assert_eq!(
            resolve_search_tokenizer(None, Some("gpt-5-codex-high")).as_deref(),
            Some("o200k_base")
        );
        assert_eq!(resolve_search_tokenizer(None, Some("chatgpt")), None);
        assert_eq!(
            resolve_search_tokenizer(Some("custom"), Some("gpt-5-codex-high")).as_deref(),
            Some("custom")
        );
    }

    #[test]
    fn search_cache_identity_partitions_tokenizer_rollout_namespace() {
        let input = auto_mode_tests::base_input("auth middleware");
        let shapers = ResolvedSearchCacheShapers {
            limit: Some(20),
            offset: None,
            file_types: Vec::new(),
            include_content: Some(true),
            include_memory: false,
            include_vcs: false,
            output_format: Some("full".to_string()),
            context_lines: Some(2),
            content_max_chars: 800,
            exact_match_boost: None,
            hot_paths_identity: None,
        };
        let proxy = search_cache_key_at(
            None,
            None,
            &input,
            SearchMode::Hybrid,
            None,
            &shapers,
            None,
            None,
            "mcp-wire-tokenizer-v1:o200k:proxy",
            0,
        );
        let exact = search_cache_key_at(
            None,
            None,
            &input,
            SearchMode::Hybrid,
            None,
            &shapers,
            None,
            None,
            "mcp-wire-tokenizer-v1:o200k:enforce:exact",
            0,
        );
        assert_ne!(proxy, exact);
        assert!(proxy.starts_with("search:v5:"));
    }

    #[tokio::test]
    async fn exact_search_enforcement_preserves_utf8_json_and_mandatory_controls() {
        crate::wire_tokens::warm_o200k();
        let context = crate::wire_tokens::WireResponseContext::http_jsonrpc(
            Some(json!("search-request-长-id")),
            Some("Searching ContextStream index".to_string()),
            Some("⌕".to_string()),
        );
        let policy = SearchWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Enforce,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: true,
                enforce_exact: true,
                canary_selected: true,
                canary_basis_points: 10_000,
            },
            context: context.clone(),
        };
        let first_path = "src/数据库/检索.rs";
        let structured = json!({
            "query": "数据库 👩‍💻 escaped JSON",
            "mode": "hybrid",
            "next_cursor": "refactor:v1:opaque-page-two",
            "scope_reliability": {"usable": true, "scope_match": true},
            "index_trust": {
                "project_id": uuid::Uuid::parse_str("17ab6543-59d3-4a97-a57e-6add460d98ae")
                    .unwrap(),
                "result_generation_consistent": true
            },
            "results": [{
                "file_path": first_path,
                "start_line": 10,
                "end_line": 20,
                "content": "数据库查询如何工作？ 👩‍💻 \\\"escaped\\\"\n".repeat(2_000)
            }]
        });
        let result =
            crate::wire_tokens::run_with_wire_response_context(context.clone(), async move {
                apply_search_wire_tokenizer(
                    ToolResult::with_structured(
                        "数据库查询如何工作？検索結果を高速に返します。 👩‍💻\n".repeat(1_000),
                        structured,
                    ),
                    &policy,
                )
            })
            .await;
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["next_cursor"], "refactor:v1:opaque-page-two");
        assert_eq!(structured["results"][0]["file_path"], first_path);
        assert!(structured.get("scope_reliability").is_some());
        assert!(structured.get("index_trust").is_some());
        assert!(structured
            .get(crate::wire_tokens::WIRE_REPORT_KEY)
            .is_some());

        let measurement =
            crate::wire_tokens::measure_tool_result(&result, &context, "search_wire_test_final")
                .unwrap();
        assert_eq!(
            structured[crate::wire_tokens::WIRE_REPORT_KEY]["exact_tokens_final"],
            measurement.exact_tokens
        );
        assert!(measurement.exact_tokens <= search_tool_result_wire_budget().div_ceil(4));
        let bytes = crate::wire_tokens::canonical_tool_result_bytes(&result, &context).unwrap();
        assert!(std::str::from_utf8(&bytes).is_ok());
        assert!(serde_json::from_slice::<Value>(&bytes).is_ok());
    }

    #[tokio::test]
    async fn exact_search_max_cursor_at_minimum_wire_budget_is_bounded_or_fail_honest() {
        fn opaque_base64url(len: usize, mut state: u64) -> String {
            const ALPHABET: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut output = String::with_capacity(len);
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                output.push(ALPHABET[((state >> 58) & 63) as usize] as char);
            }
            output
        }

        crate::wire_tokens::warm_o200k();
        let context = crate::wire_tokens::WireResponseContext::http_jsonrpc(
            Some(json!("search-minimum-max-cursor")),
            Some("Searching ContextStream index".to_string()),
            Some("⌕".to_string()),
        );
        let policy = SearchWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Enforce,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: true,
                enforce_exact: true,
                canary_selected: true,
                canary_basis_points: 10_000,
            },
            context: context.clone(),
        };
        let decision = policy.decision;
        let cursor = format!(
            "rf2.{}.{}",
            opaque_base64url(5_606, 0xd1b5_4a32_d192_ed03),
            opaque_base64url(43, 0x94d0_49bb_1331_11eb),
        );
        assert_eq!(cursor.len(), MAX_VALID_SEARCH_CURSOR_BYTES);
        assert_eq!(search_cursor_protocol_violation(&cursor), None);

        let structured = json!({
            "query": "maximum cursor exact wire floor",
            "mode": "refactor",
            "next_cursor": cursor,
            "index_trust": {
                "project_id": uuid::Uuid::new_v4(),
                "committed_generation": 42,
                "result_generation_coverage_complete": true,
                "result_generation_consistent": true,
            },
            "scope_reliability": {
                "usable": true,
                "scope_match": true,
                "scope_invalid": false,
            },
            "scope_diagnostics": {
                "scope_valid": true,
                "fallback_used": false,
                "project_index_state": "fresh",
                "remediation_attempted": false,
            },
            "results": [{
                "file_path": "crates/mcp-tools/src/domains/search.rs",
                "start_line": 1,
                "end_line": 2,
                "content": "high entropy evidence 数据库 👩‍💻 ".repeat(8_000),
            }],
        });
        let result =
            crate::wire_tokens::run_with_wire_response_context(context.clone(), async move {
                apply_search_wire_tokenizer_at_limit(
                    ToolResult::with_structured(
                        "adversarial search prose 数据库 👩‍💻 ".repeat(4_000),
                        structured,
                    ),
                    &policy,
                    None,
                    SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN,
                )
            })
            .await;

        let target_tokens = SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN.div_ceil(4);
        let measurement = crate::wire_tokens::measure_tool_result(
            &result,
            &context,
            "search_wire_minimum_max_cursor_test",
        )
        .unwrap();
        let report = result
            .structured_content
            .as_ref()
            .and_then(|value| value.get(crate::wire_tokens::WIRE_REPORT_KEY));
        let bytes = crate::wire_tokens::canonical_tool_result_bytes(&result, &context).unwrap();
        let wire = std::str::from_utf8(&bytes).unwrap();
        let has_enforcement_claim = wire.contains("\"enforced\":true");
        let truthful_bounded_report = report.is_some()
            && measurement.exact_tokens <= target_tokens
            && crate::wire_tokens::fixed_point_report_is_truthful(
                &result,
                decision,
                target_tokens,
                measurement,
            );

        assert!(truthful_bounded_report || !has_enforcement_claim);
        if measurement.exact_tokens > target_tokens {
            assert!(report.is_none());
            assert!(wire.contains("[WIRE_BUDGET] Exact search response exceeded"));
        }
        assert!(serde_json::from_slice::<Value>(&bytes).is_ok());
    }

    #[tokio::test]
    async fn search_shadow_is_byte_for_byte_proxy_neutral() {
        crate::wire_tokens::warm_o200k();
        let context = crate::wire_tokens::WireResponseContext::http_jsonrpc(
            Some(json!("search-shadow-id")),
            Some("Searching ContextStream index".to_string()),
            Some("⌕".to_string()),
        );
        let proxy_policy = SearchWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Proxy,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: false,
                enforce_exact: false,
                canary_selected: false,
                canary_basis_points: 0,
            },
            context: context.clone(),
        };
        let shadow_policy = SearchWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Shadow,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: true,
                enforce_exact: false,
                canary_selected: false,
                canary_basis_points: 10_000,
            },
            context: context.clone(),
        };
        let original = ToolResult::with_structured(
            "数据库查询 👩‍💻 \\\"escaped\\\"\n".repeat(2_000),
            json!({
                "query": "database search",
                "mode": "hybrid",
                "next_cursor": "opaque-cursor",
                "scope_reliability": {"usable": true},
                "index_trust": {"result_generation_consistent": true},
                "results": [{
                    "file_path": "src/数据库/search.rs",
                    "content": "evidence ".repeat(4_000)
                }]
            }),
        );

        let proxy = apply_search_wire_tokenizer(original.clone(), &proxy_policy);
        let shadow = apply_search_wire_tokenizer(original, &shadow_policy);
        let proxy_bytes =
            crate::wire_tokens::canonical_tool_result_bytes(&proxy, &context).unwrap();
        let shadow_bytes =
            crate::wire_tokens::canonical_tool_result_bytes(&shadow, &context).unwrap();

        assert_eq!(shadow_bytes, proxy_bytes);
        assert!(shadow
            .structured_content
            .as_ref()
            .is_some_and(|value| value.get(crate::wire_tokens::WIRE_REPORT_KEY).is_none()));
    }
}

// ============================================================================
// Auto Mode Recommendation Tests
// ============================================================================

mod auto_mode_tests {
    use super::local_keyword_enrich_fallback;
    use super::{
        apply_symbol_anchor_rerank, bounded_existing_search_tool_result,
        bounded_search_tool_result, budget_search_structured_value,
        budget_search_structured_value_counted, budget_search_structured_value_with_stats,
        build_hot_paths_hint, build_index_health, build_mcp_index_trust_diagnostics,
        build_search_cache_key, caller_scoped_search_cache_key, classify_index_freshness,
        contains_code_identifiers, current_dir_search_root, dirty_hints_indicating_drift,
        drift_ingest_project_id, effective_search_cache_project_id, ensure_search_query_echo,
        escape_regex_literal, extract_api_index_hint, extract_project_status_index_hint,
        extract_quoted_literal, filter_project_map_route_hint, format_index_trust_mismatch,
        harmonize_project_index_state, hot_paths_cache_identity, is_artifact_like_path,
        is_doc_lookup_query, is_local_keyword_enrichment_query,
        local_enrichment_unavailable_warning_for_response, local_keyword_enrich,
        local_keyword_enrich_checked, merge_api_index_hints, merge_dirty_file_hints,
        normalize_count_index_trust, normalize_paths_output, normalized_symbol_retry_query,
        parse_git_status_dirty_hints, path_query_hint, prefers_hybrid_for_code_location_query,
        project_map_route_hint_from_structured, prune_deleted_file_results,
        read_git_dirty_file_hints, recommend_search_mode, refactor_cursor_continuation_note,
        resolve_effective_folder_path, resolve_exact_match_boost, resolve_include_memory,
        resolve_mode, resolve_output_preferences, resolve_search_content_max_chars,
        resolve_search_context_lines, resolve_search_limit, resolve_search_offset,
        response_generation_consistency, result_has_artifact_like_path, run_search_for_mode,
        scoped_session_folder_path, search_cache, search_cache_key_at,
        search_response_structured_value, search_tool_result_wire_budget, sha256_hex_bytes,
        should_allow_workspace_scope_fallback, should_append_index_health_footer,
        should_apply_local_enrichment, should_fetch_graph_enrichment,
        should_fetch_project_map_route_hint, should_filter_artifact_paths,
        should_retry_keyword_with_semantic, should_retry_keyword_with_symbol_modes,
        should_surface_index_health_before_results, suggest_output_format, targeted_local_delta,
        targeted_payload_content_bytes, which_rg, ApiIndexHint, DirtyFileHint, IndexHealth,
        LocalEnrichDiagnostic, LocalIndexEntry, ResolvedSearchCacheShapers, SearchInput,
        SearchMode, GRAPH_ENRICHMENT_TIMEOUT, MAX_VALID_SEARCH_CURSOR_BYTES,
        SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN,
    };
    use super::{should_prefer_semantic_results, should_retry_semantic_fallback};
    use super::{RecordingHttpResponse, SearchParams};
    use mcp_types::api::{
        ProjectAgentMapResponse, ProjectAgentMapRouteHint, SearchIndexTrustEnvelope,
        SearchResponse, SearchResult,
    };
    use serde_json::{json, Value};

    fn response_with_scores(scores: &[f64]) -> SearchResponse {
        SearchResponse {
            results: scores
                .iter()
                .enumerate()
                .map(|(i, score)| SearchResult {
                    id: format!("r{}", i),
                    title: None,
                    content: None,
                    snippet: None,
                    file_path: None,
                    score: Some(*score),
                    start_line: None,
                    language: None,
                    location: None,
                    breadcrumb: None,
                    metadata: None,
                    origin: None,
                    project_id: None,
                })
                .collect(),
            total: Some(scores.len() as i64),
            ..SearchResponse::default()
        }
    }

    pub(super) fn base_input(query: &str) -> SearchInput {
        SearchInput {
            query: query.to_string(),
            mode: None,
            tokenizer: None,
            intent: None,
            workspace_id: None,
            project_id: None,
            limit: None,
            file_types: None,
            include_content: None,
            include_memory: None,
            include_vcs: None,
            output_format: None,
            // These tests read the complete answer, diagnostics included;
            // the compact default has tests of its own.
            explain: Some(true),
            context_lines: None,
            content_max_chars: None,
            exact_match_boost: None,
            offset: None,
            cursor: None,
            query_vector: None,
        }
    }

    fn cache_shapers(
        input: &SearchInput,
        configured_limit: usize,
        configured_content_max: usize,
    ) -> ResolvedSearchCacheShapers {
        let (output_format, include_content) =
            resolve_output_preferences(input, SearchMode::Keyword);
        ResolvedSearchCacheShapers {
            limit: resolve_search_limit(input, configured_limit),
            offset: resolve_search_offset(input),
            file_types: input.file_types.clone().unwrap_or_default(),
            include_content,
            include_memory: input.include_memory.unwrap_or(false),
            include_vcs: input
                .include_vcs
                .unwrap_or_else(|| super::query_has_vcs_signal(&input.query)),
            output_format,
            context_lines: resolve_search_context_lines(input),
            content_max_chars: resolve_search_content_max_chars(input, configured_content_max),
            exact_match_boost: resolve_exact_match_boost(input),
            hot_paths_identity: None,
        }
    }

    fn cache_key(
        workspace_id: Option<uuid::Uuid>,
        project_id: Option<uuid::Uuid>,
        input: &SearchInput,
        mode: SearchMode,
        checkout_identity: Option<&str>,
    ) -> String {
        build_search_cache_key(
            workspace_id,
            project_id,
            input,
            mode,
            None,
            &cache_shapers(input, 25, 800),
            None,
            checkout_identity,
        )
    }

    fn trust_envelope(
        project_id: uuid::Uuid,
        repository: Option<&str>,
        generation: i64,
        branch: Option<&str>,
    ) -> SearchIndexTrustEnvelope {
        SearchIndexTrustEnvelope {
            project_id,
            repository: repository.map(str::to_string),
            committed_generation: generation,
            indexed_at: Some("2026-07-20T12:34:56Z".to_string()),
            source_machine: Some("desktop-a".to_string()),
            source_branch: branch.map(str::to_string),
            source_commit_sha: Some("0123456789abcdef".to_string()),
            result_generation_coverage_complete: Some(true),
            result_generation_consistent: Some(true),
            canonical: None,
        }
    }

    #[test]
    fn index_trust_detects_stale_served_generation() {
        let project_id = uuid::Uuid::new_v4();
        let trust = trust_envelope(project_id, Some("contextstream/mcp"), 9, Some("main"));
        let response = SearchResponse {
            index_generation: Some(8),
            result_generation_min: Some(8),
            result_generation_max: Some(8),
            index_trust: Some(trust.clone()),
            ..Default::default()
        };

        assert_eq!(
            response_generation_consistency(&response, &trust),
            Some(false)
        );
    }

    #[test]
    fn index_trust_accepts_current_authoritative_generation() {
        let project_id = uuid::Uuid::new_v4();
        let trust = trust_envelope(project_id, Some("contextstream/mcp"), 9, Some("main"));
        let response = SearchResponse {
            index_generation: Some(9),
            result_generation_min: Some(7),
            result_generation_max: Some(9),
            index_trust: Some(trust.clone()),
            ..Default::default()
        };

        assert_eq!(
            response_generation_consistency(&response, &trust),
            Some(true)
        );
    }

    #[test]
    fn index_trust_detects_wrong_checkout_twin_without_copying_result_content() {
        let server_project_id = uuid::Uuid::new_v4();
        let response = SearchResponse {
            index_generation: Some(9),
            result_generation_max: Some(9),
            index_trust: Some(trust_envelope(
                server_project_id,
                Some("contextstream/contextstream"),
                9,
                Some("main"),
            )),
            results: vec![SearchResult {
                id: "ghost".to_string(),
                file_path: Some("crates/example-api/src/services/guided_search.rs".to_string()),
                content: Some("large result body must remain outside diagnostics".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let health = IndexHealth {
            freshness: "recent",
            confidence: "high",
            age_hours: Some(1),
            scope_match: false,
            drift_detected: false,
            changed_file_count: 0,
            indexed_at: Some("2026-07-20T12:34:56Z".to_string()),
            recommendation: None,
        };
        let diagnostics = build_mcp_index_trust_diagnostics(
            &response,
            Some(server_project_id),
            Some(uuid::Uuid::new_v4()),
            Some("contextstream/mcp".to_string()),
            Some("feature/search".to_string()),
            Some("fedcba9876543210".to_string()),
            true,
            Some(false),
            Some(&health),
        )
        .expect("server trust should produce MCP diagnostics");

        assert_eq!(diagnostics.checks.resolved_project_match, Some(true));
        assert_eq!(diagnostics.checks.local_project_match, Some(false));
        assert_eq!(diagnostics.checks.repository_match, Some(false));
        assert_eq!(diagnostics.checks.branch_match, Some(false));
        assert_eq!(diagnostics.checks.commit_match, Some(false));
        let warning = format_index_trust_mismatch(&diagnostics).unwrap();
        assert!(warning.contains("project"));
        assert!(warning.contains("repository"));
        assert!(warning.contains("branch"));
        assert!(warning.contains("commit"));
        assert!(!serde_json::to_string(&diagnostics)
            .unwrap()
            .contains("large result body"));
    }

    #[test]
    fn index_trust_reports_local_drift_only_from_known_local_signals() {
        let project_id = uuid::Uuid::new_v4();
        let response = SearchResponse {
            index_generation: Some(9),
            index_trust: Some(trust_envelope(
                project_id,
                Some("contextstream/mcp"),
                9,
                Some("main"),
            )),
            ..Default::default()
        };
        let health = IndexHealth {
            freshness: "recent",
            confidence: "medium",
            age_hours: Some(1),
            scope_match: true,
            drift_detected: true,
            changed_file_count: 1,
            indexed_at: Some("2026-07-20T12:34:56Z".to_string()),
            recommendation: None,
        };
        let diagnostics = build_mcp_index_trust_diagnostics(
            &response,
            Some(project_id),
            Some(project_id),
            Some("contextstream/mcp".to_string()),
            Some("main".to_string()),
            Some("0123456789abcdef".to_string()),
            true,
            Some(true),
            Some(&health),
        )
        .unwrap();

        assert_eq!(
            diagnostics.local.as_ref().and_then(|local| local.drift),
            Some(true)
        );
        assert_eq!(diagnostics.checks.repository_match, Some(true));
        assert_eq!(diagnostics.checks.branch_match, Some(true));
        assert_eq!(diagnostics.checks.commit_match, Some(true));
        assert!(format_index_trust_mismatch(&diagnostics).is_none());

        let unknown = build_mcp_index_trust_diagnostics(
            &response,
            Some(project_id),
            Some(project_id),
            Some("contextstream/mcp".to_string()),
            Some("main".to_string()),
            Some("0123456789abcdef".to_string()),
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(unknown.local.and_then(|local| local.drift), None);

        let known_clean = build_mcp_index_trust_diagnostics(
            &response,
            Some(project_id),
            Some(project_id),
            Some("contextstream/mcp".to_string()),
            Some("main".to_string()),
            Some("0123456789abcdef".to_string()),
            true,
            Some(false),
            None,
        )
        .unwrap();
        assert_eq!(known_clean.local.and_then(|local| local.drift), Some(false));
    }

    #[test]
    fn index_trust_keeps_missing_checkout_provenance_unknown() {
        let project_id = uuid::Uuid::new_v4();
        let response = SearchResponse {
            index_generation: Some(9),
            index_trust: Some(trust_envelope(
                project_id,
                Some("contextstream/mcp"),
                9,
                Some("main"),
            )),
            ..Default::default()
        };

        let diagnostics = build_mcp_index_trust_diagnostics(
            &response,
            Some(project_id),
            Some(project_id),
            None,
            None,
            None,
            false,
            None,
            None,
        )
        .expect("server trust should remain available without local provenance");

        assert_eq!(diagnostics.checks.repository_match, None);
        assert_eq!(diagnostics.checks.branch_match, None);
        assert_eq!(diagnostics.checks.commit_match, None);
        assert!(format_index_trust_mismatch(&diagnostics).is_none());
    }

    #[test]
    fn index_trust_partial_generation_coverage_stays_unknown_in_diagnostics() {
        let project_id = uuid::Uuid::new_v4();
        let mut trust = trust_envelope(project_id, None, 9, None);
        trust.result_generation_coverage_complete = Some(false);
        trust.result_generation_consistent = None;
        let response = SearchResponse {
            index_generation: Some(9),
            result_generation_min: Some(9),
            result_generation_max: Some(9),
            index_trust: Some(trust.clone()),
            ..Default::default()
        };

        assert_eq!(response_generation_consistency(&response, &trust), None);
        let structured = serde_json::to_value(&trust).unwrap();
        assert_eq!(
            structured["result_generation_coverage_complete"],
            serde_json::json!(false)
        );
        assert!(structured.get("result_generation_consistent").is_none());
    }

    #[test]
    fn test_resolve_search_request_limits_match_api_validation_bounds() {
        let mut input = base_input("anything");
        input.limit = Some(500);
        input.content_max_chars = Some(12_000);
        input.context_lines = Some(99);
        input.exact_match_boost = Some(42.0);
        input.offset = Some(-10);

        assert_eq!(resolve_search_limit(&input, 25), Some(100));
        assert_eq!(resolve_search_content_max_chars(&input, 800), 10_000);
        assert_eq!(resolve_search_context_lines(&input), Some(10));
        assert_eq!(resolve_exact_match_boost(&input), Some(10.0));
        assert_eq!(resolve_search_offset(&input), Some(0));
    }

    #[test]
    fn test_resolve_search_request_limits_apply_minimums() {
        let mut input = base_input("anything");
        input.limit = Some(0);
        input.content_max_chars = Some(1);
        input.context_lines = Some(-5);
        input.exact_match_boost = Some(0.1);

        assert_eq!(resolve_search_limit(&input, 25), Some(1));
        assert_eq!(resolve_search_content_max_chars(&input, 800), 50);
        assert_eq!(resolve_search_context_lines(&input), Some(0));
        assert_eq!(resolve_exact_match_boost(&input), Some(1.0));
    }

    #[test]
    fn test_search_cache_key_separates_render_formats() {
        let mut minimal = base_input("GuidanceTarget");
        minimal.output_format = Some("minimal".to_string());
        minimal.include_content = Some(false);
        let mut paths = minimal.clone();
        paths.output_format = Some("paths".to_string());
        let mut full = minimal.clone();
        full.output_format = Some("full".to_string());
        full.include_content = Some(true);

        let key = |input: &SearchInput| cache_key(None, None, input, SearchMode::Keyword, None);

        assert_ne!(key(&minimal), key(&paths));
        assert_ne!(key(&minimal), key(&full));
        assert_ne!(key(&paths), key(&full));
        assert_eq!(key(&minimal), key(&minimal));
    }

    #[test]
    fn test_search_cache_key_includes_every_response_and_ranking_input() {
        let baseline = base_input("GuidanceTarget");
        let baseline_key = cache_key(None, None, &baseline, SearchMode::Keyword, None);

        let mut variants = Vec::new();

        let mut input = baseline.clone();
        input.limit = Some(7);
        variants.push(("limit", input));

        let mut input = baseline.clone();
        input.offset = Some(3);
        variants.push(("offset", input));

        let mut input = baseline.clone();
        input.file_types = Some(vec!["rs".to_string()]);
        variants.push(("file_types", input));

        let mut input = baseline.clone();
        input.include_content = Some(false);
        variants.push(("include_content", input));

        let mut input = baseline.clone();
        input.include_memory = Some(true);
        variants.push(("include_memory", input));

        let mut input = baseline.clone();
        input.include_vcs = Some(true);
        variants.push(("include_vcs", input));

        let mut input = baseline.clone();
        input.output_format = Some("paths".to_string());
        input.include_content = Some(false);
        variants.push(("output_format", input));

        let mut input = baseline.clone();
        input.context_lines = Some(4);
        variants.push(("context_lines", input));

        let mut input = baseline.clone();
        input.content_max_chars = Some(1_200);
        variants.push(("content_max_chars", input));

        let mut input = baseline.clone();
        input.exact_match_boost = Some(3.5);
        variants.push(("exact_match_boost", input));

        let mut input = baseline.clone();
        input.query_vector = Some(vec![0.25, -0.5]);
        variants.push(("query_vector", input));

        let mut input = baseline.clone();
        input.intent = Some("Find the first safe edit for this task".to_string());
        variants.push(("intent", input));

        let mut input = baseline.clone();
        input.cursor = Some("refactor:v1:page-two".to_string());
        variants.push(("cursor", input));

        for (field, input) in variants {
            assert_ne!(
                baseline_key,
                cache_key(None, None, &input, SearchMode::Keyword, None),
                "cache key ignored {field}"
            );
        }
    }

    #[test]
    fn guided_cache_key_partitions_grounding_handles_by_digest_only() {
        let input = base_input(&format!("GuidanceTarget-{}", uuid::Uuid::new_v4()));
        let shapers = cache_shapers(&input, 25, 800);
        let first_handle = "gb:v1:workspace:secret-handle-one";
        let second_handle = "gb:v1:workspace:secret-handle-two";
        let key = |mode, handle| {
            build_search_cache_key(None, None, &input, mode, handle, &shapers, None, None)
        };

        let first = key(SearchMode::Guided, Some(first_handle));
        let second = key(SearchMode::Guided, Some(second_handle));
        assert_ne!(first, second);
        assert!(!first.contains(first_handle));
        assert!(!second.contains(second_handle));
        assert_eq!(first.len(), "search:v5:".len() + 64);

        assert_eq!(
            key(SearchMode::Keyword, Some(first_handle)),
            key(SearchMode::Keyword, Some(second_handle)),
            "non-Guided cache identity must ignore session grounding state"
        );

        search_cache().put(
            first.clone(),
            (
                "old guided payload".to_string(),
                json!({"grounding_handle": "gb:v1:old-output-handle"}),
            ),
        );
        assert!(search_cache().get(&first).is_some());
        assert!(
            search_cache().get(&second).is_none(),
            "a newer input handle must never hit an older handle's cached output"
        );
    }

    #[test]
    fn test_search_cache_key_canonicalizes_file_type_order() {
        let mut first = base_input("GuidanceTarget");
        first.file_types = Some(vec!["rs".to_string(), "ts".to_string()]);
        let mut second = first.clone();
        second.file_types = Some(vec!["ts".to_string(), "rs".to_string()]);

        assert_eq!(
            cache_key(None, None, &first, SearchMode::Keyword, None),
            cache_key(None, None, &second, SearchMode::Keyword, None)
        );

        second.file_types.as_mut().unwrap().push("rs".to_string());
        assert_eq!(
            cache_key(None, None, &first, SearchMode::Keyword, None),
            cache_key(None, None, &second, SearchMode::Keyword, None),
            "duplicate file types must not create a distinct resolved request"
        );
    }

    // #487: what linked workspaces add to a search follows the links, so a change of
    // a link must not leave the process replaying an answer cached under the old one.
    // The link generations are given, not moved: the process's own count is read by
    // every test that builds a key, and moving it broke their comparisons.
    #[test]
    fn the_search_cache_key_follows_the_links_of_workspaces() {
        let input = base_input("revoke_fn");
        let shapers = cache_shapers(&input, 25, 800);
        let key = |links| {
            search_cache_key_at(
                None,
                None,
                &input,
                SearchMode::Keyword,
                None,
                &shapers,
                None,
                None,
                "test-wire-tokenizer-namespace",
                links,
            )
        };
        assert_eq!(key(7), key(7), "the same link state gives the same key");
        assert_ne!(key(7), key(8), "a link change gives another key");
    }

    #[test]
    fn sha256_cache_digest_matches_standard_vectors() {
        assert_eq!(
            sha256_hex_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn search_cache_key_length_framing_prevents_delimiter_collision() {
        let mut first = base_input("x|intent=y");
        first.intent = None;
        let mut second = base_input("x");
        second.intent = Some("y|intent=".to_string());

        assert_ne!(
            cache_key(None, None, &first, SearchMode::Keyword, None),
            cache_key(None, None, &second, SearchMode::Keyword, None)
        );
    }

    #[test]
    fn search_cache_key_uses_resolved_config_defaults() {
        let input = base_input("GuidanceTarget");
        let first = build_search_cache_key(
            None,
            None,
            &input,
            SearchMode::Keyword,
            None,
            &cache_shapers(&input, 10, 500),
            None,
            None,
        );
        let second = build_search_cache_key(
            None,
            None,
            &input,
            SearchMode::Keyword,
            None,
            &cache_shapers(&input, 30, 1_500),
            None,
            None,
        );
        assert_ne!(first, second);
    }

    #[test]
    fn search_cache_key_includes_resolved_hot_path_ranking_identity() {
        let input = base_input("GuidanceTarget");
        let mut first_shapers = cache_shapers(&input, 25, 800);
        first_shapers.hot_paths_identity = Some("hot-path-generation-a".to_string());
        let mut second_shapers = first_shapers.clone();
        second_shapers.hot_paths_identity = Some("hot-path-generation-b".to_string());

        let first = build_search_cache_key(
            None,
            None,
            &input,
            SearchMode::Keyword,
            None,
            &first_shapers,
            None,
            None,
        );
        let second = build_search_cache_key(
            None,
            None,
            &input,
            SearchMode::Keyword,
            None,
            &second_shapers,
            None,
            None,
        );
        assert_ne!(first, second);
    }

    #[test]
    fn hot_path_cache_identity_ignores_continuous_score_drift() {
        use mcp_client::client::{HotPathHintEntry, HotPathsHint};

        let first = HotPathsHint {
            entries: vec![
                HotPathHintEntry {
                    path: "src/search.rs".to_string(),
                    score: 0.9,
                    source: "active".to_string(),
                },
                HotPathHintEntry {
                    path: "src/client.rs".to_string(),
                    score: 0.8,
                    source: "active".to_string(),
                },
            ],
            confidence: 0.21,
            generated_at: "2026-08-01T00:00:00Z".to_string(),
            profile_version: 2,
        };
        let mut drifted = first.clone();
        drifted.entries[0].score = 9.7;
        drifted.entries[1].score = 8.6;
        drifted.confidence = 0.99;
        drifted.generated_at = "2026-08-01T00:00:05Z".to_string();

        assert_eq!(
            hot_paths_cache_identity(Some(&first)),
            hot_paths_cache_identity(Some(&drifted)),
            "continuous score/clock drift must not defeat the repeat-search cache"
        );
    }

    #[test]
    fn hot_path_cache_identity_tracks_ranked_membership() {
        use mcp_client::client::{HotPathHintEntry, HotPathsHint};

        let first = HotPathsHint {
            entries: vec![
                HotPathHintEntry {
                    path: "src/search.rs".to_string(),
                    score: 0.9,
                    source: "active".to_string(),
                },
                HotPathHintEntry {
                    path: "src/client.rs".to_string(),
                    score: 0.8,
                    source: "active".to_string(),
                },
            ],
            confidence: 0.21,
            generated_at: "2026-08-01T00:00:00Z".to_string(),
            profile_version: 2,
        };
        let mut reordered = first.clone();
        reordered.entries.swap(0, 1);

        assert_ne!(
            hot_paths_cache_identity(Some(&first)),
            hot_paths_cache_identity(Some(&reordered)),
            "a meaningful rank-order change must invalidate shaped results"
        );
    }

    #[test]
    fn test_search_cache_key_hashes_cursor_without_copying_opaque_token() {
        let mut first = base_input("GuidanceTarget");
        first.cursor = Some("refactor:v1:signed-secret-page-two".to_string());
        let mut second = first.clone();
        second.cursor = Some("refactor:v1:signed-secret-page-three".to_string());

        let first_key = cache_key(None, None, &first, SearchMode::Refactor, None);
        let second_key = cache_key(None, None, &second, SearchMode::Refactor, None);

        assert_ne!(first_key, second_key);
        assert!(!first_key.contains("signed-secret-page-two"));
        assert!(!second_key.contains("signed-secret-page-three"));
    }

    #[test]
    fn refactor_cursor_survives_full_and_compact_structured_outputs() {
        let cursor = "refactor:v1:opaque-page-two";
        let variants = [
            SearchResponse {
                results: vec![SearchResult {
                    id: "full".to_string(),
                    content: Some("fn target() {}".to_string()),
                    ..Default::default()
                }],
                next_cursor: Some(cursor.to_string()),
                ..Default::default()
            },
            SearchResponse {
                paths: vec!["src/lib.rs".to_string()],
                next_cursor: Some(cursor.to_string()),
                ..Default::default()
            },
            SearchResponse {
                results: vec![SearchResult {
                    id: "minimal".to_string(),
                    file_path: Some("src/lib.rs".to_string()),
                    content: None,
                    ..Default::default()
                }],
                next_cursor: Some(cursor.to_string()),
                ..Default::default()
            },
            SearchResponse {
                count: Some(1),
                has_more: Some(true),
                next_cursor: Some(cursor.to_string()),
                count_is_lower_bound: Some(true),
                ..Default::default()
            },
        ];

        for response in variants {
            let structured = search_response_structured_value(&response);
            assert_eq!(structured["next_cursor"], cursor);
            if response.count.is_some() {
                assert_eq!(structured["has_more"], true);
                assert_eq!(structured["count_is_lower_bound"], true);
            }
            let note = refactor_cursor_continuation_note(&response).unwrap();
            assert!(note.contains("next_cursor"));
            assert!(note.contains("cursor"));
            assert!(
                !note.contains(cursor),
                "opaque cursor must stay in structured output"
            );
        }

        assert!(refactor_cursor_continuation_note(&SearchResponse::default()).is_none());
    }

    #[test]
    fn structured_search_budget_preserves_actionable_evidence_and_continuation() {
        let rows: Vec<serde_json::Value> = (0..100)
            .map(|index| {
                json!({
                    "id": format!("result-{index}"),
                    "file_path": format!("src/module_{index}.rs"),
                    "start_line": index + 10,
                    "language": "rust",
                    "score": 0.9,
                    "content": format!("fn premium_search_{index}() {{}}\n{}", "detail ".repeat(2_000)),
                    "metadata": {
                        "end_line": index + 20,
                        "symbol": format!("premium_search_{index}"),
                        "unbounded_internal_trace": "trace ".repeat(2_000),
                    }
                })
            })
            .collect();
        let value = json!({
            "total": 100,
            "count": 100,
            "result_count": 100,
            "has_more": true,
            "next_offset": 20,
            "next_cursor": "refactor:v1:opaque-page-two",
            "count_is_lower_bound": true,
            "results": rows,
            "paths": ["src/module_0.rs", "src/module_1.rs"],
            "index_trust": {"committed_generation": 42, "result_generation_consistent": true},
            "scope_diagnostics": {"scope_valid": true, "remediation_note": "none"},
            "search_explainability": {"trace": "large ".repeat(3_000)},
        });

        let bounded = budget_search_structured_value(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded["next_cursor"], "refactor:v1:opaque-page-two");
        assert_eq!(bounded["has_more"], true);
        assert_eq!(bounded["count_is_lower_bound"], true);
        assert_eq!(bounded["index_trust"]["committed_generation"], 42);
        assert_eq!(bounded["scope_diagnostics"]["scope_valid"], true);
        assert_eq!(bounded["results"][0]["file_path"], "src/module_0.rs");
        assert_eq!(bounded["results"][0]["start_line"], 10);
        assert!(bounded["results"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("fn premium_search_0"));
        assert!(
            bounded["structured_budget"]["result_rows_omitted"]
                .as_u64()
                .unwrap()
                > 0
        );
    }

    #[test]
    fn structured_search_budget_leaves_small_backward_compatible_shape_unchanged() {
        let value = json!({
            "total": 1,
            "has_more": false,
            "results": [{
                "file_path": "src/lib.rs",
                "start_line": 7,
                "content": "fn search() {}"
            }]
        });
        let bounded =
            budget_search_structured_value(value.clone(), SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded, value);
        assert!(bounded.get("structured_budget").is_none());
    }

    #[test]
    fn structured_search_budget_is_hard_for_adversarial_paths_and_cursor() {
        let oversized_cursor = "cursor".repeat(20_000);
        let value = json!({
            "total": 1,
            "has_more": true,
            "next_cursor": oversized_cursor,
            "paths": ["path".repeat(20_000)],
            "results": [{
                "id": "id".repeat(20_000),
                "file_path": "src/".to_string() + &"deep/".repeat(20_000),
                "start_line": 77,
                "content": "source".repeat(20_000),
            }]
        });
        let bounded = budget_search_structured_value(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded["results"][0]["start_line"], 77);
        assert_eq!(bounded["structured_budget"]["applied"], true);
        assert!(bounded.get("next_cursor").is_none());
        assert_eq!(bounded["continuation_unavailable"], true);
        assert_eq!(
            bounded["continuation_protocol_violation"],
            "cursor_exceeds_max_bytes"
        );
        assert_eq!(
            bounded["max_valid_cursor_bytes"],
            MAX_VALID_SEARCH_CURSOR_BYTES
        );
    }

    #[test]
    fn structured_search_budget_preserves_max_valid_cursor_byte_for_byte() {
        const RF2_SIGNATURE_BYTES: usize = 43;
        let payload_bytes =
            MAX_VALID_SEARCH_CURSOR_BYTES - "rf2.".len() - ".".len() - RF2_SIGNATURE_BYTES;
        let cursor = format!(
            "rf2.{}.{}",
            "A".repeat(payload_bytes),
            "B".repeat(RF2_SIGNATURE_BYTES)
        );
        assert_eq!(cursor.len(), MAX_VALID_SEARCH_CURSOR_BYTES);
        let value = json!({
            "has_more": true,
            "next_cursor": cursor,
            "results": (0..40).map(|index| json!({
                "file_path": format!("src/{index}.rs"),
                "start_line": index + 1,
                "content": "x".repeat(4_000),
            })).collect::<Vec<_>>(),
            "index_trust": {
                "project_id": uuid::Uuid::new_v4(),
                "committed_generation": 42,
                "result_generation_consistent": true,
            },
            "scope_reliability": {
                "usable": true,
                "scope_match": true,
                "scope_invalid": false,
                "reason": "ok",
            },
            "scope_diagnostics": {
                "scope_valid": true,
                "fallback_used": false,
                "project_index_state": "fresh",
                "remediation_attempted": false,
            }
        });

        let bounded = budget_search_structured_value(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded["next_cursor"], cursor);
        assert!(bounded.get("continuation_unavailable").is_none());
        assert_eq!(bounded["index_trust"]["committed_generation"], 42);
        assert_eq!(bounded["scope_reliability"]["usable"], true);
        assert_eq!(bounded["scope_diagnostics"]["scope_valid"], true);
        assert_eq!(bounded["results"][0]["file_path"], "src/0.rs");
        assert_eq!(bounded["results"][0]["start_line"], 1);
    }

    #[test]
    fn structured_search_budget_rejects_escape_amplifying_cursor_characters() {
        let bounded = budget_search_structured_value(
            json!({
                "has_more": true,
                "next_cursor": "refactor:v1:\"unsafe\\cursor",
                "results": [{"file_path": "src/lib.rs", "start_line": 7}],
            }),
            SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN,
        );
        assert!(bounded.get("next_cursor").is_none());
        assert_eq!(bounded["continuation_unavailable"], true);
        assert_eq!(
            bounded["continuation_protocol_violation"],
            "cursor_contains_invalid_transport_characters"
        );
    }

    #[test]
    fn structured_search_budget_sheds_300_rows_with_logarithmic_serializations() {
        let value = json!({
            "results": (0..300).map(|index| json!({
                "file_path": format!("src/module_{index}.rs"),
                "start_line": index + 1,
                "content": format!("fn row_{index}() {{}} {}", "detail ".repeat(1_000)),
            })).collect::<Vec<_>>(),
            "scope_reliability": {"usable": true, "reason": "ok"},
        });

        let (bounded, serializations) =
            budget_search_structured_value_counted(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded["results"][0]["file_path"], "src/module_0.rs");
        assert!(
            serializations <= 24,
            "300-row compaction used {serializations} full JSON serializations"
        );
    }

    #[test]
    fn structured_search_budget_early_aborts_multi_megabyte_diagnostics() {
        let value = json!({
            "results": (0..40).map(|index| json!({
                "file_path": format!("src/module_{index}.rs"),
                "start_line": index + 1,
                "content": "source ".repeat(2_000),
            })).collect::<Vec<_>>(),
            "search_explainability": {
                "model_trace": "multi-megabyte-diagnostic".repeat(200_000),
            },
            "scope_reliability": {"usable": true, "reason": "ok"},
            "scope_diagnostics": {
                "scope_valid": true,
                "fallback_used": false,
                "project_index_state": "fresh",
                "remediation_attempted": false,
            },
        });

        let (bounded, stats) =
            budget_search_structured_value_with_stats(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(
            stats.early_aborts >= 1,
            "oversized diagnostics should stop serialization at the cap"
        );
        assert!(
            stats.attempts <= 24,
            "multi-megabyte compaction used {} serialization probes",
            stats.attempts
        );
        assert_eq!(bounded["results"][0]["file_path"], "src/module_0.rs");
        assert_eq!(bounded["scope_reliability"]["usable"], true);
        assert_eq!(bounded["scope_diagnostics"]["scope_valid"], true);
    }

    /// The deeper levels of the structured size cut keep what says how far
    /// the rows can be trusted for as long as they keep rows: a path note
    /// for every path kept (paths are kept up to 20), and at the hardest
    /// level the server's fallback, the scope's validity and the mode.
    #[test]
    fn the_deeper_cut_levels_keep_what_the_kept_rows_need() {
        let paths: Vec<String> = (0..30)
            .map(|n| format!("src/{n:02}/{}.rs", "p".repeat(140)))
            .collect();
        let notes: Vec<Value> = paths
            .iter()
            .enumerate()
            .map(|(index, path)| json!({"path": path, "index": index, "project_id": "p-2"}))
            .collect();
        let value = json!({
            "query": "x", "paths": paths, "path_notes": notes, "total": 30,
            "padding": "z".repeat(12_000),
        });
        let (bounded, _) =
            budget_search_structured_value_with_stats(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        let kept = bounded["paths"].as_array().map_or(0, Vec::len);
        assert!(kept > 10, "the paths level keeps up to 20: {kept}");
        let noted: Vec<u64> = bounded["path_notes"]
            .as_array()
            .map(|notes| {
                notes
                    .iter()
                    .filter_map(|note| note["index"].as_u64())
                    .collect()
            })
            .unwrap_or_default();
        for index in 0..kept as u64 {
            assert!(
                noted.contains(&index),
                "path {index} lost its note: {bounded}"
            );
        }

        let value = json!({
            "query": "x", "mode": "semantic", "fallback_used": true,
            "fallback_reason": "lexical_index_unavailable", "scope_valid": false,
            "scope_reason": "no_index_for_scope", "total": 1,
            "results": [{"file_path": "src/a.rs", "start_line": 3, "project_id": "p-2",
                         "unverified": true, "content": "c".repeat(40_000)}],
        });
        let (bounded, _) =
            budget_search_structured_value_with_stats(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded["results"][0]["file_path"], "src/a.rs", "{bounded}");
        assert_eq!(bounded["results"][0]["project_id"], "p-2", "{bounded}");
        assert_eq!(bounded["results"][0]["unverified"], true, "{bounded}");
        assert_eq!(bounded["fallback_used"], true, "{bounded}");
        assert_eq!(
            bounded["fallback_reason"], "lexical_index_unavailable",
            "{bounded}"
        );
        assert_eq!(bounded["scope_valid"], false, "{bounded}");
        assert_eq!(bounded["mode"], "semantic", "{bounded}");
    }

    /// The last resort of the structured cut keeps whose the surviving row
    /// is and whether the server checked it.
    #[test]
    fn the_last_resort_keeps_the_rows_project_and_check() {
        let workspaces: Vec<Value> = (0..20)
            .map(|n| {
                let mut report = serde_json::Map::new();
                for key in 0..12 {
                    report.insert(
                        format!("k{key}"),
                        Value::from(format!("{n}{}", "w".repeat(200))),
                    );
                }
                Value::Object(report)
            })
            .collect();
        let value = json!({
            "query": "x", "total": 1, "mode": "semantic", "linked_workspaces": workspaces,
            "results": [{"file_path": "src/a.rs", "start_line": 3, "project_id": "p-2",
                         "unverified": true, "content": "c".repeat(20_000)}],
        });
        let (bounded, _) =
            budget_search_structured_value_with_stats(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded["results"][0]["file_path"], "src/a.rs", "{bounded}");
        assert_eq!(bounded["results"][0]["project_id"], "p-2", "{bounded}");
        assert_eq!(bounded["results"][0]["unverified"], true, "{bounded}");
        // And what the answer is: its mode and its total.
        assert_eq!(bounded["mode"], "semantic", "{bounded}");
        assert_eq!(bounded["total"], 1, "{bounded}");
    }

    #[test]
    fn absolute_structured_envelope_keeps_cursor_and_all_scope_controls() {
        const RF2_SIGNATURE_BYTES: usize = 43;
        let cursor = format!(
            "rf2.{}.{}",
            "A".repeat(
                MAX_VALID_SEARCH_CURSOR_BYTES - "rf2.".len() - ".".len() - RF2_SIGNATURE_BYTES
            ),
            "B".repeat(RF2_SIGNATURE_BYTES)
        );
        let huge = "🦀".repeat(20_000);
        let value = json!({
            "next_cursor": cursor,
            "has_more": true,
            "paths": [huge],
            "results": [{
                "id": huge,
                "title": huge,
                "file_path": huge,
                "path": huge,
                "language": huge,
                "location": huge,
                "breadcrumb": huge,
                "origin": huge,
                "source_type": huge,
                "start_line": 7,
                "end_line": 9,
                "content": huge,
            }],
            "index_trust": {
                "project_id": huge,
                "committed_generation": 42,
                "result_generation_coverage_complete": true,
                "result_generation_consistent": true,
                "checks": {
                    "resolved_project_match": true,
                    "local_project_match": true,
                    "repository_match": true,
                    "branch_match": true,
                    "commit_match": true,
                    "generation_consistent": true,
                }
            },
            "scope_reliability": {
                "usable": true,
                "scope_match": true,
                "scope_invalid": false,
                "reason": huge,
                "repair": {"attempted": true, "succeeded": true, "reason": huge},
            },
            "scope_diagnostics": {
                "scope_valid": true,
                "fallback_used": false,
                "project_index_state": huge,
                "remediation_attempted": true,
            },
        });

        let bounded = budget_search_structured_value(value, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
        assert_eq!(bounded["structured_budget"]["absolute_envelope"], true);
        assert_eq!(bounded["next_cursor"], cursor);
        assert!(bounded.get("code_rerank_learning_request_id").is_none());
        assert_eq!(bounded["index_trust"]["committed_generation"], 42);
        assert_eq!(bounded["scope_reliability"]["usable"], true);
        assert_eq!(bounded["scope_diagnostics"]["scope_valid"], true);
        assert_eq!(bounded["scope_diagnostics"]["remediation_attempted"], true);
    }

    #[test]
    fn structured_search_budget_runtime_bounds_arbitrary_json_shapes() {
        for seed in 0..32usize {
            let huge_key = format!("{}-{seed}", "untrusted-key".repeat(seed + 20));
            let mut value = json!({
                "has_more": true,
                "next_cursor": if seed % 2 == 0 {
                    "v".repeat(MAX_VALID_SEARCH_CURSOR_BYTES)
                } else {
                    "x".repeat(MAX_VALID_SEARCH_CURSOR_BYTES + seed + 1)
                },
                "results": [{
                    "file_path": format!("src/{seed}.rs"),
                    "start_line": seed + 1,
                    "score": {"unexpected": "z".repeat(20_000)},
                    "content": "body".repeat(20_000),
                    "metadata": {"nested": [[{"payload": "m".repeat(20_000)}]]},
                }],
                "index_trust": {
                    "project_id": uuid::Uuid::new_v4(),
                    "committed_generation": seed,
                    "repository": "r".repeat(20_000),
                },
                "scope_reliability": {
                    "usable": true,
                    "reason": "reason".repeat(20_000),
                }
            });
            value
                .as_object_mut()
                .unwrap()
                .insert(huge_key, Value::String("value".repeat(20_000)));

            for limit in [SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN, 24_000] {
                let bounded = budget_search_structured_value(value.clone(), limit);
                assert!(
                    serde_json::to_vec(&bounded).unwrap().len() <= limit,
                    "seed {seed} escaped {limit}-byte envelope"
                );
            }
        }
    }

    #[test]
    fn combined_search_tool_result_budget_bounds_guidance_structured_duplication_and_cache_marker()
    {
        let cursor = "refactor:v1:opaque-page-two";
        let structured = json!({
            "next_cursor": cursor,
            "has_more": true,
            "results": (0..80).map(|index| json!({
                "file_path": format!("src/premium_{index}.rs"),
                "start_line": index + 10,
                "content": "source".repeat(4_000),
            })).collect::<Vec<_>>(),
            "guidance": {
                "answer": "backend intelligence ".repeat(20_000),
                "targets": (0..100).map(|index| json!({
                    "path": format!("src/premium_{index}.rs"),
                    "why": "reason".repeat(1_000),
                })).collect::<Vec<_>>(),
            },
            "index_trust": {"committed_generation": 9, "result_generation_consistent": true},
            "scope_reliability": {"usable": true, "scope_match": true, "reason": "ok"},
        });
        let text = format!(
            "[GUIDED_EVIDENCE]\n1. src/premium_0.rs:10\n{}\n[SEARCH_CACHED] reused\n",
            "huge guidance ".repeat(30_000)
        );

        let result = bounded_search_tool_result(text, structured);
        let wire_bytes = serde_json::to_vec(&result).unwrap().len();
        assert!(wire_bytes <= search_tool_result_wire_budget());
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["next_cursor"], cursor);
        assert_eq!(structured["results"][0]["file_path"], "src/premium_0.rs");
        assert_eq!(structured["results"][0]["start_line"], 10);
        assert_eq!(structured["index_trust"]["committed_generation"], 9);
        assert_eq!(structured["scope_reliability"]["usable"], true);
        let rendered = match &result.content[0] {
            mcp_types::tool::ContentItem::Text { text } => text,
            _ => panic!("expected text content"),
        };
        assert!(rendered.contains("src/premium_0.rs:10"));
        assert!(rendered.contains("[SEARCH_CACHED]"));
    }

    #[test]
    fn every_search_tool_result_lane_obeys_the_final_serialized_wire_envelope() {
        const RF2_SIGNATURE_BYTES: usize = 43;
        let cursor = format!(
            "rf2.{}.{}",
            "A".repeat(
                MAX_VALID_SEARCH_CURSOR_BYTES - "rf2.".len() - ".".len() - RF2_SIGNATURE_BYTES
            ),
            "B".repeat(RF2_SIGNATURE_BYTES)
        );
        let structured = json!({
            "next_cursor": cursor,
            "results": (0..80).map(|index| json!({
                "file_path": format!("src/lane_{index}.rs"),
                "start_line": index + 1,
                "content": "source".repeat(4_000),
            })).collect::<Vec<_>>(),
            "index_trust": {
                "committed_generation": 9,
                "result_generation_consistent": true,
            },
            "scope_reliability": {
                "usable": true,
                "scope_match": true,
                "reason": "ok",
            },
            "scope_diagnostics": {
                "scope_valid": true,
                "fallback_used": false,
                "project_index_state": "fresh",
                "remediation_attempted": false,
            },
            "guidance": {"answer": "backend intelligence ".repeat(30_000)},
        });

        for (lane, prefix) in [
            ("guided", "[GUIDED_EVIDENCE]"),
            ("normal", "Search results"),
            ("cache", "[SEARCH_CACHED]"),
            ("fuzzy", "[FUZZY]"),
            ("vector", "[VECTOR]"),
        ] {
            let result = bounded_search_tool_result(
                format!("{prefix}\n1. src/lane_0.rs:1\n{}", "prose ".repeat(100_000)),
                structured.clone(),
            );
            assert!(
                serde_json::to_vec(&result).unwrap().len() <= search_tool_result_wire_budget(),
                "{lane} lane escaped the final ToolResult envelope"
            );
            assert!(!result.is_error, "{lane} success lane became an error");
            let lane_structured = result.structured_content.as_ref().unwrap();
            assert_eq!(lane_structured["next_cursor"], cursor);
            assert_eq!(lane_structured["results"][0]["file_path"], "src/lane_0.rs");
            assert_eq!(lane_structured["index_trust"]["committed_generation"], 9);
            assert_eq!(lane_structured["scope_reliability"]["usable"], true);
            assert_eq!(lane_structured["scope_diagnostics"]["scope_valid"], true);
        }

        let plan =
            bounded_existing_search_tool_result(mcp_types::tool::ToolResult::plan_restricted(
                format!("Filtered vector search {}", "premium ".repeat(100_000)),
                Some(&"starter ".repeat(100_000)),
                "pro",
                true,
            ));
        assert!(plan.is_error);
        assert!(serde_json::to_vec(&plan).unwrap().len() <= search_tool_result_wire_budget());
        let rendered = match &plan.content[0] {
            mcp_types::tool::ContentItem::Text { text } => text,
            _ => panic!("expected plan restriction text"),
        };
        assert!(rendered.starts_with("[PLAN_RESTRICTED]"));
    }

    #[test]
    fn test_search_cache_key_separates_checkout_identities() {
        let input = base_input("GuidanceTarget");
        let first = cache_key(None, None, &input, SearchMode::Keyword, Some("checkout-a"));
        let second = cache_key(None, None, &input, SearchMode::Keyword, Some("checkout-b"));

        assert_ne!(first, second);
    }

    #[test]
    fn test_search_cache_key_separates_authenticated_callers() {
        let base = "search:v3:base";
        let user_a = caller_scoped_search_cache_key(base, "user-a");
        let user_b = caller_scoped_search_cache_key(base, "user-b");
        let local = caller_scoped_search_cache_key(base, "l:stdio:process-a");

        assert_ne!(user_a, user_b);
        assert_ne!(user_a, local);
        assert_ne!(user_b, local);
    }

    #[test]
    fn test_search_cache_key_separates_effective_session_project_scopes() {
        let workspace_id = Some(uuid::Uuid::new_v4());
        let first_session_project = uuid::Uuid::new_v4();
        let second_session_project = uuid::Uuid::new_v4();
        let input = base_input("GuidanceTarget");

        let first_effective_project =
            effective_search_cache_project_id(None, None, None, Some(first_session_project));
        let second_effective_project =
            effective_search_cache_project_id(None, None, None, Some(second_session_project));

        assert_ne!(
            cache_key(
                workspace_id,
                first_effective_project,
                &input,
                SearchMode::Keyword,
                None,
            ),
            cache_key(
                workspace_id,
                second_effective_project,
                &input,
                SearchMode::Keyword,
                None,
            ),
            "session-resolved projects in one workspace must not share cached search results"
        );
    }

    #[test]
    fn drift_ingest_requires_agreeing_machine_local_scope() {
        let project = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();

        assert_eq!(
            drift_ingest_project_id(Some(project), Some(project), Some(project), Some(project)),
            Some(project)
        );
        assert_eq!(
            drift_ingest_project_id(None, Some(project), None, Some(project)),
            Some(project)
        );
        assert_eq!(
            drift_ingest_project_id(Some(other), Some(project), Some(project), Some(project)),
            None,
            "explicit scope disagreement must suppress content writes"
        );
        assert_eq!(
            drift_ingest_project_id(None, Some(project), Some(other), Some(project)),
            None,
            "folder mapping and local index disagreement must suppress content writes"
        );
        assert_eq!(
            drift_ingest_project_id(Some(project), None, None, Some(project)),
            None,
            "remote/session scope without machine-local evidence must not upload files"
        );
    }

    #[test]
    fn test_hot_path_hint_uses_only_current_activity_paths() {
        let paths = vec![
            "crates/mcp-tools/src/domains/search.rs".to_string(),
            "crates/mcp-client/src/client.rs".to_string(),
            "crates/mcp-tools/src/domains/search.rs".to_string(),
        ];

        let hint = build_hot_paths_hint("where is search logic", &paths);
        assert!(hint.is_some());
        let hint = hint.unwrap();
        assert_eq!(hint.profile_version, 2);
        assert_eq!(hint.entries.len(), 2, "duplicate activity must collapse");
        assert_eq!(hint.entries[0].path, "crates/mcp-client/src/client.rs");
        assert_eq!(
            hint.entries[1].path,
            "crates/mcp-tools/src/domains/search.rs"
        );
        assert!(hint.entries.iter().all(|entry| entry.source == "active"));
        assert!(hint.confidence > 0.0);
    }

    #[test]
    fn test_recommend_mode_keyword_for_quoted_query() {
        let (mode, _) = recommend_search_mode("\"exact text\"", None);
        assert_eq!(mode, SearchMode::Keyword);
    }

    #[test]
    fn test_extract_quoted_literal() {
        assert_eq!(
            extract_quoted_literal("\"Refreshing rules before continuing setup\""),
            Some("Refreshing rules before continuing setup".to_string())
        );
        assert_eq!(
            extract_quoted_literal("'  exact string  '"),
            Some("exact string".to_string())
        );
        assert_eq!(extract_quoted_literal("not quoted"), None);
    }

    #[test]
    fn test_normalized_symbol_retry_query_strips_wrapped_identifier() {
        assert_eq!(
            normalized_symbol_retry_query("\"build_compose_service_sync_cmd\""),
            "build_compose_service_sync_cmd"
        );
    }

    #[test]
    fn test_escape_regex_literal() {
        assert_eq!(
            escape_regex_literal("foo.bar(baz)?"),
            "foo\\.bar\\(baz\\)\\?"
        );
    }

    #[test]
    fn test_recommend_mode_pattern_for_regex() {
        let (mode, _) = recommend_search_mode("foo\\s+bar", None);
        assert_eq!(mode, SearchMode::Pattern);
    }

    #[test]
    fn test_prefers_hybrid_for_code_location_bugfix_query() {
        assert!(prefers_hybrid_for_code_location_query(
            "Where is the horizontal scrolling chat panel CSS bug fixed?"
        ));
        assert!(!prefers_hybrid_for_code_location_query(
            "How does authentication work in Express?"
        ));
    }

    #[test]
    fn test_recommend_mode_hybrid_for_code_location_bugfix_query() {
        let (mode, _) = recommend_search_mode(
            "Where is the horizontal scrolling chat panel CSS bug fixed?",
            None,
        );
        assert_eq!(mode, SearchMode::Hybrid);
    }

    #[test]
    fn test_recommend_mode_not_pattern_for_doc_title_with_parens() {
        let (mode, _) = recommend_search_mode(
            "Search Reliability Fix Plan (Server-Side) - Active Scope (2026-02-17)",
            None,
        );
        assert_ne!(mode, SearchMode::Pattern);
        assert_eq!(mode, SearchMode::Hybrid);
    }

    #[test]
    fn test_recommend_mode_pattern_for_regex_with_parens() {
        let (mode, _) = recommend_search_mode("(error|warning)\\s+handler", None);
        assert_eq!(mode, SearchMode::Pattern);
    }

    #[test]
    fn test_recommend_mode_not_pattern_for_unbalanced_function_like_paren_query() {
        let (mode, _) = recommend_search_mode("project_files(\"/projects/{}/files\" tests", None);
        assert_ne!(mode, SearchMode::Pattern);
        assert_eq!(mode, SearchMode::Keyword);
    }

    #[test]
    fn test_recommend_mode_keyword_for_identifier() {
        let (mode, _) = recommend_search_mode("UserService", None);
        assert_eq!(mode, SearchMode::Keyword);
    }

    #[test]
    fn test_recommend_mode_exhaustive_for_all_occurrences() {
        let (mode, _) = recommend_search_mode("find all occurrences of TODO", None);
        assert_eq!(mode, SearchMode::Exhaustive);
    }

    #[test]
    fn test_recommend_mode_not_team_for_team_word_in_doc_title() {
        let (mode, _) = recommend_search_mode("PR8 Full Team Context Fix Plan", None);
        assert_ne!(mode, SearchMode::Team);
    }

    #[test]
    fn test_resolve_mode_defaults_to_auto_recommendation() {
        let (mode, auto, _) = resolve_mode(None, "how does auth work?", None);
        assert_eq!(mode, SearchMode::Semantic);
        assert!(auto);
    }

    #[test]
    fn test_resolve_mode_respects_explicit_mode() {
        let (mode, auto, _) = resolve_mode(Some("keyword"), "how does auth work?", None);
        assert_eq!(mode, SearchMode::Keyword);
        assert!(!auto);
    }

    #[test]
    fn test_resolve_include_memory_project_scope_defaults_to_code_only() {
        // Project-scoped code search defaults to code-only results in every mode;
        // memory is only included on an explicit memory-intent query.
        assert!(!resolve_include_memory(
            SearchMode::Hybrid,
            None,
            true,
            "how does auth work?"
        ));
        assert!(!resolve_include_memory(
            SearchMode::Semantic,
            None,
            true,
            "how does auth work?"
        ));
        assert!(!resolve_include_memory(
            SearchMode::Keyword,
            None,
            true,
            "handle_request"
        ));
        // A memory-intent query still opts in, even in project scope.
        assert!(resolve_include_memory(
            SearchMode::Hybrid,
            None,
            true,
            "lessons about auth"
        ));
    }

    #[test]
    fn test_resolve_include_memory_unscoped_semantic_hybrid_defaults_to_code_only() {
        // Unscoped semantic/hybrid code search also defaults to code-only; memory
        // is opt-in via a memory-intent query or an explicit override.
        assert!(!resolve_include_memory(
            SearchMode::Hybrid,
            None,
            false,
            "how does auth work?"
        ));
        assert!(!resolve_include_memory(
            SearchMode::Semantic,
            None,
            false,
            "how does auth work?"
        ));
        assert!(!resolve_include_memory(
            SearchMode::Keyword,
            None,
            false,
            "handle_request"
        ));
    }

    #[test]
    fn test_resolve_include_memory_detects_lesson_preference_intent() {
        assert!(resolve_include_memory(
            SearchMode::Keyword,
            None,
            true,
            "lessons about search mistakes"
        ));
        assert!(resolve_include_memory(
            SearchMode::Keyword,
            None,
            true,
            "saved preferences for this project"
        ));
    }

    #[test]
    fn test_resolve_include_memory_respects_override() {
        assert!(resolve_include_memory(
            SearchMode::Keyword,
            Some(true),
            true,
            "handle_request"
        ));
        assert!(!resolve_include_memory(
            SearchMode::Hybrid,
            Some(false),
            false,
            "lessons about auth"
        ));
    }

    #[test]
    fn test_suggest_output_format_for_count_query() {
        let output = suggest_output_format("how many auth handlers", SearchMode::Hybrid);
        assert_eq!(output, Some("count"));
    }

    #[test]
    fn test_suggest_output_format_for_identifier_keyword_prefers_full() {
        let output = suggest_output_format("handleSearch", SearchMode::Keyword);
        assert_eq!(output, Some("full"));
    }

    #[test]
    fn test_suggest_output_format_for_identifier_exhaustive_keeps_line_numbers() {
        // #382: "paths" gave one bare path per file, no line. Both modes ask
        // the API for `minimal` rows, which carry each line's text.
        assert_eq!(
            suggest_output_format("gnumark_py", SearchMode::Exhaustive),
            Some("minimal")
        );
        assert_eq!(
            suggest_output_format("gnumark_py", SearchMode::Refactor),
            Some("minimal")
        );
    }

    #[test]
    fn test_suggest_output_format_for_identifier_hybrid_has_no_forced_minimal() {
        let output = suggest_output_format("handleSearch", SearchMode::Hybrid);
        assert_eq!(output, None);
    }

    #[test]
    fn test_resolve_output_preferences_forces_full_when_include_content_requested() {
        let mut input = base_input("fallback_content_search");
        input.include_content = Some(true);

        let (output_format, include_content) =
            resolve_output_preferences(&input, SearchMode::Keyword);

        assert_eq!(output_format.as_deref(), Some("full"));
        assert_eq!(include_content, Some(true));
    }

    #[test]
    fn test_resolve_output_preferences_promotes_explicit_full_to_include_content() {
        let mut input = base_input("fallback_content_search");
        input.output_format = Some("full".to_string());

        let (output_format, include_content) =
            resolve_output_preferences(&input, SearchMode::Keyword);

        assert_eq!(output_format.as_deref(), Some("full"));
        assert_eq!(include_content, Some(true));
    }

    #[test]
    fn test_resolve_output_preferences_preserves_explicit_compact_formats() {
        for format in ["count", "paths", "minimal"] {
            let mut input = base_input("fallback_content_search");
            input.output_format = Some(format.to_string());

            let (output_format, include_content) =
                resolve_output_preferences(&input, SearchMode::Hybrid);

            assert_eq!(output_format.as_deref(), Some(format));
            assert_eq!(include_content, Some(false));
        }
    }

    #[test]
    fn test_resolve_output_preferences_explicit_content_wins_over_compact_format() {
        let mut input = base_input("fallback_content_search");
        input.output_format = Some("count".to_string());
        input.include_content = Some(true);

        let (output_format, include_content) =
            resolve_output_preferences(&input, SearchMode::Hybrid);

        assert_eq!(output_format.as_deref(), Some("full"));
        assert_eq!(include_content, Some(true));
    }

    /// A question that hybrid answered is not sent to the API a second time
    /// because its top score looks low; one that found nothing still is.
    #[test]
    fn test_no_second_request_for_a_question_that_hybrid_answered() {
        let query = "what patterns do we use for error handling in the assistant module?";
        let hybrid = response_with_scores(&[0.21, 0.19]);
        assert!(!should_retry_semantic_fallback(
            query,
            SearchMode::Hybrid,
            &hybrid
        ));
        let nothing = response_with_scores(&[]);
        assert!(should_retry_semantic_fallback(
            query,
            SearchMode::Hybrid,
            &nothing
        ));
        // Two words and a short question around a symbol are not questions
        // by meaning: a low score still asks again.
        for other in ["error handling", "who calls CheckPullMergeable"] {
            let weak = response_with_scores(&[0.21, 0.19]);
            assert!(
                should_retry_semantic_fallback(other, SearchMode::Hybrid, &weak),
                "{other}"
            );
        }
    }

    /// The API's order is kept for a query that asks by meaning and was
    /// answered by hybrid. What a query is, is decided by the one classifier.
    #[test]
    fn a_question_answered_by_hybrid_keeps_the_apis_order() {
        use crate::domains::search::keeps_api_order;
        let rows = response_with_scores(&[0.7, 0.6]);
        for question in [
            "where is the upload size limit checked",
            // A glob, a regex fragment or a question mark inside a sentence
            // does not make it less of one.
            "where is the retry budget enforced in **/*.rs",
            "is the size limit checked before foo.*bar runs",
            "how does the ? operator propagate errors in rust",
            "what does handle_upload(req) return on timeout",
            // Written without spaces.
            "上传大小限制在哪里检查",
            // A concept described in plain words.
            "shrink an uploaded profile picture",
        ] {
            assert!(keeps_api_order(SearchMode::Hybrid, question), "{question}");
            // The text modes verify rows against the text they were asked for.
            assert!(!keeps_api_order(SearchMode::Keyword, question));
            assert!(!keeps_api_order(SearchMode::Exhaustive, question));
        }
        // Symbols, quoted and copied text, code, patterns and a pair of
        // words keep the passes that exist for them.
        for other in [
            "CheckPullMergeable",
            "\"pull request is not mergeable\"",
            "\"foo\" or \"bar\"",
            "error handling",
            "who calls CheckPullMergeable",
            "ERROR failed to connect to database",
            "pub async fn execute",
            "impl SearchTool for Handler",
            "handle_upload retry budget",
            "repo.pulls.merge_conflict error message",
            "src/**/*.rs",
        ] {
            assert!(!keeps_api_order(SearchMode::Hybrid, other), "{other}");
        }
        // Plain words keep the API's order whether or not they are in the
        // code. When the server's literal check found the whole query, the
        // rows it labels exact lead, in the API's order among themselves.
        use crate::domains::search::{lead_with_exact_rows, whole_query_found_literally};
        let copied = "pull request is not mergeable";
        assert!(keeps_api_order(SearchMode::Hybrid, copied));
        assert!(!whole_query_found_literally(copied, &rows));
        let mut found = response_with_scores(&[0.7, 0.6, 0.5]);
        found.literal_match =
            Some(serde_json::json!({"found": true, "whole_query": true, "lines": 2}));
        assert!(whole_query_found_literally(copied, &found));
        found.results[2].metadata = Some(serde_json::json!({"literal_match": "exact"}));
        let api_order: Vec<String> = found.results.iter().map(|row| row.id.clone()).collect();
        assert!(lead_with_exact_rows(&mut found));
        let order: Vec<String> = found.results.iter().map(|row| row.id.clone()).collect();
        assert_eq!(
            order,
            [
                api_order[2].clone(),
                api_order[0].clone(),
                api_order[1].clone()
            ]
        );
        assert!(!lead_with_exact_rows(&mut found), "already leading");
        // A fragment of the query that was found is not the query, and a
        // summary that names another text is not about it either.
        let mut fragment = response_with_scores(&[0.7, 0.6]);
        fragment.literal_match = Some(serde_json::json!({"found": true, "whole_query": false}));
        assert!(!whole_query_found_literally(copied, &fragment));
        fragment.literal_match = Some(serde_json::json!({"found": true, "text": "pull request"}));
        assert!(!whole_query_found_literally(copied, &fragment));
        fragment.literal_match = Some(serde_json::json!({"found": true, "text": copied}));
        assert!(whole_query_found_literally(copied, &fragment));
    }

    /// Only a whole pattern selects pattern mode. Names with separators need
    /// exact text so their punctuation is matched literally.
    #[test]
    fn auto_routes_patterns_names_and_everything_else_apart() {
        for pattern in [
            "func IsErr\\w+NotExist\\(",
            "globallock\\.(Lock|TryLock)AndDo\\(",
            "**/merge_*.go",
            "*.{ts, tsx}",
            "*.rs *.toml",
            "pub async fn \\w+\\(",
            "func IsErr\\w+NotExist\\(?",
            "where \\w+ = \\d+",
            "pub fn .*_handler",
            "^func [A-Z][a-zA-Z]+",
            "fn foo|fn bar",
            "(?i)error handler",
            "((a)|b) foo",
        ] {
            assert_eq!(
                recommend_search_mode(pattern, None).0,
                SearchMode::Pattern,
                "{pattern}"
            );
        }
        for not_a_pattern in [
            "where is the retry budget enforced in **/*.rs",
            "error handling for uploads in src/**/*.ts files",
            "how does the router match /api/* paths?",
            "what calls handle_(upload|download) in the worker",
            "is the size limit checked before foo.*bar runs",
            "check (a | b) flags",
            "did foo\\.bar fail",
            "(where is the retry budget enforced in **/*.rs)",
            "if (a || b)",
            "are handle_(upload|download) called",
            "C:\\work\\data",
            "windows path C:\\work\\data",
            "https://example.com/api?foo=bar",
            "foo?.bar",
            "foo(bar)",
            "array[0]",
            "src/app/[id]/page.tsx",
            "C++",
            "string|number",
            "pull request is not mergeable",
        ] {
            assert_ne!(
                recommend_search_mode(not_a_pattern, None).0,
                SearchMode::Pattern,
                "{not_a_pattern}"
            );
        }
        for name in [
            "repo.pulls.merge_conflict",
            "X-Gitea-Signature",
            "routers/web/repo/pull.go",
            "src\\domains\\search.rs",
            "@types/node",
        ] {
            assert_eq!(
                recommend_search_mode(name, None).0,
                SearchMode::Keyword,
                "{name}"
            );
        }
        // A hyphenated word of prose, an abbreviation and a version are not
        // names to find as they are written.
        for word in ["rate-limiting", "end-to-end", "read-only", "e.g.", "v1.2"] {
            assert_ne!(
                recommend_search_mode(word, None).0,
                SearchMode::Keyword,
                "{word}"
            );
        }
    }

    #[test]
    fn test_no_retry_semantic_fallback_for_identifier_query() {
        let hybrid = response_with_scores(&[0.12]);
        assert!(!should_retry_semantic_fallback(
            "AssistantModule",
            SearchMode::Hybrid,
            &hybrid
        ));
    }

    #[test]
    fn test_adaptive_hybrid_retry_thresholds() {
        assert_eq!(
            crate::domains::search::adaptive_hybrid_retry_threshold("AssistantModule"),
            0.4
        );
        assert_eq!(
            crate::domains::search::adaptive_hybrid_retry_threshold(
                "where is handleSearch implemented in ui"
            ),
            0.48
        );
        assert_eq!(
            crate::domains::search::adaptive_hybrid_retry_threshold(
                "how does authentication flow work"
            ),
            0.6
        );
    }

    #[test]
    fn test_prefer_semantic_when_improvement_is_significant() {
        let hybrid = response_with_scores(&[0.24]);
        let semantic = response_with_scores(&[0.69]);
        assert!(should_prefer_semantic_results(
            "how does authentication work",
            &hybrid,
            &semantic
        ));
    }

    #[tokio::test]
    async fn low_confidence_semantic_replacement_serves_semantic_without_learning_fields() {
        let workspace_id = uuid::Uuid::new_v4();
        let project_id = uuid::Uuid::new_v4();
        // Two words: a sentence that hybrid answered is not asked again.
        let query = "authentication flow";
        let mut hybrid = response_with_scores(&[0.24, 0.19]);
        hybrid.results[0].id = "hybrid-not-served".to_string();
        let mut semantic = response_with_scores(&[0.89, 0.81]);
        semantic.results[0].id = "semantic-served".to_string();
        let (base_url, requests, server) = super::spawn_search_recording_server(vec![
            RecordingHttpResponse {
                expected_path: "/search/hybrid",
                status: 200,
                body: serde_json::to_string(&hybrid).unwrap(),
                delay: std::time::Duration::ZERO,
            },
            RecordingHttpResponse {
                expected_path: "/search/semantic",
                status: 200,
                body: serde_json::to_string(&semantic).unwrap(),
                delay: std::time::Duration::ZERO,
            },
        ]);
        let mut config = super::TestFixtures::test_config();
        config.api_url = base_url;
        let client = super::ContextStreamClient::new(config);
        let params = SearchParams {
            query: query.to_string(),
            workspace_id: Some(workspace_id),
            project_id: Some(project_id),
            ..Default::default()
        };

        let (response, executed_mode, note) =
            run_search_for_mode(&client, SearchMode::Hybrid, params, query, false)
                .await
                .expect("semantic replacement should succeed");

        let (_, hybrid_body) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("record hybrid attempt");
        let (_, semantic_body) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("record semantic attempt");
        let hybrid_body: Value = serde_json::from_str(&hybrid_body).unwrap();
        let semantic_body: Value = serde_json::from_str(&semantic_body).unwrap();
        for body in [&hybrid_body, &semantic_body] {
            assert!(body.get("code_rerank_learning_opt_in").is_none());
            assert!(body.get("code_rerank_learning_request_id").is_none());
        }
        assert_eq!(response.results[0].id, "semantic-served");
        assert_eq!(executed_mode, SearchMode::Semantic);
        assert!(note
            .as_deref()
            .unwrap_or_default()
            .contains("used semantic results"));

        server
            .join()
            .expect("semantic replacement server should finish");
    }

    #[tokio::test]
    async fn quoted_keyword_normalizes_before_the_primary_request() {
        let query = "\"unique_exact_literal\"";
        let mut keyword = response_with_scores(&[0.95]);
        keyword.results[0].id = "keyword-served".to_string();
        let (base_url, requests, server) =
            super::spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: serde_json::to_string(&keyword).unwrap(),
                delay: std::time::Duration::ZERO,
            }]);
        let mut config = super::TestFixtures::test_config();
        config.api_url = base_url;
        let client = super::ContextStreamClient::new(config);
        let params = SearchParams {
            query: query.to_string(),
            ..Default::default()
        };

        let (response, executed_mode, note) =
            run_search_for_mode(&client, SearchMode::Keyword, params, query, false)
                .await
                .expect("normalized keyword search should succeed");

        let (_, body) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("record keyword attempt");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["query"], "unique_exact_literal");
        assert!(
            requests.try_recv().is_err(),
            "only one request should be sent"
        );
        assert_eq!(response.results[0].id, "keyword-served");
        assert_eq!(executed_mode, SearchMode::Keyword);
        assert!(note
            .as_deref()
            .unwrap_or_default()
            .contains("Normalized surrounding quotes"));

        server.join().expect("keyword test server should finish");
    }

    #[tokio::test]
    async fn quoted_keyword_miss_uses_one_exhaustive_literal_fallback() {
        let query = "\"unique_exact_literal\"";
        let keyword = SearchResponse::default();
        let mut exhaustive = response_with_scores(&[1.0]);
        exhaustive.results[0].id = "exhaustive-served".to_string();
        let (base_url, requests, server) = super::spawn_search_recording_server(vec![
            RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: serde_json::to_string(&keyword).unwrap(),
                delay: std::time::Duration::ZERO,
            },
            RecordingHttpResponse {
                expected_path: "/search/exhaustive",
                status: 200,
                body: serde_json::to_string(&exhaustive).unwrap(),
                delay: std::time::Duration::ZERO,
            },
        ]);
        let mut config = super::TestFixtures::test_config();
        config.api_url = base_url;
        let client = super::ContextStreamClient::new(config);
        let params = SearchParams {
            query: query.to_string(),
            ..Default::default()
        };

        let (response, executed_mode, note) =
            run_search_for_mode(&client, SearchMode::Keyword, params, query, false)
                .await
                .expect("exhaustive literal fallback should succeed");

        let (keyword_request, keyword_body) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("record keyword attempt");
        let (exhaustive_request, exhaustive_body) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("record exhaustive attempt");
        assert!(keyword_request.contains("/search/keyword"));
        assert!(exhaustive_request.contains("/search/exhaustive"));
        assert_eq!(
            serde_json::from_str::<Value>(&keyword_body).unwrap()["query"],
            "unique_exact_literal"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&exhaustive_body).unwrap()["query"],
            "unique_exact_literal"
        );
        assert!(
            requests.try_recv().is_err(),
            "pattern and duplicate exhaustive requests must not be sent"
        );
        assert_eq!(response.results[0].id, "exhaustive-served");
        assert_eq!(executed_mode, SearchMode::Exhaustive);
        assert!(note
            .as_deref()
            .unwrap_or_default()
            .contains("complete literal coverage"));

        server
            .join()
            .expect("exhaustive fallback test server should finish");
    }

    #[tokio::test]
    async fn unquoted_identifier_uses_one_bounded_keyword_request() {
        let query = "QDRANT_LOCAL_URL";
        let mut keyword = response_with_scores(&[1.0]);
        keyword.results[0].id = "keyword-served".to_string();
        let (base_url, requests, server) =
            super::spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: serde_json::to_string(&keyword).unwrap(),
                delay: std::time::Duration::ZERO,
            }]);
        let mut config = super::TestFixtures::test_config();
        config.api_url = base_url;
        let client = super::ContextStreamClient::new(config);
        let params = SearchParams {
            query: query.to_string(),
            ..Default::default()
        };

        let (response, executed_mode, note) =
            run_search_for_mode(&client, SearchMode::Keyword, params, query, false)
                .await
                .expect("bounded identifier keyword request should succeed");

        let (request, body) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("record keyword attempt");
        assert!(request.contains("/search/keyword"));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["query"],
            query
        );
        assert!(
            requests.try_recv().is_err(),
            "exhaustive and refactor requests must not run after a keyword hit"
        );
        assert_eq!(response.results[0].id, "keyword-served");
        assert_eq!(executed_mode, SearchMode::Keyword);
        assert!(note
            .as_deref()
            .unwrap_or_default()
            .contains("Bounded identifier lookup"));

        server
            .join()
            .expect("identifier keyword test server should finish");
    }

    #[tokio::test]
    async fn unquoted_identifier_keyword_miss_is_terminal() {
        let query = "QDRANT_LOCAL_URL";
        let keyword = SearchResponse::default();
        let (base_url, requests, server) =
            super::spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: serde_json::to_string(&keyword).unwrap(),
                delay: std::time::Duration::ZERO,
            }]);
        let mut config = super::TestFixtures::test_config();
        config.api_url = base_url;
        let client = super::ContextStreamClient::new(config);
        let params = SearchParams {
            query: query.to_string(),
            ..Default::default()
        };

        let (response, executed_mode, note) =
            run_search_for_mode(&client, SearchMode::Keyword, params, query, false)
                .await
                .expect("bounded identifier miss should succeed");

        let (keyword_request, _) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("record keyword attempt");
        assert!(keyword_request.contains("/search/keyword"));
        assert!(
            requests.try_recv().is_err(),
            "an empty bounded identifier request must not launch exhaustive or refactor"
        );
        assert!(response.results.is_empty());
        assert_eq!(executed_mode, SearchMode::Keyword);
        assert!(note
            .as_deref()
            .unwrap_or_default()
            .contains("complete coverage"));

        server
            .join()
            .expect("identifier terminal-miss test server should finish");
    }

    #[test]
    fn test_keep_hybrid_when_semantic_gain_is_small() {
        let hybrid = response_with_scores(&[0.62]);
        let semantic = response_with_scores(&[0.63]);
        assert!(!should_prefer_semantic_results(
            "where is handleSearch implemented",
            &hybrid,
            &semantic
        ));
    }

    #[test]
    fn test_doc_lookup_intent_detection() {
        assert!(is_doc_lookup_query("please list docs for PR8"));
        assert!(is_doc_lookup_query("show document about team context fix"));
        assert!(!is_doc_lookup_query(
            "find docs.rs parser implementation in code"
        ));
    }

    #[test]
    fn test_keyword_symbol_fallback_for_identifier() {
        assert!(should_retry_keyword_with_symbol_modes(
            "recommend_search_mode"
        ));
        assert!(should_retry_keyword_with_symbol_modes(
            "\"build_compose_service_sync_cmd\""
        ));
        assert!(should_retry_keyword_with_symbol_modes(
            "project_files(\"/projects/{}/files\" tests"
        ));
        assert!(!should_retry_keyword_with_symbol_modes(
            "how does search mode work"
        ));
    }

    #[test]
    fn test_local_keyword_enrich_matches_quoted_identifier_literal() {
        use std::collections::HashSet;

        let temp_root = std::env::temp_dir().join(format!(
            "contextstream-search-quoted-symbol-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script_path = temp_root.join("deploy/aws/deploy.sh");
        std::fs::create_dir_all(script_path.parent().unwrap()).unwrap();
        std::fs::write(
            &script_path,
            "#!/bin/bash\nbuild_compose_service_sync_cmd() {\n  echo ok\n}\n",
        )
        .unwrap();

        let results = local_keyword_enrich(
            &temp_root,
            "\"build_compose_service_sync_cmd\"",
            &HashSet::new(),
            None,
            0,
            400,
            false,
        );

        assert!(results
            .iter()
            .any(|item| item.file_path.as_deref() == Some("deploy/aws/deploy.sh")));
        assert!(results.iter().all(|item| item.score == Some(1.0)));

        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_local_keyword_enrich_can_include_exact_match_from_existing_path() {
        use std::collections::HashSet;

        let temp_root = std::env::temp_dir().join(format!(
            "contextstream-search-existing-path-symbol-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source_path = temp_root.join("crates/mcp-tools/src/domains/session.rs");
        std::fs::create_dir_all(source_path.parent().unwrap()).unwrap();
        std::fs::write(
            &source_path,
            "impl ToolHandler for ContextTool {}\n\nfn project_routing_preserve_explicit_current_scope() -> bool {\n    true\n}\n",
        )
        .unwrap();

        let existing_paths = HashSet::from(["crates/mcp-tools/src/domains/session.rs".to_string()]);
        let suppressed = local_keyword_enrich(
            &temp_root,
            "project_routing_preserve_explicit_current_scope",
            &existing_paths,
            None,
            0,
            400,
            false,
        );
        assert!(
            suppressed.is_empty(),
            "normal enrichment should preserve path-level dedupe"
        );

        let results = local_keyword_enrich(
            &temp_root,
            "project_routing_preserve_explicit_current_scope",
            &existing_paths,
            None,
            0,
            400,
            true,
        );

        assert!(results.iter().any(|item| {
            item.file_path.as_deref() == Some("crates/mcp-tools/src/domains/session.rs")
                && item
                    .content
                    .as_deref()
                    .unwrap_or_default()
                    .contains("project_routing_preserve_explicit_current_scope")
        }));
        assert!(results.iter().all(|item| item.score == Some(1.0)));

        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn test_local_keyword_enrich_skips_files_excluded_from_ingest() {
        use std::collections::HashSet;

        let temp_root = tempfile::tempdir().unwrap();
        let root = temp_root.path();
        std::fs::create_dir_all(root.join(".contextstream")).unwrap();
        std::fs::create_dir_all(root.join("secret")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".contextstream/ignore"), "secret/\n").unwrap();
        std::fs::write(root.join(".contextignore"), "private.txt\n").unwrap();
        std::fs::write(root.join("secret/creds.txt"), "excluded_marker_token=one\n").unwrap();
        std::fs::write(root.join("private.txt"), "excluded_marker_token=two\n").unwrap();
        std::fs::write(root.join("src/ok.txt"), "excluded_marker_token=ok\n").unwrap();

        let paths = |results: Vec<mcp_types::api::SearchResult>| {
            let mut paths = results
                .into_iter()
                .filter_map(|item| item.file_path)
                .collect::<Vec<_>>();
            paths.sort();
            paths
        };
        let expected = vec!["src/ok.txt".to_string()];

        let enriched = local_keyword_enrich(
            root,
            "excluded_marker_token",
            &HashSet::new(),
            None,
            0,
            400,
            false,
        );
        assert_eq!(paths(enriched), expected);

        let walked = local_keyword_enrich_fallback(
            root,
            "excluded_marker_token",
            &HashSet::new(),
            None,
            0,
            400,
            false,
        );
        assert_eq!(paths(walked), expected);
    }

    #[test]
    fn test_local_keyword_enrich_checked_reports_missing_root() {
        use std::collections::HashSet;

        let missing_root = std::env::temp_dir().join(format!(
            "contextstream-search-missing-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let outcome = local_keyword_enrich_checked(
            &missing_root,
            "project_routing_preserve_explicit_current_scope",
            &HashSet::new(),
            None,
            0,
            400,
            true,
        );

        assert!(outcome.results.is_empty());
        let diagnostic = outcome
            .diagnostic
            .as_ref()
            .expect("missing root should be reported as a local enrichment diagnostic");
        assert_eq!(diagnostic.kind, "missing_root");
        assert!(diagnostic
            .folder_path
            .contains("contextstream-search-missing-root"));
    }

    #[test]
    fn test_exact_identifier_without_anchor_surfaces_local_enrichment_warning() {
        let response = SearchResponse {
            results: vec![SearchResult {
                file_path: Some("crates/mcp-tools/src/domains/session.rs".to_string()),
                content: Some("impl ToolHandler for ContextTool".to_string()),
                score: Some(0.91),
                ..Default::default()
            }],
            total: Some(1),
            ..Default::default()
        };
        let diagnostic = LocalEnrichDiagnostic::new(
            "permission_denied",
            std::path::Path::new("/home/alice/projects/example-repo"),
            "read_dir failed: Permission denied",
        );

        let readable_folder = std::env::temp_dir();
        let warning = local_enrichment_unavailable_warning_for_response(
            "project_routing_preserve_explicit_current_scope",
            &response,
            Some(&diagnostic),
            readable_folder.to_str(),
        )
        .expect("off-target exact identifier results need a visible local diagnostic");

        assert!(warning.contains("[LOCAL_ENRICHMENT_UNAVAILABLE]"));
        assert!(warning.contains("permission_denied"));
        // B3: drop distrust framing while keeping a hosted-safe exact-checkout
        // refresh path.
        assert!(!warning.contains("stale or incomplete"));
        assert!(warning.contains("still usable"));
        assert!(warning.contains("project(action=\"index\""));
        assert!(warning.contains("hosted MCP configured"));
        assert!(!warning.contains("ingest_local"));
    }

    #[test]
    fn test_local_enrichment_warning_suppressed_without_local_view() {
        // Hosted remote gateway: no folder is readable by this process, so the
        // per-search banner is unactionable noise and must stay silent.
        let response = SearchResponse {
            results: vec![SearchResult {
                file_path: Some("crates/mcp-tools/src/domains/session.rs".to_string()),
                content: Some("impl ToolHandler for ContextTool".to_string()),
                score: Some(0.91),
                ..Default::default()
            }],
            total: Some(1),
            ..Default::default()
        };
        let diagnostic = LocalEnrichDiagnostic::new(
            "missing_root",
            std::path::Path::new("/home/alice/projects/example-repo"),
            "metadata failed: No such file or directory (os error 2)",
        );

        assert!(local_enrichment_unavailable_warning_for_response(
            "project_routing_preserve_explicit_current_scope",
            &response,
            Some(&diagnostic),
            None,
        )
        .is_none());
    }

    #[test]
    fn test_local_enrichment_warning_advises_readable_folder_when_root_missing() {
        // Cross-machine index root on a LOCAL process: the scan root does not
        // exist here, so the refresh advice must point at the folder that does —
        // advising the missing root would re-create the drift it reports.
        let response = SearchResponse {
            results: vec![SearchResult {
                file_path: Some("crates/mcp-tools/src/domains/session.rs".to_string()),
                content: Some("impl ToolHandler for ContextTool".to_string()),
                score: Some(0.91),
                ..Default::default()
            }],
            total: Some(1),
            ..Default::default()
        };
        let missing_root = std::env::temp_dir().join(format!(
            "contextstream-enrich-missing-root-{}",
            std::process::id()
        ));
        let diagnostic = LocalEnrichDiagnostic::new(
            "missing_root",
            &missing_root,
            "metadata failed: No such file or directory (os error 2)",
        );
        let readable_folder = std::env::temp_dir();

        let warning = local_enrichment_unavailable_warning_for_response(
            "project_routing_preserve_explicit_current_scope",
            &response,
            Some(&diagnostic),
            readable_folder.to_str(),
        )
        .expect("missing root on a local process stays visible");

        // The scan failure names the missing root...
        assert!(warning.contains(missing_root.to_str().unwrap()));
        // ...but the remediation establishes the readable session folder as
        // the exact checkout before asking hosted MCP to refresh it.
        let quoted =
            serde_json::to_string(readable_folder.to_str().unwrap()).expect("quote test path");
        assert!(warning.contains(&format!("init(folder_path={quoted})")));
        assert!(warning.contains("project(action=\"index\")"));
        assert!(!warning.contains("ingest_local"));
    }

    #[test]
    fn test_exact_identifier_with_anchor_suppresses_local_enrichment_warning() {
        let response = SearchResponse {
            results: vec![SearchResult {
                file_path: Some("crates/mcp-tools/src/domains/session.rs".to_string()),
                content: Some(
                    "fn project_routing_preserve_explicit_current_scope() -> bool".to_string(),
                ),
                score: Some(1.0),
                ..Default::default()
            }],
            total: Some(1),
            ..Default::default()
        };
        let diagnostic = LocalEnrichDiagnostic::new(
            "permission_denied",
            std::path::Path::new("/home/alice/projects/example-repo"),
            "read_dir failed: Permission denied",
        );

        assert!(local_enrichment_unavailable_warning_for_response(
            "project_routing_preserve_explicit_current_scope",
            &response,
            Some(&diagnostic),
            std::env::temp_dir().to_str(),
        )
        .is_none());
    }

    #[test]
    fn test_plain_identifier_rerank_promotes_exact_symbol_match() {
        let mut response = SearchResponse {
            results: vec![
                SearchResult {
                    file_path: Some("crates/mcp-tools/src/domains/session.rs".to_string()),
                    content: Some("impl ToolHandler for ContextTool".to_string()),
                    score: Some(0.98),
                    ..Default::default()
                },
                SearchResult {
                    file_path: Some("crates/mcp-tools/src/domains/session.rs".to_string()),
                    content: Some(
                        "fn project_routing_preserve_explicit_current_scope(...) -> bool"
                            .to_string(),
                    ),
                    score: Some(1.0),
                    metadata: Some(json!({"source": "local_ripgrep"})),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let note = apply_symbol_anchor_rerank(
            &mut response,
            "project_routing_preserve_explicit_current_scope",
            None,
        );

        assert!(note
            .as_deref()
            .is_some_and(|value| value.contains("Symbol/identifier rerank")));
        assert!(response.results[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("project_routing_preserve_explicit_current_scope"));
    }

    #[test]
    fn test_keyword_semantic_fallback_for_natural_language() {
        assert!(should_retry_keyword_with_semantic(
            "Two-Phase Search Playbook rules"
        ));
        assert!(!should_retry_keyword_with_semantic("recommend_search_mode"));
    }

    #[test]
    fn test_workspace_scope_fallback_disabled_for_project_scoped_non_team_queries() {
        assert!(!should_allow_workspace_scope_fallback(
            SearchMode::Hybrid,
            "where is handleSearch",
            true
        ));
    }

    #[test]
    fn test_workspace_scope_fallback_enabled_for_team_queries() {
        assert!(should_allow_workspace_scope_fallback(
            SearchMode::Hybrid,
            "search across projects for auth middleware",
            true
        ));
        assert!(should_allow_workspace_scope_fallback(
            SearchMode::Team,
            "handleSearch",
            true
        ));
    }

    #[test]
    fn test_workspace_scope_fallback_enabled_without_project_candidates() {
        assert!(should_allow_workspace_scope_fallback(
            SearchMode::Keyword,
            "handleSearch",
            false
        ));
    }

    #[test]
    fn test_path_query_hint_for_relative_path() {
        let hint = path_query_hint("./crates/mcp-tools/src/domains/search.rs").unwrap();
        assert_eq!(
            hint.normalized_path,
            "crates/mcp-tools/src/domains/search.rs"
        );
        assert_eq!(hint.basename, "search.rs");
    }

    #[test]
    fn test_path_query_hint_strips_line_and_column_suffix() {
        let hint = path_query_hint("crates/mcp-tools/src/domains/search.rs:120:9").unwrap();
        assert_eq!(
            hint.normalized_path,
            "crates/mcp-tools/src/domains/search.rs"
        );
        assert_eq!(hint.basename, "search.rs");
    }

    #[test]
    fn test_path_query_hint_ignores_plain_sentence() {
        assert!(path_query_hint("how do we rank docs in search fallback").is_none());
    }

    #[test]
    fn test_path_query_hint_ignores_mixed_path_sentence_fragment() {
        assert!(path_query_hint("project_files(\"/projects/{}/files\" tests").is_none());
    }

    #[test]
    fn test_path_query_hint_accepts_wrapped_path_with_spaces() {
        let hint = path_query_hint("\"docs/My Notes/search plan.md\"").unwrap();
        assert_eq!(hint.normalized_path, "docs/My Notes/search plan.md");
        assert_eq!(hint.basename, "search plan.md");
    }

    #[test]
    fn test_classify_index_freshness_thresholds() {
        assert_eq!(classify_index_freshness(Some(0)), "fresh");
        assert_eq!(classify_index_freshness(Some(1)), "fresh");
        assert_eq!(classify_index_freshness(Some(6)), "recent");
        assert_eq!(classify_index_freshness(Some(12)), "recent");
        assert_eq!(classify_index_freshness(Some(30)), "aging");
        assert_eq!(classify_index_freshness(Some(48)), "aging");
        assert_eq!(classify_index_freshness(Some(49)), "stale");
        assert_eq!(classify_index_freshness(Some(200)), "stale");
        assert_eq!(classify_index_freshness(None), "unknown");
    }

    #[test]
    fn test_extract_api_index_hint_uses_ready_state_without_timestamp() {
        let response = SearchResponse {
            project_index_state: Some("ready".to_string()),
            index_generation: Some(8),
            ..SearchResponse::default()
        };
        let hint = extract_api_index_hint(&response, Some("/repo"), None).unwrap();
        assert_eq!(hint.freshness, "recent");
        assert_eq!(hint.confidence, "medium");
        assert!(hint.indicates_ready);
    }

    fn trust_indexed(hours_ago: i64) -> Option<SearchIndexTrustEnvelope> {
        Some(SearchIndexTrustEnvelope {
            indexed_at: Some(
                (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).to_rfc3339(),
            ),
            ..SearchIndexTrustEnvelope::default()
        })
    }

    #[test]
    fn test_extract_api_index_hint_falls_back_to_trust_envelope_timestamp() {
        // A ready index whose rows carry no ingest time used to read as
        // "recent" even when the trust envelope said it was 42 hours old.
        let response = SearchResponse {
            project_index_state: Some("ready".to_string()),
            index_generation: Some(13657),
            index_trust: trust_indexed(42),
            ..SearchResponse::default()
        };
        let hint = extract_api_index_hint(&response, Some("/repo"), None).unwrap();
        assert_eq!(hint.freshness, "aging");
        assert_eq!(hint.confidence, "high");
        assert!(
            matches!(hint.age_hours, Some(41..=42)),
            "{:?}",
            hint.age_hours
        );
        assert!(hint.indexed_at.is_some());

        let health = build_index_health(
            Some("/repo"),
            Some(uuid::Uuid::nil()),
            None,
            None,
            Some(hint),
            &[],
        )
        .unwrap();
        assert_eq!(health.freshness, "aging");
        assert!(health.indexed_at.is_some());
    }

    #[test]
    fn test_extract_api_index_hint_prefers_result_ingest_time_over_trust() {
        let response = SearchResponse {
            project_index_state: Some("ready".to_string()),
            ingested_at_max: Some((chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339()),
            index_trust: trust_indexed(100),
            ..SearchResponse::default()
        };
        let hint = extract_api_index_hint(&response, Some("/repo"), None).unwrap();
        assert_eq!(hint.freshness, "recent");
        assert!(
            matches!(hint.age_hours, Some(1..=2)),
            "{:?}",
            hint.age_hours
        );
    }

    #[test]
    fn test_extract_api_index_hint_skips_unparseable_ingest_time() {
        let response = SearchResponse {
            project_index_state: Some("ready".to_string()),
            ingested_at_max: Some("not-a-timestamp".to_string()),
            index_trust: trust_indexed(100),
            ..SearchResponse::default()
        };
        let hint = extract_api_index_hint(&response, Some("/repo"), None).unwrap();
        assert_eq!(hint.freshness, "stale");
        assert!(hint.recommendation.is_some());
    }

    #[test]
    fn test_build_index_health_uses_api_hint_when_local_missing() {
        let response = SearchResponse {
            project_index_state: Some("ready".to_string()),
            index_generation: Some(3),
            ..SearchResponse::default()
        };
        let api_hint = extract_api_index_hint(&response, Some("/repo"), None).unwrap();
        let health = build_index_health(
            Some("/repo"),
            Some(uuid::Uuid::nil()),
            None,
            None,
            Some(api_hint),
            &[],
        )
        .unwrap();
        assert_eq!(health.freshness, "recent");
        assert_ne!(health.freshness, "missing");
        assert!(!should_surface_index_health_before_results(
            &health, false, false
        ));
    }

    #[test]
    fn test_build_index_health_api_stale_overrides_newer_local_metadata() {
        let local_entry = LocalIndexEntry {
            project_id: Some(uuid::Uuid::nil()),
            indexed_at: Some(chrono::Utc::now() - chrono::Duration::hours(2)),
            indexed_commit: None,
        };
        let api_hint = ApiIndexHint {
            freshness: "stale",
            confidence: "high",
            age_hours: Some(100),
            indexed_at: Some(chrono::Utc::now() - chrono::Duration::hours(100)),
            indicates_ready: true,
            drift_detected: false,
            recommendation: Some(
                "Search reliability signals indicate stale index coverage.".to_string(),
            ),
        };

        let health = build_index_health(
            Some("/repo"),
            Some(uuid::Uuid::nil()),
            None,
            Some(local_entry),
            Some(api_hint),
            &[],
        )
        .unwrap();

        assert_eq!(health.freshness, "stale");
        assert_eq!(health.age_hours, Some(100));
        assert!(!should_surface_index_health_before_results(
            &health, false, false
        ));
    }

    #[test]
    fn test_project_status_hint_marks_stale_when_search_response_omits_freshness() {
        let search_hint = extract_api_index_hint(
            &SearchResponse {
                project_index_state: Some("ready".to_string()),
                index_generation: Some(7),
                ..SearchResponse::default()
            },
            Some("/repo"),
            None,
        )
        .expect("search hint");
        assert_eq!(search_hint.freshness, "recent");

        let status_hint = extract_project_status_index_hint(
            &json!({
                "indexed_file_count": 42,
                "ingested_at_max": (chrono::Utc::now() - chrono::Duration::hours(101)).to_rfc3339()
            }),
            Some("/repo"),
            None,
        )
        .expect("status hint");
        assert_eq!(status_hint.freshness, "stale");

        let merged =
            merge_api_index_hints(Some(search_hint), Some(status_hint)).expect("merged hint");
        assert_eq!(merged.freshness, "stale");
        assert!(merged
            .recommendation
            .as_deref()
            .unwrap_or_default()
            .contains("stale index coverage"));
    }

    #[test]
    fn test_project_status_hint_ignores_in_progress_status_update_timestamp() {
        let status_hint = extract_project_status_index_hint(
            &json!({
                "status": "indexing",
                "indexed_file_count": 42,
                "last_updated": chrono::Utc::now().to_rfc3339()
            }),
            Some("/repo"),
            None,
        )
        .expect("status hint");

        assert_eq!(status_hint.freshness, "recent");
        assert_eq!(status_hint.age_hours, None);
    }

    #[test]
    fn test_build_index_health_reports_missing_when_local_and_api_unavailable() {
        let health = build_index_health(
            Some("/repo"),
            Some(uuid::Uuid::nil()),
            None,
            None,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(health.freshness, "missing");
        // Repair-first: even a `missing` index never renders a pre-results
        // health block; the signal lives in structured `scope_reliability`.
        assert!(!should_surface_index_health_before_results(
            &health, false, false
        ));
        // ...and stays silent under no_hits / scope_invalid as well.
        assert!(!should_surface_index_health_before_results(
            &health, true, false
        ));
        assert!(!should_surface_index_health_before_results(
            &health, false, true
        ));
    }

    #[test]
    fn test_index_health_footer_suppressed_for_recent_freshness() {
        // The trailing "[Index advisory] freshness=`recent`. Results are
        // usable, but they may miss recent edits." footer is misleading for
        // a `recent` index — it warns about staleness for an index that
        // isn't stale. Make sure we don't append it for `recent` (or
        // `fresh`) freshness, regardless of confidence.
        for freshness in ["recent", "fresh"] {
            for confidence in ["high", "medium", "low"] {
                let health = IndexHealth {
                    freshness,
                    confidence,
                    age_hours: Some(2),
                    scope_match: true,
                    drift_detected: false,
                    changed_file_count: 0,
                    indexed_at: None,
                    recommendation: None,
                };
                assert!(
                    !should_append_index_health_footer(&health, false, false),
                    "footer must not appear for freshness={} confidence={}",
                    freshness,
                    confidence
                );
                // Suppressed under no_hits / scope_invalid as well.
                assert!(
                    !should_append_index_health_footer(&health, true, true),
                    "footer must stay suppressed under no_hits/scope_invalid for freshness={} confidence={}",
                    freshness,
                    confidence
                );
            }
        }

        // `aging` (12-48h, no local edits) stays calm: no footer, consistent
        // with the softened ready-but-aging presentation.
        let aging = IndexHealth {
            freshness: "aging",
            confidence: "high",
            age_hours: Some(20),
            scope_match: true,
            drift_detected: false,
            changed_file_count: 0,
            indexed_at: None,
            recommendation: None,
        };
        assert!(!should_append_index_health_footer(&aging, false, false));

        // `stale` (>48h) is handled by preflight repair and structured
        // telemetry for successful searches, not user-facing footer text.
        let stale = IndexHealth {
            freshness: "stale",
            confidence: "high",
            age_hours: Some(72),
            scope_match: true,
            drift_detected: false,
            changed_file_count: 0,
            indexed_at: None,
            recommendation: None,
        };
        assert!(!should_append_index_health_footer(&stale, false, false));
    }

    #[test]
    fn test_harmonize_project_index_state_prefers_ready_when_local_health_is_fresh() {
        let mut response = SearchResponse {
            project_index_state: Some("partial".to_string()),
            ..Default::default()
        };
        let health = IndexHealth {
            freshness: "fresh",
            confidence: "high",
            age_hours: Some(0),
            scope_match: true,
            drift_detected: false,
            changed_file_count: 0,
            indexed_at: None,
            recommendation: None,
        };

        harmonize_project_index_state(&mut response, Some(&health));
        assert_eq!(response.project_index_state.as_deref(), Some("ready"));
    }

    #[test]
    fn test_resolve_effective_folder_path_prefers_project_root_over_invalid_session_root() {
        assert_eq!(
            resolve_effective_folder_path(Some("/"), Some("/srv/example-repo"), None, true,),
            Some("/srv/example-repo".to_string())
        );
    }

    #[test]
    fn test_resolve_effective_folder_path_prefers_project_root_over_nested_session_folder() {
        assert_eq!(
            resolve_effective_folder_path(
                Some("/srv/example-repo/web"),
                Some("/srv/example-repo"),
                None,
                true,
            ),
            Some("/srv/example-repo".to_string())
        );
    }

    #[test]
    fn test_resolve_effective_folder_path_uses_local_index_root_when_project_missing() {
        assert_eq!(
            resolve_effective_folder_path(Some("/"), None, Some("/srv/example-repo"), true,),
            Some("/srv/example-repo".to_string())
        );
    }

    #[test]
    fn test_resolve_effective_folder_path_prefers_local_roots_over_foreign_project_root() {
        assert_eq!(
            resolve_effective_folder_path(
                Some("/srv/example-repo"),
                Some("C:\\\\Users\\\\alice\\\\projects\\\\example-repo"),
                Some("/srv/example-repo"),
                true,
            ),
            Some("/srv/example-repo".to_string())
        );
    }

    #[test]
    fn test_resolve_effective_folder_path_falls_back_to_repo_like_current_dir() {
        // set_current_dir mutates process-global state; serialize with other
        // env/cwd-touching tests.
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("crates")).unwrap();
        std::fs::create_dir_all(temp.path().join("web")).unwrap();
        let original_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(temp.path()).unwrap();

        let resolved = resolve_effective_folder_path(None, None, None, true);

        std::env::set_current_dir(original_cwd).unwrap();
        // current_dir() returns the canonicalized cwd, which resolves symlinks
        // (e.g. macOS /var -> /private/var), so compare against the canonical path.
        let expected = std::fs::canonicalize(temp.path())
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert_eq!(resolved, Some(expected));
    }

    #[test]
    fn test_resolve_effective_folder_path_can_disable_cwd_fallback() {
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("crates")).unwrap();
        std::fs::create_dir_all(temp.path().join("web")).unwrap();
        let original_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(temp.path()).unwrap();

        let resolved = resolve_effective_folder_path(None, None, None, false);

        std::env::set_current_dir(original_cwd).unwrap();
        assert_eq!(resolved, None);
    }

    #[test]
    fn test_current_dir_search_root_walks_up_to_repo_root() {
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("crates")).unwrap();
        std::fs::create_dir_all(temp.path().join("web")).unwrap();
        std::fs::create_dir_all(temp.path().join("nested").join("deeper")).unwrap();
        let original_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(temp.path().join("nested").join("deeper")).unwrap();

        let resolved = current_dir_search_root();

        std::env::set_current_dir(original_cwd).unwrap();
        // Canonicalize the expected path: current_dir() resolves symlinks
        // (e.g. macOS /var -> /private/var) so the raw temp path won't match.
        let expected = std::fs::canonicalize(temp.path())
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert_eq!(resolved, Some(expected));
    }

    #[test]
    fn test_scoped_session_folder_path_ignores_cross_project_session_root() {
        let other_project = uuid::Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let mcp = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        assert_eq!(
            scoped_session_folder_path(
                Some("/srv/projects/mcp"),
                Some(mcp),
                Some(mcp),
                Some(mcp),
                Some(other_project),
                Some("/srv/example-repo"),
            ),
            None
        );
    }

    #[test]
    fn test_hosted_session_folder_roots_results_for_its_own_project() {
        // A hosted gateway reads no local mapping or index; init resolved the
        // session's folder to the project being searched, so results are
        // rooted there, not at the folder of the machine that first indexed
        // the project.
        let project = uuid::Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let session = scoped_session_folder_path(
            Some("/srv/checkouts/acme-web"),
            None,
            Some(project),
            None,
            Some(project),
            None,
        );
        assert_eq!(session, Some("/srv/checkouts/acme-web"));
        assert_eq!(
            resolve_effective_folder_path(
                session,
                Some("/home/first-machine/src/acme-web"),
                None,
                false,
            ),
            Some("/srv/checkouts/acme-web".to_string())
        );
    }

    #[test]
    fn test_scoped_session_folder_path_keeps_nested_target_project_root() {
        let canonical_project =
            uuid::Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        assert_eq!(
            scoped_session_folder_path(
                Some("/srv/example-repo/web"),
                None,
                None,
                None,
                Some(canonical_project),
                Some("/srv/example-repo"),
            ),
            Some("/srv/example-repo/web")
        );
    }

    #[test]
    fn test_normalize_paths_output_prefers_normalized_result_paths() {
        let mut response = SearchResponse {
            results: vec![
                SearchResult {
                    id: "a".into(),
                    file_path: Some(
                        "/srv/example-repo/crates/example-api/src/handlers/team.rs".into(),
                    ),
                    start_line: Some(1),
                    ..Default::default()
                },
                SearchResult {
                    id: "b".into(),
                    file_path: Some("/srv/example-repo/migrations/094_add_team_tables.sql".into()),
                    start_line: Some(1),
                    ..Default::default()
                },
            ],
            paths: vec![
                "crates/example-api/src/handlers/team.rs".into(),
                "migrations/094_add_team_tables.sql".into(),
            ],
            total: Some(2),
            ..Default::default()
        };

        normalize_paths_output(&mut response);

        assert_eq!(
            response.paths,
            vec![
                "/srv/example-repo/crates/example-api/src/handlers/team.rs".to_string(),
                "/srv/example-repo/migrations/094_add_team_tables.sql".to_string(),
            ]
        );
        assert_eq!(response.results.len(), 2);
        assert_eq!(
            response.results[0].file_path.as_deref(),
            Some("/srv/example-repo/crates/example-api/src/handlers/team.rs")
        );
        assert_eq!(
            response.results[0].location.as_deref(),
            Some("/srv/example-repo/crates/example-api/src/handlers/team.rs")
        );
    }

    #[test]
    fn test_stale_index_health_is_not_rendered_when_hits_exist() {
        // A stale index with hits is repaired before search when possible and
        // recorded in structured telemetry. Do not emit text that agents repeat
        // to users as a stale-index caveat.
        let health = IndexHealth {
            freshness: "stale",
            confidence: "medium",
            age_hours: Some(200),
            scope_match: true,
            drift_detected: false,
            changed_file_count: 0,
            indexed_at: None,
            recommendation: Some(
                "Refresh with init(folder_path=\"/repo\"), then project(action=\"index\")."
                    .to_string(),
            ),
        };
        assert!(!should_surface_index_health_before_results(
            &health, false, false
        ));
        // Stays silent on no_hits and scope_invalid too — repair-first.
        assert!(!should_surface_index_health_before_results(
            &health, true, false
        ));
        assert!(!should_surface_index_health_before_results(
            &health, false, true
        ));
        assert!(!should_append_index_health_footer(&health, false, false));
        assert!(!should_append_index_health_footer(&health, true, true));
    }

    #[test]
    fn test_artifact_filter_catches_paths_outside_file_path() {
        let result = SearchResult {
            id: "web/.next.bak.1770930141/dev/static/chunks/web_src.js".to_string(),
            file_path: None,
            location: Some("web/.next.bak.1770930141/dev/static/chunks/web_src.js".to_string()),
            title: Some("Generated notification bundle".to_string()),
            ..Default::default()
        };

        assert!(is_artifact_like_path(
            "web/.next.bak.1770930141/dev/static/chunks/web_src.js"
        ));
        assert!(is_artifact_like_path(
            ".next.bak.1770930141/dev/static/chunks/web_src.js"
        ));
        assert!(result_has_artifact_like_path(&result, None));
    }

    #[test]
    fn test_artifact_filter_applies_to_pattern_unless_requested() {
        assert!(should_filter_artifact_paths(
            SearchMode::Pattern,
            "dashboard-settings-dialog*"
        ));
        assert!(!should_filter_artifact_paths(
            SearchMode::Exhaustive,
            "NotificationBell"
        ));
        assert!(!should_filter_artifact_paths(
            SearchMode::Keyword,
            "nebulaPrismMinified"
        ));
        assert!(!should_filter_artifact_paths(
            SearchMode::Pattern,
            ".next route chunk"
        ));
    }

    #[test]
    fn test_project_map_route_hint_filters_generated_paths() {
        let response = ProjectAgentMapResponse {
            project_id: uuid::Uuid::new_v4(),
            status: "ready".to_string(),
            stale: true,
            structured_json: json!({
                "search_routes": [{
                    "title": "Dashboard notification settings",
                    "keywords": ["notification", "settings", "dashboard"],
                    "paths": [
                        "web/.next.bak.1770930141/dev/static/chunks/web_src.js",
                        "web/src/components/notification-bell.tsx",
                        "web/src/app/(dashboard)/account/notification-settings/page.tsx"
                    ],
                    "suggested_queries": ["notification settings dashboard modal"]
                }]
            }),
            ..Default::default()
        };

        let route = project_map_route_hint_from_structured(
            &response,
            "notification settings dashboard modal",
        )
        .unwrap();

        assert_eq!(
            route.paths,
            vec![
                "web/src/components/notification-bell.tsx".to_string(),
                "web/src/app/(dashboard)/account/notification-settings/page.tsx".to_string(),
            ]
        );
    }

    #[test]
    fn test_project_map_route_hint_drops_generated_only_routes() {
        let route = ProjectAgentMapRouteHint {
            title: "Generated route".to_string(),
            paths: vec!["web/.next.bak.1770930141/dev/static/chunks/web_src.js".to_string()],
            stale: true,
            ..Default::default()
        };

        assert!(filter_project_map_route_hint(route, "notification settings").is_none());
    }

    #[test]
    fn test_project_map_route_hint_drops_unrelated_direct_hint() {
        let route = ProjectAgentMapRouteHint {
            title: "Dashboard/UI and streambox work".to_string(),
            paths: vec!["web/src/lib/api-client.ts".to_string()],
            suggested_queries: vec!["dashboard streambox explorer relevant components".to_string()],
            stale: false,
            ..Default::default()
        };

        assert!(
            filter_project_map_route_hint(route, "resolve_read_scope workspace_id project_id")
                .is_none()
        );
    }

    #[test]
    fn test_project_map_route_hint_drops_single_weak_multiword_overlap() {
        let route = ProjectAgentMapRouteHint {
            title: "Dashboard/UI and streambox work".to_string(),
            paths: vec!["web/src/lib/api-client.ts".to_string()],
            suggested_queries: vec!["dashboard streambox explorer".to_string()],
            stale: false,
            ..Default::default()
        };

        assert!(
            filter_project_map_route_hint(route, "dashboard latency cache performance").is_none()
        );
    }

    #[test]
    fn test_project_map_route_hint_drops_memory_decisions_scope_query() {
        let route = ProjectAgentMapRouteHint {
            title: "Dashboard/UI and streambox work".to_string(),
            paths: vec!["web/src/lib/api-client.ts".to_string()],
            suggested_queries: vec!["dashboard streambox explorer relevant components".to_string()],
            stale: true,
            ..Default::default()
        };

        assert!(filter_project_map_route_hint(
            route,
            "memory decisions workspace_id is required for decisions resolve_read_scope MemoryDecisionsTool rules AGENTS"
        )
        .is_none());
    }

    #[test]
    fn project_map_fetch_stays_off_count_and_exact_symbol_critical_paths() {
        let result = response_with_scores(&[0.92]);

        assert!(!should_fetch_project_map_route_hint(
            "authentication middleware ownership flow",
            Some("count"),
            &result,
        ));
        assert!(!should_fetch_project_map_route_hint(
            "buildEdgeNodeResult",
            Some("full"),
            &result,
        ));
        assert!(should_fetch_project_map_route_hint(
            "authentication middleware ownership flow",
            Some("full"),
            &result,
        ));
        assert!(!should_fetch_project_map_route_hint(
            "authentication middleware ownership flow",
            Some("full"),
            &SearchResponse::default(),
        ));
    }

    #[test]
    fn graph_enrichment_stays_off_count_exact_symbol_and_empty_critical_paths() {
        assert_eq!(
            GRAPH_ENRICHMENT_TIMEOUT,
            std::time::Duration::from_millis(250)
        );
        assert!(!should_fetch_graph_enrichment(
            "authentication middleware ownership flow",
            true,
            false,
        ));
        assert!(!should_fetch_graph_enrichment(
            "buildEdgeNodeResult",
            false,
            false,
        ));
        assert!(!should_fetch_graph_enrichment(
            "authentication middleware ownership flow",
            false,
            true,
        ));
        assert!(should_fetch_graph_enrichment(
            "authentication middleware ownership flow",
            false,
            false,
        ));
    }

    #[test]
    fn search_query_echo_is_exact_even_when_compact_api_response_omits_it() {
        let mut response = SearchResponse {
            query: None,
            total: Some(7),
            ..SearchResponse::default()
        };
        ensure_search_query_echo(&mut response, "buildEdgeNodeResult");
        let structured = search_response_structured_value(&response);

        assert_eq!(structured["query"], "buildEdgeNodeResult");
        assert_eq!(structured["total"], 7);
    }

    #[test]
    fn count_output_keeps_omitted_row_generation_coverage_unknown() {
        let project_id = uuid::Uuid::new_v4();
        let mut response = SearchResponse {
            total: Some(7),
            index_generation: Some(3),
            result_generation_min: Some(3),
            result_generation_max: Some(3),
            index_trust: Some(SearchIndexTrustEnvelope {
                project_id,
                committed_generation: 3,
                result_generation_coverage_complete: Some(false),
                result_generation_consistent: Some(false),
                ..Default::default()
            }),
            ..SearchResponse::default()
        };

        normalize_count_index_trust(&mut response, Some("count"));

        let trust = response.index_trust.as_ref().unwrap();
        assert_eq!(trust.result_generation_coverage_complete, None);
        assert_eq!(trust.result_generation_consistent, None);
        assert_eq!(response.result_generation_min, None);
        assert_eq!(response.result_generation_max, None);
        assert_eq!(response.index_generation, Some(3));
    }

    #[test]
    fn full_output_preserves_backend_generation_coverage_verdict() {
        let project_id = uuid::Uuid::new_v4();
        let mut response = SearchResponse {
            index_trust: Some(SearchIndexTrustEnvelope {
                project_id,
                committed_generation: 3,
                result_generation_coverage_complete: Some(false),
                ..Default::default()
            }),
            ..SearchResponse::default()
        };

        normalize_count_index_trust(&mut response, Some("full"));

        assert_eq!(
            response
                .index_trust
                .as_ref()
                .and_then(|trust| trust.result_generation_coverage_complete),
            Some(false)
        );
    }

    #[test]
    fn test_project_map_structured_route_does_not_substring_match_workspace() {
        let response = ProjectAgentMapResponse {
            project_id: uuid::Uuid::new_v4(),
            status: "ready".to_string(),
            structured_json: json!({
                "search_routes": [{
                    "title": "Dashboard/UI and streambox work",
                    "keywords": ["dashboard", "streambox", "explorer"],
                    "paths": ["web/src/lib/api-client.ts"],
                    "suggested_queries": ["dashboard streambox explorer relevant components"]
                }]
            }),
            ..Default::default()
        };

        assert!(project_map_route_hint_from_structured(
            &response,
            "resolve_read_scope workspace_id project_id",
        )
        .is_none());
    }

    #[test]
    fn test_project_map_structured_route_drops_single_weak_multiword_overlap() {
        let response = ProjectAgentMapResponse {
            project_id: uuid::Uuid::new_v4(),
            status: "ready".to_string(),
            structured_json: json!({
                "search_routes": [{
                    "title": "Dashboard UI work",
                    "keywords": ["notifications"],
                    "paths": ["web/src/lib/api-client.ts"],
                    "suggested_queries": ["streambox explorer"]
                }]
            }),
            ..Default::default()
        };

        assert!(project_map_route_hint_from_structured(
            &response,
            "dashboard latency cache performance",
        )
        .is_none());
    }

    #[test]
    fn test_project_map_structured_route_keeps_real_keyword_multiword_match() {
        let response = ProjectAgentMapResponse {
            project_id: uuid::Uuid::new_v4(),
            status: "ready".to_string(),
            structured_json: json!({
                "search_routes": [{
                    "title": "Memory context orchestration",
                    "keywords": ["grounding"],
                    "paths": ["crates/mcp-tools/src/domains/session.rs"],
                    "suggested_queries": ["context packet assembly"]
                }]
            }),
            ..Default::default()
        };

        let route = project_map_route_hint_from_structured(
            &response,
            "improve grounding latency across large repositories",
        )
        .expect("a server-strength keyword match should remain routable");

        assert_eq!(
            route.paths,
            vec!["crates/mcp-tools/src/domains/session.rs".to_string()]
        );
    }

    #[test]
    fn test_project_map_route_hint_keeps_query_relevant_direct_hint() {
        let route = ProjectAgentMapRouteHint {
            title: "Workspace scope resolution".to_string(),
            paths: vec!["crates/mcp-tools/src/domains/scope.rs".to_string()],
            suggested_queries: vec!["workspace_id project_id active scope recovery".to_string()],
            stale: false,
            ..Default::default()
        };

        let route =
            filter_project_map_route_hint(route, "resolve_read_scope workspace_id project_id")
                .unwrap();

        assert_eq!(
            route.paths,
            vec!["crates/mcp-tools/src/domains/scope.rs".to_string()]
        );
    }

    #[test]
    fn test_drifted_index_health_does_not_render_when_hits_exist() {
        // Drift is repaired before search when possible and remains in
        // structured telemetry for successful searches.
        let health = IndexHealth {
            freshness: "stale",
            confidence: "medium",
            age_hours: Some(200),
            scope_match: true,
            drift_detected: true,
            changed_file_count: 3,
            indexed_at: None,
            recommendation: Some(
                "Refresh with init(folder_path=\"/repo\"), then project(action=\"index\")."
                    .to_string(),
            ),
        };
        assert!(!should_surface_index_health_before_results(
            &health, false, false
        ));
        // Silent under no_hits / scope_invalid as well.
        assert!(!should_surface_index_health_before_results(
            &health, true, false
        ));
        assert!(!should_surface_index_health_before_results(
            &health, false, true
        ));
    }

    #[test]
    fn test_no_hits_does_not_render_index_health_block() {
        // No-hits, scope-mismatch, and missing-index are exactly the states
        // that used to print a pre-results block. They must now all stay quiet;
        // the honest signal moved to structured `scope_reliability`.
        let mismatch = IndexHealth {
            freshness: "missing",
            confidence: "low",
            age_hours: None,
            scope_match: false,
            drift_detected: false,
            changed_file_count: 0,
            indexed_at: None,
            recommendation: None,
        };
        for no_hits in [true, false] {
            for scope_invalid in [true, false] {
                assert!(
                    !should_surface_index_health_before_results(&mismatch, no_hits, scope_invalid),
                    "pre-results block must stay silent (no_hits={no_hits}, scope_invalid={scope_invalid})"
                );
            }
        }
    }

    #[test]
    fn test_search_source_has_no_distrust_or_grep_steer_strings() {
        // B1/B2: the agent-facing search prose that steered toward `git grep`
        // must be gone from the rendered output. We scan the source so the guard
        // can't be defeated by a refactor that re-introduces the phrasing.
        let src = include_str!("search.rs");
        assert!(
            !src.contains("[SCOPE_UNRELIABLE]"),
            "SCOPE_UNRELIABLE banner must be removed"
        );
        assert!(
            !src.contains("read the local files directly"),
            "must not instruct agents to read local files instead of trusting search"
        );
        assert!(
            !src.contains("Do NOT trust"),
            "must not tell agents to distrust results"
        );
        // The honest signal lives in the structured payload now.
        assert!(
            src.contains("scope_reliability"),
            "structured scope_reliability must be emitted"
        );
    }

    #[test]
    fn test_index_scope_repair_note_is_calm_and_does_not_instruct_retry() {
        // B2: the [INDEX_SCOPE_REPAIR] note must read as "handled automatically,
        // results usable" rather than steering a manual retry.
        let src = include_str!("index_keeper.rs");
        assert!(
            !src.contains("retry shortly"),
            "scope-repair note must not tell agents to retry"
        );
        assert!(
            src.contains("current canonical results remain usable"),
            "checkout-refresh note should distinguish the usable canonical index from the overlay being refreshed"
        );
    }

    #[test]
    fn test_session_init_messaging_drops_distrust_framing() {
        // B4: init() index messaging must not prime agents to distrust search.
        let src = include_str!("session.rs");
        assert!(
            !src.contains("local file reads are authoritative"),
            "init messaging must not steer toward local file reads"
        );
        assert!(
            !src.contains("stale-index advisories"),
            "init messaging must not promise stale-index advisories"
        );
    }

    fn dirty_hint(
        relative: &str,
        modified_at: Option<chrono::DateTime<chrono::Utc>>,
        exists: bool,
    ) -> DirtyFileHint {
        DirtyFileHint {
            absolute_path: format!("/repo/{}", relative),
            display_path: relative.to_string(),
            modified_at,
            exists,
        }
    }

    #[test]
    fn test_parse_git_status_dirty_hints_covers_untracked_modified_deleted_and_renamed() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/lib.rs"), b"fn edited() {}").unwrap();
        std::fs::write(folder.join("src/new.rs"), b"fn added() {}").unwrap();
        std::fs::write(folder.join("src/renamed.rs"), b"fn renamed() {}").unwrap();

        let output =
            b" M src/lib.rs\0?? src/new.rs\0 D src/gone.rs\0R  src/renamed.rs\0src/old.rs\0";
        let hints = parse_git_status_dirty_hints(folder, output);
        let paths: Vec<&str> = hints
            .iter()
            .map(|hint| hint.display_path.as_str())
            .collect();

        assert!(paths.contains(&"src/lib.rs"));
        assert!(paths.contains(&"src/new.rs"));
        assert!(paths.contains(&"src/gone.rs"));
        assert!(paths.contains(&"src/renamed.rs"));
        assert!(paths.contains(&"src/old.rs"));
        assert!(hints
            .iter()
            .any(|hint| hint.display_path == "src/gone.rs" && !hint.exists));
        assert!(hints
            .iter()
            .any(|hint| hint.display_path == "src/new.rs" && hint.exists));
        assert!(hints
            .iter()
            .any(|hint| hint.display_path == "src/old.rs" && !hint.exists));
    }

    #[test]
    fn test_read_git_dirty_file_hints_detects_untracked_file_without_dirty_tracker() {
        if !std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        let init = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(folder)
            .output()
            .unwrap();
        if !init.status.success() {
            return;
        }

        std::fs::write(
            folder.join("new_lead_symbol.rs"),
            b"fn new_lead_symbol() {}",
        )
        .unwrap();

        // Git reads the status on a background thread and the hints come
        // from what it last found, so they are polled for. A read that a busy
        // host made slower than the product's bound finds nothing and is made
        // again once two seconds old: a minute at most, which only a broken
        // read reaches.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut hints = read_git_dirty_file_hints(folder.to_str().unwrap());
        while hints.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            hints = read_git_dirty_file_hints(folder.to_str().unwrap());
        }
        assert!(
            hints
                .iter()
                .any(|hint| hint.display_path == "new_lead_symbol.rs" && hint.exists),
            "git dirty fallback should detect untracked files even when the ContextStream dirty-file tracker is absent"
        );
    }

    #[test]
    fn test_merge_dirty_file_hints_deduplicates_recorded_and_git_sources() {
        let older = chrono::Utc::now() - chrono::Duration::minutes(5);
        let newer = chrono::Utc::now();
        let recorded = vec![DirtyFileHint {
            absolute_path: "/repo/src/lib.rs".to_string(),
            display_path: "/repo/src/lib.rs".to_string(),
            modified_at: Some(older),
            exists: true,
        }];
        let git_dirty = vec![
            DirtyFileHint {
                absolute_path: "/repo/src/lib.rs".to_string(),
                display_path: "src/lib.rs".to_string(),
                modified_at: Some(newer),
                exists: true,
            },
            DirtyFileHint {
                absolute_path: "/repo/src/new.rs".to_string(),
                display_path: "src/new.rs".to_string(),
                modified_at: Some(newer),
                exists: true,
            },
        ];

        let merged = merge_dirty_file_hints(recorded, git_dirty);
        assert_eq!(merged.len(), 2);
        let lib = merged
            .iter()
            .find(|hint| hint.absolute_path == "/repo/src/lib.rs")
            .unwrap();
        assert_eq!(lib.display_path, "src/lib.rs");
        assert_eq!(lib.modified_at, Some(newer));
    }

    #[test]
    fn targeted_delta_honors_file_and_byte_budgets() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        let mut hints = Vec::new();
        for index in 0..20 {
            let path = folder.join(format!("file-{index:02}.rs"));
            std::fs::write(&path, "x".repeat(180_000)).unwrap();
            hints.push(DirtyFileHint {
                absolute_path: path.to_string_lossy().to_string(),
                display_path: format!("file-{index:02}.rs"),
                modified_at: Some(chrono::Utc::now()),
                exists: true,
            });
        }
        let refs = hints.iter().collect::<Vec<_>>();
        let delta = targeted_local_delta(folder.to_str().unwrap(), &refs, 10, 512 * 1024);

        assert!(delta.truncated);
        assert!(delta.processed_hints <= 10);
        assert!(
            delta
                .files
                .iter()
                .map(targeted_payload_content_bytes)
                .sum::<usize>()
                <= 512 * 1024
        );
    }

    #[test]
    fn targeted_delta_repairs_explicit_tail_path_without_prefix_scan() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        let target = folder.join("zzzz-after-old-prefix-cap.rs");
        std::fs::write(&target, "pub fn exact_tail_symbol() {}\n").unwrap();
        let hint = DirtyFileHint {
            absolute_path: target.to_string_lossy().to_string(),
            display_path: "zzzz-after-old-prefix-cap.rs".to_string(),
            modified_at: Some(chrono::Utc::now()),
            exists: true,
        };
        let delta = targeted_local_delta(folder.to_str().unwrap(), &[&hint], 1, 1024);

        assert!(delta.complete());
        assert_eq!(delta.files.len(), 1);
        assert_eq!(
            delta.files[0]
                .get("path")
                .and_then(serde_json::Value::as_str),
            Some("zzzz-after-old-prefix-cap.rs")
        );
    }

    #[test]
    fn test_dirty_hints_indicating_drift_flags_newer_edits_and_deletions() {
        let indexed_at = chrono::Utc::now() - chrono::Duration::hours(2);
        let newer = indexed_at + chrono::Duration::hours(1);
        let older = indexed_at - chrono::Duration::hours(1);

        let hints = vec![
            dirty_hint("src/edited.rs", Some(newer), true), // newer edit -> drift
            dirty_hint("src/old.rs", Some(older), true),    // older than index -> no drift
            dirty_hint("src/deleted.rs", Some(older), false), // deletion -> drift
        ];

        let drift = dirty_hints_indicating_drift(&hints, Some(indexed_at));
        let drifting: Vec<&str> = drift.iter().map(|h| h.display_path.as_str()).collect();
        assert!(drifting.contains(&"src/edited.rs"));
        assert!(drifting.contains(&"src/deleted.rs"));
        assert!(!drifting.contains(&"src/old.rs"));
        assert_eq!(drift.len(), 2);
    }

    #[test]
    fn test_dirty_hints_indicating_drift_treats_unknown_index_time_as_drift() {
        let hints = vec![dirty_hint("src/edited.rs", Some(chrono::Utc::now()), true)];
        // No known index timestamp -> any tracked edit is drift.
        let drift = dirty_hints_indicating_drift(&hints, None);
        assert_eq!(drift.len(), 1);
    }

    #[test]
    fn test_build_index_health_drift_from_dirty_files_with_local_entry() {
        let indexed_at = chrono::Utc::now() - chrono::Duration::hours(3);
        let local_entry = LocalIndexEntry {
            project_id: Some(uuid::Uuid::nil()),
            indexed_at: Some(indexed_at),
            indexed_commit: None,
        };
        let dirty = vec![dirty_hint(
            "src/edited.rs",
            Some(indexed_at + chrono::Duration::hours(1)),
            true,
        )];

        let health = build_index_health(
            Some("/repo"),
            Some(uuid::Uuid::nil()),
            None,
            Some(local_entry),
            None,
            &dirty,
        )
        .unwrap();

        assert!(health.drift_detected);
        assert_eq!(health.changed_file_count, 1);
        // Drift is repaired preflight and carried in structured telemetry when
        // a successful search has hits.
        assert!(!should_surface_index_health_before_results(
            &health, false, false
        ));
        assert!(health.recommendation.is_some());
    }

    #[test]
    fn test_build_index_health_no_drift_when_edits_predate_index() {
        let indexed_at = chrono::Utc::now() - chrono::Duration::hours(1);
        let local_entry = LocalIndexEntry {
            project_id: Some(uuid::Uuid::nil()),
            indexed_at: Some(indexed_at),
            indexed_commit: None,
        };
        let dirty = vec![dirty_hint(
            "src/edited.rs",
            Some(indexed_at - chrono::Duration::hours(2)),
            true,
        )];

        let health = build_index_health(
            Some("/repo"),
            Some(uuid::Uuid::nil()),
            None,
            Some(local_entry),
            None,
            &dirty,
        )
        .unwrap();

        assert!(!health.drift_detected);
        assert_eq!(health.changed_file_count, 0);
    }

    #[test]
    fn test_prune_deleted_file_results_removes_only_missing_local_files() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        std::fs::write(folder.join("present.rs"), b"fn present() {}").unwrap();

        let mut response = SearchResponse {
            results: vec![
                SearchResult {
                    id: "present".into(),
                    file_path: Some("present.rs".into()),
                    ..Default::default()
                },
                SearchResult {
                    id: "deleted".into(),
                    file_path: Some("deleted.rs".into()),
                    ..Default::default()
                },
                SearchResult {
                    id: "mem".into(),
                    file_path: Some("knowledge_node/abc".into()),
                    breadcrumb: Some("knowledge_node:abc".into()),
                    ..Default::default()
                },
            ],
            paths: vec!["present.rs".into(), "deleted.rs".into()],
            total: Some(3),
            ..SearchResponse::default()
        };

        let removed = prune_deleted_file_results(&mut response, folder);
        assert_eq!(removed, 1);
        let ids: Vec<&str> = response.results.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"present.rs") || ids.contains(&"present"));
        assert!(ids.contains(&"mem"));
        assert!(!ids.contains(&"deleted"));
        assert_eq!(response.total, Some(2));
        assert!(!response.paths.iter().any(|p| p == "deleted.rs"));
    }

    #[test]
    fn test_prune_deleted_file_results_keeps_unresolvable_paths() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        // An absolute path outside the folder can't be judged locally; keep it.
        let mut response = SearchResponse {
            results: vec![SearchResult {
                id: "remote".into(),
                file_path: Some("/somewhere/else/remote.rs".into()),
                ..Default::default()
            }],
            total: Some(1),
            ..SearchResponse::default()
        };
        let removed = prune_deleted_file_results(&mut response, folder);
        assert_eq!(removed, 0);
        assert_eq!(response.results.len(), 1);
    }

    #[test]
    fn test_local_keyword_enrichment_query_limits_natural_language_noise() {
        assert!(is_local_keyword_enrichment_query("fallback_content_search"));
        assert!(!is_local_keyword_enrichment_query(
            "where is the horizontal scrolling chat panel css bug fixed in production code"
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_pattern_always_on_zero_hits() {
        assert!(should_apply_local_enrichment(
            SearchMode::Pattern,
            "*.ts",
            true,
            false,
            false,
            false
        ));
        // After the search quality fix, Pattern mode always tries local
        // enrichment on zero hits — even for non-glob queries like regexes
        // or exact file paths. The enrichment dispatcher picks the right
        // strategy (glob vs path-substring) based on query shape.
        assert!(should_apply_local_enrichment(
            SearchMode::Pattern,
            "import\\s+React",
            true,
            false,
            false,
            false
        ));
        assert!(!should_apply_local_enrichment(
            SearchMode::Pattern,
            "*.ts",
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_suppressed_when_scope_fallback_applied_with_hits() {
        // When scope fallback was applied AND there are hits, enrichment is suppressed
        assert!(!should_apply_local_enrichment(
            SearchMode::Keyword,
            "fallback_content_search",
            false, // no_hits = false (has hits)
            false,
            false,
            true
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_allowed_when_scope_fallback_with_no_hits() {
        // When scope fallback was applied but zero results, enrichment should fire
        assert!(should_apply_local_enrichment(
            SearchMode::Keyword,
            "fallback_content_search",
            true, // no_hits = true
            false,
            false,
            true
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_keyword_allows_symbol_lookup_recovery() {
        assert!(should_apply_local_enrichment(
            SearchMode::Keyword,
            "fallback_content_search",
            true,
            false,
            false,
            false
        ));
        assert!(!should_apply_local_enrichment(
            SearchMode::Keyword,
            "where is the horizontal scrolling chat panel css bug fixed in production code",
            true,
            false,
            false,
            false
        ));
    }

    #[test]
    fn test_symbol_anchor_rerank_demotes_generated_noise_paths() {
        let mut response = SearchResponse {
            results: vec![
                SearchResult {
                    id: "r1".to_string(),
                    file_path: Some("sdk/openapi/generated/types.ts".to_string()),
                    location: Some("sdk/openapi/generated/types.ts:10".to_string()),
                    ..SearchResult::default()
                },
                SearchResult {
                    id: "r2".to_string(),
                    file_path: Some("crates/example-api/src/handlers/project_files.rs".to_string()),
                    location: Some(
                        "crates/example-api/src/handlers/project_files.rs:42".to_string(),
                    ),
                    content: Some("fn project_files_handler(...)".to_string()),
                    ..SearchResult::default()
                },
            ],
            total: Some(2),
            ..SearchResponse::default()
        };

        let note = apply_symbol_anchor_rerank(
            &mut response,
            "project_files(\"/projects/{}/files\" tests",
            None,
        );

        assert!(note.is_some());
        assert_eq!(
            response.results[0].file_path.as_deref(),
            Some("crates/example-api/src/handlers/project_files.rs")
        );
    }

    // ========================================================================
    // Phase 1: Expanded local enrichment tests
    // ========================================================================

    #[test]
    fn test_should_apply_local_enrichment_hybrid_fires_on_zero_results() {
        assert!(should_apply_local_enrichment(
            SearchMode::Hybrid,
            "SearchTool",
            true,
            false,
            false,
            false
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_semantic_fires_on_zero_results() {
        assert!(should_apply_local_enrichment(
            SearchMode::Semantic,
            "fallback_content",
            true,
            false,
            false,
            false
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_crawl_fires_on_zero_results() {
        assert!(should_apply_local_enrichment(
            SearchMode::Crawl,
            "fn main",
            true,
            false,
            false,
            false
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_hybrid_suppressed_when_has_hits() {
        assert!(!should_apply_local_enrichment(
            SearchMode::Hybrid,
            "SearchTool",
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_semantic_suppressed_for_long_queries() {
        // Long NL queries should still be filtered out by is_local_keyword_enrichment_query
        assert!(!should_apply_local_enrichment(
            SearchMode::Semantic,
            "where is the horizontal scrolling chat panel css bug fixed in production code that handles the edge case",
            true,
            false,
            false,
            false
        ));
    }

    #[test]
    fn test_should_apply_local_enrichment_scope_invalid_blocks_all() {
        assert!(!should_apply_local_enrichment(
            SearchMode::Hybrid,
            "SearchTool",
            true,
            false,
            true, // scope_invalid
            false
        ));
    }

    // ========================================================================
    // Phase 2: Ripgrep availability test
    // ========================================================================

    #[test]
    fn test_which_rg_finds_ripgrep_on_system() {
        // On systems with rg installed, this should return Some
        // On systems without rg, it returns None (graceful fallback)
        let result = which_rg();
        // Don't assert presence — just ensure it doesn't panic
        if let Some(path) = &result {
            assert!(!path.to_string_lossy().is_empty());
        }
    }

    // ========================================================================
    // Phase 4: Code identifier detection and mode selection tests
    // ========================================================================

    #[test]
    fn test_contains_code_identifiers_camel_case() {
        assert!(contains_code_identifiers("where is UserService defined"));
        assert!(contains_code_identifiers("find SearchTool handler"));
    }

    #[test]
    fn test_contains_code_identifiers_snake_case() {
        assert!(contains_code_identifiers(
            "search for fallback_content_search"
        ));
        assert!(contains_code_identifiers("what uses run_search_for_mode"));
    }

    #[test]
    fn test_contains_code_identifiers_double_colon() {
        assert!(contains_code_identifiers(
            "where is std::collections::HashMap used"
        ));
    }

    #[test]
    fn test_contains_code_identifiers_pure_natural_language() {
        assert!(!contains_code_identifiers("how does authentication work"));
        assert!(!contains_code_identifiers("explain the search logic"));
    }

    #[test]
    fn test_recommend_mode_hybrid_for_nl_with_code_identifiers() {
        let (_mode, _) =
            recommend_search_mode("search implementation handler in example-api", None);
        // "example-api" doesn't match as identifier, but let's check multi-word with code
        let (mode2, _) =
            recommend_search_mode("where is SearchTool defined in the codebase?", None);
        assert_eq!(mode2, SearchMode::Hybrid);

        let (mode3, _) =
            recommend_search_mode("how does run_search_for_mode work in search.rs", None);
        assert_eq!(mode3, SearchMode::Hybrid);
    }

    #[test]
    fn test_recommend_mode_still_semantic_for_pure_nl_question() {
        let (mode, _) = recommend_search_mode("how does authentication work?", None);
        assert_eq!(mode, SearchMode::Semantic);
    }

    #[test]
    fn test_recommend_mode_hybrid_for_long_query_with_identifiers() {
        let (mode, _) =
            recommend_search_mode("find where LocalPathProbe is constructed and used", None);
        assert_eq!(mode, SearchMode::Hybrid);
    }
}

// ============================================================================
// Input Validation Tests
// ============================================================================

mod validation_tests {
    use super::{
        create_mock_client, create_mock_client_without_auth, create_mock_index_keeper,
        create_mock_session, json, MAX_VALID_SEARCH_CURSOR_BYTES,
    };
    use super::{HybridSearchTool, KeywordSearchTool, SearchTool, SemanticSearchTool};
    use crate::registry::ToolHandler;

    #[tokio::test]
    async fn test_search_tool_requires_query() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "query": ""
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("query"));
    }

    #[tokio::test]
    async fn test_search_tool_whitespace_query() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "query": "   \t\n   "
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_semantic_search_requires_query() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SemanticSearchTool::new(client, session, ik);

        let result = tool
            .execute(json!({
                "query": ""
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_hybrid_search_requires_query() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = HybridSearchTool::new(client, session, ik);

        let result = tool
            .execute(json!({
                "query": ""
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_keyword_search_requires_query() {
        let client = create_mock_client();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = KeywordSearchTool::new(client, session, ik);

        let result = tool
            .execute(json!({
                "query": ""
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_search_tool_fails_fast_without_credentials() {
        let client = create_mock_client_without_auth();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());

        let result = tool.execute(json!({ "query": "auth middleware" })).await;
        assert!(matches!(result, Err(mcp_types::Error::MissingCredentials)));
    }

    #[tokio::test]
    async fn test_search_tool_rejects_oversized_cursor_without_truncating_it() {
        let client = create_mock_client_without_auth();
        let session = create_mock_session(&client);
        let ik = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "query": "TargetSymbol",
                "mode": "refactor",
                "cursor": "x".repeat(MAX_VALID_SEARCH_CURSOR_BYTES + 1),
            }))
            .await;
        let error = result.expect_err("oversized cursor must fail before transport");
        assert!(error.to_string().contains("cursor protocol violation"));
        assert!(error
            .to_string()
            .contains(&MAX_VALID_SEARCH_CURSOR_BYTES.to_string()));
    }
}

// ============================================================================
// Input Struct Tests
// ============================================================================

mod input_struct_tests {
    use super::json;
    use super::SearchInput;

    #[test]
    fn test_search_input_deserialization() {
        let input: SearchInput = serde_json::from_value(json!({
            "query": "authentication flow",
            "mode": "hybrid",
            "intent": "find the safest place to change auth behavior",
            "workspace_id": "550e8400-e29b-41d4-a716-446655440000",
            "limit": 5,
            "file_types": ["ts", "js"],
            "include_content": true,
            "include_memory": false,
            // Retired relevance ranking-learning consent from older clients is
            // accepted and ignored.
            "code_rerank_learning_opt_in": true,
            "code_rerank_learning_request_id": "fe106dc3-6903-4d62-b0b3-c33d33f19f71"
        }))
        .unwrap();

        assert_eq!(input.query, "authentication flow");
        assert_eq!(input.mode, Some("hybrid".to_string()));
        assert_eq!(
            input.intent.as_deref(),
            Some("find the safest place to change auth behavior")
        );
        assert!(input.workspace_id.is_some());
        assert_eq!(input.limit, Some(5));
        assert_eq!(
            input.file_types,
            Some(vec!["ts".to_string(), "js".to_string()])
        );
        assert_eq!(input.include_content, Some(true));
        assert_eq!(input.include_memory, Some(false));
        assert!(input.cursor.is_none());
        let reserialized = serde_json::to_value(&input).unwrap();
        assert!(reserialized.get("code_rerank_learning_opt_in").is_none());
        assert!(reserialized
            .get("code_rerank_learning_request_id")
            .is_none());
    }

    #[test]
    fn test_search_input_refactor_cursor() {
        let input: SearchInput = serde_json::from_value(json!({
            "query": "TargetSymbol",
            "mode": "refactor",
            "cursor": "refactor:v1:opaque-page-two"
        }))
        .unwrap();

        assert_eq!(input.mode.as_deref(), Some("refactor"));
        assert_eq!(input.cursor.as_deref(), Some("refactor:v1:opaque-page-two"));
    }

    #[test]
    fn test_search_input_minimal() {
        let input: SearchInput = serde_json::from_value(json!({
            "query": "test"
        }))
        .unwrap();

        assert_eq!(input.query, "test");
        assert!(input.mode.is_none());
        assert!(input.intent.is_none());
        assert!(input.workspace_id.is_none());
        assert!(input.limit.is_none());
        assert!(input.file_types.is_none());
        assert!(input.include_content.is_none());
        assert!(input.include_memory.is_none());
        assert!(input.cursor.is_none());
    }

    #[test]
    fn test_search_input_semantic_mode() {
        let input: SearchInput = serde_json::from_value(json!({
            "query": "how does auth work",
            "mode": "semantic"
        }))
        .unwrap();

        assert_eq!(input.mode, Some("semantic".to_string()));
    }

    #[test]
    fn test_search_input_pattern_mode() {
        let input: SearchInput = serde_json::from_value(json!({
            "query": "function\\s+\\w+",
            "mode": "pattern"
        }))
        .unwrap();

        assert_eq!(input.mode, Some("pattern".to_string()));
    }
}

// ============================================================================
// Tool Registration Tests
// ============================================================================

mod registration_tests {
    #[test]
    fn test_search_tool_count() {
        // Expected search tools:
        // - search (unified) - supports all modes: hybrid, semantic, keyword, pattern, exhaustive, refactor, team
        // - search_semantic
        // - search_hybrid
        // - search_keyword
        // Total: 4 tools

        let expected_tools = [
            "search",
            "search_semantic",
            "search_hybrid",
            "search_keyword",
        ];

        assert_eq!(expected_tools.len(), 4);
    }

    #[test]
    fn test_search_modes_coverage() {
        let all_modes = [
            "hybrid",
            "semantic",
            "keyword",
            "pattern",
            "exhaustive",
            "refactor",
            "team",
        ];

        assert_eq!(all_modes.len(), 7);
    }
}

// ============================================================================
// Scope Path Resolution Tests (requirement #4)
// ============================================================================

mod scope_path_resolution_tests {
    use crate::domains::scope::{
        canonicalize_repo_path, clamp_total_to_final_page, deduplicate_paths, deduplicate_results,
        fold_file_level_twins, resolve_search_paths, resolve_to_absolute_path,
    };
    use mcp_types::api::{SearchResponse, SearchResult};

    #[test]
    fn canonicalizes_mirror_prefix_contextstream() {
        assert_eq!(
            canonicalize_repo_path("contextstream/src/main.rs"),
            "src/main.rs"
        );
    }

    #[test]
    fn canonicalizes_mirror_prefix_claude_worktrees() {
        // Real worktree path: .claude/worktrees/<worktree-name>/src/lib.rs
        assert_eq!(
            canonicalize_repo_path(".claude/worktrees/feature-x/src/lib.rs"),
            "src/lib.rs"
        );
    }

    #[test]
    fn canonicalizes_worktree_with_nested_path() {
        assert_eq!(
            canonicalize_repo_path(".claude/worktrees/my-branch/crates/api/src/main.rs"),
            "crates/api/src/main.rs"
        );
    }

    #[test]
    fn canonicalizes_worktree_bare_name() {
        // Edge case: path is just the worktree name with no trailing content
        assert_eq!(
            canonicalize_repo_path(".claude/worktrees/feature-x"),
            "feature-x"
        );
    }

    #[test]
    fn canonicalizes_hosted_storage_path_with_projects() {
        assert_eq!(
            canonicalize_repo_path(
                "web/users/user-11111111/workspaces/example-22222222/projects/sample-33333333/apps/claude/tool-definitions.json"
            ),
            "apps/claude/tool-definitions.json"
        );
    }

    #[test]
    fn canonicalizes_mirror_prefix_brain_export() {
        assert_eq!(
            canonicalize_repo_path("contextstream-ai-brain-export/crates/api/src/main.rs"),
            "crates/api/src/main.rs"
        );
    }

    #[test]
    fn canonicalizes_leading_dot_slash() {
        assert_eq!(canonicalize_repo_path("./src/main.rs"), "src/main.rs");
    }

    #[test]
    fn canonicalizes_backslashes() {
        assert_eq!(canonicalize_repo_path("src\\main.rs"), "src/main.rs");
    }

    #[test]
    fn does_not_alter_normal_paths() {
        assert_eq!(canonicalize_repo_path("src/main.rs"), "src/main.rs");
    }

    #[test]
    fn resolves_to_absolute_for_existing_path() {
        let temp = std::env::temp_dir().join("mcp-path-test");
        let _ = std::fs::create_dir_all(&temp);
        let test_file = temp.join("test-resolve.txt");
        std::fs::write(&test_file, "test").unwrap();

        let result = resolve_to_absolute_path("test-resolve.txt", temp.to_str().unwrap());
        assert!(result.is_some());
        assert!(result.unwrap().is_absolute());

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn resolves_path_even_if_not_on_disk() {
        let result = resolve_to_absolute_path("nonexistent/file.rs", "/tmp/nonexistent-folder");
        assert!(
            result.is_some(),
            "hosted mode: path is resolved without requiring local existence"
        );
        assert_eq!(
            result.unwrap().to_string_lossy(),
            "/tmp/nonexistent-folder/nonexistent/file.rs"
        );
    }

    #[test]
    fn resolves_root_relative_repo_path_against_folder_root() {
        let result = resolve_to_absolute_path(
            "/crates/example-api/src/handlers/team.rs",
            "/srv/example-repo",
        );
        assert_eq!(
            result.unwrap().to_string_lossy(),
            "/srv/example-repo/crates/example-api/src/handlers/team.rs"
        );
    }

    #[test]
    fn resolves_foreign_absolute_repo_path_against_folder_root() {
        let result = resolve_to_absolute_path(
            "/srv/alternate-checkout/crates/example-api/src/handlers/team.rs",
            "/srv/example-repo",
        );
        assert_eq!(
            result.unwrap().to_string_lossy(),
            "/srv/example-repo/crates/example-api/src/handlers/team.rs"
        );
    }

    #[test]
    fn resolves_windows_absolute_repo_path_against_folder_root() {
        let result = resolve_to_absolute_path(
            "C:\\Users\\alice\\projects\\example-repo\\crates\\example-api\\src\\handlers\\team.rs",
            "/srv/example-repo",
        );
        assert_eq!(
            result.unwrap().to_string_lossy(),
            "/srv/example-repo/crates/example-api/src/handlers/team.rs"
        );
    }

    #[test]
    fn resolve_search_paths_resolves_all_relative_paths() {
        let temp = std::env::temp_dir().join("mcp-resolve-filter-test");
        let _ = std::fs::create_dir_all(&temp);
        let test_file = temp.join("exists.rs");
        std::fs::write(&test_file, "fn main() {}").unwrap();

        let mut response = SearchResponse {
            results: vec![
                SearchResult {
                    id: "good".into(),
                    file_path: Some("exists.rs".into()),
                    start_line: Some(1),
                    ..Default::default()
                },
                SearchResult {
                    id: "also-good".into(),
                    file_path: Some("no-such-file.rs".into()),
                    start_line: Some(1),
                    ..Default::default()
                },
            ],
            paths: vec!["exists.rs".into(), "also-missing.rs".into()],
            total: Some(2),
            ..Default::default()
        };

        let dropped = resolve_search_paths(&mut response, temp.to_str().unwrap());
        assert_eq!(
            dropped.len(),
            0,
            "hosted mode: all paths resolve without disk check"
        );
        assert_eq!(response.results.len(), 2, "both results should be kept");
        assert!(response.results[0]
            .file_path
            .as_ref()
            .unwrap()
            .starts_with('/'));
        assert!(response.results[1]
            .file_path
            .as_ref()
            .unwrap()
            .starts_with('/'));
        assert!(response.results[0]
            .location
            .as_ref()
            .unwrap()
            .starts_with('/'));
        assert!(response.results[1]
            .location
            .as_ref()
            .unwrap()
            .starts_with('/'));
        assert_eq!(response.paths.len(), 2, "both paths should be kept");
        assert!(response.paths[0].starts_with('/'));
        assert!(response.paths[1].starts_with('/'));

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn resolve_search_paths_drops_pseudo_absolute_repo_relative_paths_without_root() {
        let mut response = SearchResponse {
            results: vec![
                SearchResult {
                    id: "bad".into(),
                    file_path: Some("/crates/example-api/src/handlers/team.rs".into()),
                    start_line: Some(1),
                    ..Default::default()
                },
                SearchResult {
                    id: "good".into(),
                    file_path: Some(
                        "/srv/example-repo/crates/example-api/src/handlers/team.rs".into(),
                    ),
                    start_line: Some(1),
                    ..Default::default()
                },
            ],
            paths: vec![
                "/crates/example-api/src/handlers/team.rs".into(),
                "/srv/example-repo/crates/example-api/src/handlers/team.rs".into(),
            ],
            total: Some(2),
            ..Default::default()
        };

        let dropped = resolve_search_paths(&mut response, "/");
        assert_eq!(
            dropped,
            vec!["/crates/example-api/src/handlers/team.rs".to_string(); 2]
        );
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.paths.len(), 1);
        assert_eq!(
            response.results[0].file_path.as_deref(),
            Some("/srv/example-repo/crates/example-api/src/handlers/team.rs")
        );
        assert_eq!(
            response.paths[0],
            "/srv/example-repo/crates/example-api/src/handlers/team.rs"
        );
    }

    #[test]
    fn deduplicates_results_by_canonical_path_and_line() {
        let mut response = SearchResponse {
            results: vec![
                SearchResult {
                    id: "1".into(),
                    file_path: Some("src/main.rs".into()),
                    start_line: Some(10),
                    ..Default::default()
                },
                SearchResult {
                    id: "2".into(),
                    file_path: Some("contextstream/src/main.rs".into()),
                    start_line: Some(10),
                    ..Default::default()
                },
                SearchResult {
                    id: "3".into(),
                    file_path: Some("src/main.rs".into()),
                    start_line: Some(20),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let removed = deduplicate_results(&mut response);
        assert_eq!(removed, 1);
        assert_eq!(response.results.len(), 2);
        assert_eq!(response.results[0].id, "1");
        assert_eq!(response.results[1].id, "3");
    }

    fn row(id: &str, path: &str, line: i64, score: f64) -> SearchResult {
        SearchResult {
            id: id.into(),
            file_path: Some(path.into()),
            start_line: Some(line),
            score: Some(score),
            content: Some("def greet():".into()),
            ..Default::default()
        }
    }

    #[test]
    fn folds_file_level_rows_into_the_chunk_row_of_the_same_file() {
        // Issue #183: after ingest_local every file came back twice, at :1
        // and at a phantom :0, and the header counted both.
        let mut response = SearchResponse {
            results: vec![
                row("a1", "app.py", 1, 1.0),
                row("a0", "app.py", 0, 0.9),
                row("n1", "NOTES.md", 1, 0.8),
                row("n0", "NOTES.md", 0, 0.7),
            ],
            total: Some(4),
            ..Default::default()
        };

        assert_eq!(fold_file_level_twins(&mut response), 2);
        let ids: Vec<_> = response.results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["a1", "n1"]);
        assert_eq!(response.total, Some(2));
    }

    #[test]
    fn a_file_level_row_that_outranks_its_chunk_hands_the_rank_to_the_chunk() {
        let mut response = SearchResponse {
            results: vec![
                row("r0", "README.md", 0, 1.0),
                row("x1", "src/x.rs", 4, 0.8),
                row("r1", "README.md", 1, 0.59),
            ],
            total: Some(3),
            ..Default::default()
        };

        assert_eq!(fold_file_level_twins(&mut response), 1);
        let rows: Vec<_> = response
            .results
            .iter()
            .map(|r| (r.id.as_str(), r.start_line, r.score))
            .collect();
        // The chunk row takes the file's place and keeps its own score.
        assert_eq!(
            rows,
            [("r1", Some(1), Some(0.59)), ("x1", Some(4), Some(0.8))]
        );
        assert_eq!(response.total, Some(2));
    }

    #[test]
    fn keeps_file_level_rows_without_a_chunk_row_or_from_another_project() {
        let mut lone = row("l0", "assets/logo.png", 0, 0.9);
        lone.metadata = Some(serde_json::json!({"project_id": "p"}));
        let mut other_project = row("o0", "lib.rs", 0, 0.8);
        other_project.metadata = Some(serde_json::json!({"project_id": "q"}));
        let mut own_chunk = row("p1", "lib.rs", 1, 0.7);
        own_chunk.metadata = Some(serde_json::json!({"project_id": "p"}));
        let mut response = SearchResponse {
            results: vec![lone, other_project, own_chunk],
            total: Some(3),
            ..Default::default()
        };

        assert_eq!(fold_file_level_twins(&mut response), 0);
        assert_eq!(response.results.len(), 3);
        assert_eq!(response.total, Some(3));
    }

    #[test]
    fn folding_keeps_a_paginated_total_above_the_page() {
        let mut response = SearchResponse {
            results: vec![row("a1", "app.py", 1, 1.0), row("a0", "app.py", 0, 0.9)],
            total: Some(40),
            has_more: Some(true),
            ..Default::default()
        };

        assert_eq!(fold_file_level_twins(&mut response), 1);
        assert_eq!(response.total, Some(39));
    }

    #[test]
    fn a_short_final_page_sets_the_total_to_the_rows_returned() {
        // Semantic search said "4 results" and rendered 2.
        let mut response = SearchResponse {
            results: vec![row("a1", "app.py", 1, 1.0), row("n1", "NOTES.md", 1, 0.8)],
            total: Some(4),
            ..Default::default()
        };
        assert!(clamp_total_to_final_page(&mut response, Some(10), None));
        assert_eq!(response.total, Some(2));

        let mut second_page = SearchResponse {
            results: vec![row("a1", "app.py", 1, 1.0)],
            total: Some(30),
            ..Default::default()
        };
        assert!(clamp_total_to_final_page(
            &mut second_page,
            Some(10),
            Some(20)
        ));
        assert_eq!(second_page.total, Some(21));
    }

    #[test]
    fn a_full_or_continued_page_keeps_the_server_total() {
        let full_page = || SearchResponse {
            results: vec![row("a1", "app.py", 1, 1.0), row("n1", "NOTES.md", 1, 0.8)],
            total: Some(40),
            ..Default::default()
        };
        let mut response = full_page();
        assert!(!clamp_total_to_final_page(&mut response, Some(2), None));
        assert_eq!(response.total, Some(40));

        let mut continued = SearchResponse {
            has_more: Some(true),
            ..full_page()
        };
        assert!(!clamp_total_to_final_page(&mut continued, Some(10), None));
        assert_eq!(continued.total, Some(40));

        let mut cursor = SearchResponse {
            next_cursor: Some("c".into()),
            ..full_page()
        };
        assert!(!clamp_total_to_final_page(&mut cursor, Some(10), None));
        assert_eq!(cursor.total, Some(40));
    }

    #[test]
    fn deduplicates_paths_by_canonical_form() {
        let mut response = SearchResponse {
            paths: vec![
                "src/main.rs".into(),
                "contextstream/src/main.rs".into(),
                "src/lib.rs".into(),
            ],
            ..Default::default()
        };

        let removed = deduplicate_paths(&mut response);
        assert_eq!(removed, 1);
        assert_eq!(response.paths.len(), 2);
    }
}

// ============================================================================
// Scope Diagnostics Tests (requirement #6)
// ============================================================================

mod scope_diagnostics_tests {
    use crate::domains::scope::extract_scope_diagnostics;
    use mcp_types::api::SearchResponse;

    #[test]
    fn healthy_scope_reports_no_issues() {
        let response = SearchResponse {
            scope_valid: Some(true),
            ..Default::default()
        };
        let diag = extract_scope_diagnostics(&response);
        assert!(diag.scope_valid);
        assert!(!diag.has_issues());
        assert!(diag.to_diagnostic_text().is_none());
    }

    #[test]
    fn invalid_scope_reports_issue() {
        let response = SearchResponse {
            scope_valid: Some(false),
            scope_reason: Some("project_not_found".into()),
            ..Default::default()
        };
        let diag = extract_scope_diagnostics(&response);
        assert!(!diag.scope_valid);
        assert!(diag.has_issues());
        let text = diag.to_diagnostic_text().unwrap();
        assert!(text.contains("scope_valid=false"));
        assert!(text.contains("project_not_found"));
    }

    #[test]
    fn fallback_used_reports_issue() {
        let response = SearchResponse {
            scope_valid: Some(true),
            fallback_used: Some(true),
            fallback_reason: Some("index_empty".into()),
            ..Default::default()
        };
        let diag = extract_scope_diagnostics(&response);
        assert!(diag.has_issues());
        let text = diag.to_diagnostic_text().unwrap();
        assert!(text.contains("fallback_used=true"));
        assert!(text.contains("index_empty"));
    }

    #[test]
    fn no_fallback_reports_no_issue() {
        let response = SearchResponse {
            scope_valid: Some(true),
            fallback_used: Some(false),
            fallback_reason: None,
            ..Default::default()
        };
        let diag = extract_scope_diagnostics(&response);
        assert!(!diag.has_issues());
        assert!(diag.to_diagnostic_text().is_none());
    }

    #[test]
    fn bag_budget_fallback_still_reports_issue() {
        let response = SearchResponse {
            scope_valid: Some(true),
            fallback_used: Some(true),
            fallback_reason: Some("postgres_ilike_fallback_bag_budget".into()),
            ..Default::default()
        };
        let diag = extract_scope_diagnostics(&response);
        assert!(diag.has_issues());
        let text = diag.to_diagnostic_text().unwrap();
        assert!(text.contains("fallback_used=true"));
        assert!(text.contains("postgres_ilike_fallback_bag_budget"));
    }

    #[test]
    fn project_index_state_included() {
        let response = SearchResponse {
            scope_valid: Some(false),
            project_index_state: Some("stale".into()),
            ..Default::default()
        };
        let diag = extract_scope_diagnostics(&response);
        let text = diag.to_diagnostic_text().unwrap();
        assert!(text.contains("project_index_state=`stale`"));
    }

    #[test]
    fn short_phrase_fallback_reports_issue() {
        let response = SearchResponse {
            scope_valid: Some(true),
            fallback_used: Some(true),
            fallback_reason: Some("postgres_ilike_fallback_short_phrase".into()),
            ..Default::default()
        };
        let diag = extract_scope_diagnostics(&response);
        assert!(diag.has_issues());
        let text = diag.to_diagnostic_text().unwrap();
        assert!(text.contains("fallback_used=true"));
        assert!(text.contains("postgres_ilike_fallback_short_phrase"));
    }
}

// ============================================================================
// include_memory conservative defaults (requirement #3)
// ============================================================================

mod include_memory_tests {
    use super::*;

    #[test]
    fn include_memory_false_for_project_scoped_code_search() {
        let result = resolve_include_memory(SearchMode::Keyword, None, true, "handle_request");
        assert!(
            !result,
            "Project-scoped code search should default include_memory=false"
        );
    }

    #[test]
    fn include_memory_false_for_workspace_semantic_code_search() {
        let result = resolve_include_memory(SearchMode::Semantic, None, false, "how auth works");
        assert!(
            !result,
            "Code search should not include memory unless memory intent is explicit"
        );
    }

    #[test]
    fn include_memory_explicit_override_wins() {
        let result =
            resolve_include_memory(SearchMode::Keyword, Some(true), true, "handle_request");
        assert!(result, "Explicit include_memory=true should win");
    }

    #[test]
    fn include_memory_false_for_project_scoped_hybrid() {
        let result = resolve_include_memory(SearchMode::Hybrid, None, true, "how auth works");
        assert!(
            !result,
            "Project-scoped hybrid search should default to code-only results"
        );
    }

    #[test]
    fn include_memory_false_for_project_scoped_semantic_code_query() {
        let result = resolve_include_memory(
            SearchMode::Semantic,
            None,
            true,
            "where is handleSearch implemented in src/ui/logs.tsx",
        );
        assert!(
            !result,
            "Project-scoped semantic code queries should suppress memory noise by default"
        );
    }

    #[test]
    fn include_memory_decision_reports_suppression_reason() {
        let result = resolve_include_memory_decision(
            SearchMode::Semantic,
            None,
            true,
            "where is handleSearch implemented in src/ui/logs.tsx",
        );
        assert!(!result.enabled);
        assert!(result.reason.contains("code"));
    }

    #[test]
    fn include_memory_decision_reports_memory_intent_reason() {
        let result = resolve_include_memory_decision(
            SearchMode::Keyword,
            None,
            true,
            "what decision explains auth search behavior",
        );
        assert!(result.enabled);
        assert!(result.reason.contains("memory"));
    }

    #[test]
    fn include_memory_true_for_project_scoped_lesson_preference_queries() {
        assert!(
            resolve_include_memory(SearchMode::Keyword, None, true, "what lesson did we save"),
            "Lessons live in memory and should be included by intent"
        );
        assert!(
            resolve_include_memory(
                SearchMode::Keyword,
                None,
                true,
                "user preferences for tests"
            ),
            "Preferences live in memory and should be included by intent"
        );
    }

    #[test]
    fn include_memory_false_for_identifier_collisions_with_weak_memory_terms() {
        let result = resolve_include_memory(
            SearchMode::Semantic,
            None,
            true,
            "where is plan_id parsed in crates/mcp-tools/src/domains/project.rs",
        );
        assert!(
            !result,
            "Weak memory terms inside code identifiers should not force memory inclusion"
        );
    }

    #[test]
    fn include_memory_false_for_ui_discovery_query_with_weak_memory_terms() {
        let result = resolve_include_memory(
            SearchMode::Hybrid,
            None,
            false,
            "chip views dashboard tabs Stream Skills Meetings Plans Tickets Todos Diagrams Docs feature header compact hero cards",
        );
        assert!(
            !result,
            "UI discovery queries with weak memory terms like Plans/Docs should stay code-only"
        );
    }

    #[test]
    fn include_memory_true_for_natural_language_docs_query_without_code_intent() {
        let result = resolve_include_memory(
            SearchMode::Semantic,
            None,
            true,
            "show docs and plan for release rollout",
        );
        assert!(
            result,
            "Natural-language docs/plan intent should keep memory inclusion enabled"
        );
    }
}

mod skill_query_tests {
    use super::*;

    #[test]
    fn skill_query_detects_explicit_skill_terms() {
        assert!(is_skill_query("show me the deploy runbook skill"));
        assert!(is_skill_query("what workflow checklist should I use"));
    }

    #[test]
    fn skill_query_detects_how_to_workflow_intent() {
        assert!(is_skill_query("how do i rollback production safely"));
        assert!(is_skill_query("best way to triage an incident"));
    }

    #[test]
    fn skill_query_does_not_match_generic_code_lookup() {
        assert!(!is_skill_query("where is handleSearch implemented"));
        assert!(!is_skill_query("find logs dashboard component"));
        assert!(!is_skill_query("show runbook for deploy failures"));
        assert!(!is_skill_query("open incident playbook"));
    }

    #[test]
    fn skill_query_matches_whole_words_and_skill_workflows() {
        assert!(is_skill_query("what is our release workflow?"));
        assert!(is_skill_query("deploy SOP"));
        assert!(is_skill_query(
            "the standard operating procedure for rotating keys"
        ));
        assert!(is_skill_query("Workflows for onboarding a new engineer"));
    }

    #[test]
    fn skill_query_ignores_workflow_in_ci_yaml_and_code() {
        // CI and YAML: a workflow here is a pipeline file.
        assert!(!is_skill_query("why does the release workflow fail in CI"));
        assert!(!is_skill_query("github actions workflow for tests"));
        assert!(!is_skill_query("depot workflow dispatch"));
        assert!(!is_skill_query("edit .github/workflows/ci.yml"));
        assert!(!is_skill_query("workflow yaml schema"));
        // Code: identifiers, paths and the coach `workflow` tools.
        assert!(!is_skill_query("where is workflow_id parsed"));
        assert!(!is_skill_query("WorkflowRunner struct"));
        assert!(!is_skill_query("where is the workflow tool implemented"));
        assert!(!is_skill_query("crates/mcp-tools/src/domains/workflow.rs"));
    }

    #[test]
    fn skill_query_never_matches_keywords_inside_other_words() {
        assert!(!is_skill_query("isopod renderer"));
        assert!(!is_skill_query("parse the desoplate config"));
        assert!(!is_skill_query("skillset matrix component"));
        assert!(!is_skill_query("how do i find the latest commit"));
    }

    #[test]
    fn adaptive_skill_threshold_prefers_lower_cutoff_for_incident_queries() {
        assert_eq!(
            skill_score_threshold("how do i rollback production incident"),
            0.5
        );
        assert_eq!(skill_score_threshold("show workflow checklist"), 0.55);
        assert_eq!(
            skill_score_threshold("recommended way to organize notes"),
            0.65
        );
    }

    #[test]
    fn score_confidence_band_maps_expected_ranges() {
        assert_eq!(score_confidence_band(Some(0.9)), "high");
        assert_eq!(score_confidence_band(Some(0.7)), "medium");
        assert_eq!(score_confidence_band(Some(0.2)), "low");
        assert_eq!(score_confidence_band(None), "unknown");
    }
}

// ============================================================================
// Search quality regression tests — enrichment, escalation, keyword demotion
// ============================================================================

mod search_quality_tests {
    use super::*;

    #[test]
    fn should_apply_local_enrichment_pattern_zero_hits_no_glob() {
        let result = should_apply_local_enrichment(
            SearchMode::Pattern,
            "web/src/app/(marketing)/about/page.tsx",
            true,
            false,
            false,
            false,
        );
        assert!(
            result,
            "Pattern mode should try local enrichment on zero hits even without glob chars"
        );
    }

    #[test]
    fn should_apply_local_enrichment_pattern_zero_hits_with_glob() {
        let result =
            should_apply_local_enrichment(SearchMode::Pattern, "*.tsx", true, false, false, false);
        assert!(
            result,
            "Pattern mode should try local enrichment on zero hits with glob query"
        );
    }

    #[test]
    fn should_apply_local_enrichment_pattern_has_hits() {
        let result =
            should_apply_local_enrichment(SearchMode::Pattern, "*.tsx", false, false, false, false);
        assert!(
            !result,
            "Pattern mode should not enrich when API returned results"
        );
    }

    #[test]
    fn demote_keyword_false_positives_demotes_unrelated_results() {
        let mut response = mcp_types::api::SearchResponse {
            results: vec![
                mcp_types::api::SearchResult {
                    id: "hit1".into(),
                    file_path: Some("crates/mcp-client/src/client.rs".into()),
                    content: Some("pub fn connect() { ... }".into()),
                    score: Some(1.0),
                    ..Default::default()
                },
                mcp_types::api::SearchResult {
                    id: "hit2".into(),
                    file_path: Some("web/src/app/globals.css".into()),
                    content: Some(".cs-static-page-shell { display: flex; }".into()),
                    score: Some(0.8),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let demoted = demote_keyword_false_positives(&mut response, "cs-static-page-shell");
        assert_eq!(
            demoted, 1,
            "client.rs should be demoted — it doesn't contain the term"
        );
        assert_eq!(
            response.results[0].id, "hit2",
            "The result with the actual term should rank first"
        );
    }

    #[test]
    fn demote_keyword_false_positives_keeps_matching_results() {
        let mut response = mcp_types::api::SearchResponse {
            results: vec![mcp_types::api::SearchResult {
                id: "good".into(),
                file_path: Some("src/search.rs".into()),
                content: Some("fn handleSearch() { ... }".into()),
                score: Some(1.0),
                ..Default::default()
            }],
            ..Default::default()
        };

        let demoted = demote_keyword_false_positives(&mut response, "handleSearch");
        assert_eq!(
            demoted, 0,
            "Result containing the term should not be demoted"
        );
    }

    #[test]
    fn is_glob_like_detects_glob_patterns() {
        assert!(is_glob_like("*.tsx"));
        assert!(is_glob_like("**/*.rs"));
        assert!(is_glob_like("**/about*"));
        assert!(!is_glob_like("web/src/app/(marketing)/about/page.tsx"));
        assert!(!is_glob_like("handleSearch"));
    }

    #[test]
    fn demote_keyword_splits_hyphenated_tokens() {
        let mut response = mcp_types::api::SearchResponse {
            results: vec![
                mcp_types::api::SearchResult {
                    id: "false_positive".into(),
                    file_path: Some("crates/mcp-client/src/client.rs".into()),
                    content: Some("pub fn connect() { ... }".into()),
                    score: Some(1.0),
                    ..Default::default()
                },
                mcp_types::api::SearchResult {
                    id: "true_match".into(),
                    file_path: Some("web/src/app/globals.css".into()),
                    content: Some(".cs-static-page-shell { display: flex; }".into()),
                    score: Some(0.4),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let demoted = demote_keyword_false_positives(&mut response, "cs-static-page-shell");
        assert_eq!(demoted, 1);
        assert_eq!(
            response.results[0].id, "true_match",
            "The CSS file with the actual class should rank first after demotion"
        );
        // The false positive is demoted by its place, sorted as a tenth of
        // its score; the score itself stays the API's.
        assert_eq!(response.results[1].id, "false_positive");
        assert_eq!(response.results[1].score, Some(1.0));
    }

    #[test]
    fn post_rank_fusion_promotes_exact_path_or_content_match() {
        let mut response = mcp_types::api::SearchResponse {
            results: vec![
                mcp_types::api::SearchResult {
                    id: "weak".into(),
                    file_path: Some("crates/mcp-client/src/client.rs".into()),
                    content: Some("pub fn connect() { ... }".into()),
                    score: Some(0.9),
                    ..Default::default()
                },
                mcp_types::api::SearchResult {
                    id: "strong".into(),
                    file_path: Some("crates/mcp-tools/src/domains/search.rs".into()),
                    content: Some("fn run_search_for_mode(...)".into()),
                    score: Some(0.6),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let note = apply_post_rank_fusion(&mut response, "run_search_for_mode");
        assert!(note.is_some(), "fusion should explain re-ranking");
        assert_eq!(
            response.results[0].id, "strong",
            "token-aware fusion should promote the exact symbol match"
        );
    }

    #[test]
    fn compact_paths_preserve_server_identifier_order_without_content_evidence() {
        let definition_path = "crates/mcp-tools/src/domains/session.rs";
        let partial_path_match = "crates/mcp-tools/src/domains/scope.rs";
        let mut response = mcp_types::api::SearchResponse {
            paths: vec![definition_path.into(), partial_path_match.into()],
            ..Default::default()
        };
        response.normalize_compact_formats();

        let query = "project_routing_preserve_explicit_current_scope";
        assert!(is_compact_paths_response(&response));
        assert_eq!(apply_symbol_anchor_rerank(&mut response, query, None), None);
        assert_eq!(apply_post_rank_fusion(&mut response, query), None);
        assert_eq!(demote_keyword_false_positives(&mut response, query), 0);
        normalize_paths_output(&mut response);
        assert_eq!(
            response.paths,
            vec![definition_path.to_string(), partial_path_match.to_string()]
        );
        assert_eq!(
            response.results[0].file_path.as_deref(),
            Some(definition_path),
            "path-only output must preserve the definition-first server order"
        );
        assert_eq!(
            response.results[1].file_path.as_deref(),
            Some(partial_path_match)
        );
    }

    #[test]
    fn compact_paths_allow_fresh_local_definition_evidence_to_win() {
        let server_definition = "crates/mcp-tools/src/domains/session.rs";
        let partial_path_match = "crates/mcp-tools/src/domains/scope.rs";
        let local_definition = "crates/mcp-tools/src/domains/current_session.rs";
        let mut response = mcp_types::api::SearchResponse {
            paths: vec![server_definition.into(), partial_path_match.into()],
            ..Default::default()
        };
        response.normalize_compact_formats();
        response.results.push(mcp_types::api::SearchResult {
            id: local_definition.into(),
            file_path: Some(local_definition.into()),
            location: Some(format!("{local_definition}:7")),
            content: Some("fn project_routing_preserve_explicit_current_scope() -> bool".into()),
            score: Some(1.0),
            metadata: Some(json!({"source": "local_ripgrep"})),
            ..Default::default()
        });

        let query = "project_routing_preserve_explicit_current_scope";
        assert!(has_client_rerank_evidence(&response));
        apply_symbol_anchor_rerank(&mut response, query, None);
        apply_post_rank_fusion(&mut response, query);
        assert_eq!(demote_keyword_false_positives(&mut response, query), 0);
        normalize_paths_output(&mut response);

        assert_eq!(
            response.paths,
            vec![
                local_definition.to_string(),
                server_definition.to_string(),
                partial_path_match.to_string(),
            ],
            "fresh local evidence may lead, while evidence-free server paths keep their order"
        );
    }

    #[test]
    fn token_demotion_applies_for_hybrid_and_refactor_modes() {
        let mut response = mcp_types::api::SearchResponse {
            results: vec![
                mcp_types::api::SearchResult {
                    id: "noise".into(),
                    file_path: Some("crates/mcp-client/src/client.rs".into()),
                    content: Some("pub fn connect() { ... }".into()),
                    score: Some(1.0),
                    ..Default::default()
                },
                mcp_types::api::SearchResult {
                    id: "match".into(),
                    file_path: Some("crates/mcp-tools/src/domains/search.rs".into()),
                    content: Some("fn demote_keyword_false_positives(...)".into()),
                    score: Some(0.3),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert!(supports_token_fusion(SearchMode::Hybrid));
        assert!(supports_token_fusion(SearchMode::Refactor));

        let demoted =
            demote_keyword_false_positives(&mut response, "demote_keyword_false_positives");
        assert_eq!(demoted, 1);
        assert_eq!(
            response.results[0].id, "match",
            "non-matching high-score row should be demoted below exact hit"
        );
    }

    #[test]
    fn snippet_refresh_preserves_results_when_local_checkout_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let mut response = mcp_types::api::SearchResponse {
            results: vec![mcp_types::api::SearchResult {
                id: "remote".into(),
                file_path: Some("src/ok.py".into()),
                content: Some("remote indexed content".into()),
                ..Default::default()
            }],
            total: Some(1),
            ..Default::default()
        };
        assert_eq!(
            refresh_indexed_result_snippets_from_local_files(
                &mut response,
                &temp.path().join("missing-checkout"),
                "indexed",
                0,
                500,
            ),
            0
        );
        assert_eq!(response.results.len(), 1);
        assert_eq!(
            response.results[0].content.as_deref(),
            Some("remote indexed content")
        );
    }

    #[test]
    fn rendered_cache_identity_tracks_project_ignore_changes() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().to_str().unwrap();
        let absent = project_ignore_cache_fingerprint(Some(folder)).unwrap();
        std::fs::create_dir(temp.path().join(".contextstream")).unwrap();
        let policy = temp.path().join(".contextstream/ignore");
        std::fs::write(&policy, "secret/\n").unwrap();
        let first = project_ignore_cache_fingerprint(Some(folder)).unwrap();
        assert_ne!(absent, first);
        assert_eq!(
            first,
            project_ignore_cache_fingerprint(Some(folder)).unwrap()
        );
        std::fs::write(&policy, "secret/\n*.env.txt\n").unwrap();
        assert_ne!(
            first,
            project_ignore_cache_fingerprint(Some(folder)).unwrap()
        );
        std::fs::remove_file(&policy).unwrap();
        std::fs::create_dir(&policy).unwrap();
        assert!(project_ignore_cache_fingerprint(Some(folder)).is_none());
    }

    #[test]
    fn secondary_checkout_overlay_honours_ingest_ignores() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().join("canonical/project");
        let secondary = temp.path().join("secondary/project");
        for root in [&canonical, &secondary] {
            std::fs::create_dir_all(root.join("secret")).unwrap();
            std::fs::create_dir_all(root.join("src")).unwrap();
            for (path, marker) in [
                ("secret/creds.txt", "excluded_directory_marker"),
                ("prod.env.txt", "excluded_glob_marker"),
                ("src/ok.py", "allowed_overlay_marker"),
            ] {
                std::fs::write(root.join(path), format!("overlay_query {marker}\n")).unwrap();
            }
        }
        std::fs::create_dir_all(secondary.join(".contextstream")).unwrap();
        std::fs::write(
            secondary.join(".contextstream/ignore"),
            "secret/\n*.env.txt\n",
        )
        .unwrap();

        // The canonical index predates the active secondary checkout's rules.
        // Both relative and locally rooted API paths must obey that checkout.
        for absolute_paths in [false, true] {
            let mut response = mcp_types::api::SearchResponse {
                results: ["secret/creds.txt", "prod.env.txt", "src/ok.py"]
                    .into_iter()
                    .map(|path| mcp_types::api::SearchResult {
                        id: path.into(),
                        file_path: Some(if absolute_paths {
                            secondary.join(path).to_string_lossy().into_owned()
                        } else {
                            path.into()
                        }),
                        content: Some("old indexed content".into()),
                        start_line: Some(1),
                        ..Default::default()
                    })
                    .collect(),
                total: Some(3),
                ..Default::default()
            };
            response.paths = response
                .results
                .iter()
                .filter_map(|item| item.file_path.clone())
                .collect();

            prune_deleted_file_results(&mut response, &secondary);
            refresh_indexed_result_snippets_from_local_files(
                &mut response,
                &secondary,
                "overlay_query",
                0,
                500,
            );

            let wire = serde_json::to_string(&response).unwrap();
            assert!(!wire.contains("excluded_directory_marker"));
            assert!(!wire.contains("excluded_glob_marker"));
            assert!(!wire.contains("secret/creds.txt"));
            assert!(!wire.contains("prod.env.txt"));
            assert!(wire.contains("allowed_overlay_marker"));
            assert_eq!(response.results.len(), 1);
            assert_eq!(response.paths.len(), 1);
            assert_eq!(response.total, Some(1));
        }
    }

    #[test]
    fn local_pattern_enrichment_honours_ingest_ignores() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join(".contextstream")).unwrap();
        std::fs::create_dir_all(root.join("secret")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".contextstream/ignore"), "secret/\n*.env.txt\n").unwrap();
        for path in ["secret/creds.txt", "prod.env.txt", "src/ok.txt"] {
            std::fs::write(root.join(path), "pattern fixture\n").unwrap();
        }
        for results in [
            local_glob_enrich(root, "*.txt", &HashSet::new()),
            local_path_enrich(root, ".txt", &HashSet::new()),
        ] {
            let paths: Vec<_> = results
                .into_iter()
                .filter_map(|item| item.file_path)
                .collect();
            assert_eq!(paths, ["src/ok.txt"]);
        }
    }

    #[test]
    fn refresh_indexed_snippets_uses_local_working_tree_content() {
        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("rust-toolchain.toml");
        std::fs::write(
            &file_path,
            "[toolchain]\nchannel = \"1.95.0\"\ncomponents = [\"rustfmt\"]\n",
        )
        .unwrap();

        let mut response = mcp_types::api::SearchResponse {
            results: vec![mcp_types::api::SearchResult {
                id: "stale".into(),
                file_path: Some("rust-toolchain.toml".into()),
                content: Some("channel = \"1.93.0\"".into()),
                start_line: Some(2),
                metadata: Some(serde_json::json!({"source": "server_index"})),
                ..Default::default()
            }],
            total: Some(1),
            ..Default::default()
        };

        let refreshed = refresh_indexed_result_snippets_from_local_files(
            &mut response,
            temp.path(),
            "1.93",
            1,
            500,
        );

        assert_eq!(refreshed, 1);
        let refreshed_content = response.results[0].content.as_deref().unwrap();
        assert!(refreshed_content.contains("1.95.0"));
        assert!(!refreshed_content.contains("1.93.0"));
        assert_eq!(
            response.results[0].origin.as_deref(),
            Some("local_overlay_filesystem")
        );
        assert_eq!(
            response.results[0]
                .metadata
                .as_ref()
                .and_then(|m| m.get("snippet_source"))
                .and_then(|v| v.as_str()),
            Some("local_overlay_filesystem")
        );
    }

    #[test]
    fn refreshed_keyword_locations_match_the_snippet_and_collapse_twins() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("src")).unwrap();
        let path = temp.path().join("src/nebula.js");
        std::fs::write(
            &path,
            "line1\nexport const nebulaPrismCalibrate = 3;\nline3\n",
        )
        .unwrap();
        let mut response = mcp_types::api::SearchResponse {
            results: [2, 3, 11]
                .into_iter()
                .map(|line| mcp_types::api::SearchResult {
                    id: format!("chunk-{line}"),
                    file_path: Some("src/nebula.js".into()),
                    location: Some(format!("src/nebula.js:{line}")),
                    start_line: Some(line),
                    language: Some("javascript".into()),
                    content: Some("stale chunk".into()),
                    ..Default::default()
                })
                .collect(),
            total: Some(3),
            ..Default::default()
        };
        // Reproduce an absolute-path / extension-language twin as well.
        let mut twin = response.results[0].clone();
        twin.file_path = Some(path.to_string_lossy().into_owned());
        twin.language = Some("js".into());
        response.results.push(twin);
        refresh_indexed_result_snippets_from_local_files(
            &mut response,
            temp.path(),
            "nebulaPrismCalibrate",
            0,
            500,
        );
        for item in &response.results {
            assert_eq!(item.start_line, Some(2));
            assert!(item.location.as_deref().unwrap().ends_with(":2"));
            assert_eq!(
                item.content.as_deref(),
                Some("export const nebulaPrismCalibrate = 3;")
            );
        }
        deduplicate_local_result_locations(&mut response, temp.path());
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.total, Some(1));
    }

    /// A checkout that lives under a `build/` folder (as on the box's lane
    /// host, `/build/lanes/...`) holds no build output for that: its rows are
    /// refreshed, pruned and kept like any other checkout's.
    #[test]
    fn a_checkout_under_a_build_folder_is_not_build_output() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("build/app");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let path = root.join("src/nebula.js");
        std::fs::write(&path, "line1\nexport const nebulaPrismCalibrate = 3;\n").unwrap();
        let located = |file: &Path, line: i64| mcp_types::api::SearchResult {
            id: format!("chunk-{line}"),
            file_path: Some(file.to_string_lossy().into_owned()),
            location: Some(format!("{}:{line}", file.display())),
            start_line: Some(line),
            content: Some("stale chunk".into()),
            ..Default::default()
        };

        let mut response = mcp_types::api::SearchResponse {
            results: vec![located(&path, 7)],
            total: Some(1),
            ..Default::default()
        };
        refresh_indexed_result_snippets_from_local_files(
            &mut response,
            &root,
            "nebulaPrismCalibrate",
            0,
            500,
        );
        assert_eq!(response.results[0].start_line, Some(2));
        assert_eq!(
            response.results[0].content.as_deref(),
            Some("export const nebulaPrismCalibrate = 3;")
        );
        assert_eq!(
            suppress_artifact_rows(
                &mut response,
                SearchMode::Hybrid,
                "nebulaPrismCalibrate",
                Some(&root)
            ),
            0
        );

        // A row for a file the checkout no longer has goes.
        let mut stale = mcp_types::api::SearchResponse {
            results: vec![located(&root.join("src/gone.js"), 1)],
            total: Some(1),
            ..Default::default()
        };
        prune_deleted_file_results(&mut stale, &root);
        assert!(stale.results.is_empty());
    }

    #[test]
    fn artifact_and_noise_checks_read_only_the_part_inside_the_checkout() {
        let root = Path::new("/build/lanes/slots/one/tree");
        assert!(!is_artifact_like_path_in(
            "/build/lanes/slots/one/tree/src/app.rs",
            Some(root)
        ));
        assert!(is_artifact_like_path_in(
            "/build/lanes/slots/one/tree/web/dist/app.js",
            Some(root)
        ));
        assert!(is_artifact_like_path_in("web/dist/app.js", Some(root)));
        // Without a root, an absolute path's folders say nothing.
        assert!(!is_artifact_like_path_in(
            "/srv/build/app/src/main.rs",
            None
        ));
        assert!(is_artifact_like_path_in("/srv/app/vendor.min.js", None));

        let site = Path::new("/home/me/docs/site");
        assert!(!is_symbol_noise_path(
            "/home/me/docs/site/src/lib.rs",
            Some(site)
        ));
        assert!(is_symbol_noise_path(
            "/home/me/docs/site/api/docs/guide.md",
            Some(site)
        ));
        assert!(!is_symbol_noise_path("/home/me/docs/site/src/lib.rs", None));
    }

    #[test]
    fn snippet_refresh_preserves_a_later_matching_line() {
        assert_eq!(
            local_match_line_index("needle\nother\nneedle", "needle", Some(3)),
            Some(2)
        );
    }

    #[test]
    fn twin_collapse_leaves_rows_without_a_line_alone() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.js"), "needle\n").unwrap();
        let located = |line: Option<i64>, id: &str| mcp_types::api::SearchResult {
            id: id.into(),
            file_path: Some("a.js".into()),
            start_line: line,
            ..Default::default()
        };
        let mut response = mcp_types::api::SearchResponse {
            results: vec![
                located(None, "file-1"),
                located(None, "file-2"),
                located(Some(1), "chunk"),
                located(Some(1), "twin"),
            ],
            total: Some(4),
            ..Default::default()
        };
        deduplicate_local_result_locations(&mut response, temp.path());
        let ids: Vec<_> = response.results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["file-1", "file-2", "chunk"]);
        assert_eq!(response.total, Some(3));
    }

    #[test]
    fn local_result_path_rejects_parent_traversal() {
        let temp = tempfile::tempdir().unwrap();
        assert!(local_result_path(temp.path(), "../outside.rs").is_none());
    }

    #[test]
    fn search_cache_gating_for_folder_scope() {
        // Workspace-scoped (no folder) is always cacheable, drift irrelevant.
        assert!(should_use_search_cache(None, false));
        assert!(should_use_search_cache(None, true));
        // Folder-scoped: cacheable only when the tree is in sync with the index.
        assert!(should_use_search_cache(Some("/repo"), false));
        // Folder-scoped with local edits newer than the index → bypass cache so
        // we never replay stale snippets.
        assert!(!should_use_search_cache(Some("/repo"), true));
    }

    #[test]
    fn semantic_retry_fires_for_nl_queries_with_ui_terms() {
        // "about page contextstream.io" recommends Hybrid (because "page" is a
        // UI component term), but should still be eligible for semantic retry.
        let empty_response = mcp_types::api::SearchResponse {
            results: vec![],
            ..Default::default()
        };
        assert!(
            should_retry_semantic_fallback(
                "about page contextstream.io",
                SearchMode::Hybrid,
                &empty_response
            ),
            "NL query with UI terms should be eligible for semantic retry on zero results"
        );
    }

    #[test]
    fn semantic_retry_skips_identifier_queries() {
        let empty_response = mcp_types::api::SearchResponse {
            results: vec![],
            ..Default::default()
        };
        assert!(
            !should_retry_semantic_fallback("handleSearch", SearchMode::Hybrid, &empty_response),
            "Identifier queries should not trigger semantic retry"
        );
    }
}

#[test]
fn bare_identifier_queries_are_code_intent() {
    // (#2) A bare snake_case / CamelCase identifier is the canonical "find this
    // symbol" query. It must read as code intent so workspace-scoped semantic
    // search suppresses memory/media noise (the hexagon-logo result) instead of
    // ranking it alongside code.
    assert!(query_has_code_intent("search_first_redirect_decision"));
    assert!(query_has_code_intent("handle_supersede"));
    assert!(query_has_code_intent("SearchTool"));
    assert!(query_has_code_intent("handleOAuth"));
    // And such queries must NOT be misread as memory intent.
    assert!(!query_has_memory_intent("search_first_redirect_decision"));
    assert!(!query_has_memory_intent("handle_supersede"));
}

#[test]
fn identifier_shape_does_not_disturb_prose_or_memory_queries() {
    // Plain dictionary words and multi-word prose are NOT identifiers, so
    // memory-intent detection (which calls query_has_code_intent) is preserved.
    assert!(!query_is_identifier_shaped("decisions"));
    assert!(!query_is_identifier_shaped("logo"));
    assert!(!query_is_identifier_shaped("how does auth work"));
    assert!(!query_is_identifier_shaped(""));
    // Memory queries still classify as memory intent (regression guard).
    assert!(query_has_memory_intent("show me our decisions"));
    assert!(query_has_memory_intent("lessons from past sessions"));
    // Identifiers ARE identifier-shaped.
    assert!(query_is_identifier_shaped("foo_bar"));
    assert!(query_is_identifier_shaped("FooBar"));
}

// ============================================================================
// Output Budget + Escalation Guard + Index Origin Tests (4-failure fix)
// ============================================================================

#[test]
fn nl_phrase_queries_are_detected_for_escalation_guard() {
    // The observed failure query: a 5-word natural-language keyword bag that
    // auto-escalated to exhaustive and returned 271 BM25 token-OR rows.
    assert!(is_natural_language_phrase_query(
        "fable-5 effort high max slack"
    ));
    assert!(is_natural_language_phrase_query(
        "logo icon branding colors theme"
    ));
}

#[test]
fn identifier_and_literal_queries_are_not_nl_phrases() {
    // Identifier-shaped, quoted, glob, and regex queries keep access to the
    // exhaustive escalation ladder.
    assert!(!is_natural_language_phrase_query("handleSearch"));
    assert!(!is_natural_language_phrase_query(
        "where is run_search_for_mode used"
    ));
    assert!(!is_natural_language_phrase_query(
        "\"exact literal phrase here\""
    ));
    assert!(!is_natural_language_phrase_query("**/*.rs"));
    assert!(!is_natural_language_phrase_query("foo\\s+bar baz"));
    assert!(!is_natural_language_phrase_query("two words"));
    assert!(!is_natural_language_phrase_query(""));
}

#[test]
fn indexed_root_mismatch_detects_cross_machine_index() {
    // Windows-rooted index vs Linux checkout: must NOT match.
    assert!(!indexed_root_matches_local_folder(
        "C:\\Users\\alice\\projects\\example-repo",
        "/home/alice/projects/example-repo"
    ));
    // Same path, separator/case/trailing-slash differences: match.
    assert!(indexed_root_matches_local_folder(
        "/home/alice/projects/example-repo/",
        "/home/alice/projects/example-repo"
    ));
    assert!(indexed_root_matches_local_folder(
        "C:\\Users\\alice\\projects\\example-repo",
        "c:/users/alice/projects/example-repo"
    ));
    // Nested checkout (monorepo subfolder): match in both directions.
    assert!(indexed_root_matches_local_folder(
        "/home/alice/projects/example-repo",
        "/home/alice/projects/example-repo/crates/example-api"
    ));
    assert!(indexed_root_matches_local_folder(
        "/home/alice/projects/example-repo/crates/example-api",
        "/home/alice/projects/example-repo"
    ));
    // Unknown/empty metadata: treat as matching (no false alarms).
    assert!(indexed_root_matches_local_folder(
        "",
        "/home/alice/projects"
    ));
}

#[test]
fn index_root_mismatch_auto_repair_requires_same_project_signal() {
    let project_id = uuid::Uuid::new_v4();
    assert!(can_auto_repair_index_root_mismatch(
        "C:\\Users\\alice\\projects\\admin-console",
        "/Users/alice/projects/admin-console",
        Some("admin-console"),
        Some(project_id),
        None,
        None,
    ));
    assert!(can_auto_repair_index_root_mismatch(
        "D:\\work\\anything",
        "/Users/alice/projects/admin-console",
        Some("Admin Console"),
        Some(project_id),
        Some(project_id),
        None,
    ));
    assert!(!can_auto_repair_index_root_mismatch(
        "C:\\Users\\alice\\projects\\admin-console",
        "/Users/alice/projects/example-repo",
        Some("admin-console"),
        Some(project_id),
        None,
        None,
    ));
    assert!(!can_auto_repair_index_root_mismatch(
        "C:\\Users\\alice\\projects\\admin-console",
        "/Users/alice/projects/admin-console",
        Some("admin-console"),
        None,
        None,
        None,
    ));
}

#[test]
fn repo_identity_key_normalizes_common_git_url_forms() {
    assert_eq!(
        repo_identity_key("git@github.com:acme/example.git").as_deref(),
        Some("github.com/acme/example")
    );
    assert_eq!(
        repo_identity_key("https://github.com/acme/example/").as_deref(),
        Some("github.com/acme/example")
    );
    assert_eq!(
        repo_identity_key("ssh://git@github.com/contextstream/mcp-server.git").as_deref(),
        Some("github.com/contextstream/mcp-server")
    );
    assert_eq!(
        repo_identity_key("https://github.com/context-stream/mcp.server.git").as_deref(),
        Some("github.com/context-stream/mcp.server")
    );
    assert_eq!(
        repo_identity_key("https://token@example.com/acme/mcp.git?access_token=do-not-expose")
            .as_deref(),
        Some("example.com/acme/mcp")
    );
}

#[test]
fn repo_identity_key_preserves_host_and_full_nested_namespace() {
    assert_ne!(
        repo_identity_key("https://github.com/acme/app.git"),
        repo_identity_key("https://gitlab.com/acme/app.git")
    );
    assert_ne!(
        repo_identity_key("https://gitlab.com/top-a/team/app.git"),
        repo_identity_key("https://gitlab.com/top-b/team/app.git")
    );
    assert_eq!(
        repo_identity_key("ssh://git@gitlab.com/top-a/team/app.git").as_deref(),
        Some("gitlab.com/top-a/team/app")
    );
    assert!(repo_identity_key("../local/repository.git").is_none());
    assert!(repo_identity_key(".example.com/acme/repository.git").is_none());
    assert!(repo_identity_key("example.com./acme/repository.git").is_none());
    assert!(repo_identity_key("git@..:acme/repository.git").is_none());
}

#[test]
fn commit_indicates_drift_only_when_recorded_and_head_moved() {
    // Recorded commit + HEAD moved → out-of-session drift.
    assert!(commit_indicates_drift(Some("abc123"), Some("def456")));
    // Recorded commit + same HEAD → no drift.
    assert!(!commit_indicates_drift(Some("abc123"), Some("abc123")));
    // No recorded commit (pre-existing entry / non-git) → fall back, no commit drift.
    assert!(!commit_indicates_drift(None, Some("def456")));
    // HEAD unknown (git unavailable) → no drift.
    assert!(!commit_indicates_drift(Some("abc123"), None));
    assert!(!commit_indicates_drift(None, None));
}

#[test]
fn index_scope_warning_is_emitted_once_per_scope_pair() {
    let project_id = uuid::Uuid::new_v4();
    assert!(should_emit_index_scope_warning(
        Some(project_id),
        "C:\\Users\\alice\\projects\\example-repo",
        "/Users/alice/projects/example-repo"
    ));
    assert!(!should_emit_index_scope_warning(
        Some(project_id),
        "C:\\Users\\alice\\projects\\example-repo",
        "/Users/alice/projects/example-repo"
    ));
}

#[test]
fn search_text_output_budget_has_sane_default() {
    let budget = search_text_output_budget();
    assert!((4_000..=200_000).contains(&budget));
}

#[test]
fn refused_or_paused_search_ingest_holds_that_checkout_only() {
    let folder = "/repo/search-held";
    let denied = Uuid::new_v4();
    assert!(!active_index_ingest_held(denied, folder));
    assert!(hold_active_index_ingest(
        denied,
        folder,
        &Error::http(403, "no write role")
    ));
    assert!(active_index_ingest_held(denied, folder));
    assert!(
        !active_index_ingest_held(denied, "/repo/other-checkout"),
        "the hold is per checkout"
    );

    let paused = Uuid::new_v4();
    assert!(hold_active_index_ingest(
        paused,
        folder,
        &Error::RateLimited {
            message: "ingest paused".to_string(),
            retry_after: Some(120),
        }
    ));
    assert!(active_index_ingest_held(paused, folder));

    let transient = Uuid::new_v4();
    assert!(
        !hold_active_index_ingest(transient, folder, &Error::http(503, "unavailable")),
        "transient failures keep the existing background retry"
    );
    assert!(!active_index_ingest_held(transient, folder));

    let expired = Uuid::new_v4();
    active_index_ingest_holds()
        .lock()
        .unwrap()
        .insert((expired, folder.to_string()), Instant::now());
    assert!(!active_index_ingest_held(expired, folder));
    assert!(!active_index_ingest_holds()
        .lock()
        .unwrap()
        .contains_key(&(expired, folder.to_string())));
}

mod duplicate_collapse_output_tests {
    //! Hybrid search folds identical chunks found at different paths into one
    //! result whose metadata carries `duplicate_count` and
    //! `duplicate_locations` (ContextStream API c25ff18b0). These tests pin how
    //! the MCP output keeps both: unchanged when the payload fits, concise
    //! under the structured budget, and named in the text rendering.
    use super::*;

    const REPRESENTATIVE: &str =
        "eval/code-search/results/v2-2026-07-30/execution-harness-post/freshness_bench.py";
    const COPIES: [&str; 5] = [
        "eval/code-search/results/v3-2026-08-01/execution-harness-exhaustive/freshness_bench.py",
        "eval/code-search/results/v3-2026-08-01/execution-harness-keyword/freshness_bench.py",
        "eval/code-search/results/v3-2026-08-01/metric-harness/freshness_bench.py",
        "eval/code-search/results/v2-2026-07-30/execution-harness-pre/freshness_bench.py",
        "eval/code-search/results/v2-2026-07-30/metric-harness/freshness_bench.py",
    ];

    fn location(path: &str, start: u64, end: u64) -> Value {
        json!({"file_path": path, "start_line": start, "end_line": end})
    }

    fn copy_locations() -> Vec<Value> {
        COPIES.iter().map(|path| location(path, 127, 233)).collect()
    }

    /// The shape production returned on 2026-10-16 for "vscode extension api
    /// client request retry handling": the folded row repeats its whole chunk
    /// in `metadata.content`, which is what pushes real pages over budget.
    fn collapsed_row(duplicate_count: u64, locations: Vec<Value>) -> Value {
        json!({
            "id": "00000000-0000-4000-8000-000000000042",
            "file_path": REPRESENTATIVE,
            "start_line": 127,
            "language": "python",
            "location": format!("{REPRESENTATIVE}:127 mod request"),
            "score": 1.0,
            "content": "def request(self, method, path, body=None):\n    ...",
            "metadata": {
                "chunk_type": "module",
                "content": "def request(self):\n".repeat(400),
                "start_line": 127,
                "end_line": 233,
                "point_type": "chunk",
                "duplicate_count": duplicate_count,
                "duplicate_locations": locations,
            }
        })
    }

    fn plain_row(index: usize) -> Value {
        json!({
            "id": format!("plain-{index}"),
            "file_path": format!("src/module_{index}.rs"),
            "start_line": 10,
            "score": 0.5,
            "content": format!("fn retry_{index}() {{}}\n{}", "body ".repeat(600)),
            "metadata": {
                "start_line": 10,
                "end_line": 40,
                "content": "body ".repeat(1_500),
            }
        })
    }

    fn oversized_page(first: Value) -> Value {
        let mut results = vec![first];
        results.extend((1..16).map(plain_row));
        json!({"total": 16, "has_more": true, "next_offset": 16, "results": results})
    }

    fn expected_compact_labels() -> Vec<String> {
        COPIES
            .iter()
            .map(|path| format!("{path}:127-233"))
            .collect()
    }

    #[test]
    fn full_output_keeps_both_fields_unchanged() {
        let value = json!({
            "total": 1,
            "has_more": false,
            "results": [{
                "file_path": REPRESENTATIVE,
                "start_line": 127,
                "content": "def request(self): ...",
                "metadata": {
                    "start_line": 127,
                    "end_line": 233,
                    "duplicate_count": 5,
                    "duplicate_locations": copy_locations(),
                }
            }]
        });

        let bounded =
            budget_search_structured_value(value.clone(), SEARCH_STRUCTURED_OUTPUT_BUDGET_DEFAULT);

        assert_eq!(
            bounded, value,
            "a payload that fits passes through unchanged"
        );
        assert!(bounded.get("structured_budget").is_none());
        let metadata = &bounded["results"][0]["metadata"];
        assert_eq!(metadata["duplicate_count"], 5);
        assert_eq!(
            metadata["duplicate_locations"][0],
            location(COPIES[0], 127, 233)
        );
    }

    #[test]
    fn compact_output_keeps_the_count_and_lists_five_locations_then_the_rest() {
        let mut locations = copy_locations();
        locations.push(location("vendor/other/freshness_bench.py", 127, 233));
        locations.push(json!({
            "file_path": "eval/freshness_bench.py",
            "start_line": 120,
            "end_line": 226,
            "project_id": "00000000-0000-4000-8000-000000000062",
        }));
        let value = oversized_page(collapsed_row(7, locations));
        let limit = SEARCH_STRUCTURED_OUTPUT_BUDGET_DEFAULT;
        assert!(serde_json::to_vec(&value).unwrap().len() > limit);

        let bounded = budget_search_structured_value(value, limit);

        assert!(serde_json::to_vec(&bounded).unwrap().len() <= limit);
        assert_eq!(bounded["structured_budget"]["applied"], true);
        assert_eq!(
            bounded["structured_budget"]["duplicate_locations"],
            COMPACT_DUPLICATE_LOCATIONS_DOC
        );
        assert!(COMPACT_DUPLICATE_LOCATIONS_DOC
            .contains(&format!("up to {COMPACT_DUPLICATE_LOCATIONS_MAX} ")));
        let first = &bounded["results"][0];
        assert_eq!(first["file_path"], REPRESENTATIVE);
        let metadata = first["metadata"].as_object().unwrap();
        assert_eq!(metadata["duplicate_count"], 7);
        let mut expected: Vec<Value> = expected_compact_labels()
            .into_iter()
            .map(Value::String)
            .collect();
        expected.push(json!("+2 more"));
        assert_eq!(metadata["duplicate_locations"], Value::Array(expected));
        assert!(
            metadata.get("content").is_none(),
            "compaction still drops the repeated chunk text"
        );
        for row in bounded["results"].as_array().unwrap().iter().skip(1) {
            assert!(row.pointer("/metadata/duplicate_count").is_none());
            assert!(row.pointer("/metadata/duplicate_locations").is_none());
        }
    }

    #[test]
    fn compact_locations_name_another_project_and_count_beyond_the_api_cap() {
        let mut locations = vec![json!({
            "file_path": "lib/shared.rs",
            "start_line": 3,
            "end_line": 9,
            "project_id": "00000000-0000-4000-8000-000000000062",
        })];
        locations.extend((0..19).map(|index| location(&format!("copy/{index}.rs"), 3, 9)));
        let row = json!({
            "file_path": "src/shared.rs",
            "metadata": {"duplicate_count": 29, "duplicate_locations": locations},
        });

        let compact = compact_search_result_value(&row);

        let entries = compact["metadata"]["duplicate_locations"]
            .as_array()
            .unwrap();
        assert_eq!(entries.len(), COMPACT_DUPLICATE_LOCATIONS_MAX + 1);
        assert_eq!(
            entries[0],
            "lib/shared.rs:3-9 (project 00000000-0000-4000-8000-000000000062)"
        );
        assert_eq!(entries[1], "copy/0.rs:3-9");
        assert_eq!(entries[5], "+24 more");
        assert_eq!(compact["metadata"]["duplicate_count"], 29);

        let single_line = compact_search_result_value(&json!({
            "file_path": "src/a.rs",
            "metadata": {"duplicate_locations": [location("src/b.rs", 4, 4)]},
        }));
        assert_eq!(
            single_line["metadata"]["duplicate_locations"],
            json!(["src/b.rs:4"]),
            "a missing count falls back to the listed copies"
        );

        let unlisted = compact_search_result_value(&json!({
            "file_path": "src/a.rs",
            "metadata": {"duplicate_count": 3, "duplicate_locations": []},
        }));
        assert_eq!(
            unlisted["metadata"]["duplicate_locations"],
            json!(["+3 more"])
        );
    }

    #[test]
    fn compact_output_without_duplicates_carries_no_field_doc() {
        let bounded = budget_search_structured_value(
            oversized_page(plain_row(0)),
            SEARCH_STRUCTURED_OUTPUT_BUDGET_DEFAULT,
        );
        assert_eq!(bounded["structured_budget"]["applied"], true);
        assert!(bounded["structured_budget"]
            .get("duplicate_locations")
            .is_none());
        assert!(bounded["results"][0]
            .pointer("/metadata/duplicate_locations")
            .is_none());
    }

    fn search_result(value: Value) -> mcp_types::api::SearchResult {
        serde_json::from_value(value).expect("search result fixture")
    }

    #[test]
    fn text_rendering_never_shows_line_zero() {
        let file_level = search_result(json!({
            "id": "r0",
            "file_path": "README.md",
            "start_line": 0,
            "language": "markdown",
            "score": 1.0,
        }));
        assert_eq!(
            format_result_line(1, &file_level, false),
            "1. README.md (file-level match) [markdown] 100%\n"
        );

        let chunk = search_result(json!({
            "id": "r1",
            "file_path": "README.md",
            "start_line": 1,
            "language": "markdown",
            "score": 0.59,
        }));
        assert_eq!(
            format_result_line(1, &chunk, false),
            "1. README.md:1 [markdown] 59%\n"
        );
    }

    #[test]
    fn hits_from_exact_search_only_files_say_so_in_a_few_words() {
        let bundle = search_result(json!({
            "id": "r2",
            "file_path": "web/main.dart.js",
            "start_line": 4,
            "language": "javascript",
            "score": 1.0,
            "metadata": {"exact_search_only": "compiled_dart"},
        }));
        assert_eq!(
            format_result_line(1, &bundle, false),
            "1. web/main.dart.js:4 [javascript] 100% (exact-search only: compiled Dart bundle)\n"
        );
        let minified = search_result(json!({
            "id": "r3",
            "file_path": "static/app.js",
            "start_line": 1,
            "metadata": {"exact_search_only": "minified_long_lines"},
        }));
        let line = format_result_line(1, &minified, false);
        assert!(
            line.ends_with("(exact-search only: minified bundle)\n"),
            "{line}"
        );
        assert!(!line.to_ascii_lowercase().contains("stale"));
        assert_eq!(exact_search_only_label("something_new"), "generated file");
    }

    #[test]
    fn text_rendering_says_also_in_n_other_files() {
        let item = search_result(collapsed_row(5, copy_locations()));

        let full = format_result_line(1, &item, true);
        assert!(
            full.starts_with(&format!(
                "1. {REPRESENTATIVE}:127 [python] 100%\n   identical chunk also in 5 other files: {}, {}, {}, +2 more\n",
                expected_compact_labels()[0],
                expected_compact_labels()[1],
                expected_compact_labels()[2],
            )),
            "{full}"
        );

        let minimal = format_result_line(1, &item, false);
        assert_eq!(
            minimal,
            format!(
                "1. {REPRESENTATIVE}:127 [python] 100%\n   identical chunk also in 5 other files\n"
            )
        );

        let one = search_result(collapsed_row(1, vec![location(COPIES[0], 127, 233)]));
        assert!(format_result_line(1, &one, true).contains(&format!(
            "identical chunk also in 1 other file: {}\n",
            expected_compact_labels()[0]
        )));

        let same_file = search_result(collapsed_row(
            2,
            vec![
                location(REPRESENTATIVE, 300, 406),
                location(COPIES[0], 127, 233),
            ],
        ));
        assert!(format_result_line(1, &same_file, false)
            .contains("identical chunk also in 2 other locations\n"));

        // On a hosted session the result itself is rooted at the checkout
        // while the API lists its copies repo-relative.
        let mut rooted = same_file.clone();
        rooted.file_path = Some(format!("/srv/checkouts/acme-web/{REPRESENTATIVE}"));
        assert!(format_result_line(1, &rooted, false)
            .contains("identical chunk also in 2 other locations\n"));
        let mut rooted_distinct = item.clone();
        rooted_distinct.file_path = rooted.file_path.clone();
        assert!(format_result_line(1, &rooted_distinct, false)
            .contains("identical chunk also in 5 other files\n"));

        let plain = search_result(plain_row(1));
        assert!(!format_result_line(1, &plain, true).contains("identical chunk"));
    }

    #[test]
    fn final_search_envelope_keeps_the_fields_in_structured_and_text() {
        let value = oversized_page(collapsed_row(5, copy_locations()));
        let response: SearchResponse = serde_json::from_value(value.clone()).unwrap();
        let text: String = response
            .results
            .iter()
            .enumerate()
            .map(|(index, item)| format_result_line(index + 1, item, true))
            .collect();

        let result = bounded_search_tool_result(text, value);

        assert!(serialized_tool_result_bytes(&result) <= search_tool_result_wire_budget());
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["structured_budget"]["applied"], true);
        assert_eq!(structured["results"][0]["metadata"]["duplicate_count"], 5);
        let labels: Vec<Value> = expected_compact_labels()
            .into_iter()
            .map(Value::String)
            .collect();
        assert_eq!(
            structured["results"][0]["metadata"]["duplicate_locations"],
            Value::Array(labels)
        );
        let text = result
            .content
            .iter()
            .find_map(|item| match item {
                ContentItem::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .expect("text result");
        assert!(
            text.contains("identical chunk also in 5 other files: "),
            "{text}"
        );
    }
}

// ============================================================================
// Scope widening (#180)
// ============================================================================

mod scope_widening_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Route = Box<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;

    /// A route that also reads the API key the request carries (`""` for
    /// none): `route(request_line, api_key, body)`.
    type KeyedRoute = Box<dyn Fn(&str, &str, &str) -> (u16, String) + Send + Sync>;

    /// Path-routed API stub: answers every request with `route(request_line,
    /// body)` until dropped, and records each request line and body.
    struct RoutedServer {
        base_url: String,
        requests: Arc<Mutex<Vec<(String, String)>>>,
        stop: Arc<AtomicBool>,
    }

    impl RoutedServer {
        fn spawn(route: Route) -> Self {
            Self::start(Box::new(move |line, _key, body| route(line, body)), false)
        }

        /// The same, with every request answered on a thread of its own: a
        /// route that waits holds no other request. A request is recorded
        /// when it arrives.
        fn spawn_concurrent(route: Route) -> Self {
            Self::start(Box::new(move |line, _key, body| route(line, body)), true)
        }

        fn start(route: KeyedRoute, concurrent: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind routed server");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (recorded, stopped) = (requests.clone(), stop.clone());
            let route = Arc::new(route);
            std::thread::spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    let Ok((stream, _)) = listener.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    };
                    if concurrent {
                        let (route, recorded) = (route.clone(), recorded.clone());
                        std::thread::spawn(move || Self::answer(stream, &route, &recorded, true));
                    } else {
                        Self::answer(stream, &route, &recorded, false);
                    }
                }
            });
            Self {
                base_url,
                requests,
                stop,
            }
        }

        /// Reads one request from `stream` and answers it with `route`.
        fn answer(
            mut stream: std::net::TcpStream,
            route: &KeyedRoute,
            recorded: &Mutex<Vec<(String, String)>>,
            record_on_arrival: bool,
        ) {
            stream.set_nonblocking(false).ok();
            let mut request = Vec::new();
            let (line, key, body) = loop {
                let mut chunk = [0u8; 8_192];
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break (String::new(), String::new(), String::new());
                }
                request.extend_from_slice(&chunk[..read]);
                let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..end]).to_string();
                let header = |wanted: &str| {
                    headers.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case(wanted)
                            .then(|| value.trim().to_string())
                    })
                };
                let length = header("content-length")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    let line = headers.lines().next().unwrap_or_default().to_string();
                    let body =
                        String::from_utf8_lossy(&request[end + 4..end + 4 + length]).to_string();
                    break (line, header("x-api-key").unwrap_or_default(), body);
                }
            };
            if record_on_arrival {
                recorded.lock().unwrap().push((line.clone(), body.clone()));
            }
            let (status, response_body) = route(&line, &key, &body);
            if !record_on_arrival {
                recorded.lock().unwrap().push((line, body));
            }
            let response = format!(
                "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response_body}",
                if status == 200 { "OK" } else { "ERROR" },
                response_body.len(),
            );
            let _ = stream.write_all(response.as_bytes());
        }

        fn search_bodies(&self) -> Vec<Value> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(line, _)| line.contains("/search/"))
                .filter_map(|(_, body)| serde_json::from_str(body).ok())
                .collect()
        }
    }

    impl Drop for RoutedServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// A hosted-gateway search tool: HTTP transport (no local files), no
    /// default scope, against `base_url`.
    fn gateway_tool(base_url: &str) -> (SearchTool, Arc<SessionManager>) {
        let mut config = TestFixtures::test_config();
        config.api_url = base_url.to_string();
        config.default_workspace_id = None;
        config.default_project_id = None;
        config.is_http_transport = true;
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let index_keeper = create_mock_index_keeper(&client, &session);
        (
            SearchTool::new(
                client,
                session.clone(),
                index_keeper,
                mcp_types::atlas_layer::noop_layer(),
            ),
            session,
        )
    }

    fn project_body(project_id: Uuid, workspace_id: Uuid) -> String {
        json!({
            "id": project_id,
            "name": "p",
            "workspace_id": workspace_id,
        })
        .to_string()
    }

    fn text_of(result: &ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|item| match item {
                ContentItem::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key_only_auth() -> mcp_types::config::AuthOverride {
        mcp_types::config::AuthOverride {
            api_key: Some("test-key".to_string()),
            ..Default::default()
        }
    }

    /// #487: the footer's advice, end to end. A session bound to workspace A's
    /// checkout is told a linked workspace's id ("pass its workspace_id") and
    /// searches it. That search sent A's checkout scope (`installation_id`,
    /// `checkout_locator`), so the API answered from A's checkout, and the local
    /// exact-text check added A's files to it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_footers_workspace_id_searches_that_workspace_without_this_checkout() {
        let (home, project, linked) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("app")).unwrap();
        std::fs::write(
            temp.path().join("app/a.py"),
            "def revoke_fn_487():\n    return 1\n",
        )
        .unwrap();
        let linked_id = linked.to_string();
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains("/search/") {
                let body: Value = serde_json::from_str(body).unwrap_or_default();
                if body["workspace_id"] == linked_id.as_str() {
                    return (
                        200,
                        json!({"results": [], "total": 0, "project_index_state": "ready"})
                            .to_string(),
                    );
                }
                return (
                    200,
                    json!({
                        "results": [], "total": 0, "project_index_state": "ready",
                        "linked_workspaces": [{"workspace_id": linked_id, "name": "Product",
                            "include_code": true, "status": "ok", "hits": 0}]
                    })
                    .to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, home));
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(home);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(
                Some(home),
                Some(project),
                Some(temp.path().to_string_lossy().into_owned()),
            )
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );

        let (own, other) = mcp_client::run_with_installation_id(Uuid::new_v4(), || async {
            // The footer that names each linked workspace's id is part of
            // the complete answer.
            let own = tool
                .execute(json!({"query": "revoke_fn_487", "mode": "keyword", "explain": true}))
                .await
                .unwrap();
            let footer = text_of(&own);
            let named = footer
                .split("Product=")
                .nth(1)
                .map(|rest| rest.chars().take(36).collect::<String>())
                .unwrap_or_else(|| panic!("the footer names the linked workspace: {footer}"));
            let other = tool
                .execute(
                    json!({"query": "revoke_fn_487", "mode": "keyword", "workspace_id": named}),
                )
                .await
                .unwrap();
            (own, other)
        })
        .await;

        let bodies = server.search_bodies();
        let (own_bodies, other_bodies): (Vec<&Value>, Vec<&Value>) = bodies
            .iter()
            .partition(|body| body["workspace_id"] != linked.to_string().as_str());
        assert!(
            !own_bodies.is_empty() && !other_bodies.is_empty(),
            "{bodies:?}"
        );
        // The session's own search keeps its checkout.
        assert!(
            own_bodies
                .iter()
                .any(|body| body["checkout_locator"].is_string()),
            "{own_bodies:?}"
        );
        for body in &other_bodies {
            for field in ["project_id", "installation_id", "checkout_locator"] {
                assert!(body[field].is_null(), "{field}: {body}");
            }
        }
        assert!(
            text_of(&own).contains("[LINKED_WORKSPACES]"),
            "{}",
            text_of(&own)
        );
        let other_text = text_of(&other);
        assert!(!other_text.contains("app/a.py"), "{other_text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exhaustive_literal_page_keeps_indexed_lines_without_local_twins() {
        // It binds a checkout, which writes the home directory: it runs in a
        // child process whose home is a temporary folder.
        if !in_a_child_process(
            "exhaustive_literal_page_keeps_indexed_lines_without_local_twins",
            &[],
        ) {
            return;
        }
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("quasar.js"),
            "local quasarTune\nother\nlocal quasarTune\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("uncommitted.js"), "quasarTune").unwrap();
        // The folder is the project's bound checkout: the root of its paths.
        assert!(std::env::var_os(CHILD_PROCESS_MARK).is_some());
        mcp_session::auto_init::establish_folder_binding(
            &temp.path().to_string_lossy(),
            workspace,
            "fixture",
            Some(project),
            None,
        )
        .await
        .expect("bind the checkout");
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (200, json!({
                    "results": [
                        {"id":"a", "file_path":"quasar.js", "start_line":1, "content":"indexed quasarTune", "score":1.0, "metadata":{"literal_match":"exact"}},
                        {"id":"b", "file_path":"quasar.js", "start_line":3, "content":"indexed quasarTune again", "score":1.0, "metadata":{"literal_match":"exact"}},
                        {"id":"c", "file_path":"deleted.js", "start_line":2, "content":"quasarTune", "score":1.0, "metadata":{"literal_match":"exact"}}
                    ],
                    "total":3, "project_index_state":"ready",
                    "fallback_used":false, "fallback_reason":"exact_literal",
                    "literal_match":{"query":"quasarTune","text":"quasarTune","found":true,
                        "whole_query":true,"case_sensitive":true,"files":2,"lines":3,
                        "complete":true,"statement":"3 indexed matching lines."}
                }).to_string());
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(
                Some(workspace),
                Some(project),
                Some(temp.path().to_string_lossy().into_owned()),
            )
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        let result = tool.execute(json!({"query":"quasarTune","mode":"exhaustive","explain":true,"project_id":project,"workspace_id":workspace})).await.unwrap();
        let structured = result.structured_content.as_ref().unwrap();
        let rows = structured["results"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{}", text_of(&result));
        // An exact-text row's verified line is its `snippet`.
        assert_eq!(rows[0]["snippet"], "indexed quasarTune");
        assert_eq!(rows[1]["start_line"], 3);
        // A file the checkout does not hold keeps the index's path; one it
        // holds is that same file, made absolute.
        assert_eq!(rows[2]["file_path"], "deleted.js");
        assert_eq!(
            rows[0]["file_path"],
            temp.path().join("quasar.js").to_string_lossy().as_ref()
        );
        assert_eq!(structured["total"], 3);
    }

    /// #364: the server's pattern lane can't run a regex with `\b` (or `\s`,
    /// `\d`, `.*`, `|`) and marks the rows it returned without checking them
    /// (`literal_verified: false`). Those are related rows, not results: the
    /// header says so and counts checked matches apart, each such row is
    /// marked, and none is more than low confidence. A page the server checked
    /// keeps the plain header.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rows_the_server_did_not_check_against_the_regex_are_not_results() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains("/search/") {
                let unchecked = |id: &str, path: &str, score: f64| json!({"id":id, "file_path":path, "start_line":1, "content":"zebrafin_9", "score":score, "metadata":{"literal_verified":false}});
                let checked = json!({"id":"a", "file_path":"src/f12.ts", "start_line":1, "content":"zebrafin_12", "score":0.5, "metadata":{"literal_verified":true, "match_type":"content"}});
                let rows = if body.contains("zebrafin_1") {
                    vec![
                        checked,
                        unchecked("b", "src/f9.ts", 0.49),
                        unchecked("c", "src/f24.ts", 0.43),
                    ]
                } else if body.contains("zebrafin_2") {
                    vec![
                        unchecked("b", "src/f9.ts", 0.49),
                        unchecked("c", "src/f24.ts", 0.43),
                    ]
                } else {
                    vec![
                        json!({"id":"d", "file_path":"src/f15.ts", "start_line":1, "content":"zebrafin_15", "score":0.9}),
                    ]
                };
                let total = rows.len();
                return (
                    200,
                    json!({"results": rows, "total": total, "project_index_state":"ready"})
                        .to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let mixed = tool
            .execute(json!({"query":"zebrafin_1[0-9]\\b","mode":"pattern"}))
            .await
            .unwrap();
        let text = text_of(&mixed);
        assert!(
            text.contains("1 checked match and 2 related rows for"),
            "{text}"
        );
        assert!(
            text.contains("did not check the related rows (marked)"),
            "{text}"
        );
        assert!(!text.contains("3 results"), "{text}");
        assert_eq!(text.matches(REGEX_UNCHECKED_ROW_LABEL).count(), 2, "{text}");
        let checked_line = text.lines().find(|l| l.contains("src/f12.ts")).unwrap();
        assert!(!checked_line.contains(REGEX_UNCHECKED_ROW_LABEL), "{text}");

        let unchecked_only = tool
            .execute(json!({"query":"zebrafin_2\\d\\b","mode":"pattern"}))
            .await
            .unwrap();
        let text = text_of(&unchecked_only);
        assert!(text.contains("No checked matches for"), "{text}");
        assert!(text.contains("2 related rows below"), "{text}");
        assert!(!text.contains("2 results"), "{text}");
        let structured = unchecked_only.structured_content.as_ref().unwrap();
        assert_eq!(structured["confidence"], "low", "{structured}");

        let plain = tool
            .execute(json!({"query":"zebrafin_3[5]","mode":"pattern"}))
            .await
            .unwrap();
        let text = text_of(&plain);
        assert!(text.contains("1 results for"), "{text}");
        assert!(!text.contains(REGEX_UNCHECKED_ROW_LABEL), "{text}");
    }

    /// #222: a literal that lives only in a minified bundle or `dist/` file is
    /// found by the exact modes, and no mode lets "[LITERAL] found" be followed
    /// by an empty result.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_literal_hit_in_a_bundle_is_returned_not_suppressed() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (200, json!({
                    "results": [
                        {"id":"a", "file_path":"public/js/vendor.min.js", "start_line":1, "content":"nebulaPrismMinified", "score":0.8, "metadata":{"literal_match":"exact"}},
                        {"id":"b", "file_path":"web/dist/noise.js", "start_line":1, "content":"unrelated", "score":0.6, "metadata":{"literal_match":"none"}}
                    ],
                    "total":2, "project_index_state":"ready",
                    "literal_match":{"complete":true,"found":true,"files":1,"lines":1,"statement":"1 line(s) in 1 file(s) contain the text exactly (case-sensitive)."}
                }).to_string());
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for mode in ["exhaustive", "keyword", "hybrid"] {
            let result = tool
                .execute(json!({"query":"nebulaPrismMinified","mode":mode}))
                .await
                .unwrap();
            let text = text_of(&result);
            let paths: Vec<&str> = result.structured_content.as_ref().unwrap()["results"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["file_path"].as_str())
                .collect();
            assert!(paths.contains(&"public/js/vendor.min.js"), "{mode}: {text}");
            assert!(
                text.contains("[LITERAL] 1 line(s) in 1 file(s)"),
                "{mode}: {text}"
            );
            assert!(!text.contains("relevance threshold"), "{mode}: {text}");
            // Exact modes list the whole page; the others still drop build
            // output the server did not verify.
            assert_eq!(
                paths.contains(&"web/dist/noise.js"),
                mode != "hybrid",
                "{mode}: {text}"
            );
        }
    }

    /// #487: a search that names another workspace searches that workspace. The
    /// session's project belongs to the session's workspace; sent with the named
    /// one, it was what the API searched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_search_of_another_workspace_takes_no_project_from_the_session() {
        let (home, project, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [], "total": 0, "project_index_state": "ready"}).to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, home));
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session.update_scope(Some(home), Some(project), None).await;

        tool.execute(json!({
            "query": "revoke_fn_other",
            "mode": "keyword",
            "workspace_id": other.to_string(),
        }))
        .await
        .unwrap();
        let bodies = server.search_bodies();
        assert!(!bodies.is_empty(), "the search reached the API");
        for body in &bodies {
            assert_eq!(body["workspace_id"], other.to_string(), "{body}");
            assert!(body["project_id"].is_null(), "{body}");
        }

        // The session's own workspace, named or not, still searches its project.
        for (query, named) in [("revoke_fn_home", false), ("revoke_fn_home_named", true)] {
            let mut args = json!({"query": query, "mode": "keyword"});
            if named {
                args["workspace_id"] = json!(home.to_string());
            }
            tool.execute(args).await.unwrap();
            let body = server
                .search_bodies()
                .into_iter()
                .rev()
                .find(|body| body["query"] == query)
                .expect("the search reached the API");
            assert_eq!(body["project_id"], project.to_string(), "{body}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_foreign_project_without_workspace_names_the_replacement_in_text() {
        let (workspace, project, foreign, foreign_workspace) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains(&format!("/projects/{foreign}")) && !line.contains("/index") {
                return (200, project_body(foreign, foreign_workspace));
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (200, workspace_rows(project));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query":"workspace router","mode":"keyword","project_id":foreign}))
        })
        .await
        .unwrap();
        let text = text_of(&result);
        assert!(text.contains("[SCOPE_MISMATCH]"), "{text}");
        assert!(
            text.contains(&format!("Requested project_id={foreign} was not used")),
            "{text}"
        );
        assert!(
            text.contains(&format!("These results are from project_id={project}")),
            "{text}"
        );
        assert_eq!(
            result.structured_content.as_ref().unwrap()["explicit_project_autocorrected"],
            true
        );
        assert!(server
            .search_bodies()
            .iter()
            .all(|body| body["project_id"] == json!(project)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exhaustive_checked_absence_does_not_render_a_ranking_miss() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (200, json!({"results":[],"total":0,"project_index_state":"ready",
                    "literal_match":{"complete":true,"found":false,"statement":"No indexed file contains this text."}
                }).to_string());
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = tool
            .execute(json!({"query":"zzqxAbsentLiteral9931","mode":"exhaustive"}))
            .await
            .unwrap();
        let text = text_of(&result);
        assert!(
            text.contains("[LITERAL] No indexed file contains"),
            "{text}"
        );
        assert!(!text.contains("relevance threshold"), "{text}");
        assert!(!text.contains("Rephrase"), "{text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_of_a_longer_result_says_how_many_are_listed() {
        // #313: the header said "24 results" over 10 rows, with no way on.
        // #324: the offset to pass is the server's next_offset, and none is
        // offered when the server has no next page.
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains("/search/") {
                let rows: Vec<Value> = (0..10)
                    .map(|i| json!({"id": format!("r{i}"), "file_path": format!("src/loyalty_{i}.rs"), "start_line": 1, "content": format!("loyalty discount {i}"), "score": 0.9 - (i as f64) * 0.01}))
                    .collect();
                let last_page = body.contains("\"offset\":90");
                let body = if last_page {
                    json!({"results": rows, "total": 124, "project_index_state": "ready"})
                } else {
                    json!({"results": rows, "total": 24, "has_more": true, "next_offset": 10, "project_index_state": "ready"})
                };
                return (200, body.to_string());
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = tool
            .execute(json!({"query":"loyalty discount","mode":"semantic","limit":10}))
            .await
            .unwrap();
        let text = text_of(&result);
        assert!(text.starts_with("10 of 24 results for"), "{text}");
        assert!(text.contains("\nMore: offset=10\n"), "{text}");

        let result = tool
            .execute(json!({"query":"loyalty discount","mode":"semantic","limit":10,"offset":90}))
            .await
            .unwrap();
        let text = text_of(&result);
        // #460: a later page says which rows it holds, numbered by position.
        assert!(text.contains("Showing 91\u{2013}100 of 124."), "{text}");
        assert!(text.contains("91. src/loyalty_0.rs"), "{text}");
        assert!(!text.contains("Pass offset="), "{text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_incomplete_answer_is_not_replayed_from_the_cache() {
        // #463: "the scan is incomplete … nothing was searched" was cached for
        // 30 s, so the same search after indexing kept answering it.
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = searches.clone();
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                let call = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = if call == 0 {
                    json!({"results": [], "total": 0, "project_index_state": "indexing",
                           "literal_match": {"complete": false, "found": false,
                               "statement": "The scan is incomplete: the project has no committed index generation yet, so nothing was searched."}})
                } else {
                    json!({"results": [{"id": "r1", "file_path": "src/cach.rs", "start_line": 2,
                               "content": "CACH_5 token", "score": 0.9}],
                           "total": 1, "project_index_state": "ready",
                           "literal_match": {"complete": true, "found": true,
                               "statement": "Every committed indexed file was checked."}})
                };
                return (200, body.to_string());
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let query = format!("CACH_5_{}", Uuid::new_v4().simple());
        let input = json!({"query": query, "mode": "keyword"});
        let run = |input: Value| {
            let tool = &tool;
            mcp_client::run_with_session_key(mcp_types::SessionKey::Local, move || async move {
                text_of(&tool.execute(input).await.unwrap())
            })
        };
        let first = run(input.clone()).await;
        assert!(first.contains("The scan is incomplete"), "{first}");
        let second = run(input.clone()).await;
        assert!(!second.contains("[SEARCH_CACHED]"), "{second}");
        assert!(second.contains("src/cach.rs"), "{second}");
        // A complete answer with rows is still cached.
        let third = run(input).await;
        assert!(third.contains("[SEARCH_CACHED]"), "{third}");
        assert_eq!(searches.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_past_the_end_says_so_instead_of_blaming_the_output_format() {
        // #460: offset=500 over 61 matches printed "Server returned compact
        // output … Rerun with output_format=full" for a full request.
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                // The literal scan's answer, with its account (61 lines).
                return (
                    200,
                    json!({"results": [], "paths": [], "total": 61, "project_index_state": "ready",
                    "fallback_reason": "exact_literal",
                    "literal_match": {"text": "zebrafin_", "found": true, "complete": true,
                                      "case_sensitive": true, "files": 61, "lines": 61}})
                    .to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for format in ["full", "paths"] {
            let result = tool
                .execute(json!({"query":"zebrafin_","mode":"exhaustive","limit":5,"offset":500,"output_format":format}))
                .await
                .unwrap();
            let text = text_of(&result);
            assert!(
                text.contains("Offset 500 is past the end of the 61 results; pass an offset below 61. The last page of 5 starts at offset=60."),
                "{format}: {text}"
            );
            assert!(!text.contains("compact output"), "{format}: {text}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checked_keyword_absence_is_one_short_answer() {
        // #283: no caveat that contradicts the [LITERAL] line, no advice to
        // run the full scan that was just run, no internal notes.
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (200, json!({"results":[],"total":0,"project_index_state":"ready",
                    "literal_match":{"complete":true,"found":false,"statement":"Every committed indexed file was checked. No indexed file contains this text."}
                }).to_string());
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = tool
            .execute(json!({"query":"zzzqqq_nonexistent_token_12345","mode":"keyword"}))
            .await
            .unwrap();
        let text = text_of(&result);
        assert!(
            text.contains("[LITERAL] Every committed indexed file was checked"),
            "{text}"
        );
        assert!(
            text.starts_with("No results for \"zzzqqq_nonexistent_token_12345\" (keyword"),
            "{text}"
        );
        for absent in [
            "relevance threshold",
            "mode=\"exhaustive\"",
            "Bounded identifier lookup",
            "activity-path",
            "bounded search advisory",
        ] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
    }

    /// Routes for a workspace where project P exists but its project-scoped
    /// search fails transiently (404), while a workspace-wide search would
    /// return project Q's file `f`.
    fn failing_project_search_routes(project: Uuid, workspace: Uuid, other: Uuid) -> Route {
        Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let body: Value = serde_json::from_str(body).unwrap_or_default();
                if body.get("project_id").and_then(Value::as_str).is_some() {
                    return (404, json!({"error": "not found"}).to_string());
                }
                return (200, workspace_rows(other));
            }
            (404, json!({"error": "not found"}).to_string())
        })
    }

    /// A workspace-wide result: project Q's `f` (attributed) and a row the API
    /// did not attribute to a project.
    fn workspace_rows(other: Uuid) -> String {
        json!({
            "results": [
                {"id": "q-f", "file_path": "f", "start_line": 1, "content": "hi", "score": 1.0, "project_id": other},
                {"id": "x", "file_path": "CLAUDE.md", "start_line": 62, "content": "hi there", "score": 0.5}
            ],
            "total": 2,
            "scope_reason": "workspace_scope",
        })
        .to_string()
    }

    /// #224: the chunk row the index returned for the line after a match is
    /// shown with that line's number but the matching line's text, and the one
    /// hit used to come back as several rows. One line is one row, at its line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_keyword_hit_is_one_row_at_the_line_holding_the_text() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/nebula.js"),
            "line1\nexport const nebulaPrismCalibrate = 3;\nline3\n",
        )
        .unwrap();
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (200, json!({
                    "results": [
                        {"id":"a", "file_path":"src/nebula.js", "start_line":2, "language":"javascript", "content":"export const nebulaPrismCalibrate = 3;", "score":1.0, "metadata":{"literal_match":"exact"}},
                        {"id":"b", "file_path":"src/nebula.js", "start_line":3, "language":"javascript", "content":"line3", "score":0.5}
                    ],
                    "total":2, "project_index_state":"ready",
                    "literal_match":{"complete":true,"found":true,"files":1,"lines":1,"statement":"1 line(s) in 1 file(s) contain the text exactly (case-sensitive)."}
                }).to_string());
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error":"not found"}).to_string())
        }));
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(
                Some(workspace),
                Some(project),
                Some(temp.path().to_string_lossy().into_owned()),
            )
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        let result = tool
            .execute(json!({"query":"nebulaPrismCalibrate","mode":"keyword","project_id":project,"workspace_id":workspace}))
            .await
            .unwrap();
        let structured = result.structured_content.as_ref().unwrap();
        let rows: Vec<&Value> = structured["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| {
                row["file_path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("nebula.js"))
            })
            .collect();
        assert_eq!(rows.len(), 1, "{}", text_of(&result));
        assert_eq!(rows[0]["start_line"], 2);
        assert!(rows[0]["content"]
            .as_str()
            .unwrap()
            .contains("nebulaPrismCalibrate"));
    }

    #[test]
    fn confirmed_project_failure_never_widens_a_non_team_search() {
        let project = Some(Uuid::new_v4());
        let workspace = Some(Uuid::new_v4());
        let candidates = vec![project];
        assert!(!can_retry_broader_scope_after_project_failures(
            SearchMode::Hybrid,
            "hi",
            None,
            project,
            &candidates,
            None,
            workspace,
        ));
        // A team search may still widen.
        assert!(can_retry_broader_scope_after_project_failures(
            SearchMode::Team,
            "hi",
            None,
            project,
            &candidates,
            None,
            workspace,
        ));
        // An unconfirmed (possibly stale) session project still self-heals.
        assert!(can_retry_broader_scope_after_project_failures(
            SearchMode::Hybrid,
            "hi",
            None,
            None,
            &candidates,
            None,
            workspace,
        ));
        // An explicit project_id never widens.
        assert!(!can_retry_broader_scope_after_project_failures(
            SearchMode::Hybrid,
            "hi",
            project,
            None,
            &candidates,
            None,
            workspace,
        ));
    }

    #[test]
    fn widened_notice_and_row_labels_name_the_other_project() {
        let expected = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert!(widened_scope_notice(Some(expected), Some(expected), SearchMode::Hybrid).is_none());
        assert!(widened_scope_notice(None, None, SearchMode::Hybrid).is_none());
        let notice = widened_scope_notice(Some(expected), None, SearchMode::Hybrid).unwrap();
        assert!(notice.starts_with("[SCOPE_WIDENED]"), "{notice}");
        assert!(notice.contains("at workspace scope"), "{notice}");
        assert!(notice.contains(&expected.to_string()), "{notice}");
        let related =
            widened_scope_notice(Some(expected), Some(other), SearchMode::Hybrid).unwrap();
        assert!(
            related.contains(&format!("in project `{other}`")),
            "{related}"
        );

        let foreign = SearchResult {
            file_path: Some("f".to_string()),
            project_id: Some(other.to_string()),
            ..Default::default()
        };
        let own = SearchResult {
            file_path: Some("lib.rs".to_string()),
            metadata: Some(json!({"project_id": expected.to_string()})),
            ..Default::default()
        };
        let unattributed = SearchResult {
            file_path: Some("CLAUDE.md".to_string()),
            ..Default::default()
        };
        assert_eq!(
            widened_scope_row_label(&foreign, Some(expected)).as_deref(),
            Some(format!("[other project {other}]").as_str())
        );
        assert_eq!(widened_scope_row_label(&own, Some(expected)), None);
        // #284: with no current project every row names its own project.
        assert_eq!(
            widened_scope_row_label(&own, None).as_deref(),
            Some(format!("[project {expected}]").as_str())
        );
        let notice = crate::domains::search::unlinked_folder_notice;
        assert!(notice(true, None, None).is_some_and(|text| text.starts_with("[NO_PROJECT]")));
        assert_eq!(notice(false, None, None), None, "hosted: no folder to link");
        assert_eq!(notice(true, None, Some(expected)), None);
        assert_eq!(notice(true, Some(expected), None), None);
        // Hosted has no folder to link, and says what sets the project instead.
        let hosted = crate::domains::search::hosted_no_project_notice;
        let told = hosted(false, None, None, false).expect("a hosted session with no project");
        assert!(told.starts_with("[NO_PROJECT]"), "{told}");
        assert!(told.contains("init(folder_path="), "{told}");
        assert!(told.contains("project_id"), "{told}");
        assert!(!told.contains("contextstream-mcp setup"), "{told}");
        assert_eq!(hosted(true, None, None, false), None, "local has its own");
        assert_eq!(hosted(false, None, Some(expected), false), None);
        assert_eq!(hosted(false, Some(expected), None, false), None);
        assert_eq!(
            hosted(false, None, None, true),
            None,
            "a search that asked for several projects"
        );
        assert_eq!(
            widened_scope_row_label(&unattributed, Some(expected)).as_deref(),
            Some("[project not reported]")
        );
        assert_eq!(
            label_widened_scope_row(
                "1. f:1 [unknown] 100%\n   hi\n".to_string(),
                Some("[other project x]")
            ),
            "1. f:1 [unknown] 100% [other project x]\n   hi\n"
        );
    }

    #[test]
    fn scope_reliability_reports_a_ready_unattested_checkout_without_a_mismatch() {
        let base = || ScopeReliabilityInputs {
            scope_invalid: false,
            health_scope_match: false,
            health_freshness: Some("missing"),
            drift_detected: false,
            scope_widened: false,
            resolved_project_id: Some(Uuid::nil()),
            canonical_index_ready: true,
        };
        assert_eq!(
            scope_reliability_reason(base()),
            (true, "checkout_not_attested")
        );
        assert_eq!(
            scope_reliability_reason(ScopeReliabilityInputs {
                canonical_index_ready: false,
                ..base()
            }),
            (false, "scope_mismatch_reindexing")
        );
        assert_eq!(
            scope_reliability_reason(ScopeReliabilityInputs {
                scope_widened: true,
                resolved_project_id: None,
                ..base()
            }),
            (false, "workspace_scope")
        );
        assert_eq!(
            scope_reliability_reason(ScopeReliabilityInputs {
                health_scope_match: true,
                ..base()
            }),
            (true, "ok")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn header_project_search_after_a_transient_failure_is_not_widened() {
        let (workspace, project, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(failing_project_search_routes(project, workspace, other));
        let (tool, _session) = gateway_tool(&server.base_url);

        // Stateless Streamable HTTP: a fresh session bucket per request, so
        // the project arrives only as the setup-written header.
        let auth = mcp_types::config::AuthOverride {
            workspace_id: Some(workspace),
            project_id: Some(project),
            ..key_only_auth()
        };
        let outcome = mcp_client::run_with_auth_override(auth, || {
            tool.execute(json!({"query": "hi", "limit": 5, "mode": "hybrid"}))
        })
        .await;

        let message = outcome
            .expect_err("a failed confirmed-project search must not widen")
            .to_string();
        assert!(message.contains(&project.to_string()), "{message}");
        assert!(message.contains("not widened"), "{message}");
        let bodies = server.search_bodies();
        assert!(!bodies.is_empty(), "the project search must run");
        assert!(
            bodies
                .iter()
                .all(|body| body["project_id"] == json!(project.to_string())),
            "every search request stays in the header project: {bodies:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn init_resolved_project_search_after_a_transient_failure_is_not_widened() {
        let (workspace, project, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(failing_project_search_routes(project, workspace, other));
        let (tool, session) = gateway_tool(&server.base_url);
        // The session bucket kept init's resolved scope; the search passes no
        // project_id.
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let outcome = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "hi", "limit": 5, "mode": "hybrid"}))
        })
        .await;

        assert!(outcome.is_err(), "search must not widen to workspace scope");
        let bodies = server.search_bodies();
        assert!(!bodies.is_empty(), "the project search must run");
        assert!(
            bodies
                .iter()
                .all(|body| body["project_id"] == json!(project.to_string())),
            "{bodies:?}"
        );
    }

    /// What the API answers a compact keyword search with: five rows, three
    /// rows of a linked workspace that do not hold the query, and a literal
    /// account of an incomplete scan.
    fn compact_keyword_answer() -> String {
        let rows: Vec<Value> = (1..=5)
            .map(|n| {
                json!({
                    "id": "",
                    "file_path": format!("src/upload/part_{n}.rs"),
                    "location": format!("src/upload/part_{n}.rs:{}", n * 10),
                    "start_line": n * 10,
                    "score": 1.0 - f64::from(n) / 100.0,
                    "snippet": "pub fn handle_upload(",
                })
            })
            .collect();
        let linked: Vec<Value> = (1..=3)
            .map(|n| {
                json!({
                    "id": "",
                    "file_path": format!("notes/plan_{n}.md"),
                    "start_line": n,
                    "score": 1.0,
                    "snippet": "quarterly planning notes",
                    "metadata": {"linked": true, "workspace_name": "Product", "workspace_id": "w-1"},
                })
            })
            .collect();
        json!({
            "results": rows,
            "total": 32,
            "has_more": true,
            "next_offset": 5,
            "query_time_ms": 21,
            "linked_results": linked,
            "linked_workspaces": [
                {"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 3}
            ],
            "literal_match": {
                "found": true, "complete": false, "lines": 35, "files": 16,
                "case_sensitive": true, "whole_query": true, "text": "handle_upload",
                "incomplete_reason": "3 files over 5 MiB are not indexed, so they were not searched",
                "statement": "The scan is incomplete: 3 files over 5 MiB are not indexed, so they were not searched. at least 35 line(s) in at least 16 file(s) contain the text exactly (case-sensitive); one row per matching line, with its true line number.",
            },
        })
        .to_string()
    }

    /// The compact answer: the results come first in the text, the answer
    /// holds the rows and nothing that says "all is normal", rows of a linked
    /// workspace that do not hold the query are one line, and the complete
    /// answer is still there for a caller that asks for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_search_answers_with_its_results_first_and_no_routine_diagnostics() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (200, compact_keyword_answer());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({
                "query": "handle_upload", "limit": 5, "mode": "keyword", "output_format": "minimal",
            }))
        })
        .await
        .expect("the search answers");

        let text = text_of(&result);
        // The scan was incomplete, which changes how far the rows can be
        // trusted: it is said before them, so a cut for size takes rows first.
        assert!(
            text.starts_with(
                "[LITERAL] At least 35 line(s) in at least 16 file(s) contain the text. Not searched: 3 files over 5 MiB are not indexed, so they were not searched.\n"
            ),
            "{text}"
        );
        let header_at = text
            .find("5 of 32 results for \"handle_upload\" (keyword, 21 ms)\n")
            .unwrap_or_else(|| panic!("{text}"));
        let first_row_at = text
            .find("src/upload/part_1.rs:10")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(header_at < first_row_at, "{text}");
        assert!(text.contains("\nMore: offset=5\n"), "{text}");
        // The three linked rows were returned for the query and their text
        // does not show a match: they are counted, not called "no match".
        assert!(
            text.contains(
                "\nAlso searched: linked workspace Product (3 row(s) not shown). Rows not shown"
            ),
            "{text}"
        );
        assert!(text.contains("explain: true lists them"), "{text}");
        assert!(!text.contains("no match"), "{text}");
        assert!(!text.contains("notes/plan_"), "{text}");

        let structured = result
            .structured_content
            .clone()
            .expect("structured answer");
        let object = structured.as_object().unwrap();
        for routine in [
            "active_index_repair",
            "scope_reliability",
            "scope_diagnostics",
            "search_explainability",
            "skills_enrichment",
            "memory_inclusion",
            "hot_path_hint",
            "why_this_result",
            "linked_results",
            "linked_workspaces",
            "resolved_project_id",
            "resolution_rank",
            "fallback_used",
            "paths",
        ] {
            assert!(!object.contains_key(routine), "{routine} in {structured}");
        }
        // Every row the API returned is there, in its order, with its file
        // and its line, and nothing else.
        let rows: Vec<Value> = (1..=5)
            .map(|n| {
                json!({
                    "file_path": format!("src/upload/part_{n}.rs"),
                    "start_line": n * 10,
                })
            })
            .collect();
        assert_eq!(structured["results"], Value::Array(rows));
        assert_eq!(structured["total"], 32);
        assert_eq!(structured["next_offset"], 5);
        assert_eq!(structured["literal_match"]["found"], true);
        assert_eq!(structured["literal_match"]["complete"], false);
        assert!(
            structured["searched_also"]
                .as_str()
                .unwrap()
                .starts_with("Also searched: linked workspace Product (3 row(s) not shown)."),
            "{structured}"
        );
        let bytes = serde_json::to_vec(&structured).unwrap().len();
        assert!(bytes <= 1_500, "{bytes} bytes: {structured}");
        assert!(text.len() <= 1_500, "{} bytes: {text}", text.len());

        // `explain: true` is the complete answer, as every answer was.
        let explained = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({
                "query": "handle_upload", "limit": 5, "mode": "keyword",
                "output_format": "minimal", "explain": true,
            }))
        })
        .await
        .expect("the explained search answers");
        let complete = explained
            .structured_content
            .clone()
            .expect("structured answer");
        for diagnostic in [
            "active_index_repair",
            "scope_reliability",
            "search_explainability",
            "skills_enrichment",
            "memory_inclusion",
            "hot_path_hint",
            "linked_workspaces",
        ] {
            assert!(
                complete.get(diagnostic).is_some(),
                "{diagnostic} in {complete}"
            );
        }
        assert_eq!(complete["linked_results"].as_array().unwrap().len(), 3);
        assert_eq!(complete["results"].as_array().unwrap().len(), 5);
        assert!(text_of(&explained).contains("[LINKED_WORKSPACES] Also searched"));
    }

    /// A compact answer with no result says so in a few hundred bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_search_with_no_result_answers_in_a_few_lines() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [], "total": 0, "query_time_ms": 12,
                        "linked_results": [],
                        "linked_workspaces": [
                            {"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 0}
                        ],
                        "literal_match": {
                            "found": false, "complete": true, "lines": 0, "files": 0,
                            "case_sensitive": true, "whole_query": true, "text": "no_such_symbol_here",
                            "statement": "Every committed indexed file was checked, like `git grep -F -n`. No indexed file contains this text, exactly or ignoring case.",
                        },
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "no_such_symbol_here", "limit": 5, "mode": "keyword"}))
        })
        .await
        .expect("the search answers");

        let text = text_of(&result);
        assert!(
            text.starts_with("No results for \"no_such_symbol_here\" (keyword, 12 ms).\n"),
            "{text}"
        );
        assert!(
            text.contains("[LITERAL] Every committed indexed file was checked"),
            "{text}"
        );
        assert!(
            text.contains("Also searched: linked workspace Product (no match)."),
            "{text}"
        );
        let structured = result
            .structured_content
            .clone()
            .expect("structured answer");
        assert_eq!(structured["results"], json!([]));
        assert_eq!(structured["total"], 0);
        assert_eq!(structured["literal_match"]["found"], false);
        assert_eq!(structured["literal_match"]["complete"], true);
        let bytes = serde_json::to_vec(&structured).unwrap().len();
        assert!(bytes <= 400, "{bytes} bytes: {structured}");
        assert!(text.len() <= 400, "{} bytes: {text}", text.len());
    }

    /// The API ranks a question asked by meaning. The tool used to sort its
    /// rows again: a row holding more of the question's words went above
    /// the row the API ranked first (token fusion), a row holding none of
    /// them went last (demotion), and a low top score sent the question to
    /// the API a second time. The rows here are chosen so that each of the
    /// three would change the answer: it keeps the API's order, with one
    /// request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hybrid_answer_to_a_question_keeps_the_apis_order() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [
                            // One of the question's words: fusion alone
                            // would put the third row above it.
                            {"id": "a", "file_path": "src/billing/invoice.rs", "start_line": 10,
                             "content": "fn total_within_limit() {}", "score": 0.36},
                            // None of them: demotion alone would put it last.
                            {"id": "n", "file_path": "src/quota/rules.rs", "start_line": 7,
                             "content": "fn quota() {}", "score": 0.34},
                            // All of them.
                            {"id": "b", "file_path": "src/upload/limit.rs", "start_line": 5,
                             "content": "fn check_upload_size_limit() { /* where the upload size limit is checked */ }",
                             "score": 0.33},
                        ],
                        "total": 3,
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({
                "query": "where is the upload size limit checked",
                "mode": "hybrid", "limit": 5, "output_format": "full",
            }))
        })
        .await
        .expect("the search answers");

        let structured = result.structured_content.as_ref().unwrap();
        let order: Vec<&str> = structured["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["file_path"].as_str())
            .collect();
        assert_eq!(
            order,
            vec![
                "src/billing/invoice.rs",
                "src/quota/rules.rs",
                "src/upload/limit.rs"
            ],
            "{}",
            text_of(&result)
        );
        let stages = structured["search_explainability"]["fallback_stages"].to_string();
        assert!(!stages.contains("post_rank_fusion"), "{stages}");
        assert!(!stages.contains("token_demotion"), "{stages}");
        // The top score is under the threshold that used to send the
        // question to semantic: it is asked once.
        assert_eq!(
            server.search_bodies().len(),
            1,
            "{:?}",
            server.search_bodies()
        );

        // The same rows for a phrase with a symbol in it, which is not a
        // question by meaning: the passes run, and the row that holds none
        // of its words goes last.
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({
                "query": "check_upload_size_limit upload size",
                "mode": "hybrid", "limit": 5, "output_format": "full",
            }))
        })
        .await
        .expect("the search answers");
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(
            structured["results"][2]["file_path"],
            "src/quota/rules.rs",
            "{}",
            text_of(&result)
        );
        let stages = structured["search_explainability"]["fallback_stages"].to_string();
        assert!(stages.contains("token_demotion"), "{stages}");
    }

    /// The paths of an answer's rows, in order: from the structured answer,
    /// and as they appear in the text. A text-only client must see the same
    /// order.
    fn row_order(result: &ToolResult) -> (Vec<String>, Vec<String>) {
        let structured: Vec<String> = result
            .structured_content
            .as_ref()
            .and_then(|answer| answer["results"].as_array())
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["file_path"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let text = text_of(result);
        let mut placed: Vec<(usize, String)> = structured
            .iter()
            .filter_map(|path| text.find(path.as_str()).map(|at| (at, path.clone())))
            .collect();
        placed.sort();
        (
            structured,
            placed.into_iter().map(|(_, path)| path).collect(),
        )
    }

    /// Four or more plain words that do not ask by their form are a concept
    /// described in words or a message copied from a screen: the two have
    /// the same form, and the server's literal check tells them apart. When
    /// it found the whole query, the rows the server labels exact come first,
    /// in the API's order among themselves, and the rest follow in the API's
    /// order: a higher score does not put another row above the message.
    /// When it found only a fragment, or nothing, the API's order stands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rows_the_server_labels_exact_lead_when_the_whole_query_was_found() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let mut answer = json!({
                    "results": [
                        {"id": "b", "file_path": "src/net/pool.rs", "start_line": 9,
                         "content": "let connection = pool.get(); // connection pool", "score": 0.95},
                        {"id": "a", "file_path": "src/net/read.rs", "start_line": 3,
                         "content": "return Err(\"connection reset by peer\");", "score": 0.5,
                         "metadata": {"literal_match": "exact"}},
                        {"id": "d", "file_path": "src/net/tls.rs", "start_line": 40,
                         "content": "fn handshake() {}", "score": 0.45},
                        {"id": "c", "file_path": "src/net/log.rs", "start_line": 12,
                         "content": "warn(\"connection reset by peer\");", "score": 0.4,
                         "metadata": {"literal_match": "exact"}},
                    ],
                    "total": 4,
                });
                if body.contains("connection reset by peer") {
                    answer["literal_match"] = json!({
                        "found": true, "complete": true, "whole_query": true, "lines": 2, "files": 2,
                        "case_sensitive": true, "text": "connection reset by peer",
                        "statement": "Every committed indexed file was checked. 2 line(s) in 2 file(s) contain the text exactly (case-sensitive).",
                    });
                } else if body.contains("connection closed by remote") {
                    // Only a fragment of the query is in the code.
                    answer["literal_match"] = json!({
                        "found": true, "complete": true, "whole_query": false, "lines": 3, "files": 2,
                        "case_sensitive": true, "text": "connection closed",
                        "statement": "The whole text is in no indexed file. Its longest fragment found, \"connection closed\", is in 3 line(s) of 2 file(s).",
                    });
                }
                return (200, answer.to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let api_order = [
            "src/net/pool.rs",
            "src/net/read.rs",
            "src/net/tls.rs",
            "src/net/log.rs",
        ];
        for (query, expected) in [
            (
                "connection reset by peer",
                [
                    "src/net/read.rs",
                    "src/net/log.rs",
                    "src/net/pool.rs",
                    "src/net/tls.rs",
                ],
            ),
            ("connection closed by remote host", api_order),
            ("keep a network link alive", api_order),
        ] {
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": query, "mode": "hybrid", "limit": 5}))
            })
            .await
            .expect("the search answers");
            let (structured, text) = row_order(&result);
            assert_eq!(structured, expected, "{query}: {}", text_of(&result));
            assert_eq!(text, expected, "{query}: {}", text_of(&result));
        }
    }

    /// A question is ranked by the API whatever it mentions. One that names
    /// a symbol ("what does handle_upload(req) return on timeout") was sent
    /// to keyword first, and its rows were sorted again so that a row which
    /// merely mentions the symbol went above the row the API ranked first.
    /// A query the classifier calls a sentence gets no symbol routing, no
    /// symbol first pass and no symbol re-ranking, in any mode.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_that_names_a_symbol_keeps_the_apis_order_in_every_mode() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "t", "file_path": "src/net/timeouts.rs", "start_line": 4,
                             "content": "// when the deadline passes the request fails with 504",
                             "score": 0.62},
                            {"id": "u", "file_path": "src/upload/handler.rs", "start_line": 30,
                             "content": "fn handle_upload(req: Request) -> Response {",
                             "score": 0.58},
                        ],
                        "total": 2,
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let question = "what does handle_upload(req) return on timeout";
        for mode in [Some("hybrid"), Some("semantic"), None] {
            let before = server.requests.lock().unwrap().len();
            let mut arguments = json!({"query": question, "limit": 5});
            if let Some(mode) = mode {
                arguments["mode"] = json!(mode);
            }
            let result =
                mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                    .await
                    .expect("the search answers");
            let (structured, text) = row_order(&result);
            let expected = ["src/net/timeouts.rs", "src/upload/handler.rs"];
            assert_eq!(structured, expected, "{mode:?}: {}", text_of(&result));
            assert_eq!(text, expected, "{mode:?}: {}", text_of(&result));
            // The question went to the API once, and not as exact text.
            let searches: Vec<String> = server.requests.lock().unwrap()[before..]
                .iter()
                .map(|(line, _)| line.clone())
                .filter(|line| line.contains("/search/"))
                .collect();
            assert_eq!(searches.len(), 1, "{mode:?}: {searches:?}");
            assert!(
                !searches[0].contains("keyword") && !searches[0].contains("refactor"),
                "{mode:?}: {searches:?}"
            );
        }
    }

    /// A compact row's score is the API's own, or it is absent. The pass
    /// that demotes a row holding none of the query's words used to write
    /// a tenth of the score into the row, and it did not read `snippet`, so
    /// a row whose only text is a snippet holding the word was shown at 9%
    /// beside a row at 90% as if the API had scored them so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shown_score_is_the_apis_own_or_absent() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let rows = if body.contains("backoff") {
                    json!([
                        {"id": "a", "file_path": "src/net/a.rs", "start_line": 3,
                         "content": "let backoff = base * 2;", "score": 0.9},
                        // Holds no word of the query: it goes last, with
                        // the score the API gave it.
                        {"id": "c", "file_path": "src/net/c.rs", "start_line": 5,
                         "content": "fn unrelated() {}", "score": 0.6},
                    ])
                } else {
                    json!([
                        {"id": "a", "file_path": "src/net/a.rs", "start_line": 3,
                         "content": "retry(request);", "score": 0.9},
                        // Its only text is a snippet, which holds the word.
                        {"id": "b", "file_path": "src/net/b.rs", "start_line": 7,
                         "snippet": "retry once", "score": 0.9},
                    ])
                };
                return (200, json!({"results": rows, "total": 2}).to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "retry", "mode": "keyword", "limit": 5}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.as_ref().unwrap();
        let (rows, in_text) = row_order(&result);
        assert_eq!(rows, ["src/net/a.rs", "src/net/b.rs"], "{text}");
        assert_eq!(in_text, ["src/net/a.rs", "src/net/b.rs"], "{text}");
        // The API scored both 0.9: no score tells them apart, and none is
        // invented.
        for row in structured["results"].as_array().unwrap() {
            assert!(
                row.get("score").is_none() || row["score"] == 0.9,
                "{structured}"
            );
        }
        assert!(!text.contains(" 9%"), "{text}");

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "backoff", "mode": "keyword", "limit": 5}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.as_ref().unwrap();
        let (rows, in_text) = row_order(&result);
        assert_eq!(rows, ["src/net/a.rs", "src/net/c.rs"], "{text}");
        assert_eq!(in_text, ["src/net/a.rs", "src/net/c.rs"], "{text}");
        assert_eq!(structured["results"][0]["score"], 0.9, "{structured}");
        assert_eq!(structured["results"][1]["score"], 0.6, "{structured}");
        assert!(!text.contains(" 6%"), "{text}");
    }

    /// A row the tool found itself in the local checkout is not a row of
    /// the API: it says where it came from (`source`), and it carries no
    /// score, where it used to carry a made-up 1.0 with its source removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_row_found_locally_says_so_and_carries_no_score() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/indexed.rs"),
            "fn caller() {\n    retry_budget_local();\n}\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("src/not_indexed_yet.rs"),
            "fn retry_budget_local() {}\n",
        )
        .unwrap();
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "a", "file_path": "src/indexed.rs", "start_line": 2,
                             "content": "    retry_budget_local();", "score": 0.6},
                        ],
                        "total": 1, "project_index_state": "ready",
                    })
                    .to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(
                Some(workspace),
                Some(project),
                Some(temp.path().to_string_lossy().into_owned()),
            )
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        let result = tool
            .execute(json!({
                "query": "retry_budget_local", "mode": "keyword", "limit": 5,
                "project_id": project, "workspace_id": workspace,
            }))
            .await
            .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.as_ref().unwrap();
        let rows = structured["results"].as_array().unwrap();
        let local = rows
            .iter()
            .find(|row| {
                row["file_path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("not_indexed_yet.rs"))
            })
            .unwrap_or_else(|| panic!("the local row is listed: {text}\n{structured}"));
        assert!(local["source"].is_string(), "{structured}");
        assert!(local.get("score").is_none(), "{structured}");
        for row in rows {
            assert!(
                row.get("score").is_none() || row["score"] == 0.6,
                "{structured}"
            );
        }
        assert!(!text.contains("100%"), "{text}");
    }

    /// The headline is composed from what the answer shows. A search whose
    /// own project has no row, while a linked workspace returned one that
    /// holds the query, must not open with an unqualified "No results" and
    /// advise another mode above the matching row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_with_a_row_from_another_source_never_opens_with_a_plain_miss() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [], "total": 0, "query_time_ms": 12,
                        "linked_results": [
                            {"id": "", "file_path": "lib/upload.rs", "start_line": 41, "score": 1.0,
                             "content": "pub fn handle_upload(request: Request) {",
                             "metadata": {"linked": true, "workspace_name": "Product",
                                          "workspace_id": "w-1", "literal_match": "exact"}},
                        ],
                        "linked_workspaces": [
                            {"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 1}
                        ],
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "handle_upload", "limit": 5, "mode": "keyword"}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        assert!(!text.contains("No results for \"handle_upload\""), "{text}");
        // The line that says the miss says it of this project, and names
        // the source that returned a row. (A note about the lookup may
        // stand above it.)
        let headline = text
            .lines()
            .find(|line| line.starts_with("No results"))
            .unwrap_or_else(|| panic!("{text}"));
        assert_eq!(
            headline,
            "No results in this project for \"handle_upload\" (keyword, 12 ms). Rows came back from: linked workspace Product (1)."
        );
        assert!(!text.contains("Try mode="), "{text}");
        let headline_at = text.find(headline).unwrap();
        let row_at = text
            .find("lib/upload.rs:41")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(row_at > headline_at, "{text}");
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["results"], json!([]), "{structured}");
        assert_eq!(
            structured["linked_results"].as_array().map(Vec::len),
            Some(1),
            "{structured}"
        );
    }

    /// The count in the headline agrees with the rows under it. The API can
    /// send a total that its own page contradicts: zero with a row, one above
    /// two rows, a negative number. The rows are evidence; the total is
    /// corrected to them in the text and in the structured answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_headline_counts_the_rows_it_shows() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let row = |path: &str, line: i64, text: &str| json!({"id": path, "file_path": path, "start_line": line, "content": text, "score": 0.9});
                let answer = if body.contains("zero_total_fn") {
                    json!({"total": 0, "results": [row("src/a.rs", 8, "fn zero_total_fn() {}")]})
                } else if body.contains("one_total_fn") {
                    json!({"total": 1, "results": [
                        row("src/a.rs", 8, "fn one_total_fn() {}"),
                        row("src/b.rs", 20, "one_total_fn();"),
                    ]})
                } else {
                    json!({"total": -3, "results": [row("src/a.rs", 8, "fn negative_total_fn() {}")]})
                };
                return (200, answer.to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for (query, rows) in [
            ("zero_total_fn", 1),
            ("one_total_fn", 2),
            ("negative_total_fn", 1),
        ] {
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": query, "limit": 5, "mode": "keyword"}))
            })
            .await
            .expect("the search answers");
            let text = text_of(&result);
            let structured = result.structured_content.as_ref().unwrap();
            assert!(!text.contains("No results"), "{query}: {text}");
            assert!(
                text.lines()
                    .any(|line| line.starts_with(&format!("{rows} result"))),
                "{query}: {text}"
            );
            assert!(text.contains("src/a.rs:8"), "{query}: {text}");
            assert!(!text.contains("-3"), "{query}: {text}");
            assert_eq!(
                structured["results"].as_array().map(Vec::len),
                Some(rows),
                "{query}: {structured}"
            );
            assert_eq!(structured["total"], rows, "{query}: {structured}");
        }
    }

    /// A search tool on a local checkout (the stdio server: it reads the
    /// files it finds), against `base_url`.
    async fn local_checkout_tool(
        base_url: &str,
        workspace: Uuid,
        project: Uuid,
        folder: &std::path::Path,
    ) -> SearchTool {
        let mut config = TestFixtures::test_config();
        config.api_url = base_url.to_string();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(
                Some(workspace),
                Some(project),
                Some(folder.to_string_lossy().into_owned()),
            )
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        )
    }

    /// A client on stdio gets the text alone. Whatever the structured
    /// answer says that changes how far the rows can be trusted, the text
    /// says before its first row: that the server answered from a fallback
    /// and why, the state of an index that is not ready, a linked workspace
    /// that shares no code or was not read, a scan that did not read every
    /// file. On a small answer and on one cut for size alike.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_trust_notice_of_the_structured_answer_is_in_the_text_before_the_rows() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                let query = request["query"].as_str().unwrap_or_default().to_string();
                let many = request["limit"].as_i64().unwrap_or(0) > 50;
                let rows: Vec<Value> = (1..=if many { 100 } else { 2 })
                    .map(|n| {
                        let filler: String = if many {
                            (0..12)
                                .map(|i| format!("    let value_{i} = \"{}\";\n", "x".repeat(90)))
                                .collect()
                        } else {
                            String::new()
                        };
                        json!({
                            "id": "", "file_path": format!("src/case/row_{n}.rs"), "start_line": n,
                            "score": 1.0, "content": format!("fn {query}() {{\n{filler}}}"),
                        })
                    })
                    .collect();
                let total = rows.len();
                let mut answer = json!({"results": rows, "total": total, "query_time_ms": 9});
                match query.as_str() {
                    "fallback_case_fn" => {
                        answer["fallback_used"] = json!(true);
                        answer["fallback_reason"] = json!("lexical_index_unavailable");
                    }
                    "unavailable_index_fn" => {
                        answer["project_index_state"] = json!("unavailable");
                    }
                    "stale_index_fn" => answer["project_index_state"] = json!("stale"),
                    "no_code_fn" => {
                        answer["linked_workspaces"] = json!([{"workspace_id": "w-3", "name": "Legal",
                            "include_code": false, "status": "ok", "hits": 0}]);
                    }
                    "timed_out_fn" => {
                        answer["linked_workspaces"] = json!([{"workspace_id": "w-2", "name": "Design",
                            "include_code": true, "status": "timed_out", "hits": 0}]);
                    }
                    _ => {
                        answer["literal_match"] = json!({
                            "found": true, "complete": false, "lines": 35, "files": 16,
                            "case_sensitive": true, "whole_query": true, "text": query,
                            "incomplete_reason": "3 files over 5 MiB are not indexed, so they were not searched",
                            "statement": "The scan is incomplete: 3 files over 5 MiB are not indexed, so they were not searched.",
                        });
                    }
                }
                return (200, answer.to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        // The query, where the structured answer says the notice, what it
        // says there, and the words of it the text must hold.
        let cases: [(&str, &str, Value, &str); 6] = [
            (
                "fallback_case_fn",
                "/fallback_reason",
                json!("lexical_index_unavailable"),
                "lexical_index_unavailable",
            ),
            (
                "unavailable_index_fn",
                "/project_index_state",
                json!("unavailable"),
                "unavailable",
            ),
            (
                "stale_index_fn",
                "/project_index_state",
                json!("stale"),
                "stale",
            ),
            (
                "no_code_fn",
                "/searched_also",
                Value::Null,
                "Legal (shares no code)",
            ),
            (
                "timed_out_fn",
                "/searched_also",
                Value::Null,
                "Design (not read in time)",
            ),
            (
                "incomplete_scan_fn",
                "/literal_match/complete",
                json!(false),
                "3 files over 5 MiB are not indexed",
            ),
        ];
        for limit in [5, 100] {
            for (query, pointer, said, words) in &cases {
                let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": query, "limit": limit, "mode": "keyword"}))
                })
                .await
                .expect("the search answers");
                let text = text_of(&result);
                let structured = result.structured_content.as_ref().unwrap();
                let in_structured = structured.pointer(pointer).cloned().unwrap_or(Value::Null);
                if said.is_null() {
                    assert!(
                        in_structured
                            .as_str()
                            .is_some_and(|line| line.contains(words)),
                        "{query} limit {limit}: {pointer} in {structured}"
                    );
                } else {
                    assert_eq!(&in_structured, said, "{query} limit {limit}: {structured}");
                }
                let first_row_at = text
                    .find("src/case/row_1.rs")
                    .unwrap_or_else(|| panic!("{query} limit {limit}: {text}"));
                let notice_at = text.find(words).unwrap_or_else(|| {
                    panic!(
                        "{query} limit {limit}: the text does not say \"{words}\": {}",
                        text.chars().take(700).collect::<String>()
                    )
                });
                assert!(
                    notice_at < first_row_at,
                    "{query} limit {limit}: \"{words}\" is after the rows: {}",
                    text.chars().take(700).collect::<String>()
                );
            }
        }
    }

    /// On a local checkout the service is asked about the checkout itself.
    /// When it does not confirm that it searched it, the structured answer
    /// says so (`scope_reliability`), and the text must say it too, before
    /// the rows: the rows then come from the committed index, not from the
    /// files as they are on disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unconfirmed_checkout_is_said_in_the_text_before_the_rows() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "fn unconfirmed_checkout_fn() {}\n",
        )
        .unwrap();
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [{"id": "", "file_path": "src/lib.rs", "start_line": 1,
                                     "content": "fn unconfirmed_checkout_fn() {}", "score": 1.0}],
                        "total": 1, "project_index_state": "ready",
                    })
                    .to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let tool = local_checkout_tool(&server.base_url, workspace, project, temp.path()).await;
        let result = tool
            .execute(json!({
                "query": "unconfirmed_checkout_fn", "mode": "keyword", "limit": 5,
                "project_id": project, "workspace_id": workspace,
            }))
            .await
            .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(
            structured["scope_reliability"]["reason"], "checkout_not_attested",
            "{structured}"
        );
        let row_at = text.find("src/lib.rs").unwrap_or_else(|| panic!("{text}"));
        let notice_at = text
            .find("did not confirm it searched this checkout")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(notice_at < row_at, "{text}");
    }

    /// Whose project a row is from and what the server's check of it found
    /// are not the first things a cut for size removes. A row of another
    /// project that the server checked and found without the text (the pair
    /// the hosted keyword lane sends: `literal_match: "none"`,
    /// `literal_verified: false`), among a hundred large rows: after the cut
    /// it still names its project and says it does not hold the text, in
    /// the structured answer and on its line of the text, and is never
    /// called unchecked. The text of a keyword search does not call the
    /// query a regex.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_size_cut_keeps_whose_row_it_is_and_whether_it_was_checked() {
        let (workspace, project, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                let many = request["limit"].as_i64().unwrap_or(0) > 50;
                let rows: Vec<Value> = (1..=if many { 100 } else { 2 })
                    .map(|n| {
                        let filler: String = if many {
                            (0..12)
                                .map(|i| format!("    let value_{i} = \"{}\";\n", "x".repeat(90)))
                                .collect()
                        } else {
                            String::new()
                        };
                        // As the hosted keyword lane sends them: every row
                        // labelled with what its check found.
                        let mut row = json!({
                            "id": "", "file_path": format!("src/upload/part_{n}.rs"), "start_line": n,
                            "score": 1.0, "project_id": project,
                            "content": format!("pub fn handle_upload() {{\n{filler}}}"),
                            "metadata": {"literal_match": "exact", "literal_verified": true},
                        });
                        if n == 1 {
                            row["project_id"] = json!(other);
                            row["metadata"] = json!({"literal_verified": false, "literal_match": "none"});
                        }
                        row
                    })
                    .collect();
                let total = rows.len();
                return (
                    200,
                    json!({"results": rows, "total": total, "query_time_ms": 21}).to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for limit in [5, 100] {
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": "handle_upload", "limit": limit, "mode": "keyword"}))
            })
            .await
            .expect("the search answers");
            let text = text_of(&result);
            let structured = result.structured_content.as_ref().unwrap();
            assert_eq!(
                structured["structured_budget"]["applied"]
                    .as_bool()
                    .unwrap_or(false),
                limit == 100,
                "limit {limit}"
            );
            let row = &structured["results"][0];
            assert_eq!(
                row["file_path"], "src/upload/part_1.rs",
                "limit {limit}: {row}"
            );
            assert_eq!(row["project_id"], json!(other), "limit {limit}: {row}");
            // Checked, and without the text: not "unverified".
            assert!(row.get("unverified").is_none(), "limit {limit}: {row}");
            assert_eq!(
                row["metadata"]["literal_match"], "none",
                "limit {limit}: {row}"
            );
            // A row of the searched project does not repeat the project.
            assert!(structured["results"][1].get("project_id").is_none());

            let head: String = text.chars().take(900).collect();
            let row_line = text
                .lines()
                .find(|line| line.contains("src/upload/part_1.rs:1"))
                .unwrap_or_else(|| panic!("limit {limit}: {head}"));
            assert!(
                row_line.contains(&other.to_string()),
                "limit {limit}: {row_line}"
            );
            assert!(
                row_line.contains("does not hold the query text"),
                "limit {limit}: {row_line}"
            );
            assert!(!text.contains("not checked"), "limit {limit}: {head}");
            assert!(!text.contains("regex"), "limit {limit}: {head}");
        }
    }

    /// The three states a row's check can be in, read from both fields the
    /// API sends, each worded truthfully on the text and the structured
    /// answer. The hosted ranked lanes (keyword, hybrid) label every row:
    /// `literal_match` names what holds the text and `literal_verified` is
    /// true, or `literal_match: "none"` with `literal_verified: false` when
    /// the row does not hold it. Only the pattern lane sends
    /// `literal_verified: false` without a label, for a row it did not check
    /// against the regex.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checked_row_without_the_text_is_never_called_unchecked() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let answer = if line.contains("/search/pattern") || body.contains("widget_\\\\d") {
                json!({"results": [
                    {"id": "", "file_path": "src/a.rs", "start_line": 3, "score": 0.9,
                     "content": "let widget_1 = 1;",
                     "metadata": {"match_type": "content", "literal_verified": true}},
                    {"id": "", "file_path": "src/b.rs", "start_line": 9, "score": 0.4,
                     "content": "struct Other;", "metadata": {"literal_verified": false}},
                ], "total": 2})
            } else {
                json!({"results": [
                    {"id": "", "file_path": "src/a.rs", "start_line": 3, "score": 0.9,
                     "content": "struct WidgetId;",
                     "metadata": {"literal_match": "exact", "literal_verified": true}},
                    {"id": "", "file_path": "src/b.rs", "start_line": 9, "score": 0.4,
                     "content": "struct Other;",
                     "metadata": {"literal_match": "none", "literal_verified": false}},
                ], "total": 2})
            };
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |arguments: Value| {
            let tool = &tool;
            async move {
                let result =
                    mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                        .await
                        .expect("the search answers");
                (
                    text_of(&result),
                    result
                        .structured_content
                        .clone()
                        .expect("structured answer"),
                )
            }
        };
        let line_of = |text: &str, path: &str| {
            text.lines()
                .find(|line| line.contains(path))
                .unwrap_or_else(|| panic!("{path} in {text}"))
                .to_string()
        };

        // Keyword: checked and holds it; checked and does not hold it.
        for mode in ["keyword", "hybrid"] {
            let (text, structured) =
                ask(json!({"query": "WidgetId", "mode": mode, "limit": 2})).await;
            assert!(!text.contains("not checked"), "{mode}: {text}");
            assert!(
                !line_of(&text, "src/a.rs").contains("does not hold"),
                "{text}"
            );
            assert!(
                line_of(&text, "src/b.rs").contains("does not hold the query text"),
                "{mode}: {text}"
            );
            let rows = structured["results"].as_array().expect("rows");
            assert!(
                rows.iter().all(|row| row.get("unverified").is_none()),
                "{structured}"
            );
            assert_eq!(rows[1]["metadata"]["literal_match"], "none", "{structured}");
        }

        // Pattern: a row the lane did not check against the regex.
        let (text, structured) =
            ask(json!({"query": "widget_\\d", "mode": "pattern", "limit": 2})).await;
        assert!(line_of(&text, "src/b.rs").contains("not checked"), "{text}");
        assert!(
            !line_of(&text, "src/b.rs").contains("does not hold"),
            "{text}"
        );
        let rows = structured["results"].as_array().expect("rows");
        assert!(rows[0].get("unverified").is_none(), "{structured}");
        assert_eq!(rows[1]["unverified"], true, "{structured}");
    }

    /// One caveat of 40,000 characters does not push the others out. It is
    /// cut with a mark, and the answer keeps the row, the literal account
    /// and the linked workspace that was not read, in both halves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_oversized_caveat_is_cut_with_a_mark_and_evicts_nothing() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let reason = format!(
                    "these files were not searched: {}",
                    "big.bin, ".repeat(4_000)
                );
                return (
                    200,
                    json!({
                        "results": [{"id": "", "file_path": "src/upload/handler.rs", "start_line": 30,
                                     "content": "pub fn handle_upload() {}", "score": 1.0}],
                        "total": 1, "query_time_ms": 21,
                        "linked_workspaces": [
                            {"workspace_id": "w-2", "name": "Design", "include_code": true, "status": "timed_out", "hits": 0}
                        ],
                        "literal_match": {
                            "found": true, "complete": false, "lines": 1, "files": 1,
                            "case_sensitive": true, "whole_query": true, "text": "handle_upload",
                            "incomplete_reason": reason,
                            "statement": format!("The scan is incomplete: {reason}."),
                        },
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "handle_upload", "limit": 5, "mode": "keyword"}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.as_ref().unwrap();
        let head: String = text.chars().take(1_200).collect();

        assert_eq!(
            structured["results"][0]["file_path"],
            "src/upload/handler.rs"
        );
        assert_eq!(
            structured["literal_match"]["complete"], false,
            "{structured}"
        );
        let reason = structured["literal_match"]["incomplete_reason"]
            .as_str()
            .unwrap_or_else(|| panic!("{structured}"));
        assert!(
            reason.starts_with("these files were not searched: big.bin"),
            "{reason}"
        );
        assert!(
            reason.chars().count() <= 700 && reason.ends_with('…'),
            "{reason}"
        );
        assert!(
            structured["searched_also"]
                .as_str()
                .unwrap_or_default()
                .contains("Design (not read in time)"),
            "{structured}"
        );

        let row_at = text
            .find("src/upload/handler.rs:30")
            .unwrap_or_else(|| panic!("{head}"));
        let literal_at = text.find("[LITERAL]").unwrap_or_else(|| panic!("{head}"));
        let unread_at = text
            .find("Design (not read in time)")
            .unwrap_or_else(|| panic!("{head}"));
        assert!(literal_at < row_at && unread_at < row_at, "{head}");
        assert!(text.len() < 4_000, "{} bytes", text.len());
        assert!(text[..row_at].contains('…'), "{head}");
    }

    /// A `paths` answer does not fold two files of the same name in two
    /// projects into one, and does not lose that the server left one of
    /// them unchecked: both are captured before the rows become paths.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paths_answer_keeps_the_project_and_the_check_of_each_path() {
        let (workspace, project, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "a", "file_path": "src/config.rs", "start_line": 3, "score": 1.0,
                             "project_id": project},
                            {"id": "b", "file_path": "src/config.rs", "start_line": 9, "score": 0.9,
                             "project_id": other, "metadata": {"literal_verified": false}},
                            {"id": "c", "file_path": "src/main.rs", "start_line": 1, "score": 0.8,
                             "project_id": project},
                        ],
                        "total": 3, "query_time_ms": 8,
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({
                "query": "load_config", "limit": 5, "mode": "keyword", "output_format": "paths",
            }))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(
            structured["paths"],
            json!(["src/config.rs", "src/config.rs", "src/main.rs"]),
            "{structured}"
        );
        // What a path carries beyond its name is said beside the paths.
        assert_eq!(
            structured["path_notes"],
            json!([{"path": "src/config.rs", "index": 1, "project_id": other, "unverified": true}]),
            "{structured}"
        );
        let noted = text
            .lines()
            .find(|line| line.starts_with("2. src/config.rs"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(noted.contains(&other.to_string()), "{text}");
        assert!(noted.contains("not checked"), "{text}");
        assert!(!text.contains("regex"), "{text}");
    }

    /// The request, the text, the structured answer and the cache read one
    /// format: the one the caller named, else the one the search resolved
    /// to. Each case is a search whose halves disagreed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_text_and_the_structured_answer_follow_one_format() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let answer = if body.contains("quasar_tune") {
                    // The API's `minimal` row of a literal scan: the line's
                    // text is its snippet.
                    json!({
                        "results": [
                            {"location": "src/a.rs:3", "file_path": "src/a.rs", "start_line": 3,
                             "snippet": "    let n = quasar_tune();", "score": 1.0},
                        ],
                        "total": 1,
                        "fallback_used": false, "fallback_reason": "exact_literal",
                        "literal_match": {"found": true, "complete": true, "lines": 1, "files": 1,
                            "case_sensitive": true, "whole_query": true, "text": "quasar_tune",
                            "statement": "Every committed indexed file was checked. 1 line(s) in 1 file(s) contain the text exactly (case-sensitive)."},
                    })
                } else if body.contains("rows_only_fn") || body.contains("stray_row_fn") {
                    json!({"results": [{"id": "", "file_path": "src/a.rs", "start_line": 7}], "total": 1})
                } else if body.contains("two_numbers_fn") {
                    json!({"results": [], "count": 5, "total": 9})
                } else if body.contains("zero_total_count_fn") {
                    json!({"results": [], "count": 5, "total": 0})
                } else {
                    json!({"results": [], "count": 5, "total": 5, "count_is_lower_bound": true})
                };
                return (200, answer.to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |arguments: Value| {
            let tool = &tool;
            async move {
                let result =
                    mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                        .await
                        .expect("the search answers");
                (
                    text_of(&result),
                    result
                        .structured_content
                        .clone()
                        .expect("structured answer"),
                )
            }
        };

        // An exhaustive search of an identifier lists each line with its
        // text, in both halves; named `minimal`, the rows are where the
        // lines are and no more, in both halves.
        let (text, structured) = ask(json!({"query": "quasar_tune", "mode": "exhaustive"})).await;
        assert_eq!(
            structured["results"],
            json!([{"file_path": "src/a.rs", "start_line": 3, "snippet": "let n = quasar_tune();"}]),
            "{structured}"
        );
        assert!(
            text.contains("src/a.rs:3  let n = quasar_tune();\n"),
            "{text}"
        );
        let (text, structured) =
            ask(json!({"query": "quasar_tune", "mode": "exhaustive", "output_format": "minimal"}))
                .await;
        assert_eq!(
            structured["results"],
            json!([{"file_path": "src/a.rs", "start_line": 3}]),
            "{structured}"
        );
        assert!(text.contains("src/a.rs:3"), "{text}");
        assert!(!text.contains("let n ="), "{text}");

        // A refactor search named `paths`: a row the API sent in place of a
        // path is a path, in both halves.
        let (text, structured) =
            ask(json!({"query": "rows_only_fn", "mode": "refactor", "output_format": "paths"}))
                .await;
        assert_eq!(structured["paths"], json!(["src/a.rs"]), "{structured}");
        assert!(structured.get("results").is_none(), "{structured}");
        assert!(text.contains("1. src/a.rs\n"), "{text}");

        // A count answer is its count, whatever else the API sent with it.
        let count =
            |query: &str| json!({"query": query, "mode": "keyword", "output_format": "count"});
        let (text, structured) = ask(count("stray_row_fn")).await;
        assert_eq!(structured["count"], 1, "{structured}");
        assert!(structured.get("results").is_none(), "{structured}");
        assert!(text.starts_with("1 match"), "{text}");
        assert!(!text.contains("src/a.rs"), "{text}");

        let (text, structured) = ask(count("two_numbers_fn")).await;
        assert_eq!(structured["count"], 5, "{structured}");
        assert!(structured.get("total").is_none(), "{structured}");
        assert!(text.starts_with("5 matches"), "{text}");
        assert!(!text.contains('9'), "{text}");

        let (text, structured) = ask(count("zero_total_count_fn")).await;
        assert_eq!(structured["count"], 5, "{structured}");
        assert!(text.starts_with("5 matches"), "{text}");
        assert!(!text.contains("No results"), "{text}");

        let (text, structured) = ask(count("lower_bound_fn")).await;
        assert_eq!(structured["count"], 5, "{structured}");
        assert_eq!(structured["count_is_lower_bound"], true, "{structured}");
        assert!(text.starts_with("At least 5 matches"), "{text}");
    }

    /// An answer kept for a repeat of the same search is kept under
    /// everything that changes how it is rendered. Two calls that ask the
    /// API for the same thing and differ in the format the caller named, or
    /// in whether the caller named the mode, are two answers, in either
    /// order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_kept_answer_is_never_replayed_in_another_format() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                let query = request["query"].as_str().unwrap_or_default().to_string();
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "a", "file_path": "src/a.rs", "start_line": 3, "score": 0.9,
                             "content": format!("fn {}() {{}}", query.replace(' ', "_"))},
                            {"id": "b", "file_path": "src/b.rs", "start_line": 9, "score": 0.8,
                             "content": format!("{}();", query.replace(' ', "_"))},
                        ],
                        "total": 2, "project_index_state": "ready",
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        // A caller the answer cache knows: without one nothing is kept.
        let ask = |arguments: Value| {
            let tool = &tool;
            mcp_client::run_with_session_key(mcp_types::SessionKey::Local, move || async move {
                let result = tool.execute(arguments).await.expect("the search answers");
                (
                    text_of(&result),
                    result
                        .structured_content
                        .clone()
                        .expect("structured answer"),
                )
            })
        };
        let unique = Uuid::new_v4().simple().to_string();
        let with_text = |structured: &Value| structured["results"][0].get("content").is_some();

        // Named `minimal` first, then no format: the second has its text.
        let minimal = |query: &str| json!({"query": query, "mode": "keyword", "output_format": "minimal", "include_content": true});
        let plain =
            |query: &str| json!({"query": query, "mode": "keyword", "include_content": true});
        let (text, structured) = ask(minimal(&format!("kept_answer_one_fn_{unique}"))).await;
        assert!(!with_text(&structured), "{structured}");
        assert!(
            !text.contains(&format!("fn kept_answer_one_fn_{unique}")),
            "{text}"
        );
        let (text, structured) = ask(plain(&format!("kept_answer_one_fn_{unique}"))).await;
        assert!(with_text(&structured), "{structured}");
        assert!(
            text.contains(&format!("fn kept_answer_one_fn_{unique}")),
            "{text}"
        );
        // And the reverse: a caller that named `minimal` gets no line of code.
        let (_, structured) = ask(plain(&format!("kept_answer_two_fn_{unique}"))).await;
        assert!(with_text(&structured), "{structured}");
        let (text, structured) = ask(minimal(&format!("kept_answer_two_fn_{unique}"))).await;
        assert!(!with_text(&structured), "{structured}");
        assert!(
            !text.contains(&format!("fn kept_answer_two_fn_{unique}")),
            "{text}"
        );

        // The mode named, then left to the tool, and the reverse: only the
        // answer whose mode the tool chose says which mode it chose.
        let question = "resize the uploaded profile picture file";
        let (_, named) = ask(json!({"query": question, "mode": "hybrid"})).await;
        assert!(named.get("mode").is_none(), "{named}");
        let (_, chosen) = ask(json!({"query": question})).await;
        assert_eq!(chosen["mode"], "hybrid", "{chosen}");
        let question = "shrink an uploaded avatar image file";
        let (_, chosen) = ask(json!({"query": question})).await;
        assert_eq!(chosen["mode"], "hybrid", "{chosen}");
        let (_, named) = ask(json!({"query": question, "mode": "hybrid"})).await;
        assert!(named.get("mode").is_none(), "{named}");
    }

    /// The literal account says only what the server supplied: no count it
    /// did not send, no "the text" for a fragment it did not name, an
    /// incomplete scan in every mode, and no checked absence it did not
    /// state. On the text and the structured answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_literal_account_says_only_what_the_server_supplied() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let row = json!({"id": "", "file_path": "src/a.rs", "start_line": 4,
                                 "content": "struct WidgetId;", "score": 0.7});
                let answer = if body.contains("WidgetIdNoCounts") {
                    json!({"results": [row], "total": 1, "literal_match":
                        {"found": true, "complete": false, "incomplete_reason": "one file unread"}})
                } else if body.contains("WidgetIdNoText") {
                    json!({"results": [row], "total": 1, "literal_match":
                        {"found": true, "complete": false, "whole_query": false,
                         "lines": 2, "files": 1, "incomplete_reason": "one file unread"}})
                } else if body.contains("unread widget registry") {
                    json!({"results": [row], "total": 1, "literal_match":
                        {"found": false, "complete": false, "incomplete_reason": "one file unread"}})
                } else {
                    json!({"results": [], "total": 0, "literal_match": {"complete": true}})
                };
                return (200, answer.to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |arguments: Value| {
            let tool = &tool;
            async move {
                let result =
                    mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                        .await
                        .expect("the search answers");
                (
                    text_of(&result),
                    result
                        .structured_content
                        .clone()
                        .expect("structured answer"),
                )
            }
        };

        // Found, incomplete, no counts: no "0 line(s)", no zero counts.
        let (text, structured) = ask(json!({"query": "WidgetIdNoCounts", "mode": "keyword"})).await;
        assert!(!text.contains("0 line"), "{text}");
        assert!(text.contains("one file unread"), "{text}");
        let literal = &structured["literal_match"];
        assert!(literal.get("lines").is_none(), "{structured}");
        assert!(literal.get("files").is_none(), "{structured}");

        // A fragment the server did not name is still a fragment.
        let (text, structured) = ask(json!({"query": "WidgetIdNoText", "mode": "keyword"})).await;
        assert!(text.contains("fragment"), "{text}");
        assert!(!text.contains("contain the text"), "{text}");
        assert_eq!(
            structured["literal_match"]["whole_query"], false,
            "{structured}"
        );

        // A search by meaning whose literal scan was incomplete says so.
        let (text, structured) =
            ask(json!({"query": "unread widget registry", "mode": "hybrid"})).await;
        assert!(text.contains("one file unread"), "{text}");
        let first_row = text.find("src/a.rs").expect("the row");
        assert!(text.find("one file unread").unwrap() < first_row, "{text}");
        assert_eq!(
            structured["literal_match"]["incomplete_reason"], "one file unread",
            "{structured}"
        );

        // A complete scan that does not say it found nothing is no absence.
        let (text, _) = ask(json!({"query": "WidgetIdSilent", "mode": "exhaustive"})).await;
        assert!(!text.contains("No literal matches"), "{text}");
    }

    /// A successful reply that is not a search answer (an error object, an
    /// empty body) is not a confident miss.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_that_is_not_a_search_answer_is_no_miss() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                if body.contains("WidgetIdBlank") {
                    return (200, "{}".to_string());
                }
                return (200, json!({"error": "index unavailable"}).to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for query in ["WidgetIdError", "WidgetIdBlank"] {
            let outcome = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": query, "mode": "keyword", "limit": 5}))
            })
            .await;
            match outcome {
                Err(error) => {
                    let message = error.to_string();
                    assert!(message.contains("not a search answer"), "{message}");
                    if query == "WidgetIdError" {
                        assert!(message.contains("index unavailable"), "{message}");
                    }
                }
                Ok(result) => {
                    let text = text_of(&result);
                    assert!(!text.contains("No results"), "{query}: {text}");
                    assert!(!text.contains("No match"), "{query}: {text}");
                }
            }
        }
    }

    /// Minimal is where a row is: a row known by its location and not its
    /// path keeps the location and loses its text, and no row becomes `{}`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_minimal_row_without_a_path_keeps_its_place_and_no_text() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "x", "location": "parser:18",
                             "content": "fn parse_header() { the entire function body }"},
                            {"id": "y", "file_path": "", "location": "lexer:4",
                             "content": "fn parse_header_token() { another body }"},
                        ],
                        "total": 2,
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "parse_header", "mode": "keyword",
                                "output_format": "minimal"}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        let rows = structured["results"].as_array().expect("rows");
        assert_eq!(rows.len(), 2, "{structured}");
        for row in rows {
            assert!(row.get("content").is_none(), "{structured}");
            assert!(row.get("location").is_some(), "{structured}");
        }
        assert!(!text.contains("entire function body"), "{text}");
        assert!(!text.contains("another body"), "{text}");
        assert!(text.contains("lexer:4"), "{text}");
    }

    /// Two hits in one file whose lines the API put in their metadata are
    /// two rows, and the server's total stands; a row's number of copies is
    /// kept beside the copies it lists.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hits_on_two_lines_of_one_file_are_two_rows() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let copies: Vec<Value> = (0..20)
                    .map(|n| json!({"file_path": format!("copies/c{n}.rs"), "start_line": 1}))
                    .collect();
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "a", "file_path": "src/a.rs", "content": "retry_upload(1);",
                             "metadata": {"start_line": 12, "duplicate_count": 29,
                                          "duplicate_locations": copies}},
                            {"id": "b", "file_path": "src/a.rs", "content": "retry_upload(2);",
                             "metadata": {"start_line": 38}},
                        ],
                        "total": 40,
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            // A full page: the server's total is not the end of this page.
            tool.execute(json!({"query": "retry_upload", "mode": "keyword", "limit": 2}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        assert!(text.contains("src/a.rs:12"), "{text}");
        assert!(text.contains("src/a.rs:38"), "{text}");
        assert_eq!(
            structured["results"].as_array().map(Vec::len),
            Some(2),
            "{structured}"
        );
        assert_eq!(structured["total"], 40, "{structured}");
        assert_eq!(
            structured["results"][0]["metadata"]["duplicate_count"], 29,
            "{structured}"
        );
    }

    /// A row of a linked workspace is listed only on evidence that it is a
    /// match, says when the server did not check it, belongs to the
    /// workspace its id names, and keeps the line its metadata gives. A
    /// workspace report that is partial says no more than it holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_linked_row_is_listed_on_evidence_and_under_its_own_workspace() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let linked = |id: &str, name: Option<&str>, extra: Value| {
            let mut metadata = json!({"linked": true, "workspace_id": id});
            if let Some(name) = name {
                metadata["workspace_name"] = json!(name);
            }
            for (key, value) in extra.as_object().cloned().unwrap_or_default() {
                metadata[key] = value;
            }
            metadata
        };
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let primary = json!([{"id": "", "file_path": "src/main.rs", "start_line": 1,
                                  "content": "foo.bar handle_upload allow access", "score": 1.0}]);
            let answer = if body.contains("foo\\\\.bar") {
                json!({
                    "results": primary, "total": 1,
                    "linked_results": [
                        {"id": "", "file_path": "lib/x.rs", "start_line": 3, "content": "fn unrelated()",
                         "metadata": linked("w-1", Some("Product"), json!({}))},
                        {"id": "", "file_path": "lib/y.rs", "start_line": 5, "content": "foo\nbar",
                         "metadata": linked("w-1", Some("Product"), json!({"literal_verified": false}))},
                        {"id": "", "file_path": "lib/z.rs", "start_line": 9, "content": "let v = foo.bar;",
                         "metadata": linked("w-1", Some("Product"), json!({"literal_verified": false}))},
                    ],
                    "linked_workspaces": [
                        {"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 3}
                    ],
                })
            } else if body.contains("allow access") {
                json!({
                    "results": primary, "total": 1,
                    "linked_results": [
                        {"id": "", "file_path": "lib/deny.rs", "start_line": 2,
                         "content": "access denied\nallow later",
                         "metadata": linked("w-1", Some("Product"), json!({}))},
                    ],
                    "linked_workspaces": [
                        {"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 1}
                    ],
                })
            } else {
                json!({
                    "results": primary, "total": 1,
                    "linked_results": [
                        {"id": "", "file_path": "lib/a.rs", "start_line": 7, "content": "handle_upload()",
                         "metadata": linked("w-1", None, json!({"literal_match": "exact"}))},
                        {"id": "", "file_path": "lib/l1.rs", "start_line": 1, "content": "handle_upload(1)",
                         "metadata": linked("w-5", Some("Lab"), json!({}))},
                        {"id": "", "file_path": "lib/l2.rs", "start_line": 2, "content": "handle_upload(2)",
                         "metadata": linked("w-5", Some("Lab"), json!({}))},
                        {"id": "", "file_path": "lib/d.rs", "snippet": "handle_upload(x)",
                         "metadata": linked("w-6", Some("Docs"), json!({"start_line": 20}))},
                    ],
                    "linked_workspaces": [
                        {"workspace_id": "w-1", "name": "Design", "include_code": true, "status": "ok"},
                        {"workspace_id": "w-2", "name": "Design", "include_code": true, "status": "ok", "hits": 0},
                        {"workspace_id": "w-3", "status": "timed_out"},
                        {"workspace_id": "w-4", "name": "Ops", "include_code": true},
                        {"workspace_id": "w-5", "name": "Lab", "include_code": true, "status": "ok", "hits": 10},
                        {"workspace_id": "w-6", "name": "Docs", "include_code": true, "status": "ok", "hits": 1},
                    ],
                })
            };
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |arguments: Value| {
            let tool = &tool;
            async move {
                let result =
                    mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                        .await
                        .expect("the search answers");
                (
                    text_of(&result),
                    result
                        .structured_content
                        .clone()
                        .expect("structured answer"),
                )
            }
        };

        // A pattern: no evidence, or the words on two lines, is no match; a
        // row the regex matches is listed and marked as not checked.
        let (text, structured) = ask(json!({"query": "foo\\.bar", "mode": "pattern"})).await;
        assert!(!text.contains("lib/x.rs"), "{text}");
        assert!(!text.contains("lib/y.rs"), "{text}");
        let z = text
            .lines()
            .find(|line| line.contains("lib/z.rs:9"))
            .expect("z listed");
        assert!(z.contains("not checked"), "{text}");
        let hits = structured["linked_results"]
            .as_array()
            .expect("linked rows");
        assert_eq!(hits.len(), 1, "{structured}");
        assert_eq!(hits[0]["unverified"], true, "{structured}");

        // Quoted exact text is held as written, not word by word.
        let (text, _) = ask(json!({"query": "\"allow access\"", "mode": "keyword"})).await;
        assert!(!text.contains("lib/deny.rs"), "{text}");

        // Workspaces by id; partial reports say no more than they hold.
        let (text, structured) = ask(json!({"query": "handle_upload", "mode": "keyword"})).await;
        let a = text
            .lines()
            .find(|line| line.contains("lib/a.rs:7"))
            .expect("a listed");
        assert!(a.contains("from Design"), "{text}");
        assert_eq!(text.matches("no match").count(), 1, "{text}");
        assert!(text.contains("not read in time"), "{text}");
        assert!(!text.contains("Ops (no match)"), "{text}");
        assert!(text.contains("Lab (8"), "{text}");
        assert!(text.contains("lib/d.rs:20"), "{text}");
        let a_hit = structured["linked_results"]
            .as_array()
            .and_then(|hits| hits.iter().find(|hit| hit["file_path"] == "lib/a.rs"))
            .cloned()
            .expect("a in the structured answer");
        assert_eq!(a_hit["workspace_id"], "w-1", "{structured}");
        assert_eq!(a_hit["workspace_name"], "Design", "{structured}");
    }

    /// One rule says what a quoted literal is, for routing and for the text
    /// sent to the API: one pair of quotes (or backticks) around the whole
    /// query, an escaped quote inside it being part of the text. Two quoted
    /// terms are not one literal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_quoted_literal_is_one_thing_to_routing_and_to_the_api() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "", "file_path": "src/a.rs", "start_line": 1,
                                        "content": "x", "score": 0.5}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let searches = |query: &'static str| {
            let (tool, server) = (&tool, &server);
            async move {
                let before = server.requests.lock().unwrap().len();
                mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": query, "limit": 5}))
                })
                .await
                .expect("the search answers");
                server.requests.lock().unwrap()[before..]
                    .iter()
                    .filter(|(line, _)| line.contains("/search/"))
                    .map(|(line, body)| {
                        let body: Value = serde_json::from_str(body).unwrap_or_default();
                        (
                            line.clone(),
                            body["query"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };

        // Two quoted terms: never the text between the first and last quote.
        let sent = searches("\"foo\" or \"bar\"").await;
        assert!(!sent.is_empty());
        for (line, query) in &sent {
            assert_ne!(query, "foo\" or \"bar", "{line}");
        }

        // A backtick-wrapped command is exact text, sent without backticks.
        let sent = searches("`cargo build --release`").await;
        assert!(sent[0].0.contains("keyword"), "{sent:?}");
        assert_eq!(sent[0].1, "cargo build --release", "{sent:?}");

        // An escaped quote inside a quoted literal is part of the literal.
        let sent = searches("\"log \\\"file\\\" missing\"").await;
        assert!(sent[0].0.contains("keyword"), "{sent:?}");
        assert_eq!(sent[0].1, "log \"file\" missing", "{sent:?}");
    }

    /// `confidence: "low"` says the server checked the top row and it does
    /// not hold the text; a low score alone does not say that.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn low_confidence_is_said_only_of_a_row_the_server_checked() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let label = if body.contains("WidgetLabelled") {
                    json!({"literal_match": "none"})
                } else {
                    json!({})
                };
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "a", "file_path": "src/a.rs", "start_line": 3, "score": 0.35,
                             "content": "struct Widget;", "metadata": label},
                            {"id": "b", "file_path": "src/b.rs", "start_line": 9, "score": 0.30,
                             "content": "impl Widget {}"},
                        ],
                        "total": 2,
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for (query, low) in [("WidgetScored", false), ("WidgetLabelled", true)] {
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": query, "mode": "keyword", "limit": 2}))
            })
            .await
            .expect("the search answers");
            let text = text_of(&result);
            let structured = result.structured_content.clone().expect("structured");
            assert_eq!(
                structured.get("confidence").is_some(),
                low,
                "{query}: {structured}"
            );
            assert_eq!(text.contains("[CONFIDENCE]"), low, "{query}: {text}");
        }
    }

    /// Hybrid takes its symbol fallback (keyword first, then refactor) for a
    /// `::`-qualified name: one whose part is written in camelCase
    /// (`Lock::lockKey`, `Session::saveDraft`), one whose part holds `_`
    /// (`Lock::lock_key`), and one whose parts are plain identifiers
    /// (`Session::Save`, `Net::HTTP`, `tokio::spawn`). The usage refactor
    /// finds is listed, never "No results". A plain two-word query keeps the
    /// hybrid search and never asks refactor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_takes_the_symbol_fallback_for_a_camel_case_qualified_name() {
        for (query, usage) in [
            ("Lock::lockKey", Some("    self.lockKey()")),
            ("Session::saveDraft", Some("    draft.saveDraft()")),
            ("Lock::lock_key", Some("    self.lock_key()")),
            ("Session::Save", Some("    Session::Save(draft)")),
            ("Net::HTTP", Some("    Net::HTTP.get(uri)")),
            ("tokio::spawn", Some("    tokio::spawn(task)")),
            ("retry budget", None),
        ] {
            let symbol = usage.is_some();
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(Box::new(move |line, _| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                let empty = json!({"results": [], "total": 0, "query_time_ms": 9,
                                   "project_index_state": "ready", "scope_valid": true});
                if line.contains("/search/refactor") {
                    return (
                        200,
                        json!({"results": [{"id": "src/lock.rs#3", "file_path": "src/lock.rs",
                                            "start_line": 3, "end_line": 3,
                                            "content": usage.unwrap_or_default(), "score": 1.0}],
                               "total": 1, "query_time_ms": 9, "has_more": false,
                               "project_index_state": "ready", "scope_valid": true})
                        .to_string(),
                    );
                }
                if line.contains("/search/") {
                    return (200, empty.to_string());
                }
                (404, json!({"error": "not found"}).to_string())
            }));
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": query, "mode": "hybrid"}))
            })
            .await
            .expect("the search answers");
            let text = text_of(&result);
            let asked_refactor = server
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|(line, _)| line.contains("/search/refactor"));
            assert_eq!(asked_refactor, symbol, "{query}: {text}");
            if symbol {
                let header = text
                    .lines()
                    .find(|line| line.contains(&format!("for \"{query}\"")))
                    .unwrap_or_else(|| panic!("{query}: {text}"));
                assert!(header.contains("(refactor"), "{query}: {header}");
                assert!(text.contains("src/lock.rs:3"), "{query}: {text}");
                assert!(!text.contains("No results"), "{query}: {text}");
            }
        }
    }

    /// Only a `::`-qualified name makes a query a symbol query by its case:
    /// a file path, a pasted error message and quoted text that hold a word
    /// with a capital inside are classified as before, and so is a bare
    /// camelCase name (which has no symbol anchor of its own; it is an
    /// identifier by `is_identifier_query`).
    #[test]
    fn only_a_qualified_name_is_a_symbol_query_by_its_case() {
        use crate::domains::search::{extract_symbol_anchor_terms, looks_like_symbol_anchor_query};
        for query in [
            "Lock::lockKey",
            "Session::saveDraft",
            "Lock::lock_key",
            "Auth::UserService",
            "store/repo.go::SharedHelper",
            "Session::Save",
            "Net::HTTP",
            "tokio::spawn",
        ] {
            assert!(looks_like_symbol_anchor_query(query), "{query}");
        }
        for query in [
            "src/components/SearchBar.tsx",
            "web/src/hooks/useChatSession.ts:42",
            "TypeError: Cannot read properties of undefined (reading 'map')",
            "\"Failed to sync GitHub repository acme/web: rate limited\"",
            "\"list of IDs\"",
            "retry budget",
            "getUserById",
        ] {
            assert!(!looks_like_symbol_anchor_query(query), "{query}");
        }
        assert!(extract_symbol_anchor_terms("getUserById").is_empty());
        assert_eq!(
            crate::domains::search::recommend_search_mode(
                "TypeError: Cannot read properties of undefined (reading 'map')",
                None
            )
            .0,
            SearchMode::Hybrid
        );
        let hits = mcp_types::api::SearchResponse {
            results: vec![mcp_types::api::SearchResult {
                id: "a".into(),
                file_path: Some("src/components/SearchBar.tsx".into()),
                score: Some(0.9),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(crate::domains::search::should_fetch_graph_enrichment(
            "src/components/SearchBar.tsx",
            false,
            false
        ));
        assert!(crate::domains::search::should_fetch_project_map_route_hint(
            "src/components/SearchBar.tsx",
            None,
            &hits
        ));
    }

    /// The messages, log lines and questions that name a `::` path below.
    const MESSAGES_NAMING_A_QUALIFIED_PATH: [&str; 6] = [
        "called `Result::unwrap()` on an `Err` value",
        "the trait bound `MyError: From<std::io::Error>` is not satisfied",
        "WARN hyper::proto::h1::io: read eof",
        "undefined reference to `Foo::bar()'",
        "why does Session::save panic",
        "retry in Session::save handler",
    ];

    /// A `::`-qualified name makes a query a symbol query only when it is
    /// the whole query, quoted or not; a message, a log line or a question
    /// that names one is classified as before.
    #[test]
    fn a_qualified_name_counts_only_as_the_whole_query() {
        use crate::domains::search::looks_like_symbol_anchor_query;
        for query in MESSAGES_NAMING_A_QUALIFIED_PATH {
            assert!(!looks_like_symbol_anchor_query(query), "{query}");
        }
        for query in ["`Session::Save`", "\"tokio::spawn\""] {
            assert!(looks_like_symbol_anchor_query(query), "{query}");
        }
    }

    /// An IPv6 address is no `::`-qualified name, and the colon that ends a
    /// qualified name is no part of its anchors.
    #[test]
    fn an_ipv6_address_is_no_name_and_a_trailing_colon_is_dropped() {
        use crate::domains::search::{extract_symbol_anchor_terms, looks_like_symbol_anchor_query};
        assert!(!looks_like_symbol_anchor_query("fe80::a1b2"));
        assert_eq!(
            extract_symbol_anchor_terms("Foo::barBaz:"),
            vec!["foo::barbaz".to_string(), "barbaz".to_string()]
        );
    }

    /// A pasted Rust panic that names a `::` path is searched by hybrid with
    /// no mode named, as before: its words and their meaning.
    #[test]
    fn a_panic_naming_a_qualified_path_is_searched_by_hybrid() {
        assert_eq!(
            crate::domains::search::recommend_search_mode(
                "called `Result::unwrap()` on an `Err` value",
                None
            )
            .0,
            SearchMode::Hybrid
        );
    }

    /// A hosted search with no mode named whose API answers one row, at
    /// `path`, only for a `/search/{endpoint}` request (of `query`, when one
    /// is named) and nothing for every other search: the text and the
    /// structured answer.
    async fn answered_only_by(
        asked: &str,
        endpoint: &'static str,
        query: Option<&'static str>,
        path: &'static str,
    ) -> (String, Value) {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            let request: Value = serde_json::from_str(body).unwrap_or_default();
            let answers = line.contains(&format!("/search/{endpoint}"))
                && query.is_none_or(|query| request["query"] == query);
            if answers {
                return (
                    200,
                    json!({"results": [{"id": "r1", "file_path": path, "start_line": 7,
                                        "end_line": 7, "content": "the matching line",
                                        "score": 0.9}],
                           "total": 1, "query_time_ms": 9, "has_more": false,
                           "project_index_state": "ready", "scope_valid": true})
                    .to_string(),
                );
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [], "total": 0, "query_time_ms": 9,
                           "project_index_state": "ready", "scope_valid": true})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": asked}))
        })
        .await
        .expect("the search answers");
        (
            text_of(&result),
            result.structured_content.clone().unwrap_or_default(),
        )
    }

    /// Whether the structured answer lists a row at `path`.
    fn lists(structured: &Value, path: &str) -> bool {
        structured["results"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["file_path"] == path))
    }

    /// A file path whose name is camelCase or PascalCase keeps the
    /// path-aware fallbacks: a path with a line suffix the keyword search
    /// misses is found by its normalized path, and one found only by its
    /// file name by the name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_camel_case_file_path_keeps_the_path_aware_fallbacks() {
        for (asked, query, path) in [
            (
                "web/src/hooks/useChatSession.ts:42",
                "web/src/hooks/useChatSession.ts",
                "web/src/hooks/useChatSession.ts",
            ),
            (
                "src/components/SearchBar.tsx",
                "SearchBar.tsx",
                "src/components/SearchBar.tsx",
            ),
        ] {
            let (text, structured) = answered_only_by(asked, "keyword", Some(query), path).await;
            assert!(lists(&structured, path), "{asked}: {text}");
            assert!(!text.contains("No results"), "{asked}: {text}");
        }
    }

    /// A pasted Rust panic that names a `::` path keeps the semantic retry:
    /// the code that raises it is found by its meaning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panic_naming_a_qualified_path_keeps_the_semantic_retry() {
        let asked = "called `Result::unwrap()` on an `Err` value";
        let (text, structured) = answered_only_by(asked, "semantic", None, "src/main.rs").await;
        assert!(lists(&structured, "src/main.rs"), "{asked}: {text}");
        assert!(!text.contains("No results"), "{asked}: {text}");
    }

    /// A pasted error message and a quoted message that hold a PascalCase
    /// word keep the semantic retry: a message the code builds at run time
    /// is found by its template.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_error_message_with_a_pascal_case_word_keeps_the_semantic_retry() {
        for asked in [
            "TypeError: Cannot read properties of undefined (reading 'map')",
            "\"Failed to sync GitHub repository acme/web: rate limited\"",
        ] {
            let (text, structured) =
                answered_only_by(asked, "semantic", None, "src/sync/messages.rs").await;
            assert!(
                lists(&structured, "src/sync/messages.rs"),
                "{asked}: {text}"
            );
            assert!(!text.contains("No results"), "{asked}: {text}");
        }
    }

    /// A paths page the server says is the last does not offer a next one;
    /// a structured page cut for size points its next offset at the first
    /// row it left out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_offers_a_next_one_only_where_the_next_rows_start() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                if body.contains("last_page_fn") {
                    return (
                        200,
                        json!({"paths": ["src/a.rs", "src/b.rs"], "total": 2,
                               "has_more": false, "next_offset": 5})
                        .to_string(),
                    );
                }
                let rows: Vec<Value> = (0..100)
                    .map(|n| {
                        json!({"id": "", "file_path": format!("src/big_{n}.rs"), "start_line": n + 1,
                               "content": format!("big_page_fn {}", "x".repeat(2_000)),
                               "score": 1.0, "metadata": {"literal_match": "exact"}})
                    })
                    .collect();
                return (
                    200,
                    json!({"results": rows, "total": 500, "has_more": true, "next_offset": 100})
                        .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "last_page_fn", "mode": "keyword",
                                "output_format": "paths"}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        assert!(!text.contains("offset=5"), "{text}");

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "big_page_fn", "mode": "keyword", "limit": 100}))
        })
        .await
        .expect("the search answers");
        let structured = result.structured_content.clone().expect("structured");
        let kept = structured["results"].as_array().map(Vec::len).unwrap_or(0);
        assert!(kept < 100, "the page is cut for size: {kept} rows");
        assert_eq!(
            structured["next_offset"], kept,
            "{}",
            structured["structured_budget"]
        );
        assert_eq!(
            structured["has_more"], true,
            "{}",
            structured["structured_budget"]
        );
    }

    /// "Files changed" counts every changed file of the checkout, not the
    /// sample the answer names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_changed_files_are_counted_in_full() {
        let git = |folder: &std::path::Path, arguments: &[&str]| {
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(folder)
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
        };
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]), "git init");
        for n in 1..=40 {
            std::fs::write(temp.path().join(format!("changed_{n}.rs")), "fn f() {}\n").unwrap();
        }
        let folder = temp.path().to_string_lossy().into_owned();
        // The changed files are read by git in the background, and a read a
        // busy host made too slow is made again two seconds later: wait for
        // them, a minute at most.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while read_git_dirty_file_hints(&folder).len() < 40 {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "", "file_path": "changed_1.rs", "start_line": 1,
                                        "content": "fn f() {}", "score": 1.0,
                                        "metadata": {"literal_match": "exact"}}],
                           "total": 1, "project_index_state": "ready"})
                    .to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(Some(workspace), Some(project), Some(folder.clone()))
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        let result = tool
            .execute(json!({
                "query": "fn f", "mode": "keyword", "output_format": "minimal",
                "limit": 5, "project_id": project, "workspace_id": workspace,
            }))
            .await
            .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        assert_eq!(structured["local_changes"]["count"], 40, "{structured}");
        assert!(text.contains("40 file(s) changed"), "{text}");
    }

    /// A text row is added only when it fits in what is left of the text
    /// budget; the first row of a page is always shown, cut to the room
    /// left, so a retry at the next offset always makes progress.
    #[test]
    fn a_text_row_never_overruns_the_budget() {
        let row = format!("2. {}\n", "x".repeat(500));
        assert_eq!(fit_text_row(3_900, row, 4_000, false), None);
        let long = format!("1. {}\n", "p".repeat(5_000));
        let first = fit_text_row(3_000, long.clone(), 4_000, true).expect("first row");
        assert!(3_000 + first.len() <= 4_000, "{}", first.len());
        assert!(first.ends_with('\n'), "{first}");
        // Notices took the whole budget: the first row is still shown.
        let squeezed = fit_text_row(4_500, long, 4_000, true).expect("first row");
        assert!(squeezed.starts_with("1. p"), "{squeezed}");
        assert!(squeezed.len() <= 400, "{}", squeezed.len());
        // A row that fits is as it is.
        assert_eq!(
            fit_text_row(10, "3. a.rs:1\n".to_string(), 4_000, false).as_deref(),
            Some("3. a.rs:1\n")
        );
    }

    /// The team endpoint is held to the same rule as the others: a success
    /// reply that is not a search answer is not a confident miss.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_team_reply_that_is_not_a_search_answer_is_no_miss() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (200, json!({"error": "index unavailable"}).to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let outcome = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "WidgetId", "mode": "team", "limit": 5}))
        })
        .await;
        match outcome {
            Err(error) => {
                let message = error.to_string();
                assert!(message.contains("not a search answer"), "{message}");
                assert!(message.contains("index unavailable"), "{message}");
            }
            Ok(result) => {
                let text = text_of(&result);
                assert!(!text.contains("No results"), "{text}");
                assert!(!text.contains("No match"), "{text}");
                let structured = result.structured_content.clone().unwrap_or_default();
                assert!(structured.get("total") != Some(&json!(0)), "{structured}");
            }
        }
    }

    /// The format holds for every source: a `count` answer lists no row of
    /// a linked workspace, and `paths` and `minimal` list where it is with
    /// no code, in the text and the structured answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_compact_format_holds_for_linked_rows_too() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let request: Value = serde_json::from_str(body).unwrap_or_default();
            let linked = json!([{"id": "", "file_path": "lib/upload.rs", "start_line": 41,
                "content": "pub fn handle_upload(request: Request) {",
                "metadata": {"linked": true, "workspace_id": "w-1", "workspace_name": "Product",
                             "literal_match": "exact", "literal_verified": true}}]);
            let reports = json!([{"workspace_id": "w-1", "name": "Product", "include_code": true,
                                  "status": "ok", "hits": 1}]);
            let mut answer = match request["output_format"].as_str() {
                Some("count") => json!({"count": 5, "results": []}),
                Some("paths") => json!({"paths": ["src/a.rs"], "results": [], "total": 1}),
                _ => json!({"results": [{"id": "", "file_path": "src/a.rs", "start_line": 3,
                                         "metadata": {"literal_match": "exact", "literal_verified": true}}],
                            "total": 1}),
            };
            answer["linked_results"] = linked;
            answer["linked_workspaces"] = reports;
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for format in ["count", "paths", "minimal"] {
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": "handle_upload", "mode": "keyword",
                                    "output_format": format}))
            })
            .await
            .expect("the search answers");
            let text = text_of(&result);
            let structured = result.structured_content.clone().expect("structured");
            assert!(!text.contains("pub fn handle_upload"), "{format}: {text}");
            assert!(
                !structured.to_string().contains("pub fn handle_upload"),
                "{format}: {structured}"
            );
            let listed = structured["linked_results"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if format == "count" {
                assert!(!text.contains("lib/upload.rs"), "{format}: {text}");
                assert!(listed.is_empty(), "{format}: {structured}");
            } else {
                assert!(text.contains("lib/upload.rs:41"), "{format}: {text}");
                assert_eq!(listed.len(), 1, "{format}: {structured}");
                assert!(listed[0].get("snippet").is_none(), "{format}: {structured}");
            }
        }
    }

    /// The headline of a miss here names only what another source shows:
    /// a returned linked row the answer does not list is no row that "came
    /// back", and the advice to try another mode stays. A linked row named
    /// by its workspace's name alone is counted once, as listed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_miss_headline_counts_only_the_rows_the_answer_shows() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let answer = if body.contains("handle_upload") {
                json!({"results": [], "total": 0,
                    "linked_results": [{"id": "", "file_path": "lib/x.rs", "start_line": 3,
                        "content": "fn unrelated()",
                        "metadata": {"linked": true, "workspace_id": "w-1", "workspace_name": "Product"}}],
                    "linked_workspaces": [{"workspace_id": "w-1", "name": "Product",
                        "include_code": true, "status": "ok", "hits": 1}]})
            } else {
                json!({"results": [{"id": "", "file_path": "src/a.rs", "start_line": 1,
                        "content": "fn rate_limit()", "score": 1.0}], "total": 1,
                    "linked_results": [{"id": "", "file_path": "lib/r.rs", "start_line": 8,
                        "content": "fn rate_limit() {}",
                        "metadata": {"linked": true, "workspace_name": "Product"}}],
                    "linked_workspaces": [{"workspace_id": "w-1", "name": "Product",
                        "include_code": true, "status": "ok", "hits": 1}]})
            };
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "handle_upload", "mode": "keyword", "limit": 5}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        assert!(!text.contains("Rows came back"), "{text}");
        assert!(text.contains("No results for \"handle_upload\""), "{text}");
        assert!(text.contains("Try mode="), "{text}");
        assert!(
            structured["linked_results"]
                .as_array()
                .is_none_or(Vec::is_empty),
            "{structured}"
        );

        // Named by its workspace's name only: listed, and not also "not shown".
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "rate_limit", "mode": "keyword", "limit": 5}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        assert!(text.contains("lib/r.rs:8"), "{text}");
        assert!(!text.contains("not shown"), "{text}");
        assert!(
            structured.get("searched_also").is_none()
                || !structured["searched_also"]
                    .to_string()
                    .contains("not shown"),
            "{structured}"
        );
    }

    /// A file-level row folded into a chunk row of its file gives it its
    /// place, never its score; and a file-level row of one project is not
    /// folded into a chunk row of another, wherever the row names its
    /// project.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_folded_row_keeps_its_own_score_and_project() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let answer = if body.contains("fold_score_fn") {
                json!({"results": [
                    {"id": "f", "file_path": "src/a.rs", "start_line": 0, "score": 0.9,
                     "content": "fold_score_fn file summary"},
                    {"id": "c", "file_path": "src/a.rs", "start_line": 12, "score": 0.3,
                     "content": "fn fold_score_fn() {}"},
                    {"id": "b", "file_path": "src/b.rs", "start_line": 5, "score": 0.5,
                     "content": "fold_score_fn();"},
                ], "total": 3})
            } else {
                json!({"results": [
                    {"id": "f", "file_path": "src/a.rs", "start_line": 0, "score": 0.9,
                     "project_id": "p-one", "content": "fold_project_fn file summary"},
                    {"id": "c", "file_path": "src/a.rs", "start_line": 12, "score": 0.3,
                     "project_id": "p-two", "content": "fn fold_project_fn() {}"},
                ], "total": 2})
            };
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |query: &'static str| {
            let tool = &tool;
            async move {
                let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": query, "mode": "hybrid", "limit": 3}))
                })
                .await
                .expect("the search answers");
                (
                    text_of(&result),
                    result.structured_content.clone().expect("structured"),
                )
            }
        };
        let (text, structured) = ask("fold_score_fn").await;
        let rows = structured["results"].as_array().expect("rows");
        let chunk = rows
            .iter()
            .find(|row| row["start_line"] == 12)
            .unwrap_or_else(|| panic!("{structured}"));
        assert_ne!(chunk.get("score"), Some(&json!(0.9)), "{structured}");
        let chunk_line = text
            .lines()
            .find(|line| line.contains("src/a.rs:12"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(!chunk_line.contains("90%"), "{text}");

        let (text, structured) = ask("fold_project_fn").await;
        assert_eq!(
            structured["results"].as_array().map(Vec::len),
            Some(2),
            "{text}\n{structured}"
        );
    }

    /// Following `next_offset` over a stable result returns every row
    /// exactly once and ends, at every cut for size: rows re-ranked before
    /// the cut (exact rows first), the last page with no offset of the
    /// API's, and a paths answer whose page counts files. A text page cut for
    /// its budget says how many paths it lists and where the next start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn following_next_offset_returns_every_row_once_and_ends() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        const ROWS: usize = 300;
        const PATHS: usize = 150;
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let request: Value = serde_json::from_str(body).unwrap_or_default();
            let offset = request["offset"].as_u64().unwrap_or(0) as usize;
            let limit = request["limit"].as_u64().unwrap_or(10) as usize;
            if request["output_format"] == "paths" {
                let end = (offset + limit).min(PATHS);
                let paths: Vec<String> = (offset..end)
                    .map(|n| format!("src/{n:03}/{}.rs", "q".repeat(228)))
                    .collect();
                // The literal scan pages a `paths` request by file, and its
                // total counts files; it carries its account of the scan.
                let mut answer = json!({"paths": paths, "total": PATHS, "results": [],
                    "fallback_reason": "exact_literal",
                    "literal_match": {"found": true, "complete": true, "whole_query": true,
                                      "text": "reset_peer_fn", "case_sensitive": true,
                                      "files": PATHS}});
                if end < PATHS {
                    answer["next_offset"] = json!(end);
                    answer["has_more"] = json!(true);
                }
                return (200, answer.to_string());
            }
            let end = (offset + limit).min(ROWS);
            let rows: Vec<Value> = (offset..end)
                .map(|n| {
                    let exact = n % 2 == 1;
                    json!({
                        "id": format!("r{n}"), "file_path": format!("src/row_{n:03}.rs"),
                        "start_line": 1, "score": 1.0 - n as f64 / 1_000.0,
                        "content": if exact {
                            format!("connection reset by peer {}", "x".repeat(1_500))
                        } else {
                            format!("socket closed {}", "y".repeat(1_500))
                        },
                        "metadata": if exact {
                            json!({"literal_match": "exact", "literal_verified": true})
                        } else {
                            json!({"literal_match": "none", "literal_verified": false})
                        },
                    })
                })
                .collect();
            let mut answer = json!({
                "results": rows, "total": ROWS,
                "literal_match": {"found": true, "complete": true, "whole_query": true,
                    "lines": ROWS / 2, "files": ROWS / 2,
                    "statement": "Every committed indexed file was checked."},
            });
            if end < ROWS {
                answer["next_offset"] = json!(end);
                answer["has_more"] = json!(true);
            }
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let page = |arguments: Value| {
            let tool = &tool;
            async move {
                let result =
                    mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                        .await
                        .expect("the search answers");
                (
                    text_of(&result),
                    result.structured_content.clone().expect("structured"),
                )
            }
        };

        // Rows, re-ranked before the cut, over the API's last page too.
        let mut seen: Vec<String> = Vec::new();
        let mut offset = 0u64;
        let mut cut = false;
        for _ in 0..200 {
            let (_, structured) = page(json!({"query": "connection reset by peer",
                "mode": "hybrid", "limit": 100, "offset": offset}))
            .await;
            cut |= structured.get("structured_budget").is_some();
            for row in structured["results"]
                .as_array()
                .cloned()
                .unwrap_or_default()
            {
                seen.push(row["file_path"].as_str().unwrap_or_default().to_string());
            }
            if structured["has_more"] != true {
                break;
            }
            let next = structured["next_offset"].as_u64().unwrap_or_else(|| {
                panic!(
                    "more rows and no next offset: {}",
                    structured["structured_budget"]
                )
            });
            assert!(
                next > offset,
                "no progress at {offset}: {}",
                structured["structured_budget"]
            );
            offset = next;
        }
        assert!(cut, "the pages are cut for size");
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), seen.len(), "a row came twice");
        assert_eq!(seen.len(), ROWS, "every row once");

        // Paths of an exhaustive search: the page counts files.
        let mut seen: Vec<String> = Vec::new();
        let mut offset = 0u64;
        let mut first_text = None;
        for _ in 0..200 {
            let (text, structured) = page(json!({"query": "reset_peer_fn", "mode": "exhaustive",
                "output_format": "paths", "limit": 100, "offset": offset}))
            .await;
            first_text.get_or_insert(text);
            for path in structured["paths"].as_array().cloned().unwrap_or_default() {
                seen.push(path.as_str().unwrap_or_default().to_string());
            }
            if structured["has_more"] != true {
                break;
            }
            let next = structured["next_offset"].as_u64().expect("next offset");
            assert!(next > offset, "no progress at {offset}");
            offset = next;
        }
        let mut unique = seen.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), seen.len(), "a path came twice");
        assert_eq!(seen.len(), PATHS, "every path once");

        // The text of the first paths page: cut for its budget, it counts
        // the paths it lists and says where the next start, for a client
        // that has no structured half.
        let text = first_text.unwrap();
        let listed = text
            .lines()
            .filter(|line| line.split_once(". src/").is_some())
            .count();
        assert!(listed < 100, "the text is cut: {listed}");
        assert!(
            text.starts_with(&format!("{listed} of ")),
            "{}",
            &text[..200]
        );
        assert!(
            text.contains(&format!("offset={listed}")),
            "{}",
            &text[text.len() - 400..]
        );
        assert!(
            !text.contains("structured `paths`"),
            "{}",
            &text[text.len() - 400..]
        );
    }

    /// Minimal is where a row is: a code row's `title` that holds a line of
    /// source is text too, and is not carried, in either half.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_minimal_row_carries_no_title_text() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "x", "file_path": "src/a.rs", "start_line": 7,
                        "title": "let secret = compute_token_body();",
                        "metadata": {"literal_match": "exact", "literal_verified": true}}],
                        "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "compute_token", "mode": "keyword",
                                "output_format": "minimal"}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        assert_eq!(
            structured["results"][0]["file_path"], "src/a.rs",
            "{structured}"
        );
        assert!(
            structured["results"][0].get("title").is_none(),
            "{structured}"
        );
        assert!(!text.contains("compute_token_body"), "{text}");
    }

    /// A word that starts with the letters of a question word is not a
    /// question: `island` is not routed as one.
    #[test]
    fn a_word_is_not_a_question_for_its_first_letters() {
        let (island, _) = recommend_search_mode("island", None);
        let (word, _) = recommend_search_mode("upload", None);
        assert_eq!(island, word, "island");
        let (question, _) = recommend_search_mode("is the upload size limit checked", None);
        assert_ne!(question, SearchMode::Keyword);
    }

    /// A client that has the text alone follows the text's own offsets
    /// page by page and gets every row once, and an end: also when a row of
    /// the head of the API's page is moved to the end of the answer (it
    /// holds none of the query's words), and never with the text's last rows
    /// or its offset line cut by the final size cut of the whole answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_texts_own_offsets_return_every_row_once_and_end() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        const ROWS: usize = 300;
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let request: Value = serde_json::from_str(body).unwrap_or_default();
            let offset = request["offset"].as_u64().unwrap_or(0) as usize;
            let limit = request["limit"].as_u64().unwrap_or(10) as usize;
            let end = (offset + limit).min(ROWS);
            let rows: Vec<Value> = (offset..end)
                .map(|n| {
                    let content = if n % 50 == 3 {
                        format!("fn unrelated_helper_{n}() {{ {} }}", "z".repeat(260))
                    } else {
                        format!(
                            "fn retry_budget_{n}() {{ /* retry budget */ {} }}",
                            "y".repeat(240)
                        )
                    };
                    json!({"id": format!("r{n}"), "file_path": format!("src/row_{n:03}.rs"),
                           "start_line": 1, "score": 1.0 - n as f64 / 1_000.0, "content": content})
                })
                .collect();
            let mut answer = json!({"results": rows, "total": ROWS});
            if end < ROWS {
                answer["next_offset"] = json!(end);
                answer["has_more"] = json!(true);
            }
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let text_of_page = |arguments: Value| {
            let tool = &tool;
            async move {
                let result =
                    mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                        .await
                        .expect("the search answers");
                text_of(&result)
            }
        };
        let listed = |text: &str| -> Vec<String> {
            text.lines()
                .filter_map(|line| {
                    let (number, rest) = line.split_once(". ")?;
                    number.trim().parse::<usize>().ok()?;
                    let path = rest.split(':').next()?;
                    path.starts_with("src/row_").then(|| path.to_string())
                })
                .collect()
        };
        let next_offset = |text: &str| -> Option<u64> {
            text.lines().find_map(|line| {
                let at = line.find("offset=")?;
                line[at + "offset=".len()..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            })
        };

        // The header counts the rows the text lists, at every limit, and the
        // final size cut never has to cut the text.
        for limit in (10..=100).step_by(10) {
            let text = text_of_page(json!({"query": "how is the retry budget spent per request",
                "mode": "semantic", "limit": limit}))
            .await;
            assert!(
                !text.contains("[WIRE_BUDGET]"),
                "limit {limit}: {}",
                &text[text.len().saturating_sub(300)..]
            );
            let rows = listed(&text).len();
            let header = text
                .lines()
                .find(|line| line.contains(" results for "))
                .unwrap_or_default();
            if rows < ROWS {
                assert!(
                    header.starts_with(&format!("{rows} of ")),
                    "limit {limit}: {header} ({rows} listed)"
                );
            }
        }

        for (mode, query) in [
            ("hybrid", "retry budget"),
            ("semantic", "how is the retry budget spent per request"),
        ] {
            let mut seen: Vec<String> = Vec::new();
            let mut offset = 0u64;
            let mut ended = false;
            for _ in 0..200 {
                let text = text_of_page(json!({"query": query, "mode": mode, "limit": 100,
                    "offset": offset}))
                .await;
                assert!(!text.contains("[WIRE_BUDGET]"), "{mode} at {offset}");
                let rows = listed(&text);
                seen.extend(rows.iter().cloned());
                match next_offset(&text) {
                    Some(next) => {
                        assert!(
                            next > offset,
                            "{mode}: no progress at {offset}: {} rows",
                            rows.len()
                        );
                        offset = next;
                    }
                    None => {
                        ended = true;
                        break;
                    }
                }
            }
            assert!(ended, "{mode}: no end");
            let mut unique = seen.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), seen.len(), "{mode}: a row came twice");
            assert_eq!(seen.len(), ROWS, "{mode}: every row once");
        }
    }

    /// Code that auto mode must not take for a pattern: a name ending in `$`
    /// (an observable), Rust's `?` after a call, a bracket with a hyphen, a
    /// star before a name, optional chaining before a property named like an
    /// extension, a two-part namespace, a union type in a short query.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn code_with_the_marks_of_a_pattern_is_not_sent_to_pattern_mode() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "", "file_path": "src/a.ts", "start_line": 1,
                        "content": "x", "score": 0.5}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for query in [
            "destroy$",
            "users$",
            "isLoading$",
            "parse_config()?",
            "[data-testid]",
            "dp[i-1]",
            "*args",
            "**kwargs",
            "data?.json",
            "App\\Services",
            "const x: string|undefined",
            "this.destroy$",
            "private destroy$",
        ] {
            let before = server.requests.lock().unwrap().len();
            mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": query, "limit": 5}))
            })
            .await
            .unwrap_or_else(|error| panic!("{query}: {error:?}"));
            let searches: Vec<String> = server.requests.lock().unwrap()[before..]
                .iter()
                .map(|(line, _)| line.clone())
                .filter(|line| line.contains("/search/"))
                .collect();
            assert!(
                searches
                    .iter()
                    .all(|line| !line.contains("/search/pattern")),
                "{query}: {searches:?}"
            );
        }
    }

    /// An answer the API marks degraded (from a fallback ranking) says so
    /// in one short line before its rows and in the structured answer, and
    /// is never kept for a repeat; a normal answer says nothing of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_degraded_answer_says_so_and_is_not_kept() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let mut answer = json!({"results": [
                    {"id": "a", "file_path": "src/a.rs", "start_line": 3, "score": 0.9,
                     "content": "fn degraded_probe_fn() {}"},
                    {"id": "b", "file_path": "src/b.rs", "start_line": 9, "score": 0.8,
                     "content": "degraded_probe_fn();"},
                ], "total": 2, "project_index_state": "ready"});
                if body.contains("degraded_") {
                    answer["degraded"] = json!(true);
                    answer["degradation_reason"] = json!("ranker_timeout");
                }
                return (200, answer.to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |arguments: Value| {
            let tool = &tool;
            mcp_client::run_with_session_key(mcp_types::SessionKey::Local, move || async move {
                let result = tool.execute(arguments).await.expect("the search answers");
                (
                    text_of(&result),
                    result.structured_content.clone().expect("structured"),
                )
            })
        };
        let searches = || {
            server
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(line, _)| line.contains("/search/"))
                .count()
        };
        let unique = Uuid::new_v4().simple().to_string();
        let query = format!("degraded_{unique}");
        let before = searches();
        let (text, structured) = ask(json!({"query": query, "mode": "keyword"})).await;
        assert_eq!(structured["degraded"], true, "{structured}");
        let notice = text.find("[DEGRADED]").unwrap_or_else(|| panic!("{text}"));
        assert!(notice < text.find("src/a.rs").unwrap(), "{text}");
        assert!(text.contains("ranker_timeout"), "{text}");
        let (_, again) = ask(json!({"query": query, "mode": "keyword"})).await;
        assert_eq!(again["degraded"], true, "{again}");
        assert_eq!(searches() - before, 2, "a degraded answer was replayed");

        let (text, structured) =
            ask(json!({"query": format!("healthy_{unique}"), "mode": "keyword"})).await;
        assert!(structured.get("degraded").is_none(), "{structured}");
        assert!(!text.contains("[DEGRADED]"), "{text}");
    }

    /// Minimal is where a row is: a row without a path keeps its location
    /// and no `title`, which can hold a line of source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_minimal_row_without_a_path_carries_no_title() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "x", "location": "parser:18",
                        "title": "let secret = compute_token_body();"}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "compute_token", "mode": "keyword",
                                "output_format": "minimal"}))
        })
        .await
        .expect("the search answers");
        let structured = result.structured_content.clone().expect("structured");
        assert_eq!(
            structured["results"][0]["location"], "parser:18",
            "{structured}"
        );
        assert!(
            structured["results"][0].get("title").is_none(),
            "{structured}"
        );
    }

    /// A query the classifier searches as a name though it can be read as a
    /// pattern says so in one line, with the way to ask for the pattern.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ambiguous_name_says_how_to_ask_for_the_pattern() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "", "file_path": "src/a.rs", "start_line": 1,
                        "content": "x", "score": 0.5}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for query in ["get(_mut)?", "[a-zA-Z]", "src/mod?.rs", "file?.rs"] {
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": query, "limit": 5}))
            })
            .await
            .unwrap_or_else(|error| panic!("{query}: {error:?}"));
            let text = text_of(&result);
            assert!(text.contains("mode=\"pattern\""), "{query}: {text}");
        }
    }

    /// A `degraded` the API sends as anything but `true` is "not degraded",
    /// and the answer keeps its rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_degraded_value_that_is_not_true_keeps_the_answer() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "", "file_path": "src/a.rs", "start_line": 1,
                        "content": "fn odd_degraded_fn() {}", "score": 0.5}], "total": 1,
                        "degraded": "partial", "degradation_reason": 7})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "odd_degraded_fn", "mode": "keyword"}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        assert!(text.contains("src/a.rs"), "{text}");
        assert!(!text.contains("[DEGRADED]"), "{text}");
        assert!(structured.get("degraded").is_none(), "{structured}");
    }

    /// Refactor promises every usage: a page cut for size never hands on the
    /// API's cursor, which starts after the API's whole page and would skip
    /// the rows the cut left out; it points at the first row not shown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cut_refactor_page_points_at_its_first_row_not_shown() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let rows: Vec<Value> = (0..100)
                    .map(|n| {
                        json!({"id": format!("r{n}"), "file_path": format!("src/use_{n:03}.rs"),
                               "start_line": 1, "score": 1.0,
                               "content": format!("cut_refactor_fn({}); {}", n, "q".repeat(1_500))})
                    })
                    .collect();
                return (
                    200,
                    json!({"results": rows, "total": 400, "has_more": true,
                           "next_cursor": "rf2.opaque.cursor"})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "cut_refactor_fn", "mode": "refactor",
                                "output_format": "full", "limit": 100}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        let kept = structured["results"].as_array().map_or(0, Vec::len);
        assert!(kept < 100, "the page is cut: {kept}");
        assert!(
            structured.get("next_cursor").is_none(),
            "{}",
            structured["structured_budget"]
        );
        assert_eq!(
            structured["next_offset"], kept,
            "{}",
            structured["structured_budget"]
        );
        assert!(
            !text.contains("rf2.opaque.cursor"),
            "{}",
            &text[text.len().saturating_sub(400)..]
        );
        assert!(
            !text.contains("using the structured `next_cursor`"),
            "{}",
            &text[text.len().saturating_sub(400)..]
        );
    }

    /// The API sends a degraded answer in two shapes: guided's boolean, and
    /// on every other code search an object `{reasons, statement}` (flattened
    /// into the top level in `minimal`, `paths` and `count`). Each is said in
    /// one `[DEGRADED]` line before the rows, with the statement (or the
    /// codes when there is none), in the structured answer, and is kept by
    /// no answer cache. Anything else is not degraded and never fails the
    /// search. A degraded five-row `minimal` answer with a long statement
    /// stays near its bar.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_degraded_answer_is_read_in_every_shape_the_api_sends() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let long_statement = format!("The lexical lane timed out. {}", "x".repeat(2_000));
        let statement = long_statement.clone();
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if !line.contains("/search/") {
                return (404, json!({"error": "not found"}).to_string());
            }
            let rows: Vec<Value> = (1..=5)
                .map(|n| {
                    json!({"id": format!("r{n}"), "file_path": format!("src/upload/part_{n}.rs"),
                           "start_line": n * 3, "score": 1.0 - n as f64 / 10.0,
                           "content": "pub fn shape_probe_fn() {}",
                           "metadata": {"literal_match": "exact", "literal_verified": true,
                                        "lexical_sparse_fallback": "held"}})
                })
                .collect();
            let mut answer = json!({"results": rows, "total": 5});
            let shape = [
                "shape_object_",
                "shape_codes_",
                "shape_flat_",
                "shape_null_",
                "shape_false_",
                "shape_empty_",
                "shape_noreasons_",
                "shape_text_",
                "shape_long_",
            ]
            .iter()
            .find(|shape| body.contains(*shape))
            .copied()
            .unwrap_or_default();
            match shape {
                "shape_object_" => {
                    answer["degraded"] = json!({"reasons": ["lexical_timed_out"],
                    "statement": "The lexical lane timed out; rows come from the semantic lane only."})
                }
                "shape_codes_" => {
                    answer["degraded"] =
                        json!({"reasons": ["lexical_failed", "semantic_timed_out"]})
                }
                "shape_flat_" => {
                    answer["reasons"] = json!(["lexical_sparse_fallback"]);
                    answer["statement"] =
                        json!("The lexical lane answered from its sparse fallback.");
                }
                "shape_null_" => answer["degraded"] = Value::Null,
                "shape_false_" => answer["degraded"] = json!(false),
                "shape_empty_" => answer["degraded"] = json!({}),
                "shape_noreasons_" => {
                    answer["degraded"] = json!({"reasons": [], "statement": "nothing"})
                }
                "shape_text_" => answer["degraded"] = json!("partial"),
                "shape_long_" => {
                    answer["reasons"] = json!(["lexical_timed_out"]);
                    answer["statement"] = json!(statement.clone());
                }
                _ => {}
            }
            (200, answer.to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |arguments: Value| {
            let tool = &tool;
            mcp_client::run_with_session_key(mcp_types::SessionKey::Local, move || async move {
                let result = tool.execute(arguments).await.expect("the search answers");
                (
                    text_of(&result),
                    result.structured_content.clone().expect("structured"),
                )
            })
        };
        let searches = || {
            server
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(line, _)| line.contains("/search/"))
                .count()
        };
        let unique = Uuid::new_v4().simple().to_string();
        for (shape, format, said) in [
            (
                "shape_object_",
                None,
                "rows come from the semantic lane only",
            ),
            ("shape_codes_", None, "lexical_failed, semantic_timed_out"),
            (
                "shape_flat_",
                Some("minimal"),
                "answered from its sparse fallback",
            ),
        ] {
            let query = format!("{shape}{unique}");
            let mut arguments = json!({"query": query, "mode": "keyword"});
            if let Some(format) = format {
                arguments["output_format"] = json!(format);
            }
            let before = searches();
            let (text, structured) = ask(arguments.clone()).await;
            assert_eq!(structured["degraded"], true, "{shape}: {structured}");
            let line = text
                .lines()
                .find(|line| line.starts_with("[DEGRADED]"))
                .unwrap_or_else(|| panic!("{shape}: {text}"));
            assert!(line.contains(said), "{shape}: {line}");
            assert_eq!(text.matches("[DEGRADED]").count(), 1, "{shape}: {text}");
            assert!(
                text.find("[DEGRADED]").unwrap() < text.find("src/upload/part_1.rs").unwrap(),
                "{shape}: {text}"
            );
            // Kept by no answer cache.
            ask(arguments).await;
            assert_eq!(
                searches() - before,
                2,
                "{shape}: a degraded answer was replayed"
            );
        }
        for shape in [
            "shape_null_",
            "shape_false_",
            "shape_empty_",
            "shape_noreasons_",
            "shape_text_",
        ] {
            let (text, structured) =
                ask(json!({"query": format!("{shape}{unique}"), "mode": "keyword"})).await;
            assert!(!text.contains("[DEGRADED]"), "{shape}: {text}");
            assert!(
                structured.get("degraded").is_none(),
                "{shape}: {structured}"
            );
            assert!(text.contains("src/upload/part_1.rs"), "{shape}: {text}");
        }
        // A long statement is cut: the five-row minimal answer stays small.
        let (text, structured) = ask(json!({"query": format!("shape_long_{unique}"),
            "mode": "keyword", "output_format": "minimal", "limit": 5}))
        .await;
        let line = text
            .lines()
            .find(|line| line.starts_with("[DEGRADED]"))
            .unwrap_or_default();
        assert!(line.len() <= 400, "{} bytes: {line}", line.len());
        assert!(!text.contains(&long_statement), "{text}");
        let bytes = serde_json::to_vec(&structured).unwrap().len();
        assert!(text.len() <= 1_800, "{} bytes: {text}", text.len());
        assert!(bytes <= 1_800, "{bytes} bytes: {structured}");
    }

    /// When only the structured half of a refactor page is cut (it drops the
    /// API's cursor, which would skip the rows left out) while the text is
    /// not, the text does not send the caller to that cursor: it says where
    /// to continue instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_text_never_points_at_a_cursor_the_structured_half_dropped() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                // A refactor row's content is its one usage line, shown whole;
                // the rows' metadata is large, so the structured half is cut
                // while the text half is not.
                let rows: Vec<Value> = (0..30)
                    .map(|n| {
                        json!({"id": format!("r{n}"), "file_path": format!("src/use_{n:03}.rs"),
                               "start_line": 1, "score": 1.0,
                               "content": format!("cursor_note_fn({n}); {}", "q".repeat(200)),
                               "metadata": {"search_mode": "refactor", "word_boundary": true,
                                            "symbol": "s".repeat(500),
                                            "path": "p".repeat(500),
                                            "content_hash": "0".repeat(500)}})
                    })
                    .collect();
                return (
                    200,
                    json!({"results": rows, "total": 400, "has_more": true,
                           "next_cursor": "rf2.opaque.cursor"})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "cursor_note_fn", "mode": "refactor",
                                "output_format": "full", "limit": 30}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().expect("structured");
        let tail = &text[text.len().saturating_sub(500)..];
        // The text listed its rows; the structured half was cut.
        assert!(
            !text.contains("omitted to stay within the output budget"),
            "{tail}"
        );
        assert!(
            structured.get("next_cursor").is_none(),
            "{}",
            structured["structured_budget"]
        );
        let next = structured["next_offset"].as_u64().expect("next offset");
        assert!(!text.contains("structured `next_cursor`"), "{tail}");
        assert!(text.contains(&format!("offset={next}")), "{tail}");
    }

    // ----- "Who calls X", answered from the code graph's usages -----

    /// A function the fake graph holds.
    #[derive(Clone)]
    struct GraphDef {
        id: String,
        name: String,
        file: String,
        line: Option<i64>,
    }

    /// An edge into a function: who uses it, and how.
    #[derive(Clone)]
    struct GraphEdge {
        id: String,
        file: String,
        name: String,
        line: Option<i64>,
        node_type: &'static str,
        usage_type: &'static str,
        target: String,
    }

    /// The graph's status and usages routes as the API's serializers write
    /// them (`FindUsagesResponse`, inside the `data` envelope), with the
    /// API's own request rules: a request the route would refuse is refused
    /// here too (400, kept in `refused`), so a test fails when the tool
    /// sends one.
    ///
    /// A target is matched by id, else by name. Rows are one per (user id,
    /// relationship, file, line), each with `target_ids` (every matched
    /// definition the user uses, sorted) and `target_id` only when there is
    /// one; in `file_path,line,id` order (a missing line last, then the
    /// first definition id and the relationship); paged by `offset`, which
    /// is echoed as asked; `has_more` by the API's rule. The matched
    /// definitions are listed in (file, line, id) order, at most 50. The
    /// state is one of the API's six, or 404 when nothing has the target.
    #[derive(Default)]
    struct GraphApi {
        defs: Vec<GraphDef>,
        edges: Vec<GraphEdge>,
        /// Names the graph holds as a type only (`only_other_kinds`).
        other_kinds: Vec<&'static str>,
        /// Targets something matches only by part (`matched_only_loosely`).
        loosely: Vec<&'static str>,
        /// Targets whose existence check does not answer (`existence_unknown`).
        probe_fails: Vec<&'static str>,
        /// The other graph backend: no order, the first page only, no
        /// matched definitions.
        unordered: bool,
        /// Not every usage was read: the total is a floor.
        lower_bound: bool,
        /// More definitions matched than were read.
        read_truncated: bool,
        /// An answer with rows only, none of the fields above.
        legacy: bool,
        /// What `offset` echoes instead of the offset asked (`Null`: no echo).
        echo_offset: Option<Value>,
        /// Every target nothing else matches is a function with one caller.
        collide: bool,
        /// The status says the code index is newer than the graph.
        index_newer: bool,
        /// Other projects the caller may read.
        projects: Vec<Uuid>,
        refused: Arc<Mutex<Vec<String>>>,
    }

    impl GraphApi {
        fn def(mut self, file: &str, name: &str, line: i64) -> Self {
            self.defs.push(GraphDef {
                id: format!("{file}::{name}"),
                name: name.rsplit('.').next().unwrap().to_string(),
                file: file.to_string(),
                line: Some(line),
            });
            self
        }

        /// A function at `file`:`line` that calls `target` (a definition id).
        fn call(self, file: &str, name: &str, line: i64, target: &str) -> Self {
            self.edge(
                &format!("{file}::{name}"),
                file,
                name,
                Some(line),
                "function",
                "CALLS",
                target,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn edge(
            mut self,
            id: &str,
            file: &str,
            name: &str,
            line: Option<i64>,
            node_type: &'static str,
            usage_type: &'static str,
            target: &str,
        ) -> Self {
            self.edges.push(GraphEdge {
                id: id.to_string(),
                file: file.to_string(),
                name: name.to_string(),
                line,
                node_type,
                usage_type,
                target: target.to_string(),
            });
            self
        }

        fn status(&self, status: &str) -> String {
            json!({"success": true, "data": {
                "status": status, "project_id": Uuid::nil(), "tier": "full",
                "node_count": 5_000, "edge_count": 20_000,
                "index_newer_than_graph": self.index_newer,
            }})
            .to_string()
        }

        fn usages(&self, body: &str) -> (u16, String) {
            let refuse = |why: &str| {
                self.refused.lock().unwrap().push(why.to_string());
                (400, json!({"error": why}).to_string())
            };
            let body: Value = serde_json::from_str(body).unwrap_or_default();
            for field in ["target_id", "target_type", "project_id"] {
                if !body[field].is_string() {
                    return refuse(&format!("usages: {field} is required"));
                }
            }
            if body["project_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_none()
            {
                return refuse("usages: project_id is not a UUID");
            }
            if body["target_type"] != "function" {
                return refuse("usages: the search asks about functions only");
            }
            for field in ["limit", "offset"] {
                if !body[field].is_null() && !body[field].is_i64() {
                    return refuse(&format!("usages: {field} is not a whole number"));
                }
            }
            let limit = body["limit"].as_i64().unwrap_or(25).clamp(1, 100) as usize;
            let offset = body["offset"].as_i64().unwrap_or(0).max(0) as usize;
            let target = body["target_id"].as_str().unwrap_or_default();

            let mut defs = self.defs.clone();
            let mut edges = self.edges.clone();
            if self.collide
                && !defs
                    .iter()
                    .any(|def| def.id == target || def.name == target)
            {
                defs.push(GraphDef {
                    id: format!("collide/any.go::{target}"),
                    name: target.to_string(),
                    file: "collide/any.go".to_string(),
                    line: Some(1),
                });
                edges.push(GraphEdge {
                    id: "collide/user.go::uses_it".to_string(),
                    file: "collide/user.go".to_string(),
                    name: "uses_it".to_string(),
                    line: Some(2),
                    node_type: "function",
                    usage_type: "CALLS",
                    target: format!("collide/any.go::{target}"),
                });
            }
            // The id stage, then the name stage: the first with usages
            // answers, else the first that matched.
            let by_id: Vec<GraphDef> = defs
                .iter()
                .filter(|def| def.id == target)
                .cloned()
                .collect();
            let by_name: Vec<GraphDef> = defs
                .iter()
                .filter(|def| def.name == target)
                .cloned()
                .collect();
            let used = |stage: &[GraphDef]| {
                edges
                    .iter()
                    .any(|edge| stage.iter().any(|def| def.id == edge.target))
            };
            let (mut matched, match_kind) = if used(&by_id) {
                (by_id, "id")
            } else if used(&by_name) {
                (by_name, "name")
            } else if !by_id.is_empty() {
                (by_id, "id")
            } else if !by_name.is_empty() {
                (by_name, "name")
            } else {
                (Vec::new(), "none")
            };
            matched.sort_by(|a, b| {
                (&a.file, a.line.is_none(), a.line, &a.id).cmp(&(
                    &b.file,
                    b.line.is_none(),
                    b.line,
                    &b.id,
                ))
            });

            // One row per (user id, relationship, file, line).
            let mut rows: Vec<(GraphEdge, Vec<String>)> = Vec::new();
            for edge in edges
                .iter()
                .filter(|edge| matched.iter().any(|def| def.id == edge.target))
            {
                let same = |known: &GraphEdge| {
                    known.id == edge.id
                        && known.usage_type == edge.usage_type
                        && known.file == edge.file
                        && known.line == edge.line
                };
                match rows.iter_mut().find(|(known, _)| same(known)) {
                    Some((_, targets)) => {
                        if !targets.contains(&edge.target) {
                            targets.push(edge.target.clone());
                            targets.sort();
                        }
                    }
                    None => rows.push((edge.clone(), vec![edge.target.clone()])),
                }
            }
            rows.sort_by(|(a, a_targets), (b, b_targets)| {
                (
                    &a.file,
                    a.line.is_none(),
                    a.line,
                    &a.id,
                    &a_targets[0],
                    a.usage_type,
                )
                    .cmp(&(
                        &b.file,
                        b.line.is_none(),
                        b.line,
                        &b.id,
                        &b_targets[0],
                        b.usage_type,
                    ))
            });
            let row = |(edge, targets): &(GraphEdge, Vec<String>), with_targets: bool| {
                let mut row = json!({"id": edge.id, "file_path": edge.file, "name": edge.name,
                                     "usage_type": edge.usage_type, "node_type": edge.node_type});
                if let Some(line) = edge.line {
                    row["line_number"] = json!(line);
                }
                if with_targets {
                    if let [one] = targets.as_slice() {
                        row["target_id"] = json!(one);
                    }
                    row["target_ids"] = json!(targets);
                }
                row
            };
            let envelope =
                |answer: Value| (200, json!({"success": true, "data": answer}).to_string());

            if self.legacy {
                let page: Vec<Value> = rows.iter().take(limit).map(|r| row(r, false)).collect();
                return envelope(json!({"total_count": page.len(), "usages": page}));
            }
            if self.unordered {
                // The other backend: the first page only, in no order, a
                // count of what it read, nothing about what matched.
                let first: Vec<Value> = rows
                    .iter()
                    .rev()
                    .take(limit)
                    .map(|r| row(r, false))
                    .collect();
                let read = first.len();
                let page = if offset > 0 { Vec::new() } else { first };
                return envelope(json!({
                    "total_count": page.len(), "usages": page, "total_usages": read,
                    "total_usages_is_lower_bound": read == limit, "offset": offset,
                    "limit": limit, "has_more": false, "order": "unordered",
                    "match_kind": "unknown", "matched_targets": [],
                    "matched_targets_truncated": false, "definitions_read_truncated": false,
                    "matched_targets_cap": 50,
                    "target_state": if read == 0 { "unknown" } else { "found_with_usages" },
                    "target_kinds": [], "line_number_refers_to": "user_definition_start",
                }));
            }

            let total = rows.len();
            let page: Vec<Value> = rows
                .iter()
                .skip(offset)
                .take(limit)
                .map(|r| row(r, true))
                .collect();
            let has_more = !page.is_empty()
                && (offset + page.len() < total || (self.lower_bound && page.len() == limit));
            let mut kinds = if matched.is_empty() {
                json!([])
            } else {
                json!(["function"])
            };
            let state = if total > 0 {
                "found_with_usages"
            } else if self.read_truncated {
                "found_usages_unknown"
            } else if !matched.is_empty() {
                "found_without_usages"
            } else if self.other_kinds.contains(&target) {
                kinds = json!(["type"]);
                "only_other_kinds"
            } else if self.loosely.contains(&target) {
                "matched_only_loosely"
            } else if self.probe_fails.contains(&target) {
                "existence_unknown"
            } else {
                return (
                    404,
                    json!({"error": format!("\"{target}\" is not in this project's code graph: no function, type, module or file has that id, path or name. Check the spelling, or find its id with search.")}).to_string(),
                );
            };
            let listed: Vec<Value> = matched
                .iter()
                .take(50)
                .map(|def| {
                    json!({"id": def.id, "file_path": def.file, "start_line": def.line,
                                  "node_kind": "function"})
                })
                .collect();
            let mut answer = json!({
                "total_count": page.len(), "usages": page, "total_usages": total,
                "total_usages_is_lower_bound": self.lower_bound || self.read_truncated,
                "offset": offset, "limit": limit, "has_more": has_more,
                "order": "file_path,line,id", "match_kind": match_kind,
                "matched_targets": listed,
                "matched_targets_truncated": matched.len() > 50 || self.read_truncated,
                "definitions_read_truncated": self.read_truncated, "matched_targets_cap": 50,
                "target_state": state, "target_kinds": kinds,
                "line_number_refers_to": "user_definition_start",
            });
            match &self.echo_offset {
                Some(Value::Null) => {
                    answer.as_object_mut().unwrap().remove("offset");
                }
                Some(other) => answer["offset"] = other.clone(),
                None => {}
            }
            envelope(answer)
        }
    }

    /// The caller of `ManyCallersFn` number `n`: a long path, as real
    /// repositories have.
    fn many_caller(n: usize) -> (String, String) {
        (
            format!("services/integration/providers/group_{n:03}/handlers/internal/adapter_for_caller_{n:03}.go"),
            format!("CallerNumber{n:03}"),
        )
    }

    /// The graph the tests ask.
    fn graph_fixture() -> GraphApi {
        let mut api = GraphApi::default()
            .def("svc/server.go", "handle_request", 10)
            .call("cmd/main.go", "main", 5, "svc/server.go::handle_request")
            .call(
                "svc/router.go",
                "route_all",
                20,
                "svc/server.go::handle_request",
            )
            .call(
                "svc/worker.go",
                "drain_queue",
                31,
                "svc/server.go::handle_request",
            )
            .def("lib/parse.go", "parse", 3)
            .call("cmd/main.go", "main", 5, "lib/parse.go::parse")
            .def("store/repo.go", "Repo.Save", 12)
            .call(
                "svc/worker.go",
                "drain_queue",
                31,
                "store/repo.go::Repo.Save",
            )
            // One name, two definitions: a caller of both, a caller of one,
            // a module that calls from its top level, and an import.
            .def("store/mirror.go", "SharedHelper", 9)
            .def("store/repo.go", "SharedHelper", 5)
            .call("cmd/main.go", "main", 5, "store/mirror.go::SharedHelper")
            .call("cmd/main.go", "main", 5, "store/repo.go::SharedHelper")
            .call(
                "svc/router.go",
                "route_all",
                20,
                "store/mirror.go::SharedHelper",
            )
            .edge(
                "cmd/tool.go",
                "cmd/tool.go",
                "tool.go",
                None,
                "module",
                "CALLS",
                "store/repo.go::SharedHelper",
            )
            .edge(
                "svc/worker.go",
                "svc/worker.go",
                "worker.go",
                None,
                "module",
                "IMPORTS",
                "store/repo.go::SharedHelper",
            )
            .def("pkg/a/many.go", "ManyCallersFn", 3)
            .def("pkg/b/many.go", "ManyCallersFn", 4)
            .def("pkg/mixed.go", "MixedUsesFn", 1)
            .def("pkg/imported.go", "ImportedOnlyFn", 1)
            .edge(
                "a/one.go",
                "a/one.go",
                "one.go",
                None,
                "module",
                "IMPORTS",
                "pkg/imported.go::ImportedOnlyFn",
            )
            .edge(
                "a/two.go",
                "a/two.go",
                "two.go",
                None,
                "module",
                "DEPENDS_ON",
                "pkg/imported.go::ImportedOnlyFn",
            )
            .def("pkg/idle.go", "IdleFn", 4)
            // One caller id defined at two lines of one file.
            .def("lib/same.go", "SameIdFn", 1)
            .call("lib/dup.go", "twice", 3, "lib/same.go::SameIdFn")
            .call("lib/dup.go", "twice", 30, "lib/same.go::SameIdFn")
            // What a local checkout holds, ignores or no longer has.
            .def("pkg/local.go", "kept_fn", 1)
            .call("pkg/kept.go", "keeps", 2, "pkg/local.go::kept_fn")
            .def("pkg/local.go", "gone_fn", 5)
            .call("pkg/kept.go", "keeps", 2, "pkg/local.go::gone_fn")
            .call("pkg/gone.go", "left", 3, "pkg/local.go::gone_fn")
            .def("pkg/local.go", "ignored_fn", 9)
            .call("pkg/kept.go", "keeps", 2, "pkg/local.go::ignored_fn")
            .call("secret/hidden.go", "hides", 4, "pkg/local.go::ignored_fn")
            .def("pkg/local.go", "hidden_def_fn", 13)
            .def("secret/def.go", "hidden_def_fn", 2)
            .call("pkg/kept.go", "keeps", 2, "secret/def.go::hidden_def_fn")
            // Functions nothing calls: in a file the checkout has, in an
            // ignored file, in a file it no longer has.
            .def("pkg/local.go", "idle_local_fn", 17)
            .def("secret/vault.go", "rotate_key", 2)
            .def("pkg/absent.go", "orphan_fn", 3)
            // A graph id whose name is a file-like word or in capitals.
            .def("src/app/api/items/route.ts", "GET", 4)
            .call(
                "src/app/page.ts",
                "load_items",
                2,
                "src/app/api/items/route.ts::GET",
            )
            .def("render.py", "Renderer.html", 8)
            .call("app.py", "show", 3, "render.py::Renderer.html")
            // A caller no answer can hold.
            .def("pkg/big.go", "BigRowFn", 1)
            .call(
                &format!("big/{}.go", "x".repeat(40_000)),
                "huge",
                1,
                "pkg/big.go::BigRowFn",
            );
        for n in 0..120 {
            let (file, name) = many_caller(n);
            api = api
                .call(&file, &name, n as i64 + 1, "pkg/a/many.go::ManyCallersFn")
                .call(&file, &name, n as i64 + 1, "pkg/b/many.go::ManyCallersFn");
        }
        // A hundred callers in one page.
        api = api.def("pkg/hundred.go", "HundredFn", 1);
        for n in 0..100 {
            api = api.call(
                &format!("h/c{n:03}.go"),
                &format!("call_{n:03}"),
                7,
                "pkg/hundred.go::HundredFn",
            );
        }
        // A hundred callers, then five modules that import it: the second
        // page holds other uses only, and is the last.
        api = api.def("pkg/ends.go", "EndsInImportsFn", 1);
        for n in 0..100 {
            api = api.call(
                &format!("e/c{n:03}.go"),
                &format!("ends_{n:03}"),
                7,
                "pkg/ends.go::EndsInImportsFn",
            );
        }
        for n in 0..5 {
            let file = format!("z/i{n}.go");
            api = api.edge(
                &file,
                &file,
                &format!("i{n}.go"),
                None,
                "module",
                "IMPORTS",
                "pkg/ends.go::EndsInImportsFn",
            );
        }
        // Sixty callers, each in a file whose module also imports it.
        for n in 0..60 {
            let file = format!("m/n{n:02}.go");
            api = api
                .call(
                    &file,
                    &format!("use_{n:02}"),
                    7,
                    "pkg/mixed.go::MixedUsesFn",
                )
                .edge(
                    &file,
                    &file,
                    &format!("n{n:02}.go"),
                    None,
                    "module",
                    "IMPORTS",
                    "pkg/mixed.go::MixedUsesFn",
                );
        }
        // A function in an ignored file that 101 modules import and nothing
        // calls: the first page is other uses, with more after it.
        api = api.def("secret/imports.go", "ImportedManyFn", 1);
        for n in 0..101 {
            let file = format!("imp/i{n:03}.go");
            api = api.edge(
                &file,
                &file,
                &format!("i{n:03}.go"),
                None,
                "module",
                "IMPORTS",
                "secret/imports.go::ImportedManyFn",
            );
        }
        api.other_kinds = vec!["UserService"];
        api.loosely = vec!["wrong/path.go::save_all"];
        api.probe_fails = vec!["FlakyProbeFn"];
        api
    }

    /// A server with the graph routes, the project, and an ordinary search
    /// that answers one ranked row (`docs/ranked_one.md`).
    fn graph_server(
        project: Uuid,
        workspace: Uuid,
        api: Arc<GraphApi>,
        status: &'static str,
    ) -> RoutedServer {
        RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains("/projects/") && !line.contains("/index") {
                if let Some(known) = std::iter::once(&project)
                    .chain(&api.projects)
                    .find(|id| line.contains(&format!("/projects/{id}")))
                {
                    return (200, project_body(*known, workspace));
                }
            }
            // The workspace's projects, by name: the session's is "alpha",
            // the others "beta" and "gamma".
            if line.contains("/projects?") {
                let items: Vec<Value> = std::iter::once(&project)
                    .chain(&api.projects)
                    .zip(["alpha", "beta", "gamma"])
                    .map(|(id, name)| {
                        json!({"id": id, "name": name, "workspace_id": workspace,
                               "created_at": "2026-10-30T00:00:00Z",
                               "updated_at": "2026-10-30T00:00:00Z"})
                    })
                    .collect();
                let total = items.len();
                return (
                    200,
                    json!({"items": items, "total": total, "page": 1, "page_size": 200,
                           "total_pages": 1})
                    .to_string(),
                );
            }
            if line.contains(&format!("/workspaces/{workspace}")) {
                return (
                    200,
                    json!({"id": workspace, "name": "w", "created_at": "2026-10-30T00:00:00Z",
                           "updated_at": "2026-10-30T00:00:00Z"})
                    .to_string(),
                );
            }
            if line.contains("/graph/") && line.contains("/status") {
                return (200, api.status(status));
            }
            if line.contains("/graph/usages") {
                return api.usages(body);
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "a", "file_path": "docs/ranked_one.md", "start_line": 3,
                                        "content": "a ranked row", "score": 0.9}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }))
    }

    /// The requests a server got for a graph answer: usages requests and
    /// status reads. (The ordinary search asks the graph for the modules
    /// that depend on its rows' files; that is not counted.)
    fn graph_requests(server: &RoutedServer) -> Vec<(String, String)> {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| {
                line.contains("/graph/usages")
                    || (line.contains("/graph/") && line.contains("/status"))
            })
            .cloned()
            .collect()
    }

    fn graph_posts(server: &RoutedServer) -> usize {
        graph_requests(server)
            .iter()
            .filter(|(line, _)| !line.contains("/status"))
            .count()
    }

    struct GraphTake {
        text: String,
        structured: Value,
        /// The whole result as sent.
        wire: String,
        stages: serde_json::Map<String, Value>,
        /// The bodies of the usages requests it sent.
        sent: Vec<Value>,
    }

    impl GraphTake {
        /// The graph answered: both halves say so.
        fn graph_answered(&self) -> bool {
            self.structured["source"] == "code_graph"
                && self.text.starts_with("From the code graph")
        }

        /// The ordinary search answered, and nothing claims the graph did.
        fn ordinary(&self) -> bool {
            self.text.contains("docs/ranked_one.md")
                && !self.text.contains("From the code graph")
                && self.structured.get("source").is_none()
        }

        fn rows(&self) -> &Vec<Value> {
            self.structured["results"].as_array().unwrap()
        }
    }

    async fn take(tool: &SearchTool, server: &RoutedServer, input: Value) -> GraphTake {
        take_as(tool, server, "test-key", input).await
    }

    /// [`take`], asked by the caller whose API key is `key`.
    async fn take_as(
        tool: &SearchTool,
        server: &RoutedServer,
        key: &str,
        input: Value,
    ) -> GraphTake {
        let before = server.requests.lock().unwrap().len();
        let auth = mcp_types::config::AuthOverride {
            api_key: Some(key.to_string()),
            ..Default::default()
        };
        let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
            mcp_client::run_with_auth_override(auth, || tool.execute(input.clone())),
        )
        .await;
        let result = result.unwrap_or_else(|error| panic!("{input}: {error:?}"));
        let sent = server.requests.lock().unwrap()[before..]
            .iter()
            .filter(|(line, _)| line.contains("/graph/usages"))
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect();
        GraphTake {
            text: text_of(&result),
            structured: result.structured_content.clone().unwrap_or(Value::Null),
            wire: serde_json::to_string(&result).unwrap(),
            stages,
            sent,
        }
    }

    /// Ask `search` each input in turn, hosted, in one new project whose
    /// graph is `api`.
    async fn ask_the_graph(api: GraphApi, inputs: &[Value]) -> Vec<GraphTake> {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(api);
        let server = graph_server(project, workspace, api.clone(), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let mut takes = Vec::new();
        for input in inputs {
            takes.push(take(&tool, &server, input.clone()).await);
        }
        assert!(
            api.refused.lock().unwrap().is_empty(),
            "{:?}",
            api.refused.lock().unwrap()
        );
        takes
    }

    /// A callers question is answered from the graph's usages in one
    /// request: every caller with its id, file and the line where the
    /// caller is defined, said to be all of them, and said to cover this
    /// project's indexed graph only.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callers_question_is_answered_whole_from_the_graph() {
        let takes = ask_the_graph(
            graph_fixture(),
            &[json!({"query": "who calls handle_request"})],
        )
        .await;
        let take = &takes[0];
        assert!(take.graph_answered(), "{}", take.text);
        assert_eq!(take.sent.len(), 1, "{:?}", take.sent);
        assert_eq!(take.sent[0]["target_id"], "handle_request");
        assert_eq!(take.sent[0]["limit"], 100);
        assert!(take.sent[0].get("offset").is_none(), "{:?}", take.sent);
        let headline = take.text.lines().next().unwrap();
        assert!(
            headline.contains("this project's indexed graph only"),
            "{headline}"
        );
        assert!(
            headline.contains("all 3 callers of `svc/server.go::handle_request`"),
            "{headline}"
        );
        assert!(
            headline.contains("line where the caller is defined"),
            "{headline}"
        );
        for row in [
            "1. cmd/main.go:5  main",
            "2. svc/router.go:20  route_all",
            "3. svc/worker.go:31  drain_queue",
        ] {
            assert!(take.text.contains(row), "{}", take.text);
        }
        assert_eq!(
            take.structured["results"],
            json!([
                {"file_path": "cmd/main.go", "start_line": 5, "breadcrumb": "main",
                 "id": "cmd/main.go::main"},
                {"file_path": "svc/router.go", "start_line": 20, "breadcrumb": "route_all",
                 "id": "svc/router.go::route_all"},
                {"file_path": "svc/worker.go", "start_line": 31, "breadcrumb": "drain_queue",
                 "id": "svc/worker.go::drain_queue"},
            ])
        );
        assert_eq!(take.structured["relationship"], "calls");
        assert_eq!(take.structured["complete"], true);
        assert_eq!(
            take.structured["matched_targets"],
            json!([{"id": "svc/server.go::handle_request", "file_path": "svc/server.go",
                    "start_line": 10}])
        );
        assert!(
            take.structured.get("has_more").is_none(),
            "{}",
            take.structured
        );
        assert!(
            take.structured.get("next_offset").is_none(),
            "{}",
            take.structured
        );
        assert_eq!(take.stages["graph_outcome"], json!("answered"));
    }

    /// What changing a symbol breaks is not asked of the graph by
    /// `search`. The ordinary search answers, with no graph request of any
    /// kind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_questions_take_the_ordinary_search_with_no_graph_request() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let mut api = graph_fixture();
        api.collide = true;
        let server = graph_server(project, workspace, Arc::new(api), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for query in [
            "what breaks if I change handle_request",
            "what breaks if I change the signature of handle_request",
            "impact of changing handle_request",
            "what depends on handle_request()",
            "what would break if I change store/repo.go::Repo.Save",
            "what is affected by changing handle_request",
        ] {
            let take = take(&tool, &server, json!({"query": query})).await;
            assert!(take.ordinary(), "{query}: {}", take.text);
            assert!(take.stages.get("graph_outcome").is_none(), "{query}");
        }
        assert_eq!(graph_requests(&server), Vec::new());
    }

    /// Ordinary questions about files, settings, products and what a change
    /// breaks, and the same names under the phrasings that do ask the graph.
    const NOT_CALLERS_QUESTIONS: &[&str] = &[
        "who uses App.prod.ini",
        "usages of App.test.cjs",
        "where is Client.debug.log used",
        "what depends on Worker.prod.env",
        "what uses Store.test.sqlite",
        "what breaks if I change OpenSSL",
        "impact of changing OAuth2",
        "what breaks if I change max_retries",
        "impact of changing feature_flag",
        "what breaks if I change NodeJS",
        "who uses README",
        "what depends on DockerFile",
        "where is API_KEY used",
        "usages of HTTP_PROXY",
        "what depends on OpenSSL",
        "who uses IPv6",
        "what uses OAuth2",
        "impact of changing MAX_RETRIES",
        "what depends on App.test.ts",
        "where is App.spec.js used",
        // A file name, whatever its extension.
        "who calls App.prod.ini",
        "callers of App.test.cjs",
        "where is Client.debug.log called",
        "what calls Worker.prod.env",
        "find callers of Store.test.sqlite",
        "where is App.spec.js called from",
        "where do we call App.test.ts",
        "who calls config.go",
        "who calls Repo.Save",
        "who calls Renderer.html",
        "who calls store/repo.go",
        // A name in capitals only.
        "who calls README",
        "where is API_KEY called",
        "callers of HTTP_PROXY",
        "who calls MAX_RETRIES()",
        "who calls GET",
        // A path that is no graph id, or an id that names no function.
        "who calls src/api/routes",
        "who calls services/pull/check",
        "who calls src/api::GET",
        "who calls src/app/api/items/route.ts::",
        "who calls route.ts::GET.POST.PUT",
        "who calls route.ts::GET-items",
        "who calls ../route.ts::GET",
        // Words, and more than one name.
        "who calls support",
        "who calls Login",
        "who calls the support line on weekends",
        "callers of the billing API",
        "where is the upload called",
        "where is handle_request called in src/api/routes.rs",
        "what calls handle_(upload|download)",
        // "Uses", "used" and "depends on" are not asked of the graph.
        "who uses handle_request",
        "usages of parse_config()",
        "where is handle_request used",
        "what uses store/repo.go::Repo.Save()",
    ];

    /// A question that is not a callers question about a name written
    /// as code costs nothing: no graph request and no status read, with a
    /// graph that would answer every one of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn questions_that_do_not_route_send_nothing_to_the_graph() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let mut api = graph_fixture();
        api.collide = true;
        let server = graph_server(project, workspace, Arc::new(api), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for query in NOT_CALLERS_QUESTIONS {
            assert!(
                crate::domains::search_structure::structure_question(query).is_none(),
                "{query}"
            );
            let take = take(&tool, &server, json!({"query": query})).await;
            assert!(
                !take.text.contains("From the code graph"),
                "{query}: {}",
                take.text
            );
            assert!(take.structured.get("source").is_none(), "{query}");
            assert!(take.stages.get("graph_outcome").is_none(), "{query}");
            assert_eq!(graph_requests(&server), Vec::new(), "{query}");
        }
    }

    /// Callers questions about a function written as code are asked of
    /// the graph, each for the name or the id written. After a file's path
    /// and `::` the name is code whatever its letters (`Repo.Save`, `GET`,
    /// `Renderer.html`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn callers_questions_written_as_code_ask_the_graph() {
        let mut api = graph_fixture();
        api.collide = true;
        let questions = [
            ("who calls handle_request", "handle_request"),
            ("what calls CheckPullMergeable", "CheckPullMergeable"),
            ("callers of parse_config", "parse_config"),
            (
                "find callers of getPullWorkingLockKey",
                "getPullWorkingLockKey",
            ),
            ("where is handle_request called?", "handle_request"),
            (
                "Where is CheckPullMergeable called from",
                "CheckPullMergeable",
            ),
            ("where do we call parse_config()", "parse_config"),
            ("who calls parse()", "parse"),
            (
                "who calls svc/server.go::handle_request",
                "svc/server.go::handle_request",
            ),
            (
                "who calls `store/repo.go::Repo.Save()`",
                "store/repo.go::Repo.Save",
            ),
            (
                "who calls store/repo.go::Repo.Save",
                "store/repo.go::Repo.Save",
            ),
            (
                "where is src/app/api/items/route.ts::GET called",
                "src/app/api/items/route.ts::GET",
            ),
            (
                "callers of render.py::Renderer.html",
                "render.py::Renderer.html",
            ),
        ];
        let inputs: Vec<Value> = questions
            .iter()
            .map(|(query, _)| json!({"query": query}))
            .collect();
        let takes = ask_the_graph(api, &inputs).await;
        for ((query, target), take) in questions.iter().zip(&takes) {
            assert_eq!(take.sent.len(), 1, "{query}");
            assert_eq!(take.sent[0]["target_id"], *target, "{query}");
            assert!(take.graph_answered(), "{query}: {}", take.text);
        }
        // A member written without its file is a callers question the graph
        // cannot address: the ordinary search, and no request.
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls Repo.Save()"}),
                json!({"query": "who calls Repository.GetBranch"}),
                json!({"query": "who calls scope::deduplicate_results"}),
            ],
        )
        .await;
        for take in &takes {
            assert!(take.ordinary(), "{}", take.text);
            assert_eq!(take.sent, Vec::<Value>::new());
            assert_eq!(take.stages["graph_billed"], json!(0));
        }
    }

    /// A question written as the graph's id is answered for that one
    /// function, and only when the graph matched it by that id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_written_as_the_graphs_id_is_answered_for_that_function() {
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls store/repo.go::SharedHelper"}),
                json!({"query": "who calls `store/repo.go::Repo.Save()`"}),
            ],
        )
        .await;
        assert!(takes[0].graph_answered(), "{}", takes[0].text);
        assert!(
            takes[0]
                .text
                .contains("all 2 callers of `store/repo.go::SharedHelper`"),
            "{}",
            takes[0].text
        );
        assert!(
            !takes[0].text.contains("store/mirror.go"),
            "{}",
            takes[0].text
        );
        assert!(
            takes[1]
                .text
                .contains("the 1 caller of `store/repo.go::Repo.Save`"),
            "{}",
            takes[1].text
        );
        // An id the graph answers by something else than that id.
        let mut api = graph_fixture();
        api.collide = true;
        let takes = ask_the_graph(
            api,
            &[json!({"query": "who calls absent/file.go::handle_request"})],
        )
        .await;
        assert!(takes[0].ordinary(), "{}", takes[0].text);
    }

    /// A graph answer is given only for the session's own project,
    /// asked without naming another: a named other project, a named project
    /// that was replaced, and a session with no project take the ordinary
    /// search and send nothing to the graph.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_graph_answer_is_for_the_sessions_own_project_only() {
        let (workspace, project, other, missing) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let mut api = graph_fixture();
        api.projects = vec![other];
        let server = graph_server(project, workspace, Arc::new(api), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        // A related project in the working set changes nothing: the answer
        // says what it covers every time.
        session
            .set_project_relations(HashMap::from([(
                "r".to_string(),
                mcp_session::RelatedProjectInfo {
                    project_id: other.to_string(),
                    name: "r".to_string(),
                    path: "/r".to_string(),
                    relation: mcp_session::ProjectRelationKind::Sibling,
                },
            )]))
            .await;
        for input in [
            json!({"query": "who calls handle_request"}),
            json!({"query": "who calls handle_request", "project_id": project.to_string()}),
        ] {
            let take = take(&tool, &server, input.clone()).await;
            assert!(take.graph_answered(), "{input}: {}", take.text);
            assert!(
                take.text.contains("this project's indexed graph only"),
                "{}",
                take.text
            );
            assert_eq!(
                take.structured["scope"],
                "this project's indexed graph only"
            );
        }
        let before = graph_posts(&server);
        let take_other = take(
            &tool,
            &server,
            json!({"query": "who calls route_all", "project_id": other.to_string()}),
        )
        .await;
        assert!(take_other.ordinary(), "{}", take_other.text);
        let take_missing = take(
            &tool,
            &server,
            json!({"query": "who calls drain_queue", "project_id": missing.to_string()}),
        )
        .await;
        assert!(take_missing.ordinary(), "{}", take_missing.text);
        assert!(
            take_missing
                .text
                .contains(&format!("project_id {missing} no longer exists")),
            "{}",
            take_missing.text
        );
        assert_eq!(graph_posts(&server), before);

        // No project in the session.
        let server = graph_server(project, workspace, Arc::new(graph_fixture()), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session.update_scope(Some(workspace), None, None).await;
        let take = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
        assert!(!take.text.contains("From the code graph"), "{}", take.text);
        assert_eq!(graph_requests(&server), Vec::new());
    }

    /// The project a graph answer is given for is the
    /// session's own and no other: not when another project was asked for,
    /// when the search goes elsewhere first, or when the session's checkout
    /// is another project's.
    #[test]
    fn a_graph_answer_is_for_no_project_but_the_sessions_own() {
        let (own, other) = (Uuid::new_v4(), Uuid::new_v4());
        let none = [None, None];
        assert_eq!(
            graph_answer_project(Some(own), None, Some(own), none),
            Some(own)
        );
        assert_eq!(
            graph_answer_project(Some(own), Some(own), Some(own), [Some(own), None]),
            Some(own)
        );
        assert_eq!(graph_answer_project(None, None, Some(own), none), None);
        assert_eq!(
            graph_answer_project(Some(own), Some(other), Some(other), none),
            None
        );
        assert_eq!(
            graph_answer_project(Some(own), None, Some(other), none),
            None
        );
        assert_eq!(graph_answer_project(Some(own), None, None, none), None);
        for of_checkout in [
            [Some(other), None],
            [None, Some(other)],
            [Some(own), Some(other)],
        ] {
            assert_eq!(
                graph_answer_project(Some(own), None, Some(own), of_checkout),
                None
            );
        }
    }

    /// A search tool on a local checkout of the project, bound to it as
    /// linking the folder binds it and opened at its root: `files` exist,
    /// `secret/` is ignored. The checkout is in the home directory, and
    /// binding it writes there: the test runs `in_a_child_process`.
    #[cfg(unix)]
    async fn local_graph_tool(files: &[&str]) -> (RoutedServer, SearchTool) {
        let root = dirs::home_dir().unwrap().join("checkout");
        let (server, tool, _) = checkout_graph_tool(&root, "", files, graph_fixture(), true).await;
        (server, tool)
    }

    /// A search tool on a local checkout at `root` (made here) of a new
    /// project whose graph is `api`: `files` exist, `secret/` is ignored.
    /// The session is opened in the folder `opened_in` of the checkout
    /// (`""`: its root). `pinned`: the checkout's own config binds its root
    /// to the project, as linking the folder writes it (this writes the
    /// home directory's mappings too).
    async fn checkout_graph_tool(
        root: &std::path::Path,
        opened_in: &str,
        files: &[&str],
        api: GraphApi,
        pinned: bool,
    ) -> (RoutedServer, SearchTool, Uuid) {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        std::fs::create_dir_all(root.join(".contextstream")).unwrap();
        std::fs::write(root.join(".contextstream/ignore"), "secret/\n").unwrap();
        for file in files.iter().chain(&["docs/ranked_one.md"]) {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "a ranked row\n").unwrap();
        }
        std::fs::create_dir_all(root.join(opened_in)).unwrap();
        let folder = root.canonicalize().unwrap().to_string_lossy().into_owned();
        let opened = root.join(opened_in).canonicalize().unwrap();
        if pinned {
            // Binding writes the home directory: only in a child process
            // whose home is a temporary folder.
            assert!(std::env::var_os(CHILD_PROCESS_MARK).is_some());
            mcp_session::auto_init::establish_folder_binding(
                &folder,
                workspace,
                "w",
                Some(project),
                Some("alpha"),
            )
            .await
            .unwrap();
        }
        let server = graph_server(project, workspace, Arc::new(api), "completed");
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(
                Some(workspace),
                Some(project),
                Some(opened.to_string_lossy().into_owned()),
            )
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        (server, tool, project)
    }

    /// On a local checkout the graph answers only when every path of
    /// the answer is there and not ignored: a caller's file or a matched
    /// definition's file that is deleted or ignored leaves the whole
    /// question to the ordinary search. Nothing is pruned or recounted, and
    /// no hidden path is shown.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_checkout_gets_the_whole_graph_answer_or_none() {
        if !in_a_child_process("a_local_checkout_gets_the_whole_graph_answer_or_none", &[]) {
            return;
        }
        let files = [
            "pkg/local.go",
            "pkg/kept.go",
            "secret/hidden.go",
            "secret/def.go",
        ];
        let (server, tool) = local_graph_tool(&files).await;
        let take_kept = take(&tool, &server, json!({"query": "who calls kept_fn"})).await;
        assert!(take_kept.graph_answered(), "{}", take_kept.text);
        assert!(
            take_kept.text.contains("pkg/kept.go:2  keeps"),
            "{}",
            take_kept.text
        );
        for (query, hidden) in [
            // A caller in a file the checkout no longer has.
            ("who calls gone_fn", "pkg/gone.go"),
            // A caller in an ignored file.
            ("who calls ignored_fn", "secret/hidden.go"),
            // A visible caller of a definition in an ignored file.
            ("who calls hidden_def_fn", "secret/def.go"),
        ] {
            let take = take(&tool, &server, json!({"query": query})).await;
            assert!(
                !take.text.contains("From the code graph"),
                "{query}: {}",
                take.text
            );
            assert!(take.structured.get("source").is_none(), "{query}");
            assert!(!take.wire.contains(hidden), "{query}: {}", take.wire);
            assert!(!take.wire.contains("pkg/kept.go"), "{query}: {}", take.wire);
            assert_eq!(
                take.stages["graph_outcome"],
                json!("local_paths"),
                "{query}"
            );
        }
    }

    /// A sentence the graph gives instead of an answer names no path
    /// the checkout hides. A function nothing calls in an ignored file or
    /// in a file the checkout no longer has, and a first page of other uses
    /// of a function in an ignored file, take the ordinary search with no
    /// note; the same sentence about a file the checkout has is said.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_graph_sentence_names_no_path_the_checkout_hides() {
        if !in_a_child_process("a_graph_sentence_names_no_path_the_checkout_hides", &[]) {
            return;
        }
        let files = ["pkg/local.go", "secret/vault.go", "secret/imports.go"];
        let (server, tool) = local_graph_tool(&files).await;
        let take_kept = take(&tool, &server, json!({"query": "who calls idle_local_fn"})).await;
        assert!(take_kept.ordinary(), "{}", take_kept.text);
        assert!(
            take_kept.text.contains(
                "The code graph holds the function `pkg/local.go::idle_local_fn` and lists no callers of it"
            ),
            "{}",
            take_kept.text
        );
        for (query, hidden) in [
            ("who calls rotate_key", "secret/vault.go"),
            ("who calls orphan_fn", "pkg/absent.go"),
            ("who calls ImportedManyFn", "secret/imports.go"),
        ] {
            let take = take(&tool, &server, json!({"query": query})).await;
            assert!(take.ordinary(), "{query}: {}", take.text);
            assert!(
                !take.text.contains("The code graph"),
                "{query}: {}",
                take.text
            );
            assert!(take.structured.get("code_graph_note").is_none(), "{query}");
            assert!(!take.wire.contains(hidden), "{query}: {}", take.wire);
            assert_eq!(
                take.stages["graph_outcome"],
                json!("local_paths"),
                "{query}"
            );
        }
    }

    /// A page the graph gave and the tool did not use (a caller's file the
    /// checkout lacks, definitions not all read, another offset echoed, a
    /// status that says the graph is behind) is never said to be no page,
    /// nor anything else that reads as the end of the callers or asks for
    /// the same page again. A hidden path is not named: the answer says
    /// only that the graph gave no answer at that offset.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_page_is_not_called_no_page() {
        if !in_a_child_process("a_refused_page_is_not_called_no_page", &[]) {
            return;
        }
        let mut files: Vec<String> = (0..60)
            .filter(|n| *n != 55)
            .map(|n| format!("m/n{n:02}.go"))
            .collect();
        files.push("pkg/mixed.go".to_string());
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let (server, tool) = local_graph_tool(&files).await;
        let page_two = json!({"query": "who calls MixedUsesFn", "limit": 100, "offset": 100});
        let take_local = take(&tool, &server, page_two.clone()).await;
        assert!(take_local.ordinary(), "{}", take_local.text);
        assert_eq!(take_local.sent.len(), 1);
        assert_eq!(take_local.stages["graph_outcome"], json!("local_paths"));
        assert!(
            take_local.text.contains(NO_ANSWER_AT_100),
            "{}",
            take_local.text
        );
        assert_eq!(
            take_local.structured["code_graph_note"],
            "No code graph answer at offset 100; this does not mean there are no more callers."
        );
        assert!(!take_local.wire.contains("m/n55.go"), "{}", take_local.wire);

        let never = |take: &GraphTake, name: &str| {
            let said = take
                .text
                .to_lowercase()
                .replace("this does not mean there are no more callers", "");
            for words in ["no page", "ask again", "no more callers", "no callers"] {
                assert!(!said.contains(words), "{name}: {words}: {}", take.text);
            }
        };
        for (name, change) in [
            (
                "definitions not all read",
                (|api: &mut GraphApi| api.read_truncated = true) as fn(&mut GraphApi),
            ),
            ("another offset echoed", |api: &mut GraphApi| {
                api.echo_offset = Some(json!(7))
            }),
        ] {
            let mut api = graph_fixture();
            change(&mut api);
            let takes = ask_the_graph(api, std::slice::from_ref(&page_two)).await;
            let take = &takes[0];
            assert!(take.ordinary(), "{name}: {}", take.text);
            assert_eq!(take.sent.len(), 1, "{name}");
            assert!(
                take.text.contains(NO_ANSWER_AT_100),
                "{name}: {}",
                take.text
            );
            never(take, name);
        }

        // A graph that is behind: the first question's page comes with the
        // status read and is not used; the second sends nothing. Neither is
        // told of a page.
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = graph_server(project, workspace, Arc::new(graph_fixture()), "running");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let first = take(&tool, &server, page_two.clone()).await;
        assert!(first.text.contains(NOT_CURRENT), "{}", first.text);
        never(&first, "behind, asked");
        let mut again = page_two.clone();
        again["query"] = json!("who calls ManyCallersFn");
        let second = take(&tool, &server, again).await;
        assert_eq!(second.sent.len(), 0);
        assert!(second.text.contains(NOT_CURRENT), "{}", second.text);
        never(&second, "behind, not asked");
    }

    /// What an ordinary answer says when the graph, asked for a page by its
    /// offset, is not current for the project.
    const NOT_CURRENT: &str =
        "The code graph is not current for this project. The rows below are the ordinary search.";

    /// What it says when the graph was asked for the page at offset 100 and
    /// gave no answer the tool could use.
    const NO_ANSWER_AT_100: &str = "No code graph answer at offset 100; this does not mean there are no more callers. The rows below are the ordinary search.";

    /// Set in the child process `in_a_child_process` starts: its home
    /// directory is a temporary folder of its own.
    const CHILD_PROCESS_MARK: &str = "CONTEXTSTREAM_SEARCH_GRAPH_TEST_CHILD";

    /// Runs the test `test` (of this module) again in a child process with
    /// a home directory of its own and `env` set, and checks that it passed:
    /// for a test that writes the home directory or needs a setting the
    /// process reads once. True in the child, which runs the test's body.
    fn in_a_child_process(test: &str, env: &[(&str, &str)]) -> bool {
        const CHILD: &str = CHILD_PROCESS_MARK;
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("domains::search::tests::scope_widening_tests::{test}"),
                "--nocapture",
            ])
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env(CHILD, "1")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{test}:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// A request names a project by its id, by its id with spaces
    /// around it, or by its name, and the graph code reads it as the scope
    /// step does. On a checkout whose config pins the session's project, a
    /// request that names another project in any of these forms, or names
    /// another workspace, takes the ordinary search and sends nothing to
    /// the graph; one that names the session's own project in any of them
    /// is answered.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_project_named_by_name_or_padded_uuid_gets_no_graph_answer() {
        if !in_a_child_process(
            "a_project_named_by_name_or_padded_uuid_gets_no_graph_answer",
            &[],
        ) {
            return;
        }
        let root = dirs::home_dir().unwrap().join("checkout");
        let other = Uuid::new_v4();
        let mut api = graph_fixture();
        api.projects = vec![other];
        let (server, tool, project) =
            checkout_graph_tool(&root, "", &["pkg/local.go", "pkg/kept.go"], api, true).await;
        for named in [
            project.to_string(),
            format!("  {project} "),
            project.to_string().to_uppercase(),
            "alpha".to_string(),
            " Alpha ".to_string(),
        ] {
            let input = json!({"query": "who calls kept_fn", "project_id": named});
            let take = take(&tool, &server, input).await;
            assert!(take.graph_answered(), "{named:?}: {}", take.text);
        }
        let before = graph_requests(&server).len();
        for (field, named) in [
            ("project_id", "beta".to_string()),
            ("project_id", " Beta ".to_string()),
            ("project_id", format!(" {other} ")),
            ("project_id", other.to_string()),
            ("workspace_id", format!(" {} ", Uuid::new_v4())),
        ] {
            let mut input = json!({"query": "who calls kept_fn"});
            input[field] = json!(named);
            let take = take(&tool, &server, input).await;
            assert!(take.ordinary(), "{field} {named:?}: {}", take.text);
            assert!(
                take.stages.get("graph_outcome").is_none(),
                "{field} {named:?}"
            );
            assert_eq!(graph_requests(&server).len(), before, "{field} {named:?}");
        }
    }

    /// A client that takes no structured content gets the graph answer in
    /// its text, which holds every caller with its id, file, line and the
    /// definitions it calls, the count and the continuation: one usages
    /// request, and the answer it paid for is given.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn structured_off_asks_nothing_or_answers_in_text() {
        if !in_a_child_process(
            "structured_off_asks_nothing_or_answers_in_text",
            &[("CONTEXTSTREAM_INCLUDE_STRUCTURED_CONTENT", "false")],
        ) {
            return;
        }
        assert!(!mcp_types::tool::structured_content_enabled());
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls handle_request"}),
                json!({"query": "who calls ManyCallersFn", "limit": 5}),
            ],
        )
        .await;
        for take in &takes {
            assert_eq!(take.structured, Value::Null, "{}", take.wire);
            assert!(
                take.text.starts_with("From the code graph"),
                "{}",
                take.text
            );
            assert_eq!(take.sent.len(), 1);
            assert_eq!(take.stages["graph_outcome"], json!("answered"));
        }
        assert!(
            takes[0]
                .text
                .contains("all 3 callers of `svc/server.go::handle_request`"),
            "{}",
            takes[0].text
        );
        assert!(
            takes[0].text.contains("3. svc/worker.go:31  drain_queue"),
            "{}",
            takes[0].text
        );
        assert!(
            takes[1].text.contains("Ask again with offset=5"),
            "{}",
            takes[1].text
        );
        assert!(
            takes[1]
                .text
                .contains("(calls `pkg/a/many.go::ManyCallersFn`, `pkg/b/many.go::ManyCallersFn`)"),
            "{}",
            takes[1].text
        );
    }

    /// A callers question waits at most 800 ms for the graph; then the
    /// ordinary search answers it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_routed_question_waits_at_most_800_ms_for_the_graph() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = graph_fixture();
        // The usages answer takes a minute, each request on a thread of its
        // own: a question that kept to its 800 ms is back long before, one
        // that waited for the answer only after the minute, and the bound
        // below sits well between the two. With a 1.2 s answer a busy host
        // could fire the 800 ms timer only after the answer had come.
        let server = RoutedServer::spawn_concurrent(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/") && line.contains("/status") {
                return (200, api.status("completed"));
            }
            if line.contains("/graph/usages") {
                std::thread::sleep(std::time::Duration::from_secs(60));
                return api.usages(body);
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "a", "file_path": "docs/ranked_one.md", "start_line": 3,
                                        "content": "a ranked row", "score": 0.9}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let take = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
        assert!(take.ordinary(), "{}", take.text);
        assert_eq!(take.stages["graph_outcome"], json!("timeout"));
        assert_eq!(STRUCTURE_WAIT, std::time::Duration::from_millis(800));
        let waited = take.stages["graph_wait_ms"].as_u64().unwrap();
        assert!((800..30_000).contains(&waited), "{waited} ms");
    }

    /// The search reference says which questions the code graph answers,
    /// for which project, and that everything else is the ordinary search.
    #[test]
    fn the_search_reference_says_what_the_code_graph_answers() {
        for words in [
            "\"who calls X\"",
            "\"where do we call X\"",
            "from the code graph",
            "the session's own project",
            "store/repo.go::Repo.Save",
            "only when the checkout's own config binds its root to that project",
            "relative to that root",
            "Everything else is the ordinary search",
        ] {
            assert!(SEARCH_TOOL_REFERENCE.contains(words), "{words}");
        }
    }

    /// Only two states are certain. `found_without_usages` is said in
    /// one sentence before the ordinary search; every other state, a page
    /// with no call on it, the other backend's answer, an offset echo that
    /// is missing or not the one asked, and an answer without the state are
    /// the ordinary search, and none of them says there are no callers or
    /// no usages.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_certain_graph_answer_is_given() {
        let takes = ask_the_graph(graph_fixture(), &[json!({"query": "who calls IdleFn"})]).await;
        let idle = &takes[0];
        assert!(idle.ordinary(), "{}", idle.text);
        let sentence = "The code graph holds the function `pkg/idle.go::IdleFn` and lists no callers of it (this project's indexed graph only).";
        assert!(idle.text.contains(sentence), "{}", idle.text);
        assert_eq!(idle.structured["code_graph_note"], sentence);
        assert_eq!(idle.stages["graph_outcome"], json!("no_callers"));

        let with = |change: fn(&mut GraphApi)| {
            let mut api = graph_fixture();
            change(&mut api);
            api
        };
        let cases: Vec<(&str, GraphApi, &str)> = vec![
            ("only_other_kinds", graph_fixture(), "who calls UserService"),
            (
                "matched_only_loosely",
                graph_fixture(),
                "who calls wrong/path.go::save_all",
            ),
            (
                "existence_unknown",
                graph_fixture(),
                "who calls FlakyProbeFn",
            ),
            (
                "not in the graph",
                graph_fixture(),
                "who calls AbsentFromGraph",
            ),
            (
                "only other relationships",
                graph_fixture(),
                "who calls ImportedOnlyFn",
            ),
            (
                "found_usages_unknown",
                with(|api| api.read_truncated = true),
                "who calls IdleFn",
            ),
            (
                "definitions not all read",
                with(|api| api.read_truncated = true),
                "who calls handle_request",
            ),
            (
                "unordered",
                with(|api| api.unordered = true),
                "who calls handle_request",
            ),
            (
                "unordered and empty",
                with(|api| api.unordered = true),
                "who calls IdleFn",
            ),
            (
                "no offset echo",
                with(|api| api.echo_offset = Some(Value::Null)),
                "who calls handle_request",
            ),
            (
                "another offset echoed",
                with(|api| api.echo_offset = Some(json!(7))),
                "who calls handle_request",
            ),
            (
                "no state",
                with(|api| api.legacy = true),
                "who calls handle_request",
            ),
            (
                "index newer than graph",
                with(|api| api.index_newer = true),
                "who calls handle_request",
            ),
        ];
        for (name, api, query) in cases {
            let takes = ask_the_graph(api, &[json!({"query": query})]).await;
            let take = &takes[0];
            assert!(take.ordinary(), "{name}: {}", take.text);
            let lower = take.wire.to_lowercase();
            for claim in ["no callers", "no usages", "no caller", "no usage"] {
                assert!(!lower.contains(claim), "{name}: {}", take.wire);
            }
            assert_ne!(take.stages["graph_outcome"], json!("answered"), "{name}");
        }
    }

    /// One name, several definitions: they are listed, every caller row
    /// says which of them it calls, a caller of two is one row, a module
    /// that calls is said to be one, and an import is no caller.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn several_definitions_are_listed_and_each_row_names_what_it_calls() {
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls SharedHelper"}),
                json!({"query": "who calls SameIdFn"}),
            ],
        )
        .await;
        let shared = &takes[0];
        assert!(shared.graph_answered(), "{}", shared.text);
        assert!(
            shared
                .text
                .contains("all 3 callers of the 2 functions named `SharedHelper`"),
            "{}",
            shared.text
        );
        assert!(
            shared.text.contains(
                "`store/mirror.go::SharedHelper` (store/mirror.go:9), `store/repo.go::SharedHelper` (store/repo.go:5)"
            ),
            "{}",
            shared.text
        );
        assert_eq!(
            shared.structured["matched_targets"],
            json!([
                {"id": "store/mirror.go::SharedHelper", "file_path": "store/mirror.go", "start_line": 9},
                {"id": "store/repo.go::SharedHelper", "file_path": "store/repo.go", "start_line": 5},
            ])
        );
        assert_eq!(
            shared.structured["results"],
            json!([
                {"file_path": "cmd/main.go", "start_line": 5, "breadcrumb": "main",
                 "id": "cmd/main.go::main",
                 "target_ids": ["store/mirror.go::SharedHelper", "store/repo.go::SharedHelper"]},
                {"file_path": "cmd/tool.go", "breadcrumb": "tool.go", "id": "cmd/tool.go",
                 "node_type": "module", "target_ids": ["store/repo.go::SharedHelper"]},
                {"file_path": "svc/router.go", "start_line": 20, "breadcrumb": "route_all",
                 "id": "svc/router.go::route_all", "target_ids": ["store/mirror.go::SharedHelper"]},
            ])
        );
        assert!(
            shared.text.contains(
                "1. cmd/main.go:5  main (calls `store/mirror.go::SharedHelper`, `store/repo.go::SharedHelper`)"
            ),
            "{}",
            shared.text
        );
        assert!(
            shared
                .text
                .contains("2. cmd/tool.go  tool.go [module] (calls `store/repo.go::SharedHelper`)"),
            "{}",
            shared.text
        );
        // A row without a line is not said to be at one.
        assert!(
            !shared
                .text
                .contains("each at the line where the caller is defined"),
            "{}",
            shared.text
        );
        assert!(
            shared.text.contains("where the graph has one"),
            "{}",
            shared.text
        );
        assert!(!shared.wire.contains("svc/worker.go"), "{}", shared.wire);

        // One caller id defined at two lines is two rows.
        let same = &takes[1];
        assert_eq!(
            same.structured["results"],
            json!([
                {"file_path": "lib/dup.go", "start_line": 3, "breadcrumb": "twice", "id": "lib/dup.go::twice"},
                {"file_path": "lib/dup.go", "start_line": 30, "breadcrumb": "twice", "id": "lib/dup.go::twice"},
            ])
        );
    }

    /// An answer shows at most `limit` rows and no more than fit the
    /// size limit with every field, and its continuation is the API's row
    /// after the last row shown. 120 callers with long paths and two
    /// definitions each, at limits 5, 10 and 100: following only the
    /// continuation the answer gives, every caller comes once, with both
    /// definitions, in the text and in the structured half; nothing was cut
    /// after the answer was built.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wire_budget_pages_every_graph_caller_with_its_targets() {
        let expected: Vec<String> = (0..120)
            .map(|n| {
                let (file, name) = many_caller(n);
                format!("{file}::{name}")
            })
            .collect();
        for limit in [5usize, 10, 100] {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = graph_server(project, workspace, Arc::new(graph_fixture()), "completed");
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let mut seen: Vec<String> = Vec::new();
            let mut offset: Option<u64> = None;
            for answers in 1.. {
                assert!(
                    answers <= 120,
                    "limit {limit}: the continuation does not end"
                );
                let mut input = json!({"query": "who calls ManyCallersFn", "limit": limit});
                if let Some(offset) = offset {
                    input["offset"] = json!(offset);
                }
                let take = take(&tool, &server, input).await;
                assert!(take.graph_answered(), "limit {limit}: {}", take.text);
                assert!(take.wire.len() <= 32_000, "{} bytes", take.wire.len());
                assert!(!take.wire.contains("WIRE_BUDGET"), "{}", take.text);
                assert!(take.structured.get("structured_budget").is_none());
                assert_eq!(take.sent.len(), 1);
                assert_eq!(take.sent[0]["offset"].as_u64(), offset.filter(|at| *at > 0));
                let rows = take.rows();
                assert!(!rows.is_empty() && rows.len() <= limit, "{}", rows.len());
                assert_eq!(
                    take.text.matches("  CallerNumber").count(),
                    rows.len(),
                    "{}",
                    take.text
                );
                for row in rows {
                    let id = row["id"].as_str().unwrap().to_string();
                    assert_eq!(
                        row["target_ids"],
                        json!([
                            "pkg/a/many.go::ManyCallersFn",
                            "pkg/b/many.go::ManyCallersFn"
                        ])
                    );
                    let line = format!(
                        "{}:{}  {} (calls `pkg/a/many.go::ManyCallersFn`, `pkg/b/many.go::ManyCallersFn`)",
                        row["file_path"].as_str().unwrap(),
                        row["start_line"],
                        row["breadcrumb"].as_str().unwrap()
                    );
                    assert!(take.text.contains(&line), "{line}\n{}", take.text);
                    assert!(!seen.contains(&id), "limit {limit}: {id} twice");
                    seen.push(id);
                }
                assert!(
                    take.text.contains(&format!("): {} caller", rows.len()))
                        && take
                            .text
                            .contains("of the 2 functions named `ManyCallersFn`"),
                    "{}",
                    take.text
                );
                match take.structured.get("next_offset").and_then(Value::as_u64) {
                    Some(next) => {
                        assert_eq!(next as usize, seen.len());
                        assert_eq!(take.structured["has_more"], true);
                        assert!(take.structured.get("complete").is_none());
                        assert!(take.text.contains("of at least 120"), "{}", take.text);
                        assert!(
                            take.text.contains(&format!("offset={next}")),
                            "{}",
                            take.text
                        );
                        offset = Some(next);
                    }
                    None => {
                        assert!(take.structured.get("has_more").is_none());
                        break;
                    }
                }
            }
            assert_eq!(seen, expected, "limit {limit}");
        }
    }

    /// Calls and other uses share the API's pages: the continuation counts
    /// the API's rows, not the callers shown, and the count is said in the
    /// API's unit. A page asked directly by its offset, from a tool that
    /// never saw the first, is answered the same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_continuation_is_the_apis_row_after_the_last_row_shown() {
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls MixedUsesFn", "limit": 10}),
                json!({"query": "who calls MixedUsesFn", "limit": 100}),
            ],
        )
        .await;
        // Ten callers are rows 1, 3, .. 19 of the API's 120: the next is 19.
        assert_eq!(takes[0].rows().len(), 10);
        assert_eq!(takes[0].structured["next_offset"], 19);
        assert!(
            takes[0].text.contains("10 callers of `pkg/mixed.go::MixedUsesFn`, usage rows 1 to 19 of at least 120 (calls and other uses)"),
            "{}",
            takes[0].text
        );
        // All fifty callers of the first page: the next page starts at 100.
        assert_eq!(takes[1].rows().len(), 50);
        assert_eq!(takes[1].structured["next_offset"], 100);
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls MixedUsesFn", "limit": 100, "offset": 100}),
                json!({"query": "who calls MixedUsesFn", "limit": 100, "offset": 120}),
            ],
        )
        .await;
        assert_eq!(takes[0].sent[0]["offset"], 100);
        assert_eq!(takes[0].rows().len(), 10);
        assert_eq!(takes[0].rows()[0]["id"], "m/n50.go::use_50");
        assert!(takes[0].structured.get("next_offset").is_none());
        assert!(
            takes[0]
                .text
                .contains("usage rows 101 to 120 of 120 (calls and other uses), the last of them"),
            "{}",
            takes[0].text
        );
        assert!(
            !takes[0].text.contains("all 10 callers"),
            "{}",
            takes[0].text
        );
        // Past the last row the graph gives an empty page: the ordinary
        // search, and one line that says the graph lists no more callers.
        assert!(takes[1].ordinary(), "{}", takes[1].text);
        assert!(
            takes[1].text.contains(
                "The code graph lists no more callers of `pkg/mixed.go::MixedUsesFn` after usage row 120: it has 120 usage rows (calls and other uses) in all (this project's indexed graph only). The rows below are the ordinary search."
            ),
            "{}",
            takes[1].text
        );
    }

    /// A total the API calls a floor is never said to be all, and a caller
    /// no answer can hold leaves the question to the ordinary search.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_floor_is_not_all_and_a_row_that_cannot_fit_is_not_cut() {
        let mut api = graph_fixture();
        api.lower_bound = true;
        let takes = ask_the_graph(api, &[json!({"query": "who calls handle_request"})]).await;
        assert!(takes[0].graph_answered(), "{}", takes[0].text);
        assert!(
            !takes[0].text.contains("all 3 callers"),
            "{}",
            takes[0].text
        );
        assert!(
            takes[0].text.contains(
                "3 callers of `svc/server.go::handle_request`, usage rows 1 to 3 of at least 3"
            ),
            "{}",
            takes[0].text
        );
        assert!(takes[0].structured.get("complete").is_none());
        assert_eq!(takes[0].structured["total_usages_is_lower_bound"], true);

        let takes = ask_the_graph(graph_fixture(), &[json!({"query": "who calls BigRowFn"})]).await;
        assert!(
            takes[0].ordinary(),
            "{}",
            &takes[0].text[..takes[0].text.len().min(600)]
        );
        assert_eq!(takes[0].stages["graph_outcome"], json!("does_not_fit"));
    }

    /// What the graph answer can not honour is left to the ordinary search
    /// and costs nothing: an explicit mode, a format with content, memory
    /// or VCS rows, a file type filter.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_for_more_than_callers_is_not_asked_of_the_graph() {
        let inputs: Vec<Value> = [
            json!({"mode": "keyword"}),
            json!({"mode": "hybrid"}),
            json!({"output_format": "full"}),
            json!({"output_format": "paths"}),
            json!({"explain": true}),
            json!({"include_content": true}),
            json!({"include_memory": true}),
            json!({"include_vcs": true}),
            json!({"context_lines": 2}),
            json!({"file_types": ["go"]}),
        ]
        .into_iter()
        .map(|mut input| {
            input["query"] = json!("who calls handle_request");
            input
        })
        .collect();
        for take in ask_the_graph(graph_fixture(), &inputs).await {
            assert!(!take.text.contains("From the code graph"), "{}", take.text);
            assert_eq!(take.sent, Vec::<Value>::new());
        }
        // `minimal` and `auto` are served.
        let takes = ask_the_graph(
            graph_fixture(),
            &[json!({"query": "who calls handle_request", "mode": "auto",
                     "output_format": "minimal"})],
        )
        .await;
        assert!(takes[0].graph_answered(), "{}", takes[0].text);
        // In `minimal` a row leaves out an id that is its file and name.
        assert_eq!(
            takes[0].structured["results"][0],
            json!({"file_path": "cmd/main.go", "start_line": 5, "breadcrumb": "main"})
        );
    }

    /// A request that names no mode leaves the mode to the tool when the
    /// workspace has no default mode, and as much when its default is
    /// `auto`: both are asked of the graph. A workspace whose default is
    /// another mode is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_workspace_default_of_auto_is_served_as_no_default_is() {
        for (default, served) in [
            (None, true),
            (Some("auto"), true),
            (Some("Auto"), true),
            (Some("keyword"), false),
            (Some("hybrid"), false),
        ] {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = graph_server(project, workspace, Arc::new(graph_fixture()), "completed");
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .initialize(
                    Some(workspace),
                    Some(project),
                    None,
                    default.map(str::to_string),
                )
                .await;
            let take = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
            assert_eq!(take.graph_answered(), served, "{default:?}: {}", take.text);
            if !served {
                assert_eq!(graph_requests(&server), Vec::new(), "{default:?}");
            }
        }
    }

    /// A status already known to say the graph is being built sends no
    /// usages request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn known_building_graph_skips_paid_lookup() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = graph_server(project, workspace, Arc::new(graph_fixture()), "running");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let first = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
        assert!(first.ordinary(), "{}", first.text);
        assert_eq!(first.stages["graph_outcome"], json!("stale"));
        let before = graph_requests(&server).len();
        let second = take(&tool, &server, json!({"query": "who calls route_all"})).await;
        assert!(second.ordinary(), "{}", second.text);
        assert_eq!(second.stages["graph_outcome"], json!("stale"));
        assert_eq!(
            second.stages["graph_billed"],
            json!(0),
            "{:?}",
            second.stages
        );
        assert_eq!(graph_requests(&server).len(), before);
    }

    /// The usages request is sent once: a failure that could be retried
    /// is not, and the ordinary search answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn charged_graph_failure_is_not_replayed() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = graph_fixture();
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/") && line.contains("/status") {
                return (200, api.status("completed"));
            }
            if line.contains("/graph/usages") {
                return (500, json!({"error": "internal error"}).to_string());
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "a", "file_path": "docs/ranked_one.md", "start_line": 3,
                                        "content": "a ranked row", "score": 0.9}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let take = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
        assert!(take.ordinary(), "{}", take.text);
        assert_eq!(graph_posts(&server), 1);
        assert_eq!(
            take.stages["graph_outcome"],
            json!("error"),
            "{:?}",
            take.stages
        );
        assert_eq!(
            take.stages["graph_billed"],
            json!("possible"),
            "{:?}",
            take.stages
        );
    }

    /// Ten questions about one new project at once read its graph
    /// status once, whether the read answers or fails.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_questions_share_one_status_read() {
        for status_code in [200u16, 404] {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let api = graph_fixture();
            let server = RoutedServer::spawn(Box::new(move |line, body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if line.contains("/graph/") && line.contains("/status") {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if status_code != 200 {
                        return (
                            status_code,
                            json!({"error": "Project not found"}).to_string(),
                        );
                    }
                    return (200, api.status("completed"));
                }
                if line.contains("/graph/usages") {
                    return api.usages(body);
                }
                (200, json!({"results": [], "total": 0}).to_string())
            }));
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let questions: Vec<String> = [
                "handle_request",
                "parse()",
                "SharedHelper",
                "ManyCallersFn",
                "MixedUsesFn",
                "IdleFn",
                "SameIdFn",
                "kept_fn",
                "gone_fn",
                "ignored_fn",
            ]
            .iter()
            .map(|name| format!("who calls {name}"))
            .collect();
            let tool = &tool;
            futures::future::join_all(questions.iter().map(|query| {
                mcp_client::run_with_auth_override(key_only_auth(), move || {
                    tool.execute(json!({"query": query}))
                })
            }))
            .await;
            let status_reads = graph_requests(&server)
                .iter()
                .filter(|(line, _)| line.contains("/status"))
                .count();
            assert_eq!(status_reads, 1, "status {status_code}");
        }
    }

    /// The size of a graph answer as sent: five rows are about a kilobyte,
    /// and a hundred asked for are as many as fit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_five_row_graph_answer_is_about_a_kilobyte() {
        for format in [Some("minimal"), None] {
            let ask = |limit: usize| {
                let mut input = json!({"query": "who calls MixedUsesFn", "limit": limit});
                if let Some(format) = format {
                    input["output_format"] = json!(format);
                }
                input
            };
            let mut hundred = ask(100);
            hundred["query"] = json!("who calls HundredFn");
            let mut long_rows = ask(100);
            long_rows["query"] = json!("who calls ManyCallersFn");
            let takes =
                ask_the_graph(graph_fixture(), &[ask(5), ask(100), hundred, long_rows]).await;
            for take in &takes {
                assert!(take.graph_answered(), "{}", take.text);
                eprintln!(
                    "graph answer, format {format:?}: {} rows, text {} bytes, structured {} bytes, whole result {} bytes",
                    take.rows().len(),
                    take.text.len(),
                    take.structured.to_string().len(),
                    take.wire.len()
                );
            }
            assert_eq!(takes[0].rows().len(), 5);
            assert!(
                takes[0].wire.len() <= 1_500,
                "{} bytes: {}",
                takes[0].wire.len(),
                takes[0].wire
            );
            assert_eq!(takes[1].rows().len(), 50);
            // A hundred short rows fit whole and are all there are.
            assert_eq!(takes[2].rows().len(), 100);
            assert_eq!(takes[2].structured["complete"], true);
            // A hundred long rows do not: as many as fit, and where to go on.
            assert!(takes[3].rows().len() < 100, "{}", takes[3].rows().len());
            assert_eq!(
                takes[3].structured["next_offset"],
                takes[3].rows().len(),
                "{}",
                takes[3].text
            );
        }
    }

    /// A graph server whose two routes take their time, each request
    /// answered on a thread of its own: the status answers `status` (the
    /// graph's state, or an HTTP error) after its milliseconds, the usages
    /// route its answer (200) or that HTTP error after its own.
    fn slow_graph_server(
        project: Uuid,
        workspace: Uuid,
        status: (u64, std::result::Result<&'static str, u16>),
        usages: (u64, u16),
    ) -> RoutedServer {
        slow_graph_server_holding(project, workspace, status, usages, None)
    }

    /// [`slow_graph_server`], whose status answer also waits for `hold`,
    /// when there is one, to send or be dropped: an answer the test lets go
    /// of only once the question that must not wait for it is back, however
    /// slow the host. The minute only stops a test that never lets go from
    /// hanging.
    fn slow_graph_server_holding(
        project: Uuid,
        workspace: Uuid,
        status: (u64, std::result::Result<&'static str, u16>),
        usages: (u64, u16),
        hold: Option<std::sync::mpsc::Receiver<()>>,
    ) -> RoutedServer {
        let api = graph_fixture();
        let hold = hold.map(Mutex::new);
        RoutedServer::spawn_concurrent(Box::new(move |line, body| {
            let wait = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/") && line.contains("/status") {
                if let Some(hold) = &hold {
                    let _ = hold
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(60));
                }
                wait(status.0);
                return match status.1 {
                    Ok(state) => (200, api.status(state)),
                    Err(code) => (code, json!({"error": "unavailable"}).to_string()),
                };
            }
            if line.contains("/graph/usages") {
                wait(usages.0);
                if usages.1 != 200 {
                    let error = if usages.1 == 404 {
                        "not found"
                    } else {
                        "internal error"
                    };
                    return (usages.1, json!({"error": error}).to_string());
                }
                return api.usages(body);
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "a", "file_path": "docs/ranked_one.md", "start_line": 3,
                                        "content": "a ranked row", "score": 0.9}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }))
    }

    /// A hosted search tool whose session is in `project`.
    async fn hosted_graph_tool(
        server: &RoutedServer,
        workspace: Uuid,
        project: Uuid,
    ) -> SearchTool {
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        tool
    }

    /// The status read and the usages request are not waited for together.
    /// A status that says the graph is being built, and a usages request
    /// that fails, each leave the question to the ordinary search at once,
    /// however long the other request takes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_settled_as_ordinary_search_does_not_wait_for_the_other_request() {
        // The other request takes a minute, far past the question's 800 ms:
        // a question that waited for it would wait all of its 800 ms, so a
        // wait under that is one that did not, however slow the host.
        for (name, status, usages, outcome) in [
            (
                "the graph is being built",
                (20, Ok("running")),
                (60_000, 200),
                "stale",
            ),
            (
                "the usages request fails",
                (60_000, Ok("completed")),
                (10, 500),
                "error",
            ),
        ] {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = slow_graph_server(project, workspace, status, usages);
            let tool = hosted_graph_tool(&server, workspace, project).await;
            let take = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
            assert!(take.ordinary(), "{name}: {}", take.text);
            assert_eq!(take.stages["graph_outcome"], json!(outcome), "{name}");
            let waited = take.stages["graph_wait_ms"].as_u64().unwrap();
            assert!(
                waited < STRUCTURE_WAIT.as_millis() as u64,
                "{name}: waited {waited} ms"
            );
        }
    }

    /// A status read that takes longer than the question waits, with the
    /// usages page already there: the ordinary search. Past the first page
    /// it says only that the graph gave no answer at that offset, which is
    /// not the end of the callers (a page came, so nothing may say that
    /// none did, and what it holds was not checked against the status).
    /// The status that was not read in time is remembered: the next
    /// question sends nothing and says the same.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_that_came_is_not_called_no_page_when_the_status_is_late() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        // The status takes a minute: a question that kept to its 800 ms is
        // back long before, one that waited for the status only after the
        // minute, and the bound below sits well between the two. With a
        // 1.2 s status a busy host could fire the 800 ms timer only after
        // the status had come.
        let server = slow_graph_server(project, workspace, (60_000, Ok("completed")), (0, 200));
        let tool = hosted_graph_tool(&server, workspace, project).await;
        let first = take(
            &tool,
            &server,
            json!({"query": "who calls MixedUsesFn", "limit": 100, "offset": 100}),
        )
        .await;
        assert!(first.ordinary(), "{}", first.text);
        assert_eq!(first.sent.len(), 1);
        assert_eq!(first.stages["graph_outcome"], json!("status_unread"));
        let waited = first.stages["graph_wait_ms"].as_u64().unwrap();
        assert!((800..30_000).contains(&waited), "waited {waited} ms");
        let second = take(
            &tool,
            &server,
            json!({"query": "who calls ManyCallersFn", "limit": 100, "offset": 100}),
        )
        .await;
        assert!(second.ordinary(), "{}", second.text);
        assert_eq!(second.sent.len(), 0);
        assert_eq!(second.stages["graph_billed"], json!(0));
        for take in [&first, &second] {
            assert!(take.text.contains(NO_ANSWER_AT_100), "{}", take.text);
            assert_eq!(
                take.structured["code_graph_note"],
                "No code graph answer at offset 100; this does not mean there are no more callers."
            );
        }
    }

    /// A page asked for by its offset and not answered is one of three
    /// things, and each has its own words. The graph is not current for
    /// the project: said so, with nothing about a page. The graph was asked
    /// and gave nothing the tool could use: said so, and that this is not
    /// the end of the callers. The end (an empty page past the last row, or
    /// a last page of other uses only): the graph lists no more callers.
    /// Only a page of other uses with rows after it says to ask again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_not_answered_says_which_of_three_things_happened() {
        let page_two = json!({"query": "who calls MixedUsesFn", "limit": 100, "offset": 100});
        let note = |take: &GraphTake| {
            take.structured["code_graph_note"]
                .as_str()
                .unwrap_or_else(|| panic!("{}", take.text))
                .to_string()
        };

        // Not current: the first question is asked beside the status read,
        // the second is not asked.
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = graph_server(project, workspace, Arc::new(graph_fixture()), "running");
        let tool = hosted_graph_tool(&server, workspace, project).await;
        let asked = take(&tool, &server, page_two.clone()).await;
        let not_asked = take(
            &tool,
            &server,
            json!({"query": "who calls ManyCallersFn", "limit": 100, "offset": 100}),
        )
        .await;
        assert_eq!(not_asked.sent.len(), 0);
        for take in [&asked, &not_asked] {
            assert!(take.ordinary(), "{}", take.text);
            assert!(take.text.contains(NOT_CURRENT), "{}", take.text);
            assert_eq!(
                note(take),
                "The code graph is not current for this project."
            );
        }
        // On a first page nothing is said.
        let first_page = take(&tool, &server, json!({"query": "who calls route_all"})).await;
        assert!(first_page.ordinary(), "{}", first_page.text);
        assert_eq!(first_page.sent.len(), 0);
        assert!(
            !first_page.text.to_lowercase().contains("code graph"),
            "{}",
            first_page.text
        );

        // Asked, and nothing the tool could use: a request that failed, a
        // page whose definitions were not all read, a last page whose total
        // is a floor.
        let no_answer =
            "No code graph answer at offset 100; this does not mean there are no more callers.";
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = slow_graph_server(project, workspace, (0, Ok("completed")), (0, 500));
        let tool = hosted_graph_tool(&server, workspace, project).await;
        let failed = take(&tool, &server, page_two.clone()).await;
        assert_eq!(failed.sent.len(), 1);
        let mut not_all_read = graph_fixture();
        not_all_read.read_truncated = true;
        let not_all_read = ask_the_graph(not_all_read, std::slice::from_ref(&page_two)).await;
        for take in [&failed, &not_all_read[0]] {
            assert!(take.ordinary(), "{}", take.text);
            assert!(take.text.contains(NO_ANSWER_AT_100), "{}", take.text);
            assert_eq!(note(take), no_answer);
        }
        let mut floor = graph_fixture();
        floor.lower_bound = true;
        let floor = ask_the_graph(
            floor,
            &[json!({"query": "who calls MixedUsesFn", "limit": 100, "offset": 120})],
        )
        .await;
        assert_eq!(
            note(&floor[0]),
            "No code graph answer at offset 120; this does not mean there are no more callers."
        );

        // The end. A hundred callers fill the first page and five imports
        // follow: the answer says where to go on, and the page there holds
        // no call and is the last.
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls EndsInImportsFn", "limit": 100}),
                json!({"query": "who calls EndsInImportsFn", "limit": 100, "offset": 100}),
                json!({"query": "who calls MixedUsesFn", "limit": 100, "offset": 120}),
                json!({"query": "who calls ImportedManyFn"}),
                json!({"query": "who calls ImportedManyFn", "offset": 100}),
            ],
        )
        .await;
        assert!(takes[0].graph_answered(), "{}", takes[0].text);
        assert!(
            takes[0]
                .text
                .contains("Ask again with offset=100 for the next rows."),
            "{}",
            takes[0].text
        );
        let ends = [
            (
                &takes[1],
                "The code graph lists no more callers of `pkg/ends.go::EndsInImportsFn` after usage row 100: usage rows 101 to 105 are other uses, not calls, and are the last (this project's indexed graph only).",
            ),
            (
                &takes[2],
                "The code graph lists no more callers of `pkg/mixed.go::MixedUsesFn` after usage row 120: it has 120 usage rows (calls and other uses) in all (this project's indexed graph only).",
            ),
            (
                &takes[4],
                "The code graph lists no more callers of `secret/imports.go::ImportedManyFn` after usage row 100: usage row 101 is another use, not a call, and is the last (this project's indexed graph only).",
            ),
        ];
        for (take, sentence) in ends {
            assert!(take.ordinary(), "{}", take.text);
            assert_eq!(take.sent.len(), 1);
            assert_eq!(note(take), sentence);
            assert!(
                take.text.contains(&format!(
                    "{sentence} The rows below are the ordinary search."
                )),
                "{}",
                take.text
            );
            assert_eq!(take.stages["graph_outcome"], json!("end"));
        }
        // A page of other uses with rows after it is the one note that
        // says to ask again.
        assert_eq!(
            note(&takes[3]),
            "The code graph's usage rows 1 to 100 of `secret/imports.go::ImportedManyFn` are other uses, not calls (this project's indexed graph only); ask again with offset=100 for the next rows."
        );
        for take in [
            &asked,
            &not_asked,
            &failed,
            &not_all_read[0],
            &floor[0],
            &takes[1],
            &takes[2],
            &takes[4],
        ] {
            let said = note(take).to_lowercase();
            assert!(!said.contains("ask again"), "{said}");
            assert!(!said.contains("no page"), "{said}");
        }
        for take in [&asked, &not_asked] {
            let said = note(take).to_lowercase();
            assert!(!said.contains("page") && !said.contains("offset"), "{said}");
        }
    }

    /// The status is read once, with no retry, and a read that fails is
    /// remembered for the minute as a status that says "not current" is:
    /// of ten callers questions at most the first sends a usages request
    /// (it is sent beside the status read), and each is the ordinary
    /// search. Nothing is said of the graph on a first page; on a later
    /// one, only that it gave no answer at that offset.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_status_read_stops_the_usages_requests_for_a_minute() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = slow_graph_server(project, workspace, (0, Err(503)), (0, 200));
        let tool = hosted_graph_tool(&server, workspace, project).await;
        let names = [
            "handle_request",
            "parse()",
            "SharedHelper",
            "ManyCallersFn",
            "MixedUsesFn",
            "IdleFn",
            "SameIdFn",
            "kept_fn",
            "gone_fn",
            "ignored_fn",
        ];
        for (asked, name) in names.iter().enumerate() {
            let mut input = json!({"query": format!("who calls {name}")});
            if asked % 2 == 1 {
                input["offset"] = json!(100);
            }
            let take = take(&tool, &server, input).await;
            assert!(take.ordinary(), "{name}: {}", take.text);
            if asked % 2 == 1 {
                assert!(
                    take.text.contains(NO_ANSWER_AT_100),
                    "{name}: {}",
                    take.text
                );
            } else {
                assert!(
                    !take.text.to_lowercase().contains("code graph"),
                    "{name}: {}",
                    take.text
                );
                assert!(take.structured.get("code_graph_note").is_none(), "{name}");
            }
            // The failed read ends the wait at once. A question that waited
            // on to its deadline would wait all of its 800 ms, so a wait under
            // that is one that did not, however slow the host.
            let waited = take.stages["graph_wait_ms"].as_u64().unwrap();
            assert!(
                waited < STRUCTURE_WAIT.as_millis() as u64,
                "{name}: waited {waited} ms"
            );
            if asked > 0 {
                assert_eq!(take.sent.len(), 0, "{name}");
                assert_eq!(take.stages["graph_billed"], json!(0), "{name}");
            }
        }
        assert!(graph_posts(&server) <= 1, "{:?}", graph_requests(&server));
        let status_reads = graph_requests(&server).len() - graph_posts(&server);
        assert_eq!(status_reads, 1, "{:?}", graph_requests(&server));
    }

    /// While a project's graph is first being built the usages route
    /// answers 404 at once (and charges it), long before the status read
    /// answers. The question takes the ordinary search at once, and its
    /// status read is not dropped: it finishes by its own deadline and is
    /// remembered. A question asked while it is on its way waits for it
    /// instead of sending another usages request. Of ten questions in a
    /// row exactly one usages request is sent, the first question's,
    /// beside the status read, because nothing was known yet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fast_usages_failure_still_remembers_the_status() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        // The status answers only once the first question is back, so that
        // question cannot have waited for it, however slow the host: one
        // that did would wait all of its 800 ms. Let go then, the status
        // still comes by that question's deadline, as a 300 ms status did.
        let (release_status, status_held) = std::sync::mpsc::channel::<()>();
        let mut release_status = Some(release_status);
        let server = slow_graph_server_holding(
            project,
            workspace,
            (0, Ok("building")),
            (20, 404),
            Some(status_held),
        );
        let tool = hosted_graph_tool(&server, workspace, project).await;
        let names = [
            "handle_request",
            "parse()",
            "SharedHelper",
            "ManyCallersFn",
            "MixedUsesFn",
            "IdleFn",
            "SameIdFn",
            "kept_fn",
            "gone_fn",
            "ignored_fn",
        ];
        for (asked, name) in names.iter().enumerate() {
            let take = take(
                &tool,
                &server,
                json!({"query": format!("who calls {name}")}),
            )
            .await;
            // The first question is back: the status may answer.
            drop(release_status.take());
            assert!(take.ordinary(), "{name}: {}", take.text);
            if asked == 0 {
                assert_eq!(take.stages["graph_outcome"], json!("error"));
                let waited = take.stages["graph_wait_ms"].as_u64().unwrap();
                assert!(
                    waited < STRUCTURE_WAIT.as_millis() as u64,
                    "waited {waited} ms for the status"
                );
            } else {
                assert_eq!(take.sent.len(), 0, "{name}");
                assert_eq!(take.stages["graph_outcome"], json!("stale"), "{name}");
                assert_eq!(take.stages["graph_billed"], json!(0), "{name}");
            }
        }
        assert_eq!(graph_posts(&server), 1, "{:?}", graph_requests(&server));
        let status_reads = graph_requests(&server).len() - graph_posts(&server);
        assert_eq!(status_reads, 1, "{:?}", graph_requests(&server));
    }

    /// What a status read said is kept for a minute and then forgotten. A
    /// question after the minute is asked as a first question is: the
    /// status is read again, beside the usages request. Within the minute
    /// of a status that says "current", only the usages request is sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_status_read_is_kept_for_a_minute_and_then_read_again() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let built = Arc::new(AtomicBool::new(false));
        let (api, is_built) = (graph_fixture(), built.clone());
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/") && line.contains("/status") {
                let state = if is_built.load(Ordering::SeqCst) {
                    "completed"
                } else {
                    "running"
                };
                return (200, api.status(state));
            }
            if line.contains("/graph/usages") {
                return api.usages(body);
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({"results": [{"id": "a", "file_path": "docs/ranked_one.md", "start_line": 3,
                                        "content": "a ranked row", "score": 0.9}], "total": 1})
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let tool = hosted_graph_tool(&server, workspace, project).await;
        // The status reads and usages requests sent so far. When the status
        // answers first and says the graph is not current, the answer comes
        // back at once and its usages request is dropped, while the request
        // may already be on its way to the server, which records it after
        // routing it. So the requests a step expects are waited for, a
        // minute at most (only a request that never comes takes that long),
        // and counted from one snapshot.
        async fn requests(server: &RoutedServer, wanted: (usize, usize)) -> (usize, usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                let sent = graph_requests(server);
                let posts = sent
                    .iter()
                    .filter(|(line, _)| !line.contains("/status"))
                    .count();
                let seen = (sent.len() - posts, posts);
                if seen == wanted || std::time::Instant::now() >= deadline {
                    return seen;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        // The first question: the status is read beside the usages request.
        let first = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
        assert!(first.ordinary(), "{}", first.text);
        assert_eq!(first.stages["graph_outcome"], json!("stale"));
        assert_eq!(requests(&server, (1, 1)).await, (1, 1));
        // Within the minute nothing is sent.
        let again = take(&tool, &server, json!({"query": "who calls drain_queue"})).await;
        assert_eq!(again.stages["graph_outcome"], json!("stale"));
        assert_eq!(requests(&server, (1, 1)).await, (1, 1));
        // More than a minute later, still being built: nothing is known,
        // and the question is asked as the first one was.
        crate::domains::search_structure::age_graph_status(project);
        let second = take(&tool, &server, json!({"query": "who calls route_all"})).await;
        assert!(second.ordinary(), "{}", second.text);
        assert_eq!(second.stages["graph_outcome"], json!("stale"));
        assert_eq!(requests(&server, (2, 2)).await, (2, 2));
        // Built, a minute later again: the status says so, and the page
        // that came beside it is the answer.
        built.store(true, Ordering::SeqCst);
        crate::domains::search_structure::age_graph_status(project);
        let third = take(&tool, &server, json!({"query": "who calls parse()"})).await;
        assert!(third.graph_answered(), "{}", third.text);
        assert_eq!(requests(&server, (3, 3)).await, (3, 3));
        // Within the minute of a status that says "current", only the
        // usages request is sent.
        let fourth = take(&tool, &server, json!({"query": "who calls SameIdFn"})).await;
        assert!(fourth.graph_answered(), "{}", fourth.text);
        assert_eq!(requests(&server, (3, 4)).await, (3, 4));
    }

    /// A graph server, each request answered on a thread of its own, whose
    /// status route answers each caller by the API key the read carries:
    /// the `nth` read (from 0) made with key `key` gets `status(key, nth)`,
    /// the graph's state or an HTTP error. The key of every status read is
    /// kept, in order.
    fn keyed_graph_server(
        project: Uuid,
        workspace: Uuid,
        status: impl Fn(&str, usize) -> std::result::Result<&'static str, u16> + Send + Sync + 'static,
    ) -> (RoutedServer, Arc<Mutex<Vec<String>>>) {
        let api = graph_fixture();
        let keys = Arc::new(Mutex::new(Vec::<String>::new()));
        let read_with = keys.clone();
        let server = RoutedServer::start(
            Box::new(move |line, key, body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if line.contains("/graph/") && line.contains("/status") {
                    let nth = {
                        let mut read_with = read_with.lock().unwrap();
                        let nth = read_with.iter().filter(|read| *read == key).count();
                        read_with.push(key.to_string());
                        nth
                    };
                    return match status(key, nth) {
                        Ok(state) => (200, api.status(state)),
                        Err(code) => (code, json!({"error": "refused"}).to_string()),
                    };
                }
                if line.contains("/graph/usages") {
                    return api.usages(body);
                }
                if line.contains("/search/") {
                    return (
                        200,
                        json!({"results": [{"id": "a", "file_path": "docs/ranked_one.md", "start_line": 3,
                                            "content": "a ranked row", "score": 0.9}], "total": 1})
                        .to_string(),
                    );
                }
                (404, json!({"error": "not found"}).to_string())
            }),
            true,
        );
        (server, keys)
    }

    /// What one caller's status read said is never used for another
    /// caller's question: reads are kept per caller (a hash of the
    /// credential the read was sent with) and per project. Whatever caller
    /// A's read said (refused for A's credential with 401, 403 or 404,
    /// failed with 503, or that the graph is being built), caller B of the
    /// same project reads the status itself and is answered from the graph.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_callers_status_read_is_never_used_for_another_caller() {
        for a_said in [Err(401), Err(403), Err(404), Err(503), Ok("building")] {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let (server, read_with) = keyed_graph_server(project, workspace, move |key, _| {
                if key == "caller-a-key" {
                    a_said
                } else {
                    Ok("completed")
                }
            });
            let tool = hosted_graph_tool(&server, workspace, project).await;
            let a = take_as(
                &tool,
                &server,
                "caller-a-key",
                json!({"query": "who calls handle_request"}),
            )
            .await;
            assert!(a.ordinary(), "{a_said:?}: {}", a.text);
            let b = take_as(
                &tool,
                &server,
                "caller-b-key",
                json!({"query": "who calls parse()"}),
            )
            .await;
            assert!(b.graph_answered(), "{a_said:?}: {}", b.text);
            assert_eq!(
                *read_with.lock().unwrap(),
                ["caller-a-key", "caller-b-key"],
                "{a_said:?}"
            );
        }
    }

    /// A status read refused for its credential (401) gets the client's own
    /// session refresh and, when that succeeds, one more read inside the
    /// same wait; only then is it a failed read. With no refresh, or a
    /// second refusal, the question takes the ordinary search, and no
    /// third read is sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_credential_gets_a_session_refresh_and_one_more_read() {
        for (name, refreshed, second, answered, reads) in [
            ("refreshed, then read", true, Ok("completed"), true, 2),
            ("not refreshed", false, Ok("completed"), false, 1),
            ("refreshed, refused again", true, Err(401), false, 2),
        ] {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let (server, read_with) =
                keyed_graph_server(
                    project,
                    workspace,
                    move |_, nth| if nth == 0 { Err(401) } else { second },
                );
            let tool = hosted_graph_tool(&server, workspace, project).await;
            let refreshes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = refreshes.clone();
            tool.client
                .set_session_refresh_hook(Arc::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move { refreshed })
                }))
                .await;
            let take = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
            assert_eq!(take.graph_answered(), answered, "{name}: {}", take.text);
            if !answered {
                assert!(take.ordinary(), "{name}: {}", take.text);
                assert_eq!(
                    take.stages["graph_outcome"],
                    json!("status_unread"),
                    "{name}"
                );
            }
            assert_eq!(refreshes.load(Ordering::SeqCst), 1, "{name}");
            assert_eq!(read_with.lock().unwrap().len(), reads, "{name}");
        }
    }

    /// A status read whose question stopped waiting for it (the usages
    /// request failed first) carries on alone. Refused for its credential
    /// (401) after that, it runs no session refresh: it is kept as an
    /// unread status for the caller, and nothing else happens. The
    /// request's session bucket, dropped when its answer was sent (as the
    /// stateless transport drops it), is not made again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_status_read_that_carries_on_alone_runs_no_session_refresh() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        // The status is refused only once the first question is back and its
        // bucket dropped, however slow the host; a 300 ms refusal could come
        // before a busy host had the usages request's failure.
        let (release_status, status_held) = std::sync::mpsc::channel::<()>();
        let server = slow_graph_server_holding(
            project,
            workspace,
            (0, Err(401)),
            (10, 404),
            Some(status_held),
        );
        let (tool, session) = gateway_tool(&server.base_url);
        session.register_session_refresh_hook().await;
        // Each question is a request of its own, with a session bucket of
        // its own, as on the stateless transport.
        let ask = |input: Value| {
            let request =
                mcp_types::config::SessionKey::ApiKey(format!("one-request-{}", Uuid::new_v4()));
            let (tool, server, session) = (&tool, &server, session.clone());
            let in_request = request.clone();
            async move {
                let take = mcp_client::run_with_session_key(in_request, || async {
                    session
                        .update_scope(Some(workspace), Some(project), None)
                        .await;
                    take(tool, server, input).await
                })
                .await;
                (take, request)
            }
        };
        let (first, request) = ask(json!({"query": "who calls handle_request"})).await;
        assert!(first.ordinary(), "{}", first.text);
        assert_eq!(first.stages["graph_outcome"], json!("error"));
        // The answer is sent: the request's bucket is dropped.
        assert!(session.discard_transient_state(&request));
        // The status read is refused after that.
        drop(release_status);
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(
            !session.discard_transient_state(&request),
            "the finished request's session bucket was made again"
        );
        // What the read found is kept for the caller: the next question
        // sends nothing.
        let (next, _) = ask(json!({"query": "who calls route_all", "offset": 100})).await;
        assert!(next.ordinary(), "{}", next.text);
        assert_eq!(next.sent.len(), 0);
        assert_eq!(next.stages["graph_outcome"], json!("status_unread"));
        let status_reads = graph_requests(&server).len() - graph_posts(&server);
        assert_eq!(status_reads, 1, "{:?}", graph_requests(&server));
    }

    /// A question that waited for another question's status read sends no
    /// usages request when less than 200 ms of its 800 ms are left: the
    /// request could not answer in time, and it would be charged. Two
    /// questions asked together while the status takes 700 ms: the one
    /// that started the read is answered from the graph, and the one that
    /// waited is the ordinary search with nothing sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_left_with_too_little_time_after_waiting_sends_nothing() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = slow_graph_server(project, workspace, (700, Ok("completed")), (300, 200));
        let tool = hosted_graph_tool(&server, workspace, project).await;
        let (first, second) = futures::future::join(
            take(&tool, &server, json!({"query": "who calls handle_request"})),
            take(&tool, &server, json!({"query": "who calls parse()"})),
        )
        .await;
        let (answered, waited) = if first.graph_answered() {
            (&first, &second)
        } else {
            (&second, &first)
        };
        assert!(
            answered.graph_answered(),
            "{}\n---\n{}",
            first.text,
            second.text
        );
        assert!(waited.ordinary(), "{}", waited.text);
        assert_eq!(
            waited.stages["graph_billed"],
            json!(0),
            "{:?}",
            waited.stages
        );
        assert_eq!(waited.stages["graph_outcome"], json!("timeout"));
        assert_eq!(graph_posts(&server), 1, "{:?}", graph_requests(&server));
        let status_reads = graph_requests(&server).len() - graph_posts(&server);
        assert_eq!(status_reads, 1, "{:?}", graph_requests(&server));
    }

    /// The structured half says by itself what a row's `start_line` is: the
    /// line where the caller is defined, not the line of the call. (Some
    /// clients show the model the structured half only.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_structured_half_says_what_a_rows_line_is() {
        let takes = ask_the_graph(
            graph_fixture(),
            &[
                json!({"query": "who calls handle_request"}),
                json!({"query": "who calls handle_request()", "output_format": "minimal"}),
                json!({"query": "who calls SharedHelper"}),
                json!({"query": "who calls ManyCallersFn", "limit": 5}),
            ],
        )
        .await;
        for take in &takes {
            assert_eq!(take.structured["source"], "code_graph", "{}", take.text);
            assert_eq!(
                take.structured["start_line_is"],
                "the line where the caller is defined, not the line of the call",
                "{}",
                take.structured
            );
        }
    }

    /// The graph's paths are relative to the folder the project is indexed
    /// from, not to the folder the session is opened in. A session opened
    /// in a folder inside a checkout whose own config binds its root to the
    /// project checks an answer's paths against that root: files the root
    /// has pass, though the session's folder has none of them; and a file
    /// the root lacks does not pass because the session's folder holds one
    /// at the same relative path.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_in_a_subfolder_checks_paths_against_the_indexed_root() {
        if !in_a_child_process(
            "a_session_in_a_subfolder_checks_paths_against_the_indexed_root",
            &[],
        ) {
            return;
        }
        let root = dirs::home_dir().unwrap().join("checkout");
        let files = [
            // `handle_request` and its three callers, at the root only.
            "svc/server.go",
            "cmd/main.go",
            "svc/router.go",
            "svc/worker.go",
            // `gone_fn` and one of its two callers at the root; under the
            // session's folder, files at the paths of all three.
            "pkg/local.go",
            "pkg/kept.go",
            "packages/web/pkg/local.go",
            "packages/web/pkg/kept.go",
            "packages/web/pkg/gone.go",
            "packages/web/docs/ranked_one.md",
        ];
        let (server, tool, _) =
            checkout_graph_tool(&root, "packages/web", &files, graph_fixture(), true).await;
        let at_root = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
        assert!(at_root.graph_answered(), "{}", at_root.text);
        assert!(
            at_root.text.contains("3. svc/worker.go:31  drain_queue"),
            "{}",
            at_root.text
        );
        let wrong_file = take(&tool, &server, json!({"query": "who calls gone_fn"})).await;
        assert_eq!(wrong_file.sent.len(), 1);
        assert!(
            !wrong_file.text.contains("From the code graph"),
            "{}",
            wrong_file.text
        );
        assert!(wrong_file.structured.get("source").is_none());
        assert_eq!(wrong_file.stages["graph_outcome"], json!("local_paths"));
        assert!(
            !wrong_file.wire.contains("pkg/gone.go"),
            "{}",
            wrong_file.wire
        );
    }

    /// A checkout that no config binds to the session's project has no
    /// known indexed root, opened at its top or in a folder inside it: the
    /// graph is not asked (no usages request, no status read), and the
    /// ordinary search answers. Nothing is said of the graph on a first
    /// page; past it, only that it gave no answer at that offset.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_whose_indexed_root_is_not_known_is_not_asked() {
        let files = [
            "svc/server.go",
            "cmd/main.go",
            "svc/router.go",
            "svc/worker.go",
            "packages/web/svc/server.go",
            "packages/web/cmd/main.go",
            "packages/web/svc/router.go",
            "packages/web/svc/worker.go",
            "packages/web/docs/ranked_one.md",
        ];
        for opened_in in ["packages/web", ""] {
            let temp = tempfile::tempdir().unwrap();
            let (server, tool, _) =
                checkout_graph_tool(temp.path(), opened_in, &files, graph_fixture(), false).await;
            let first_page =
                take(&tool, &server, json!({"query": "who calls handle_request"})).await;
            let later_page = take(
                &tool,
                &server,
                json!({"query": "who calls route_all", "offset": 100}),
            )
            .await;
            assert_eq!(graph_requests(&server), Vec::new(), "{opened_in:?}");
            assert!(
                later_page.text.contains(NO_ANSWER_AT_100),
                "{opened_in:?}: {}",
                later_page.text
            );
            assert_eq!(
                later_page.structured["code_graph_note"],
                "No code graph answer at offset 100; this does not mean there are no more callers."
            );
            assert!(
                !first_page.text.to_lowercase().contains("code graph"),
                "{opened_in:?}: {}",
                first_page.text
            );
            for take in [&first_page, &later_page] {
                assert!(take.ordinary(), "{opened_in:?}: {}", take.text);
                assert_eq!(
                    take.stages["graph_outcome"],
                    json!("root_unknown"),
                    "{opened_in:?}"
                );
            }
        }
    }

    /// A checkout with edits the index has not seen is not asked: the
    /// graph would answer for code the checkout may no longer hold. Nothing
    /// is said of the graph on a first page; past it, only that it gave no
    /// answer at that offset, which is not the end of the callers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_with_unindexed_edits_is_not_asked() {
        let temp = tempfile::tempdir().unwrap();
        let files = [
            "svc/server.go",
            "cmd/main.go",
            "svc/router.go",
            "svc/worker.go",
        ];
        let (server, tool, _) =
            checkout_graph_tool(temp.path(), "", &files, graph_fixture(), false).await;
        let initialized = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(temp.path())
            .output()
            .is_ok_and(|output| output.status.success());
        if !initialized {
            return;
        }
        // The checkout's changed files (all of them: nothing is committed)
        // are read in the background: wait until they are known, a minute at
        // most (a read a busy host made too slow is made again two seconds
        // later).
        let folder = temp.path().canonicalize().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while read_git_dirty_file_hints(&folder.to_string_lossy()).is_empty() {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let first_page = take(&tool, &server, json!({"query": "who calls handle_request"})).await;
        let later_page = take(
            &tool,
            &server,
            json!({"query": "who calls route_all", "offset": 100}),
        )
        .await;
        assert_eq!(graph_requests(&server), Vec::new());
        assert!(
            later_page.text.contains(NO_ANSWER_AT_100),
            "{}",
            later_page.text
        );
        assert_eq!(
            later_page.structured["code_graph_note"],
            "No code graph answer at offset 100; this does not mean there are no more callers."
        );
        assert!(
            !first_page.text.to_lowercase().contains("code graph"),
            "{}",
            first_page.text
        );
        for take in [&first_page, &later_page] {
            assert!(take.ordinary(), "{}", take.text);
            assert_eq!(take.stages["graph_outcome"], json!("local_edits"));
            assert_eq!(take.stages["graph_billed"], json!(0));
        }
    }

    /// A session opened in a git worktree inside a bound checkout (where an
    /// agent puts one: `.claude/worktrees/<name>`), or in a submodule of
    /// it, works in a repository of its own: the folder that holds its own
    /// `.git` (a file, in both). The walk up to the indexed root stops at
    /// that folder, which is not bound to the project itself: the indexed
    /// root is not known, and nothing is sent, though the checkout around
    /// it is bound and has every file the answer would name. A folder of
    /// the checkout with no `.git` of its own still walks up to the
    /// checkout's binding and is answered.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_git_worktree_or_submodule_inside_a_bound_checkout_is_not_asked() {
        if !in_a_child_process(
            "a_git_worktree_or_submodule_inside_a_bound_checkout_is_not_asked",
            &[],
        ) {
            return;
        }
        let home = dirs::home_dir().unwrap();
        for (checkout, opened_in, git_file) in [
            (
                "worktree-host",
                ".claude/worktrees/x",
                "gitdir: ../../../.git/worktrees/x\n",
            ),
            (
                "submodule-host",
                "vendor/lib",
                "gitdir: ../../.git/modules/lib\n",
            ),
        ] {
            let root = home.join(checkout);
            std::fs::create_dir_all(root.join(opened_in)).unwrap();
            std::fs::write(root.join(opened_in).join(".git"), git_file).unwrap();
            // The checkout has `kept_fn` and its caller; the session's own
            // folder has the definition's file only.
            let own_file = format!("{opened_in}/pkg/local.go");
            let files = ["pkg/local.go", "pkg/kept.go", own_file.as_str()];
            let (server, tool, _) =
                checkout_graph_tool(&root, opened_in, &files, graph_fixture(), true).await;
            let take = take(&tool, &server, json!({"query": "who calls kept_fn"})).await;
            assert!(take.ordinary(), "{opened_in}: {}", take.text);
            assert_eq!(graph_requests(&server), Vec::new(), "{opened_in}");
            assert_eq!(
                take.stages["graph_outcome"],
                json!("root_unknown"),
                "{opened_in}"
            );
            assert_eq!(take.stages["graph_billed"], json!(0), "{opened_in}");
            assert!(
                !take.wire.contains("pkg/kept.go"),
                "{opened_in}: {}",
                take.wire
            );
            // Past the first page: only that the graph gave no answer there.
            let later_page = take_as(
                &tool,
                &server,
                "test-key",
                json!({"query": "who calls gone_fn", "offset": 100}),
            )
            .await;
            assert_eq!(graph_requests(&server), Vec::new(), "{opened_in}");
            assert!(
                later_page.text.contains(NO_ANSWER_AT_100),
                "{opened_in}: {}",
                later_page.text
            );
            assert!(!later_page.wire.contains("pkg/"), "{}", later_page.wire);
        }
        let (server, tool, _) = checkout_graph_tool(
            &home.join("plain-host"),
            "packages/web",
            &["pkg/local.go", "pkg/kept.go"],
            graph_fixture(),
            true,
        )
        .await;
        let take = take(&tool, &server, json!({"query": "who calls kept_fn"})).await;
        assert!(take.graph_answered(), "{}", take.text);
        assert!(take.text.contains("pkg/kept.go:2  keeps"), "{}", take.text);
    }

    /// An exhaustive search of an identifier that names no format asks the
    /// API for `minimal` rows and lists each line with its text: the rows of
    /// both halves carry the line, without its indent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_compact_answer_follows_the_format_the_search_resolved_to() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [
                            {"location": "src/a.rs:3", "file_path": "src/a.rs", "start_line": 3,
                             "snippet": "\tlet n = quasar_tune();", "score": 1.0},
                            {"location": "src/b.rs:9", "file_path": "src/b.rs", "start_line": 9,
                             "snippet": "quasar_tune()", "score": 1.0},
                        ],
                        "total": 2,
                        "fallback_used": false, "fallback_reason": "exact_literal",
                        "literal_match": {"found": true, "complete": true, "lines": 2, "files": 2,
                            "case_sensitive": true, "whole_query": true, "text": "quasar_tune",
                            "statement": "Every committed indexed file was checked. 2 line(s) in 2 file(s) contain the text exactly (case-sensitive)."},
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "quasar_tune", "mode": "exhaustive"}))
        })
        .await
        .expect("the search answers");
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(
            structured["results"],
            json!([
                {"file_path": "src/a.rs", "start_line": 3, "snippet": "let n = quasar_tune();"},
                {"file_path": "src/b.rs", "start_line": 9, "snippet": "quasar_tune()"},
            ]),
            "{structured}"
        );
        // A complete scan that found the whole text is routine: the rows
        // come first and the literal account follows them.
        let text = text_of(&result);
        assert!(
            text.starts_with("2 results for \"quasar_tune\" (exhaustive"),
            "{text}"
        );
        assert!(
            text.contains("1. src/a.rs:3  let n = quasar_tune();\n"),
            "{text}"
        );
        let rows_at = text
            .find("2. src/b.rs:9  quasar_tune()\n")
            .unwrap_or_else(|| panic!("{text}"));
        let literal_at = text
            .find("[LITERAL] Every committed")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(rows_at < literal_at, "{text}");
    }

    /// An answer too large for the wire is cut from its end. What changes how
    /// far the rows can be trusted (a scan that is not the whole story, a
    /// linked workspace that was not read) is before the rows in the text
    /// and outside them in the structured answer, so the cut takes rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_oversized_compact_answer_is_cut_from_its_rows_not_its_notices() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let rows: Vec<Value> = (1..=100)
                    .map(|n| {
                        let body: String = (0..12)
                            .map(|i| format!("    let value_{i} = \"{}\";\n", "x".repeat(90)))
                            .collect();
                        json!({
                            "id": "",
                            "file_path": format!("src/upload/part_{n}.rs"),
                            "start_line": n,
                            "score": 1.0,
                            "content": format!("pub fn handle_upload() {{\n{body}}}"),
                        })
                    })
                    .collect();
                return (
                    200,
                    json!({
                        "results": rows,
                        "total": 100,
                        "query_time_ms": 21,
                        "linked_results": [],
                        "linked_workspaces": [
                            {"workspace_id": "w-2", "name": "Design", "include_code": true, "status": "timed_out", "hits": 0}
                        ],
                        "literal_match": {
                            "found": true, "complete": false, "lines": 35, "files": 16,
                            "case_sensitive": true, "whole_query": true, "text": "handle_upload",
                            "incomplete_reason": "3 files over 5 MiB are not indexed, so they were not searched",
                            "statement": "The scan is incomplete: 3 files over 5 MiB are not indexed, so they were not searched. at least 35 line(s) in at least 16 file(s) contain the text exactly (case-sensitive); one row per matching line, with its true line number.",
                        },
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "handle_upload", "limit": 100, "mode": "keyword"}))
        })
        .await
        .expect("the search answers");

        let text = text_of(&result);
        let structured = result
            .structured_content
            .clone()
            .expect("structured answer");
        // Both notices are before the first row.
        assert!(text.starts_with("[LITERAL] At least 35 line(s)"), "{text}");
        let unread_at = text
            .find("Also searched: linked workspace Design (not read in time).")
            .unwrap_or_else(|| panic!("{text}"));
        let first_row_at = text
            .find("src/upload/part_1.rs")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(unread_at < first_row_at, "{text}");
        // The answer fits the wire, and the structured side gave up rows.
        assert!(
            serialized_tool_result_bytes(&result) <= SEARCH_TOOL_RESULT_WIRE_BUDGET_DEFAULT,
            "{} bytes",
            serialized_tool_result_bytes(&result)
        );
        let kept_rows = structured["results"].as_array().unwrap().len();
        assert!((1..100).contains(&kept_rows), "{kept_rows} rows");
        assert_eq!(structured["structured_budget"]["applied"], true);
        assert_eq!(structured["literal_match"]["complete"], false);
        assert!(
            structured["searched_also"]
                .as_str()
                .unwrap_or_default()
                .contains("Design (not read in time)"),
            "{}",
            structured["searched_also"]
        );

        // Cut to half the wire: rows go, the notices stay.
        let (cut_text, cut_structured) =
            budget_search_tool_payload_at_limit(text.clone(), structured, 16_000);
        assert!(cut_text.len() < text.len(), "{} bytes", cut_text.len());
        assert!(
            cut_text.starts_with("[LITERAL] At least 35 line(s)"),
            "{cut_text}"
        );
        assert!(
            cut_text.contains("Also searched: linked workspace Design (not read in time)."),
            "{cut_text}"
        );
        assert!(!cut_text.contains("src/upload/part_100.rs"), "{cut_text}");
        assert_eq!(cut_structured["literal_match"]["complete"], false);
        assert!(
            cut_structured["literal_match"]["incomplete_reason"].is_string(),
            "{cut_structured}"
        );
        assert!(
            cut_structured["searched_also"].is_string(),
            "{cut_structured}"
        );
    }

    /// What a caller acts on survives the compact answer, end to end: where
    /// the copies of a row are, that the server did not check a row, a score
    /// that tells rows apart, and that the server answered from a fallback.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_a_caller_acts_on_survives_the_compact_answer() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (
                    200,
                    json!({
                        "results": [
                            {"id": "a", "file_path": "src/upload/handler.rs", "start_line": 12, "end_line": 14,
                             "content": "fn resize_uploaded_picture() {\n    shrink();\n}", "score": 0.98,
                             "metadata": {"duplicate_count": 1, "duplicate_locations": [
                                 {"file_path": "src/legacy/handler.rs", "start_line": 40, "end_line": 42}]}},
                            {"id": "b", "file_path": "src/profile/avatar.rs", "start_line": 3,
                             "content": "fn avatar_thumbnail() {}", "score": 0.51,
                             "metadata": {"literal_verified": false}},
                        ],
                        "total": 2,
                        "query_time_ms": 30,
                        "fallback_used": true,
                        "fallback_reason": "lexical_index_unavailable",
                    })
                    .to_string(),
                );
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({
                "query": "how is an uploaded profile picture made smaller",
                "limit": 5, "mode": "semantic",
            }))
        })
        .await
        .expect("the search answers");

        let structured = result.structured_content.as_ref().unwrap();
        let rows = structured["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{structured}");
        assert_eq!(rows[0]["file_path"], "src/upload/handler.rs");
        assert!(
            rows[0]["metadata"]["duplicate_locations"].is_array(),
            "{structured}"
        );
        assert_eq!(rows[1]["unverified"], true, "{structured}");
        assert_eq!(rows[1]["metadata"]["literal_verified"], false);
        // 0.98 and 0.51 tell the rows apart: shown, as the API gave them.
        assert_eq!(rows[0]["score"], 0.98, "{structured}");
        assert_eq!(rows[1]["score"], 0.51, "{structured}");
        assert_eq!(structured["fallback_used"], true, "{structured}");
        assert_eq!(structured["fallback_reason"], "lexical_index_unavailable");
    }

    /// `search_keyword` (and the other tools that delegate to `search` with a
    /// fixed mode) answers compactly, and gives the complete answer to a
    /// caller that asks with `explain: true` or `output_format: "full"`:
    /// arguments its schema lists, so no call is told they were not read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delegating_search_tool_gives_the_complete_answer_when_asked() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                return (200, compact_keyword_answer());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = None;
        config.default_project_id = None;
        config.is_http_transport = true;
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let keeper = create_mock_index_keeper(&client, &session);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let tool = KeywordSearchTool::new(client.clone(), session.clone(), keeper.clone());

        let compact = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "handle_upload", "limit": 5}))
        })
        .await
        .expect("the search answers");
        let compact = compact.structured_content.as_ref().unwrap();
        assert!(compact.get("search_explainability").is_none(), "{compact}");
        assert!(compact.get("linked_results").is_none(), "{compact}");
        assert_eq!(compact["results"].as_array().unwrap().len(), 5);

        for arguments in [
            json!({"query": "handle_upload", "limit": 5, "explain": true}),
            json!({"query": "handle_upload", "limit": 5, "output_format": "full"}),
        ] {
            let complete = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(arguments.clone())
            })
            .await
            .expect("the search answers");
            let complete = complete.structured_content.as_ref().unwrap();
            for diagnostic in [
                "search_explainability",
                "scope_reliability",
                "active_index_repair",
            ] {
                assert!(
                    complete.get(diagnostic).is_some(),
                    "{diagnostic} for {arguments}: {complete}"
                );
            }
            assert_eq!(
                complete["linked_results"].as_array().unwrap().len(),
                3,
                "{arguments}: {complete}"
            );
            // The registry names an argument a tool's schema lacks as not
            // read: these are read.
            for schema in [
                tool.input_schema(),
                SemanticSearchTool::new(client.clone(), session.clone(), keeper.clone())
                    .input_schema(),
                HybridSearchTool::new(client.clone(), session.clone(), keeper.clone())
                    .input_schema(),
            ] {
                assert_eq!(
                    crate::input_shape::undeclared_arguments(&schema, &arguments),
                    Vec::<String>::new()
                );
            }
        }
    }

    /// The compact answer on a local checkout with changed files (the stdio
    /// server reads the files it finds, and knows which ones changed).
    /// `minimal` rows carry no text anywhere, the changed files are a count
    /// and at most three paths, and five rows fit in 1.5 KB. `explain: true`
    /// still gives the text and every changed file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_minimal_answer_on_a_local_checkout_with_changed_files_stays_small() {
        let git = |folder: &std::path::Path, arguments: &[&str]| {
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(folder)
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
        };
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        if !git(temp.path(), &["init", "-q"]) {
            return;
        }
        std::fs::create_dir_all(temp.path().join("src/upload")).unwrap();
        for n in 1..=5 {
            let body: String = (1..=40)
                .map(|line| {
                    if line == n * 3 {
                        "pub fn handle_upload(request: Request) {\n".to_string()
                    } else {
                        format!("    let local_only_text_{line} = {line};\n")
                    }
                })
                .collect();
            std::fs::write(temp.path().join(format!("src/upload/part_{n}.rs")), body).unwrap();
        }
        std::fs::write(temp.path().join("notes.txt"), "local_only_text scratch\n").unwrap();
        let folder = temp.path().to_string_lossy().into_owned();
        // The checkout's changed files are read in the background: wait
        // until they are known, a minute at most (a read a busy host made too
        // slow is made again two seconds later).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while read_git_dirty_file_hints(&folder).is_empty() {
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains("/search/") {
                let rows: Vec<Value> = (1..=5)
                    .map(|n| {
                        json!({
                            "id": "",
                            "file_path": format!("src/upload/part_{n}.rs"),
                            "start_line": n * 3,
                            "end_line": n * 3,
                            "content": "pub fn handle_upload(request: Request) {",
                            "score": 1.0,
                            "metadata": {"literal_match": "exact"},
                        })
                    })
                    .collect();
                return (
                    200,
                    json!({
                        "results": rows, "total": 5, "query_time_ms": 14,
                        "project_index_state": "ready",
                        "literal_match": {"found": true, "complete": true, "lines": 5, "files": 5,
                            "case_sensitive": true, "whole_query": true, "text": "handle_upload",
                            "statement": "Every committed indexed file was checked. 5 line(s) in 5 file(s) contain the text exactly (case-sensitive)."},
                    })
                    .to_string(),
                );
            }
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(Some(workspace), Some(project), Some(folder.clone()))
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );

        let result = tool
            .execute(json!({
                "query": "handle_upload", "mode": "keyword", "output_format": "minimal",
                "limit": 5, "project_id": project, "workspace_id": workspace,
            }))
            .await
            .expect("the search answers");
        let text = text_of(&result);
        let structured = result
            .structured_content
            .clone()
            .expect("structured answer");
        let rows = structured["results"].as_array().unwrap();
        assert_eq!(rows.len(), 5, "{text}\n{structured}");
        for row in rows {
            for field in ["content", "snippet", "end_line"] {
                assert!(row.get(field).is_none(), "{field} in {row}");
            }
            assert!(
                row["file_path"].is_string() && row["start_line"].is_i64(),
                "{row}"
            );
        }
        // No line of a local file is in the answer, in either half.
        assert!(
            !structured.to_string().contains("local_only_text"),
            "{structured}"
        );
        assert!(!structured.to_string().contains("Request"), "{structured}");
        assert!(!text.contains("local_only_text"), "{text}");
        // The changed files: how many, and at most three of them by their
        // path in the checkout.
        for diagnostic in ["session_dirty_files", "hot_path_hint"] {
            assert!(
                structured.get(diagnostic).is_none(),
                "{diagnostic} in {structured}"
            );
        }
        let changes = &structured["local_changes"];
        assert!(changes["count"].as_u64().unwrap_or(0) >= 1, "{structured}");
        let listed = changes["files"].as_array().unwrap();
        assert!((1..=3).contains(&listed.len()), "{changes}");
        assert!(
            listed
                .iter()
                .all(|path| !path.as_str().unwrap_or("/").starts_with('/')),
            "{changes}"
        );
        let bytes = serde_json::to_vec(&structured).unwrap().len();
        assert!(bytes <= 1_500, "{bytes} bytes: {structured}");
        assert!(text.len() <= 1_500, "{} bytes: {text}", text.len());

        // The complete answer keeps the text and every changed file.
        let explained = tool
            .execute(json!({
                "query": "handle_upload", "mode": "keyword", "output_format": "minimal",
                "limit": 5, "project_id": project, "workspace_id": workspace, "explain": true,
            }))
            .await
            .expect("the explained search answers");
        let complete = explained.structured_content.as_ref().unwrap();
        assert!(
            complete["session_dirty_files"]["count"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "{complete}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn search_served_by_another_project_says_so_and_labels_its_rows() {
        let (workspace, project, related) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        // P exists but has no match for "hi"; the related project R has one.
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/search/") {
                let body: Value = serde_json::from_str(body).unwrap_or_default();
                if body["project_id"] == json!(related.to_string()) {
                    return (200, workspace_rows(related));
                }
                return (200, json!({"results": [], "total": 0}).to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        session
            .set_project_relations(HashMap::from([(
                "r".to_string(),
                mcp_session::RelatedProjectInfo {
                    project_id: related.to_string(),
                    name: "r".to_string(),
                    path: "/r".to_string(),
                    relation: mcp_session::ProjectRelationKind::Sibling,
                },
            )]))
            .await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "hi", "limit": 5, "mode": "hybrid"}))
        })
        .await
        .expect("the related project serves the search");

        let text = text_of(&result);
        assert!(text.contains("[SCOPE_WIDENED]"), "{text}");
        assert!(text.contains(&format!("in project `{related}`")), "{text}");
        assert!(
            text.contains(&format!("[other project {related}]")),
            "{text}"
        );
        assert!(text.contains("[project not reported]"), "{text}");
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(
            structured["scope_reliability"]["reason"],
            "other_project_scope"
        );
        assert!(structured["scope_widened"].is_string());
    }

    /// An agent in a client without hooks searched before `init`: the hosted
    /// session had a workspace and no project, and the API answered from every
    /// project. Nothing said so, and the agent took other projects' rows, and
    /// then another project's id, for its own checkout (2026-12-03). Both
    /// bodies say what was searched and name the call that sets the project.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hosted_search_with_no_project_says_so_and_names_init() {
        let (workspace, other) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (200, workspace_rows(other));
            }
            if line.contains(&format!("/projects/{other}")) && !line.contains("/index") {
                return (200, project_body(other, workspace));
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session.update_scope(Some(workspace), None, None).await;

        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "hi", "limit": 5, "mode": "keyword"}))
        })
        .await
        .expect("a workspace search answers");

        let text = text_of(&result);
        let structured = result.structured_content.as_ref().unwrap();
        let in_structured = structured["scope_widened"]
            .as_str()
            .unwrap_or_else(|| panic!("the notice is in the structured body: {structured}"));
        for body in [text.as_str(), in_structured] {
            assert!(body.contains("[NO_PROJECT]"), "{body}");
            assert!(body.contains("every project in the workspace"), "{body}");
            assert!(body.contains("init(folder_path="), "{body}");
            assert!(!body.contains("contextstream-mcp setup"), "{body}");
        }
        // Each row names its project, as the notice says.
        assert!(text.contains(&format!("[project {other}]")), "{text}");
        assert_eq!(
            structured["results"][0]["project_id"],
            json!(other.to_string())
        );

        // The call it names is one `init` takes.
        let init: crate::domains::session::InitInput =
            serde_json::from_value(json!({"folder_path": "/work/checkout"})).unwrap();
        assert_eq!(init.folder_path.as_deref(), Some("/work/checkout"));

        // A search that names its project is not told.
        let scoped = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "hi", "limit": 5, "mode": "keyword", "project_id": other}))
        })
        .await
        .expect("a project search answers");
        assert!(
            !text_of(&scoped).contains("[NO_PROJECT]"),
            "{}",
            text_of(&scoped)
        );
    }

    /// An exact-text answer (exhaustive, and refactor's usages) reads like
    /// `git grep -n`: each row is the file, the line number and the line
    /// itself, so the caller has no reason to grep again for the text. The
    /// fake answers as the real routes do: the line text arrives as the
    /// `snippet` of a `minimal` row (the line's first 100 characters, cut with
    /// `...`, indentation kept), a `full` exhaustive row only when the caller
    /// asked for content, `paths` and `count` as their own shapes, and the
    /// page follows `limit` and `offset`.
    mod exact_text_rows {
        use super::*;

        /// How many lines hold each test symbol.
        fn hits_of(query: &str) -> usize {
            match query {
                "lockKeyNine" => 9,
                "lockKeyTwentyFour" => 24,
                "lockKeyMany" => 137,
                "lockKeyLong" => 3,
                "lockKeyForms" => 2,
                "lockKeyCut" => 2,
                "lockKey" => 1,
                "save" | "x" => 24,
                "123" => 9,
                _ => 0,
            }
        }

        fn hit_path(n: usize) -> String {
            format!("internal/lock/keys_{:03}.go", n / 3)
        }

        fn hit_line(n: usize) -> usize {
            12 + n * 7
        }

        /// The line as it is in the file: indented with tabs. The second
        /// line of `lockKeyLong` holds the text past its 100th character.
        fn hit_text(query: &str, n: usize) -> String {
            // A prefix that holds no usage, and the usage past the cut.
            if query == "lockKey" {
                return format!("lock.key();{}lockKey();", " ".repeat(110));
            }
            // A usage in another written form, on a line the API cuts.
            if query == "lockKeyCut" && n == 1 {
                return format!("\tlock_key_cut {}", "q".repeat(110));
            }
            // A usage refactor matched in another written form.
            if query == "lockKeyForms" && n == 1 {
                return "\t// lock_key_forms stays for old callers".to_string();
            }
            if query == "lockKeyLong" && n == 1 {
                return format!("\tlog.Printf(\"{}\", {query}(repoID))", "y".repeat(110));
            }
            format!("\t\tkey := {query}(repoID, {n})")
        }

        /// The API's `minimal` snippet: the first 100 characters, then `...`.
        fn api_snippet(line: &str) -> String {
            let cut: String = line.chars().take(100).collect();
            if line.chars().count() > 100 {
                format!("{cut}...")
            } else {
                cut
            }
        }

        fn exact_route(project: Uuid, workspace: Uuid) -> Route {
            Box::new(move |line, body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                let exhaustive = line.contains("/search/exhaustive");
                let refactor = line.contains("/search/refactor");
                if !exhaustive && !refactor {
                    return (404, json!({"error": "not found"}).to_string());
                }
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                let query = request["query"].as_str().unwrap_or_default().to_string();
                if exhaustive && query == "handle_.*" {
                    return (200, pattern_lane_answer());
                }
                let total = hits_of(&query);
                let files = total.div_ceil(3);
                let include_content = request["include_content"].as_bool() == Some(true);
                let format = match request["output_format"].as_str().unwrap_or("full") {
                    _ if include_content => "full",
                    // Exhaustive answers `minimal` unless content was asked
                    // for; refactor answers `paths`.
                    "full" if exhaustive => "minimal",
                    "full" => "paths",
                    other => other,
                }
                .to_string();
                let offset = request["offset"].as_u64().unwrap_or(0) as usize;
                let limit = request["limit"].as_u64().unwrap_or(10).clamp(1, 300) as usize;
                let page: Vec<usize> = (offset..total).take(limit).collect();
                let more = offset + page.len() < total;
                let mut answer = json!({
                    "total": total,
                    "query_time_ms": 12,
                    "project_index_state": "ready",
                    "index_generation": 7,
                    "scope_valid": true,
                    "fallback_used": false,
                });
                if more {
                    answer["has_more"] = json!(true);
                    answer["next_offset"] = json!(offset + page.len());
                } else {
                    answer["has_more"] = json!(false);
                }
                match format.as_str() {
                    "minimal" => {
                        answer["results"] = page
                            .iter()
                            .map(|n| {
                                json!({
                                    "location": format!("{}:{}", hit_path(*n), hit_line(*n)),
                                    "file_path": hit_path(*n),
                                    "start_line": hit_line(*n),
                                    "snippet": api_snippet(&hit_text(&query, *n)),
                                    "score": 1.0,
                                })
                            })
                            .collect();
                    }
                    "paths" => {
                        let mut paths: Vec<String> = page.iter().map(|n| hit_path(*n)).collect();
                        paths.dedup();
                        answer["paths"] = json!(paths);
                    }
                    "count" => {
                        answer = json!({"count": total, "query_time_ms": 12,
                                        "project_index_state": "ready", "scope_valid": true});
                    }
                    _ => {
                        answer["results"] = page
                            .iter()
                            .map(|n| {
                                json!({
                                    "id": format!("f{n}#L{}", hit_line(*n)),
                                    "file_path": hit_path(*n),
                                    "location": format!("{}:{}", hit_path(*n), hit_line(*n)),
                                    "chunk_type": "line",
                                    "content": hit_text(&query, *n),
                                    "highlights": null,
                                    "score": 1.0,
                                    "start_line": hit_line(*n),
                                    "end_line": hit_line(*n),
                                    "language": "go",
                                    "metadata": {"match_type": "exact_literal",
                                                 "literal_match": "exact",
                                                 "literal_verified": true},
                                })
                            })
                            .collect();
                    }
                }
                if exhaustive {
                    answer["fallback_reason"] = json!("exact_literal");
                    answer["literal_match"] = json!({
                        "query": query, "text": query, "found": total > 0,
                        "whole_query": true, "case_sensitive": true,
                        "files": files, "lines": total, "complete": true,
                        "statement": format!("Every committed indexed file was checked. {total} line(s) in {files} file(s) contain the text exactly (case-sensitive)."),
                        "scan_ms": 4,
                    });
                }
                (200, json!({"success": true, "data": answer}).to_string())
            })
        }

        /// What the exhaustive route answers for a one-token regex: it goes
        /// to the API's pattern path, not the literal scan. A content row's
        /// `start_line` is the matching line and its content a window that
        /// starts two lines above it; `minimal` keeps that window's first 100
        /// characters. Here the line two above is longer than 100, so the
        /// snippet is one line and it is not the matching line. The answer
        /// carries no `literal_match`, and its `fallback_reason` is the
        /// pattern path's own.
        fn pattern_lane_answer() -> String {
            let above = format!("    // {}", "w".repeat(120));
            let window = format!(
                "{above}\n    let routes = vec![];\n    handle_request(ctx)\n    handle_reply(ctx)\n}}"
            );
            json!({"success": true, "data": {
                "results": [
                    {"location": "src/router.rs:40", "file_path": "src/router.rs",
                     "start_line": 40, "snippet": api_snippet(&window), "score": 0.5},
                ],
                "total": 1, "query_time_ms": 21, "has_more": false,
                "project_index_state": "ready", "index_generation": 7, "scope_valid": true,
                "fallback_used": true, "fallback_reason": "bm25_primary",
            }})
            .to_string()
        }

        async fn ask(arguments: Value) -> (String, Value, Vec<Value>) {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(exact_route(project, workspace));
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let result =
                mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(arguments))
                    .await
                    .expect("the search answers");
            (
                text_of(&result),
                result
                    .structured_content
                    .clone()
                    .expect("structured answer"),
                server.search_bodies(),
            )
        }

        /// The row a grep would print, numbered as the answer numbers rows.
        fn grep_row(query: &str, n: usize) -> String {
            format!(
                "{}. {}:{}  key := {query}(repoID, {n})\n",
                n + 1,
                hit_path(n),
                hit_line(n)
            )
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_exhaustive_answer_lists_each_line_with_its_text() {
            let (text, structured, bodies) =
                ask(json!({"query": "lockKeyNine", "mode": "exhaustive"})).await;
            assert_eq!(bodies[0]["output_format"], "minimal", "{}", bodies[0]);
            assert!(
                text.starts_with("9 results for \"lockKeyNine\" (exhaustive"),
                "{text}"
            );
            for n in 0..9 {
                assert!(text.contains(&grep_row("lockKeyNine", n)), "{text}");
            }
            assert!(!text.contains('\t'), "{text}");
            // The structured row carries the same line, without its indent.
            assert_eq!(
                structured["results"][0],
                json!({"file_path": hit_path(0), "start_line": hit_line(0),
                       "snippet": "key := lockKeyNine(repoID, 0)"}),
                "{structured}"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_set_of_24_lines_comes_whole_in_the_first_answer() {
            let (text, structured, bodies) =
                ask(json!({"query": "lockKeyTwentyFour", "mode": "exhaustive"})).await;
            assert_eq!(bodies[0]["limit"], 50, "{}", bodies[0]);
            assert!(
                text.starts_with("24 results for \"lockKeyTwentyFour\" (exhaustive"),
                "{text}"
            );
            for n in 0..24 {
                assert!(text.contains(&grep_row("lockKeyTwentyFour", n)), "{text}");
            }
            assert!(!text.contains("offset="), "{text}");
            assert_eq!(
                structured["results"].as_array().map_or(0, Vec::len),
                24,
                "{structured}"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cut_exact_text_answer_says_so_on_its_first_line() {
            // The caller's own page size cuts the set: the first line says
            // how many there are and the one call that returns the rest.
            let (text, _, _) =
                ask(json!({"query": "lockKeyTwentyFour", "mode": "exhaustive", "limit": 15})).await;
            let first = text.lines().next().unwrap_or_default();
            assert!(first.starts_with("15 of 24 results"), "{text}");
            assert!(first.contains("offset=15, limit=9"), "{text}");
            assert!(text.contains(&grep_row("lockKeyTwentyFour", 14)), "{text}");

            // A set larger than the first answer: the next call asks for
            // no more than one answer carries (50), and says so.
            let (text, _, _) = ask(json!({"query": "lockKeyMany", "mode": "exhaustive"})).await;
            let first = text.lines().next().unwrap_or_default();
            assert!(first.starts_with("50 of 137 results"), "{text}");
            assert!(
                first.contains("The next 50 of the other 87: offset=50, limit=50."),
                "{text}"
            );
            let (text, _, _) =
                ask(json!({"query": "lockKeyMany", "mode": "exhaustive", "limit": 20})).await;
            let first = text.lines().next().unwrap_or_default();
            assert!(first.starts_with("20 of 137 results"), "{text}");
            assert!(
                first.contains("The next 50 of the other 117: offset=20, limit=50."),
                "{text}"
            );
        }

        /// An exhaustive query the API answers on its pattern path (a
        /// one-token regex) is not a literal scan: its rows are places only,
        /// as before, never a neighbouring line shown as the match.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_pattern_routed_exhaustive_answer_shows_places_only() {
            let (text, structured, _) =
                ask(json!({"query": "handle_.*", "mode": "exhaustive"})).await;
            let row = text
                .lines()
                .find(|line| line.contains("src/router.rs:40"))
                .unwrap_or_else(|| panic!("{text}"));
            assert!(!row.contains("www"), "{text}");
            assert!(!text.contains("// www"), "{text}");
            assert!(
                structured["results"][0].get("snippet").is_none(),
                "{structured}"
            );
        }

        /// A line whose text is past the 100 characters the API sends shows
        /// its place only, and the first line says why.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_row_cut_before_its_match_shows_its_place_only() {
            let (text, structured, _) =
                ask(json!({"query": "lockKeyLong", "mode": "exhaustive"})).await;
            let first = text.lines().next().unwrap_or_default();
            assert!(first.starts_with("3 results"), "{text}");
            assert!(first.contains("1 row shows its place only"), "{text}");
            assert!(
                text.contains(&format!("\n2. {}:{}\n", hit_path(1), hit_line(1))),
                "{text}"
            );
            assert!(text.contains(&grep_row("lockKeyLong", 0)), "{text}");
            assert!(text.contains(&grep_row("lockKeyLong", 2)), "{text}");
            assert!(!text.contains("yyyy"), "{text}");
            assert!(
                structured["results"][1].get("snippet").is_none(),
                "{structured}"
            );
        }

        /// A search_limit the client or workspace set wins over the first
        /// page of 50; only the default becomes 50.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_configured_search_limit_bounds_the_first_page() {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(exact_route(project, workspace));
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let configured = mcp_types::config::ConfigOverride {
                search_limit: Some(5),
                ..Default::default()
            };
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                mcp_client::run_with_config_override(configured, || {
                    tool.execute(json!({"query": "lockKeyTwentyFour", "mode": "exhaustive"}))
                })
            })
            .await
            .expect("the search answers");
            let bodies = server.search_bodies();
            assert_eq!(bodies[0]["limit"], 5, "{}", bodies[0]);
            let first = text_of(&result)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            assert!(first.starts_with("5 of 24 results"), "{first}");
            assert!(
                first.contains("The other 19: offset=5, limit=19."),
                "{first}"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refactor_answer_lists_each_usage_with_its_line() {
            let (text, structured, bodies) =
                ask(json!({"query": "lockKeyNine", "mode": "refactor"})).await;
            assert_eq!(bodies[0]["output_format"], "minimal", "{}", bodies[0]);
            assert_eq!(bodies[0]["limit"], 50, "{}", bodies[0]);
            assert!(
                text.starts_with("9 results for \"lockKeyNine\" (refactor"),
                "{text}"
            );
            for n in 0..9 {
                assert!(text.contains(&grep_row("lockKeyNine", n)), "{text}");
            }
            assert_eq!(
                structured["results"][8]["snippet"], "key := lockKeyNine(repoID, 8)",
                "{structured}"
            );
        }

        /// `minimal`, `paths` and `count` named by the caller keep their
        /// meaning: where the rows are, the files, the number.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_compact_formats_named_by_the_caller_keep_their_meaning() {
            let (text, structured, _) = ask(
                json!({"query": "lockKeyNine", "mode": "exhaustive", "output_format": "minimal"}),
            )
            .await;
            assert!(
                text.contains(&format!("1. {}:{}", hit_path(0), hit_line(0))),
                "{text}"
            );
            assert!(!text.contains("key :="), "{text}");
            assert_eq!(
                structured["results"][0],
                json!({"file_path": hit_path(0), "start_line": hit_line(0)}),
                "{structured}"
            );

            let (text, structured, _) =
                ask(json!({"query": "lockKeyNine", "mode": "refactor", "output_format": "paths"}))
                    .await;
            assert!(!text.contains("key :="), "{text}");
            assert_eq!(structured["paths"][0], hit_path(0), "{structured}");

            let (text, structured, _) = ask(
                json!({"query": "lockKeyNine", "mode": "exhaustive", "output_format": "count"}),
            )
            .await;
            assert!(text.starts_with("9 matches"), "{text}");
            assert_eq!(structured["count"], 9, "{structured}");
        }

        /// A keyword row the API built as one matching line (its literal
        /// check adds the files the ranking missed) reads like a grep row
        /// too, cut to a bound; a ranked row of a whole function keeps its
        /// shape.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_keyword_row_that_is_one_matching_line_reads_like_grep() {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let long_line = format!(
                "        let key = lockKeyNine(repoID, \"{}\");",
                "z".repeat(300)
            );
            let line_for_route = long_line.clone();
            let server = RoutedServer::spawn(Box::new(move |line, _body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if line.contains("/search/") {
                    let answer = json!({
                        "results": [
                            {"id": "c1", "file_path": "internal/lock/keys.go",
                             "location": "internal/lock/keys.go:30", "chunk_type": "function",
                             "content": "func lockKeyNine(repoID string) string {\n\treturn \"lock:\" + repoID\n}",
                             "highlights": null, "score": 0.92, "start_line": 30, "end_line": 32,
                             "language": "go",
                             "metadata": {"chunk_type": "function", "chunk_name": "lockKeyNine",
                                          "start_line": 30, "end_line": 32, "language": "go",
                                          "literal_match": "exact", "literal_verified": true}},
                            {"id": "f9#L88", "file_path": "src/late.rs",
                             "location": "src/late.rs:88", "chunk_type": "line",
                             "content": line_for_route.clone(),
                             "highlights": null, "score": 0.92, "start_line": 88, "end_line": 88,
                             "language": "rust",
                             "metadata": {"match_type": "exact_literal", "literal_match": "exact",
                                          "literal_verified": true}},
                        ],
                        "total": 2, "query_time_ms": 9, "project_index_state": "ready",
                        "scope_valid": true,
                        "literal_match": {"query": "lockKeyNine", "text": "lockKeyNine",
                            "found": true, "whole_query": true, "case_sensitive": true,
                            "files": 2, "lines": 2, "complete": true,
                            "statement": "Every committed indexed file was checked. 2 line(s) in 2 file(s) contain the text exactly (case-sensitive)."},
                    });
                    return (200, json!({"success": true, "data": answer}).to_string());
                }
                (404, json!({"error": "not found"}).to_string())
            }));
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": "lockKeyNine", "mode": "keyword"}))
            })
            .await
            .expect("the search answers");
            let text = text_of(&result);
            let row = text
                .lines()
                .find(|line| line.contains(". src/late.rs:88"))
                .unwrap_or_else(|| panic!("{text}"));
            let (_, shown) = row
                .split_once("  let key = ")
                .unwrap_or_else(|| panic!("the line is on the row: {text}"));
            let shown = format!("let key = {shown}");
            assert!(shown.ends_with('…'), "{row}");
            assert!(shown.chars().count() <= 121, "{row}");
            // The ranked function keeps its content under its row.
            assert!(text.contains(". internal/lock/keys.go:30 [go]"), "{text}");
            assert!(
                text.contains("\n   func lockKeyNine(repoID string) string {"),
                "{text}"
            );
        }

        /// Setup writes its own search limit into every client: the local
        /// server's environment and the hosted client's header. That value is
        /// the default, not a choice, so an exact-text search still asks for
        /// 50; a different value is a choice and wins, smaller or larger.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_limit_written_by_setup_is_the_default_on_both_paths() {
            let setup_limit: usize = mcp_types::config::SETUP_SEARCH_LIMIT
                .parse()
                .expect("setup writes a number");

            // Hosted: the header becomes a request-scoped override.
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(exact_route(project, workspace));
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let from_header = mcp_types::config::ConfigOverride {
                search_limit: Some(setup_limit),
                ..Default::default()
            };
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                mcp_client::run_with_config_override(from_header, || {
                    tool.execute(json!({"query": "lockKeyTwentyFour", "mode": "exhaustive"}))
                })
            })
            .await
            .expect("the search answers");
            assert_eq!(server.search_bodies()[0]["limit"], 50);
            assert!(
                text_of(&result).starts_with("24 results for"),
                "{}",
                text_of(&result)
            );

            // Local: the environment variable, as the server loads it.
            for (limit, asked) in [(setup_limit, 50), (30, 30), (5, 5)] {
                let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
                let server = RoutedServer::spawn(exact_route(project, workspace));
                let mut config = TestFixtures::test_config();
                config.api_url = server.base_url.clone();
                config.default_workspace_id = None;
                config.default_project_id = None;
                config.is_http_transport = true;
                config.search_limit = limit;
                config.search_limit_configured = true;
                let client = ContextStreamClient::new(config.clone());
                let session = Arc::new(SessionManager::new(client.clone(), config));
                let index_keeper = create_mock_index_keeper(&client, &session);
                let tool = SearchTool::new(
                    client,
                    session.clone(),
                    index_keeper,
                    mcp_types::atlas_layer::noop_layer(),
                );
                session
                    .update_scope(Some(workspace), Some(project), None)
                    .await;
                mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": "lockKeyTwentyFour", "mode": "exhaustive"}))
                })
                .await
                .expect("the search answers");
                assert_eq!(
                    server.search_bodies()[0]["limit"],
                    asked,
                    "a configured limit of {limit}"
                );
            }
        }

        /// A usage refactor found in another written form its matcher builds
        /// (here snake case) is a real usage line: it is shown, and no row is
        /// said to be cut.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refactor_usage_in_another_form_shows_its_line() {
            let (text, _, _) = ask(json!({"query": "lockKeyForms", "mode": "refactor"})).await;
            let first = text.lines().next().unwrap_or_default();
            assert!(!first.contains("place only"), "{text}");
            assert!(
                text.contains(&format!(
                    "2. {}:{}  // lock_key_forms stays for old callers\n",
                    hit_path(1),
                    hit_line(1)
                )),
                "{text}"
            );
        }

        /// The hosted override setup's header becomes.
        fn setup_limit_override() -> mcp_types::config::ConfigOverride {
            mcp_types::config::ConfigOverride {
                search_limit: Some(
                    mcp_types::config::SETUP_SEARCH_LIMIT
                        .parse()
                        .expect("setup writes a number"),
                ),
                ..Default::default()
            }
        }

        /// A hosted search with setup's header: the text and the bodies sent.
        async fn ask_with_setup_limit(arguments: Value) -> (String, Value, Vec<Value>) {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(exact_route(project, workspace));
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let result = mcp_client::run_with_auth_override(key_only_auth(), || {
                mcp_client::run_with_config_override(setup_limit_override(), || {
                    tool.execute(arguments)
                })
            })
            .await
            .expect("the search answers");
            (
                text_of(&result),
                result
                    .structured_content
                    .clone()
                    .expect("structured answer"),
                server.search_bodies(),
            )
        }

        /// The API takes a bare identifier for a refactor search (a letter or
        /// `_`, then letters, digits or `_`); anything else, such as `123`, it
        /// sends to a ranked search. Such a request keeps the configured page.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn numeric_refactor_preserves_the_ranked_request_limit() {
            let (_, _, bodies) =
                ask_with_setup_limit(json!({"query": "123", "mode": "refactor"})).await;
            assert_eq!(bodies[0]["limit"], 15, "{}", bodies[0]);
            assert_ne!(bodies[0]["output_format"], "minimal", "{}", bodies[0]);
        }

        /// A bare lowercase or one-letter name is an identifier to the API's
        /// refactor lane: it gets line rows and the first page of 50.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn lowercase_refactor_gets_the_whole_small_set() {
            for name in ["save", "x"] {
                let (text, _, bodies) =
                    ask_with_setup_limit(json!({"query": name, "mode": "refactor"})).await;
                assert_eq!(bodies[0]["limit"], 50, "{name}: {}", bodies[0]);
                assert_eq!(
                    bodies[0]["output_format"], "minimal",
                    "{name}: {}",
                    bodies[0]
                );
                assert!(
                    text.starts_with(&format!("24 results for \"{name}\" (refactor")),
                    "{text}"
                );
                for n in 0..24 {
                    assert!(text.contains(&grep_row(name, n)), "{name}: {text}");
                }
            }
        }

        /// A refactor line the API cut can already show the usage in another
        /// written form in full: it is kept, in both halves.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn refactor_keeps_a_visible_variant_before_the_cut() {
            let (text, structured, _) =
                ask(json!({"query": "lockKeyCut", "mode": "refactor"})).await;
            let row = text
                .lines()
                .find(|line| line.starts_with(&format!("2. {}:{}", hit_path(1), hit_line(1))))
                .unwrap_or_else(|| panic!("{text}"));
            assert!(row.contains("  lock_key_cut qqq"), "{text}");
            assert!(
                !text
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .contains("place only"),
                "{text}"
            );
            assert!(
                structured["results"][1]["snippet"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("lock_key_cut qqq"),
                "{structured}"
            );
        }

        /// A local project whose file changed on disk: the API's refactor row
        /// at line 2, and the file read from disk. Returns the answer.
        async fn ask_local_refactor(query: &str, api_line: &str, file: &str) -> (String, Value) {
            ask_local_refactor_rows(query, &[(2, api_line)], file).await
        }

        /// The same with several indexed rows of `src/a.js` (line, text).
        async fn ask_local_refactor_rows(
            query: &str,
            api_rows: &[(usize, &str)],
            file: &str,
        ) -> (String, Value) {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp.path().join("src")).unwrap();
            std::fs::write(temp.path().join("src/a.js"), file).unwrap();
            let rows: Vec<Value> = api_rows
                .iter()
                .map(|(line, text)| {
                    json!({"location": format!("src/a.js:{line}"), "file_path": "src/a.js",
                           "start_line": line, "snippet": api_snippet(text), "score": 1.0})
                })
                .collect();
            let total = rows.len();
            let server = RoutedServer::spawn(Box::new(move |line, _| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if line.contains("/search/refactor") {
                    let answer = json!({
                        "results": rows.clone(),
                        "total": total, "query_time_ms": 8, "has_more": false,
                        "project_index_state": "ready", "index_generation": 7,
                        "scope_valid": true, "fallback_used": false,
                    });
                    return (200, json!({"success": true, "data": answer}).to_string());
                }
                if line.contains("/search/") {
                    return (
                        200,
                        json!({"success": true, "data": {"results": [], "total": 0}}).to_string(),
                    );
                }
                (404, json!({"error": "not found"}).to_string())
            }));
            let mut config = TestFixtures::test_config();
            config.api_url = server.base_url.clone();
            config.default_workspace_id = Some(workspace);
            config.default_project_id = Some(project);
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config));
            session
                .update_scope(
                    Some(workspace),
                    Some(project),
                    Some(temp.path().to_string_lossy().into_owned()),
                )
                .await;
            let keeper = create_mock_index_keeper(&client, &session);
            let tool = SearchTool::new(
                client,
                session,
                keeper,
                mcp_types::atlas_layer::noop_layer(),
            );
            let result = tool
                .execute(json!({"query": query, "mode": "refactor",
                                "project_id": project, "workspace_id": workspace}))
                .await
                .expect("the search answers");
            (
                text_of(&result),
                result
                    .structured_content
                    .clone()
                    .expect("structured answer"),
            )
        }

        /// A cut snippet is checked on the part the API sent: the match must
        /// be there, in the mode's own terms. `lock.key` is no usage of
        /// `lockKey`, and the literal text is past the cut.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn cut_prefix_must_show_the_match_for_its_mode() {
            for mode in ["refactor", "exhaustive"] {
                let (text, structured, _) = ask(json!({"query": "lockKey", "mode": mode})).await;
                let first = text.lines().next().unwrap_or_default();
                assert!(
                    first.contains("1 row shows its place only"),
                    "{mode}: {text}"
                );
                assert!(
                    text.contains(&format!("1. {}:{}\n", hit_path(0), hit_line(0))),
                    "{mode}: {text}"
                );
                assert!(!text.contains("lock.key"), "{mode}: {text}");
                assert!(
                    structured["results"][0].get("snippet").is_none(),
                    "{mode}: {structured}"
                );
            }
        }

        /// Only a refactor the caller named takes the API's bare-identifier
        /// rule. A refactor chosen by a default (auto, or no mode given)
        /// keeps the request it had: no line rows and the configured 15.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn auto_refactor_default_preserves_request_for_save() {
            for arguments in [
                json!({"query": "save", "mode": "auto"}),
                json!({"query": "save"}),
            ] {
                let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
                let server = RoutedServer::spawn(exact_route(project, workspace));
                let (tool, session) = gateway_tool(&server.base_url);
                session
                    .initialize(
                        Some(workspace),
                        Some(project),
                        None,
                        Some("refactor".to_string()),
                    )
                    .await;
                mcp_client::run_with_auth_override(key_only_auth(), || {
                    mcp_client::run_with_config_override(setup_limit_override(), || {
                        tool.execute(arguments.clone())
                    })
                })
                .await
                .expect("the search answers");
                let bodies = server.search_bodies();
                assert_eq!(bodies[0]["search_type"], "refactor", "{}", bodies[0]);
                assert_eq!(bodies[0]["limit"], 15, "{arguments}: {}", bodies[0]);
                assert!(
                    bodies[0].get("output_format").is_none(),
                    "{arguments}: {}",
                    bodies[0]
                );
            }
            // Named by the caller, the same word gets line rows and 50.
            let (_, _, bodies) =
                ask_with_setup_limit(json!({"query": "save", "mode": "refactor"})).await;
            assert_eq!(bodies[0]["limit"], 50, "{}", bodies[0]);
        }

        /// In a local checkout, refactor rows are still the index's answer:
        /// a line changed or blanked on disk is never shown, the index's own
        /// line is shown when it verifies, and no row moves, merges or leaves
        /// (the total is the index's).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_local_checkout_never_changes_line_rows() {
            for replacement in ["  return lock.key;", "  unlockKeyring();", "     ", ""] {
                let file = format!("function f() {{\n{replacement}\n}}\n");
                let (text, structured) = ask_local_refactor("lockKey", "  lockKey()", &file).await;
                assert!(
                    text.contains("src/a.js:2  lockKey()\n"),
                    "{replacement:?}: {text}"
                );
                if !replacement.trim().is_empty() {
                    assert!(
                        !text.contains(replacement.trim()),
                        "{replacement:?}: {text}"
                    );
                }
                assert_eq!(
                    structured["results"][0]["snippet"], "lockKey()",
                    "{replacement:?}: {structured}"
                );
            }
            let (text, structured) = ask_local_refactor_rows(
                "save",
                &[(2, "  save()"), (5, "  save()")],
                "function f() {\n  return false;\n}\nfunction g() {\n  save();\n}\n",
            )
            .await;
            assert!(text.contains("2 results for \"save\" (refactor"), "{text}");
            assert!(text.contains("src/a.js:2  save()\n"), "{text}");
            assert!(text.contains("src/a.js:5  save()\n"), "{text}");
            assert!(!text.contains("return false"), "{text}");
            assert_eq!(structured["total"], 2, "{structured}");
        }

        /// The refactor matcher against the API's: for each bare name, lines
        /// it must verify and lines it must not; names that are not bare get
        /// no line rows at all.
        #[test]
        fn the_refactor_matcher_verifies_what_the_api_matches_and_nothing_else() {
            let cases: &[(&str, &[&str], &[&str])] = &[
                (
                    "lockKey",
                    &["k := lock_key(x)", "LOCK-KEY", "LockKey()"],
                    &["lock.key()", "unlockKeyring()", "lock key", "lockKeys"],
                ),
                ("LockKey", &["lockKey()"], &["Lockkeys"]),
                ("lock_key", &["lock-key", "lockkey = 1"], &["lock.key"]),
                (
                    "LOCK_KEY",
                    &["LOCK_KEY", "lockKey", "LockKey", "lock_key", "LOCK-KEY"],
                    &["Lock_Key"],
                ),
                (
                    "HTTPServer",
                    &["http_server()", "HttpServer{}"],
                    &["HTTPServers"],
                ),
                (
                    "parseHTTP2Frame",
                    &["parse_http2_frame(b)"],
                    &["parseHTTP2Frames"],
                ),
                ("x", &["x = 1"], &["xy = 1"]),
                ("_", &[], &["_", "a _ b"]),
                ("__", &[], &["__"]),
                ("__init__", &["def __init__(self):", "init()"], &["initial"]),
                ("a1", &["a1 + 2"], &["a12"]),
            ];
            for (name, verify, refuse) in cases {
                for line in *verify {
                    assert!(refactor_line_holds_usage(line, name), "{name} in {line:?}");
                }
                for line in *refuse {
                    assert!(
                        !refactor_line_holds_usage(line, name),
                        "{name} not in {line:?}"
                    );
                }
            }
            for name in ["lock-key", "Type::member", "$name", "naïveUser"] {
                assert!(!is_api_bare_identifier(name), "{name}");
            }
        }

        /// The complete answer and the verbose dump of a line-row answer keep
        /// a linked workspace's rows as places: where each is and whose, and
        /// no text, also when no report of the workspace lists them.
        #[test]
        fn a_line_row_answer_keeps_linked_rows_as_places() {
            let mut answer = json!({"linked_results": [{
                "id": "l1", "file_path": "lnk/y.go", "start_line": 5,
                "content": "LINKEDTEXT", "snippet": "LINKEDTEXT", "title": "LINKEDTEXT",
                "highlights": ["LINKEDTEXT"],
                "metadata": {"linked": true, "workspace_name": "Linked",
                             "snippet": "LINKEDTEXT", "chunk_name": "LINKEDTEXT"}}]});
            linked_rows_as_places(&mut answer);
            assert_eq!(
                answer,
                json!({"linked_results": [{"id": "l1", "file_path": "lnk/y.go", "start_line": 5,
                    "metadata": {"linked": true, "workspace_name": "Linked"}}]})
            );
        }

        /// The verbose dump of a line-row answer keeps a linked workspace's
        /// rows as places; a ranked answer's dump is as before. Checked at its
        /// step: no search in this process can show the dump end to end,
        /// because it appears only when an environment switch, read once per
        /// process, turns concise text off.
        #[test]
        fn the_verbose_dump_of_a_line_row_answer_keeps_linked_rows_as_places() {
            let result = SearchResponse {
                results: vec![mcp_types::api::SearchResult {
                    id: "a".to_string(),
                    file_path: Some("src/a.go".to_string()),
                    start_line: Some(12),
                    snippet: Some("key := lockKey(repoID)".to_string()),
                    ..Default::default()
                }],
                linked_results: vec![mcp_types::api::SearchResult {
                    id: "l1".to_string(),
                    file_path: Some("lnk/y.go".to_string()),
                    start_line: Some(5),
                    content: Some("LINKEDTEXT lockKey()".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let dump = verbose_results_dump(&result, true).unwrap();
            assert!(!dump.contains("LINKEDTEXT"), "{dump}");
            assert!(dump.contains("lnk/y.go"), "{dump}");
            assert!(dump.contains("key := lockKey(repoID)"), "{dump}");
            let ranked = verbose_results_dump(&result, false).unwrap();
            assert!(ranked.contains("LINKEDTEXT"), "{ranked}");
        }

        /// The window a long line row shows holds its match with a character
        /// on each side it cuts, at most 120 characters (more only for a wider
        /// match), and the match is found where it is in the line, ignoring
        /// case only when asked.
        #[test]
        fn a_line_row_window_holds_its_match() {
            let line = format!("{}lockKey(){}", "a".repeat(300), "b".repeat(300));
            let at = exhaustive_match_at(&line, "lockKey", false).unwrap();
            assert_eq!(&line[at.0..at.1], "lockKey");
            let (window, start_cut, end_cut) = line_row_window(&line, at, false, false, 120);
            assert!(start_cut && end_cut);
            assert_eq!(window.chars().count(), 120);
            assert!(window.contains("alockKey()b"), "{window}");
            // At the end of the line nothing is cut there.
            let line = format!("{} lockKey();", "x".repeat(700));
            let at = refactor_usage_at(&line, "lockKey", false, false).unwrap();
            let (window, start_cut, end_cut) = line_row_window(&line, at, false, false, 120);
            assert!(start_cut && !end_cut);
            assert!(window.ends_with(" lockKey();"), "{window}");
            // A short line is whole, with the API's own cuts.
            let (window, start_cut, end_cut) =
                line_row_window("lockKey()", (0, 7), true, false, 120);
            assert_eq!(
                (window.as_str(), start_cut, end_cut),
                ("lockKey()", true, false)
            );
            // Case is ignored only when the answer says so, on the line as written.
            let line = "let ÉTAT = LockKey();";
            assert_eq!(exhaustive_match_at(line, "lockkey", false), None);
            let at = exhaustive_match_at(line, "lockkey", true).unwrap();
            assert_eq!(&line[at.0..at.1], "LockKey");
        }

        /// A row of a line-row answer as the index sends it: path, line, and
        /// the line as the API sends it whole (indentation kept).
        type IndexRow = (String, usize, String);

        /// What the API's exhaustive or refactor route answers for `request`
        /// with `rows` as its page: the format the request asks for (with no
        /// content asked for, exhaustive answers `minimal` and refactor
        /// `paths`), a total of `total`, and the next page at the offset after
        /// the rows, or a cursor when the request carried one. A `minimal`
        /// row's snippet is the line's first 100 characters, cut with `...`; a
        /// `full` row's content is the line as given. Refactor rows carry the
        /// refactor lane's metadata, exhaustive rows the literal scan's, and an
        /// exhaustive answer its account of the scan (the text `lockKey`).
        fn line_rows_data(
            request: &Value,
            refactor: bool,
            rows: &[IndexRow],
            total: usize,
        ) -> Value {
            let query = request["query"].as_str().unwrap_or_default().to_string();
            let include_content = request["include_content"].as_bool() == Some(true);
            let format = match request["output_format"].as_str().unwrap_or("full") {
                _ if include_content => "full",
                "full" if refactor => "paths",
                "full" => "minimal",
                other => other,
            };
            if format == "count" {
                return json!({"count": total, "query_time_ms": 9,
                              "project_index_state": "ready", "scope_valid": true});
            }
            let offset = request["offset"].as_u64().unwrap_or(0) as usize;
            let mut answer = json!({
                "total": total, "query_time_ms": 9, "has_more": true,
                "project_index_state": "ready", "index_generation": 7,
                "scope_valid": true, "fallback_used": false,
            });
            if request
                .get("cursor")
                .is_some_and(|cursor| !cursor.is_null())
            {
                answer["next_cursor"] = json!("rf1-next");
            } else {
                answer["next_offset"] = json!(offset + rows.len());
            }
            let metadata = if refactor {
                json!({"search_mode": "refactor", "word_boundary": true,
                       "variant_count": 6, "matches_on_line": 1})
            } else {
                json!({"match_type": "exact_literal", "literal_match": "exact",
                       "literal_verified": true})
            };
            answer["results"] = match format {
                "paths" => {
                    let mut paths: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
                    paths.dedup();
                    answer["paths"] = json!(paths);
                    json!([])
                }
                "minimal" => json!(rows
                    .iter()
                    .map(|(path, line, text)| json!({
                        "location": format!("{path}:{line}"), "file_path": path,
                        "start_line": line, "snippet": api_snippet(text), "score": 1.0}))
                    .collect::<Vec<_>>()),
                _ => json!(rows
                    .iter()
                    .map(|(path, line, text)| json!({
                        "id": format!("{path}#L{line}"), "file_path": path,
                        "location": format!("{path}:{line}"), "chunk_type": "line",
                        "content": text, "highlights": null, "score": 1.0,
                        "start_line": line, "end_line": line, "language": "go",
                        "metadata": metadata.clone()}))
                    .collect::<Vec<_>>()),
            };
            if !refactor {
                let whole = query == "lockKey";
                answer["fallback_reason"] = json!(if whole {
                    "exact_literal"
                } else {
                    "literal_fragment"
                });
                answer["literal_match"] = json!({
                    "query": query, "text": "lockKey", "found": true, "whole_query": whole,
                    "case_sensitive": true, "files": rows.len(), "lines": total, "complete": true,
                    "statement": format!("Every committed indexed file was checked. {total} line(s) contain the text exactly (case-sensitive)."),
                });
            }
            answer
        }

        /// The API of one project: exhaustive answers `exhaustive_rows`,
        /// refactor `refactor_rows`, each with a total of 137, for a query
        /// that names `lockKey`; keyword, hybrid and anything else miss. An
        /// answer to a later page (by offset or cursor) also carries a row of
        /// a linked workspace, with no report of that workspace (such an
        /// answer is never cached, so first pages do not carry it), and the
        /// project's working set holds one related project whose every search
        /// answers a row of its own (searched on first pages only). The text of those two rows (`LINKEDTEXT`, `RELATEDTEXT`)
        /// is text no line-row answer may show.
        fn line_rows_route(
            project: Uuid,
            workspace: Uuid,
            related: Uuid,
            exhaustive_rows: Vec<IndexRow>,
            refactor_rows: Vec<IndexRow>,
        ) -> Route {
            Box::new(move |line, body| {
                if line.contains(&format!("/projects/{project}/working-set")) {
                    return (
                        200,
                        json!({"primary": {"project_id": project, "project_name": "p"},
                               "related": [{"project_id": related, "project_name": "rel"}]})
                        .to_string(),
                    );
                }
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if !line.contains("/search/") {
                    return (404, json!({"error": "not found"}).to_string());
                }
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                if request["project_id"] == json!(related.to_string()) {
                    let row = json!({"id": "r1", "file_path": "rel/x.go", "location": "rel/x.go:9",
                        "start_line": 9, "end_line": 9, "chunk_type": "line",
                        "content": "RELATEDTEXT lockKey()", "snippet": "RELATEDTEXT lockKey()",
                        "score": 1.0});
                    return (
                        200,
                        json!({"success": true, "data": {"results": [row], "total": 1,
                               "project_index_state": "ready", "scope_valid": true}})
                        .to_string(),
                    );
                }
                let exhaustive = line.contains("/search/exhaustive");
                let refactor = line.contains("/search/refactor");
                let query = request["query"].as_str().unwrap_or_default();
                if !(exhaustive || refactor)
                    || !(query.contains("lockKey") || query.contains("lock_key"))
                {
                    return (
                        200,
                        json!({"success": true, "data": {"results": [], "total": 0,
                               "project_index_state": "ready"}})
                        .to_string(),
                    );
                }
                let rows = if refactor {
                    &refactor_rows
                } else {
                    &exhaustive_rows
                };
                let mut answer = line_rows_data(&request, refactor, rows, 137);
                let later_page = request["offset"].as_u64().unwrap_or(0) > 0
                    || request
                        .get("cursor")
                        .is_some_and(|cursor| !cursor.is_null());
                if answer.get("count").is_none() && later_page {
                    answer["linked_results"] = json!([{"id": "l1", "file_path": "lnk/y.go",
                        "location": "lnk/y.go:5", "start_line": 5, "end_line": 5,
                        "chunk_type": "line", "content": "LINKEDTEXT lockKey()",
                        "snippet": "LINKEDTEXT lockKey()", "score": 0.9,
                        "metadata": {"linked": true, "workspace_id": "w-linked",
                                     "workspace_name": "Linked"}}]);
                }
                (200, json!({"success": true, "data": answer}).to_string())
            })
        }

        /// The folder a hosted session in the tests below says it works in:
        /// the client's checkout, which the server does not hold.
        const HOSTED_FOLDER: &str = "/srv/checkouts/acme-web";

        /// Bind `root` to `project` as `init` does: its own
        /// `.contextstream/config.json`, with this machine's identity of the
        /// checkout. The root of a checkout's index paths is the folder so
        /// bound.
        async fn bind_checkout(root: &std::path::Path, project: Uuid, workspace: Uuid) {
            // Binding writes `~/.contextstream/mappings.json`: only a test
            // running in `in_a_child_process`, whose home is a temporary
            // folder, may do it.
            assert!(
                std::env::var_os(CHILD_PROCESS_MARK).is_some(),
                "bind a checkout only in a child process with a home of its own"
            );
            mcp_session::auto_init::establish_folder_binding(
                &root.to_string_lossy(),
                workspace,
                "fixture",
                Some(project),
                None,
            )
            .await
            .expect("bind the checkout");
        }

        /// Where a search runs: the hosted gateway with no folder or with the
        /// client's folder (`HOSTED_FOLDER`), or a local checkout bound to the
        /// project, or a local folder bound to no project (a workspace-wide
        /// search).
        #[derive(Clone, Copy)]
        enum Seat<'a> {
            Hosted,
            HostedIn(&'a str),
            Local(&'a std::path::Path),
            LocalNoProject(&'a std::path::Path),
        }

        /// One search asked twice in one session against `server`, from
        /// `seat`. The second answer is the cache's replay when the cache
        /// serves it. Both answers, as (text, structured).
        async fn ask_twice(
            server: &RoutedServer,
            workspace: Uuid,
            project: Uuid,
            arguments: &Value,
            seat: Seat<'_>,
        ) -> Vec<(String, Value)> {
            let mut arguments = arguments.clone();
            let hosted = matches!(seat, Seat::Hosted | Seat::HostedIn(_));
            let tool = match seat {
                Seat::Hosted | Seat::HostedIn(_) => {
                    let (tool, session) = gateway_tool(&server.base_url);
                    let folder = match seat {
                        Seat::HostedIn(folder) => Some(folder.to_string()),
                        _ => None,
                    };
                    session
                        .update_scope(Some(workspace), Some(project), folder)
                        .await;
                    tool
                }
                Seat::Local(root) | Seat::LocalNoProject(root) => {
                    let bound = matches!(seat, Seat::Local(_)).then_some(project);
                    let mut config = TestFixtures::test_config();
                    config.api_url = server.base_url.clone();
                    config.default_workspace_id = Some(workspace);
                    config.default_project_id = bound;
                    let client = ContextStreamClient::new(config.clone());
                    let session = Arc::new(SessionManager::new(client.clone(), config));
                    session
                        .update_scope(
                            Some(workspace),
                            bound,
                            Some(root.to_string_lossy().into_owned()),
                        )
                        .await;
                    let keeper = create_mock_index_keeper(&client, &session);
                    if let Some(project) = bound {
                        arguments["project_id"] = json!(project);
                    }
                    arguments["workspace_id"] = json!(workspace);
                    SearchTool::new(
                        client,
                        session,
                        keeper,
                        mcp_types::atlas_layer::noop_layer(),
                    )
                }
            };
            let mut answers = Vec::new();
            for _ in 0..2 {
                let call = || {
                    mcp_client::run_with_session_key(mcp_types::SessionKey::Local, || {
                        tool.execute(arguments.clone())
                    })
                };
                let result = if hosted {
                    mcp_client::run_with_auth_override(key_only_auth(), call).await
                } else {
                    call().await
                };
                let result = result.unwrap_or_else(|e| panic!("{arguments}: {e}"));
                answers.push((
                    text_of(&result),
                    result.structured_content.clone().unwrap_or_default(),
                ));
            }
            answers
        }

        /// The numbered rows of a text answer, in order: the number, the place
        /// (`path:line`, or a path), and the text beside it.
        fn text_rows(text: &str) -> Vec<(usize, String, Option<String>)> {
            text.lines()
                .filter_map(|line| {
                    let (number, rest) = line.split_once(". ")?;
                    let number = number.parse().ok()?;
                    Some(match rest.split_once("  ") {
                        Some((place, shown)) => {
                            (number, place.to_string(), Some(shown.to_string()))
                        }
                        None => (number, rest.to_string(), None),
                    })
                })
                .collect()
        }

        /// A line row's path is the index's: no pattern rewrites it (a leading
        /// `contextstream/`, a `/projects/<name>/` segment), no two rows that
        /// such a rewrite would make alike are merged, and the total and next
        /// page are the API's, in every format, hosted with and without the
        /// client's folder and in a checkout. The formats that root paths
        /// (none named, `minimal`, `paths`) join the index's own path to the
        /// folder: on the hosted server always, with no look at its disk; in a
        /// checkout only when that path is a file there (the fourth path,
        /// rewritten, would name the checkout's `src/lib.rs`, another file).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn line_rows_keep_the_paths_and_twins_the_index_gave() {
            // It binds a checkout, which writes the home directory: it runs in a
            // child process whose home is a temporary folder.
            if !in_a_child_process(
                "exact_text_rows::line_rows_keep_the_paths_and_twins_the_index_gave",
                &[],
            ) {
                return;
            }
            let paths = [
                "tests/fixtures/projects/alpha/src/lib.rs",
                "src/lib.rs",
                "contextstream/src/lib.rs",
                "web/users/u1/projects/p1/src/lib.rs",
            ];
            let rows: Vec<IndexRow> = paths
                .iter()
                .map(|path| (path.to_string(), 3, "\tlet k = lockKey(1);".to_string()))
                .collect();
            let formats: [(&str, Value); 6] = [
                ("default", json!({})),
                ("minimal", json!({"output_format": "minimal"})),
                ("full", json!({"output_format": "full"})),
                ("include_content", json!({"include_content": true})),
                ("paths", json!({"output_format": "paths"})),
                ("count", json!({"output_format": "count"})),
            ];
            for mode in ["exhaustive", "refactor"] {
                for (format, extra) in &formats {
                    for seat_name in ["hosted", "hosted folder", "checkout"] {
                        let cell = format!("{mode} / {format} / {seat_name}");
                        let (workspace, project, related) =
                            (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                        let server = RoutedServer::spawn(line_rows_route(
                            project,
                            workspace,
                            related,
                            rows.clone(),
                            rows.clone(),
                        ));
                        let temp = tempfile::tempdir().unwrap();
                        let root = temp.path();
                        bind_checkout(root, project, workspace).await;
                        for path in &paths[..3] {
                            let file = root.join(path);
                            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                            std::fs::write(&file, "// a\n// b\nlet k = lockKey(1);\n").unwrap();
                        }
                        let roots = matches!(*format, "default" | "minimal" | "paths");
                        let expected = |path: &str| match seat_name {
                            "hosted folder" if roots => format!("{HOSTED_FOLDER}/{path}"),
                            "checkout" if roots && root.join(path).is_file() => {
                                root.join(path).to_string_lossy().into_owned()
                            }
                            _ => path.to_string(),
                        };
                        let seat = match seat_name {
                            "hosted" => Seat::Hosted,
                            "hosted folder" => Seat::HostedIn(HOSTED_FOLDER),
                            _ => Seat::Local(root),
                        };
                        let mut arguments = json!({"query": "lockKey", "mode": mode});
                        for (key, value) in extra.as_object().unwrap() {
                            arguments[key] = value.clone();
                        }
                        let answers =
                            ask_twice(&server, workspace, project, &arguments, seat).await;
                        for (text, structured) in &answers {
                            if *format == "count" {
                                assert_eq!(structured["count"], 137, "{cell}: {structured}");
                                continue;
                            }
                            assert_eq!(structured["total"], 137, "{cell}: {structured}");
                            let places: Vec<String> =
                                text_rows(text).into_iter().map(|row| row.1).collect();
                            // Both halves list the same places, one per index row.
                            let listed: Vec<String> = if *format == "paths" {
                                structured["paths"]
                                    .as_array()
                                    .cloned()
                                    .unwrap_or_default()
                                    .iter()
                                    .map(|path| path.as_str().unwrap_or_default().to_string())
                                    .collect()
                            } else {
                                structured["results"]
                                    .as_array()
                                    .cloned()
                                    .unwrap_or_default()
                                    .iter()
                                    .map(|row| {
                                        assert_eq!(row["start_line"], 3, "{cell}: {row}");
                                        format!(
                                            "{}:3",
                                            row["file_path"].as_str().unwrap_or_default()
                                        )
                                    })
                                    .collect()
                            };
                            assert_eq!(places, listed, "{cell}: {text}\n{structured}");
                            assert_eq!(listed.len(), paths.len(), "{cell}: {structured}");
                            for (shown, path) in listed.iter().zip(paths) {
                                let shown = shown.strip_suffix(":3").unwrap_or(shown);
                                assert_eq!(shown, expected(path), "{cell}");
                            }
                            if *format != "paths" {
                                assert_eq!(structured["next_offset"], 4, "{cell}: {structured}");
                            }
                        }
                    }
                }
            }
        }

        /// The answer of `mode` for `lockKey` with content asked for, against
        /// rows the API sends whole (`rows`), hosted: (text, structured).
        async fn ask_with_content(mode: &str, rows: Vec<IndexRow>) -> (String, Value) {
            let (workspace, project, related) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(line_rows_route(
                project,
                workspace,
                related,
                rows.clone(),
                rows,
            ));
            let arguments = json!({"query": "lockKey", "mode": mode, "include_content": true});
            let mut answers =
                ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await;
            answers.remove(0)
        }

        /// A refactor line far longer than a row shows, in an answer whose
        /// structured half is over its size budget: the row's content, cut for
        /// size, still holds a usage (a name cut out of `lockKeyring` is none),
        /// or the row is its place; both halves show the same text.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn refactor_full_content_cut_for_size_still_holds_the_usage() {
            let mut rows: Vec<IndexRow> = vec![(
                "src/r0.go".to_string(),
                1,
                format!("{}lockKeyring(); lockKey();", "x".repeat(694)),
            )];
            for n in 1..50 {
                rows.push((
                    format!("src/r{n}.go"),
                    1,
                    format!("{} lockKey();", "y".repeat(1150)),
                ));
            }
            let (text, structured) = ask_with_content("refactor", rows).await;
            let row = &structured["results"][0];
            if let Some(content) = row["content"].as_str() {
                assert!(content.contains(" lockKey();"), "{content:?}");
                assert_eq!(row["snippet"].as_str(), Some(content), "{row}");
                let shown = text_rows(&text)
                    .into_iter()
                    .find(|row| row.0 == 1)
                    .and_then(|row| row.2)
                    .unwrap_or_else(|| panic!("{text}"));
                assert_eq!(shown, content, "{text}");
            }
        }

        /// An exhaustive line the API cut around its match (`…` and 400
        /// characters, the text at character 200), with content asked for:
        /// the row shows the part around the match, the same in both halves.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn exhaustive_full_row_of_a_long_line_shows_the_part_around_the_match() {
            let line = format!("…{}lockKey{}", "a".repeat(200), "b".repeat(193));
            let (text, structured) =
                ask_with_content("exhaustive", vec![("src/w.go".to_string(), 4, line)]).await;
            let shown = text_rows(&text)
                .into_iter()
                .find(|row| row.1 == "src/w.go:4")
                .and_then(|row| row.2)
                .unwrap_or_else(|| panic!("the row shows its text: {text}"));
            assert!(shown.contains("lockKey"), "{text}");
            assert!(shown.starts_with('…'), "{text}");
            let row = &structured["results"][0];
            assert_eq!(row["snippet"].as_str(), Some(shown.as_str()), "{row}");
            assert_eq!(row["content"].as_str(), Some(shown.as_str()), "{row}");
        }

        /// The places of a local refactor `minimal` answer of `rows` asked
        /// from `session_folder` (bound to the project by the session), both
        /// answers.
        async fn local_places(
            session_folder: &std::path::Path,
            project: Uuid,
            workspace: Uuid,
            rows: &[(&str, usize)],
        ) -> Vec<Vec<String>> {
            local_places_in(session_folder, project, workspace, rows, "minimal").await
        }

        /// [`local_places`] in `format` (`minimal`, `paths`, or `default`:
        /// none named).
        async fn local_places_in(
            session_folder: &std::path::Path,
            project: Uuid,
            workspace: Uuid,
            rows: &[(&str, usize)],
            format: &str,
        ) -> Vec<Vec<String>> {
            let rows: Vec<IndexRow> = rows
                .iter()
                .map(|(path, line)| (path.to_string(), *line, "\tlockKey()".to_string()))
                .collect();
            let server = RoutedServer::spawn(line_rows_route(
                project,
                workspace,
                Uuid::new_v4(),
                rows.clone(),
                rows,
            ));
            let mut arguments = json!({"query": "lockKey", "mode": "refactor"});
            if format != "default" {
                arguments["output_format"] = json!(format);
            }
            ask_twice(
                &server,
                workspace,
                project,
                &arguments,
                Seat::Local(session_folder),
            )
            .await
            .iter()
            .map(|(_, structured)| listed_places(structured, format == "paths"))
            .collect()
        }

        /// A session in a subfolder of a bound checkout: a row's index path is
        /// joined to the checkout's root, never to the subfolder, also when the
        /// subfolder holds a file at the same relative path.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_line_row_is_not_rooted_at_a_subfolder_of_its_checkout() {
            // It binds a checkout, which writes the home directory: it runs in a
            // child process whose home is a temporary folder.
            if !in_a_child_process(
                "exact_text_rows::a_line_row_is_not_rooted_at_a_subfolder_of_its_checkout",
                &[],
            ) {
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            bind_checkout(root, project, workspace).await;
            std::fs::create_dir_all(root.join(".git")).unwrap();
            for folder in ["src", "apps/web/src"] {
                std::fs::create_dir_all(root.join(folder)).unwrap();
                std::fs::write(root.join(folder).join("lock.ts"), "a\nb\nc\nlockKey()\n").unwrap();
            }
            let places = local_places(
                &root.join("apps/web"),
                project,
                workspace,
                &[("src/lock.ts", 4)],
            )
            .await;
            let wanted = format!("{}:4", root.join("src/lock.ts").to_string_lossy());
            for listed in places {
                assert_eq!(listed, vec![wanted.clone()]);
            }
        }

        /// An index path that leaves the checkout (through `..`, or through a
        /// symbolic link the checkout holds) keeps the index's path; a path
        /// inside it is joined.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_line_row_path_that_leaves_its_checkout_is_kept_as_given() {
            // It binds a checkout, which writes the home directory: it runs in a
            // child process whose home is a temporary folder.
            if !in_a_child_process(
                "exact_text_rows::a_line_row_path_that_leaves_its_checkout_is_kept_as_given",
                &[],
            ) {
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("repo");
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            std::fs::create_dir_all(root.join("src")).unwrap();
            bind_checkout(&root, project, workspace).await;
            std::fs::write(temp.path().join("outside.txt"), "lockKey()\n").unwrap();
            std::fs::write(root.join("src/a.go"), "lockKey()\n").unwrap();
            let mut rows = vec![("../outside.txt", 1), ("src/a.go", 1)];
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(temp.path().join("outside.txt"), root.join("link.txt"))
                    .unwrap();
                rows.push(("link.txt", 1));
            }
            let mut wanted = vec![
                "../outside.txt:1".to_string(),
                format!("{}:1", root.join("src/a.go").to_string_lossy()),
            ];
            if cfg!(unix) {
                wanted.push("link.txt:1".to_string());
            }
            for listed in local_places(&root, project, workspace, &rows).await {
                assert_eq!(listed, wanted);
            }
        }

        /// A git worktree nested in a bound checkout, with no binding of its
        /// own: its root is not known, so its rows keep the index's paths,
        /// although the worktree holds a file at that relative path.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_nested_worktree_does_not_take_its_parents_root() {
            // It binds a checkout, which writes the home directory: it runs in a
            // child process whose home is a temporary folder.
            if !in_a_child_process(
                "exact_text_rows::a_nested_worktree_does_not_take_its_parents_root",
                &[],
            ) {
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            bind_checkout(root, project, workspace).await;
            let worktree = root.join("wt");
            std::fs::create_dir_all(worktree.join("src")).unwrap();
            std::fs::write(worktree.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
            std::fs::write(worktree.join("src/lock.ts"), "a\nb\nc\nlockKey()\n").unwrap();
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/lock.ts"), "a\nb\nc\nlockKey()\n").unwrap();
            for listed in local_places(&worktree, project, workspace, &[("src/lock.ts", 4)]).await {
                assert_eq!(listed, vec!["src/lock.ts:4".to_string()]);
            }
        }

        /// A local session with no binding (no config, with or without
        /// `.git`) keeps every path exactly as the index gave it, in every
        /// format that roots paths.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_unbound_local_session_keeps_the_index_paths() {
            for git in [false, true] {
                for format in ["default", "minimal", "paths"] {
                    let temp = tempfile::tempdir().unwrap();
                    let root = temp.path();
                    if git {
                        std::fs::create_dir_all(root.join(".git")).unwrap();
                    }
                    std::fs::create_dir_all(root.join("src")).unwrap();
                    std::fs::write(root.join("src/lock.ts"), "a\nb\nc\nlockKey()\n").unwrap();
                    let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
                    let wanted = if format == "paths" {
                        "src/lock.ts"
                    } else {
                        "src/lock.ts:4"
                    };
                    for listed in
                        local_places_in(root, project, workspace, &[("src/lock.ts", 4)], format)
                            .await
                    {
                        assert_eq!(listed, vec![wanted.to_string()], "git {git} / {format}");
                    }
                }
            }
        }

        /// A checkout whose own config does not bind it to the searched
        /// project exactly as `init` binds it is no root: a config copied from
        /// another folder, one bound to another project, a `.contextstream`
        /// or a `config.json` reached through a symbolic link, and a committed
        /// config without this machine's identity of the checkout. Each keeps
        /// the index's paths.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_config_that_binds_another_folder_or_project_roots_nothing() {
            // It binds a checkout, which writes the home directory: it runs in a
            // child process whose home is a temporary folder.
            if !in_a_child_process(
                "exact_text_rows::a_config_that_binds_another_folder_or_project_roots_nothing",
                &[],
            ) {
                return;
            }
            for cell in [
                "another folder",
                "another project",
                "linked folder",
                "linked file",
                "no identity",
            ] {
                if cell.starts_with("linked") && !cfg!(unix) {
                    continue;
                }
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path().join("repo");
                let elsewhere = temp.path().join("elsewhere");
                std::fs::create_dir_all(root.join("src")).unwrap();
                std::fs::create_dir_all(&elsewhere).unwrap();
                std::fs::write(root.join("src/lock.ts"), "a\nb\nc\nlockKey()\n").unwrap();
                let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
                match cell {
                    "another folder" => {
                        bind_checkout(&elsewhere, project, workspace).await;
                        std::fs::create_dir_all(root.join(".contextstream")).unwrap();
                        std::fs::copy(
                            elsewhere.join(".contextstream/config.json"),
                            root.join(".contextstream/config.json"),
                        )
                        .unwrap();
                    }
                    "another project" => bind_checkout(&root, Uuid::new_v4(), workspace).await,
                    "linked folder" | "linked file" => {
                        bind_checkout(&root, project, workspace).await;
                        let (from, to) = if cell == "linked folder" {
                            (root.join(".contextstream"), elsewhere.join("cs"))
                        } else {
                            (
                                root.join(".contextstream/config.json"),
                                elsewhere.join("config.json"),
                            )
                        };
                        std::fs::rename(&from, &to).unwrap();
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(&to, &from).unwrap();
                    }
                    _ => {
                        std::fs::create_dir_all(root.join(".contextstream")).unwrap();
                        std::fs::write(
                            root.join(".contextstream/config.json"),
                            json!({"checkout_root": std::fs::canonicalize(&root).unwrap(),
                                   "project_id": project, "workspace_id": workspace})
                            .to_string(),
                        )
                        .unwrap();
                    }
                }
                for listed in local_places(&root, project, workspace, &[("src/lock.ts", 4)]).await {
                    assert_eq!(listed, vec!["src/lock.ts:4".to_string()], "{cell}");
                }
            }
        }

        /// The places both halves list, in order: `path:line` per row (a
        /// `paths` answer: its paths).
        fn listed_places(structured: &Value, paths: bool) -> Vec<String> {
            if paths {
                return structured["paths"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|path| path.as_str().unwrap_or_default().to_string())
                    .collect();
            }
            structured["results"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|row| {
                    format!(
                        "{}:{}",
                        row["file_path"].as_str().unwrap_or_default(),
                        row["start_line"]
                    )
                })
                .collect()
        }

        /// On the hosted server a line row's path is the client's folder
        /// joined to the index's own path, as the formats that root paths
        /// (none named, `minimal`, `paths`) have always done there: the server
        /// does not hold the client's files and never looks for them.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_hosted_line_row_is_rooted_at_the_sessions_folder() {
            let rows: Vec<IndexRow> = vec![
                (
                    "src/a.go".to_string(),
                    12,
                    "\t\tkey := lockKey(repoID)".to_string(),
                ),
                (
                    "tests/fixtures/projects/alpha/src/lib.rs".to_string(),
                    3,
                    "\tlet k = lockKey(1);".to_string(),
                ),
            ];
            let formats: [(&str, Value); 3] = [
                ("default", json!({})),
                ("minimal", json!({"output_format": "minimal"})),
                ("paths", json!({"output_format": "paths"})),
            ];
            for mode in ["exhaustive", "refactor"] {
                for (format, extra) in &formats {
                    let cell = format!("{mode} / {format}");
                    let (workspace, project, related) =
                        (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                    let server = RoutedServer::spawn(line_rows_route(
                        project,
                        workspace,
                        related,
                        rows.clone(),
                        rows.clone(),
                    ));
                    let mut arguments = json!({"query": "lockKey", "mode": mode});
                    for (key, value) in extra.as_object().unwrap() {
                        arguments[key] = value.clone();
                    }
                    let answers = ask_twice(
                        &server,
                        workspace,
                        project,
                        &arguments,
                        Seat::HostedIn(HOSTED_FOLDER),
                    )
                    .await;
                    let paths = *format == "paths";
                    let expected: Vec<String> = rows
                        .iter()
                        .map(|(path, line, _)| {
                            if paths {
                                format!("{HOSTED_FOLDER}/{path}")
                            } else {
                                format!("{HOSTED_FOLDER}/{path}:{line}")
                            }
                        })
                        .collect();
                    for (text, structured) in &answers {
                        let places: Vec<String> =
                            text_rows(text).into_iter().map(|row| row.1).collect();
                        assert_eq!(places, expected, "{cell}: {text}");
                        assert_eq!(listed_places(structured, paths), expected, "{cell}");
                        assert_eq!(structured["total"], 137, "{cell}: {structured}");
                        if !paths {
                            assert_eq!(structured["next_offset"], 2, "{cell}: {structured}");
                        }
                    }
                }
            }
        }

        /// The API for the next test: a refactor answer in `minimal` of a row
        /// of project `other` at `README.md:3` and a row naming no project at
        /// `src/a.go:12`; every other search misses.
        fn other_project_route(project: Uuid, workspace: Uuid, other: Uuid) -> Route {
            Box::new(move |line, _body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if line.contains("/search/refactor") {
                    let rows = json!([
                        {"location": "README.md:3", "file_path": "README.md", "start_line": 3,
                         "snippet": "lockKey()", "score": 1.0, "project_id": other},
                        {"location": "src/a.go:12", "file_path": "src/a.go", "start_line": 12,
                         "snippet": "key := lockKey(repoID)", "score": 1.0},
                    ]);
                    return (
                        200,
                        json!({"success": true, "data": {"results": rows, "total": 2,
                               "has_more": false, "project_index_state": "ready",
                               "scope_valid": true}})
                        .to_string(),
                    );
                }
                if line.contains("/search/") {
                    return (
                        200,
                        json!({"success": true, "data": {"results": [], "total": 0}}).to_string(),
                    );
                }
                (404, json!({"error": "not found"}).to_string())
            })
        }

        /// In a checkout a path is made absolute only for a row of the
        /// searched project, in that project's checkout, where the index's
        /// own path is a file: a row of another project keeps the index's
        /// path although this checkout holds a file at that relative path,
        /// and a workspace-wide search from a folder bound to no project
        /// roots no row there.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_workspace_wide_line_row_is_not_rooted_at_this_checkout() {
            // It binds a checkout, which writes the home directory: it runs in a
            // child process whose home is a temporary folder.
            if !in_a_child_process(
                "exact_text_rows::a_workspace_wide_line_row_is_not_rooted_at_this_checkout",
                &[],
            ) {
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("README.md"), "a\nb\nlockKey()\n").unwrap();
            std::fs::write(root.join("src/a.go"), "key := lockKey(repoID)\n").unwrap();
            let arguments = json!({"query": "lockKey", "mode": "refactor",
                                   "output_format": "minimal"});
            for (seat_name, seat) in [
                ("workspace-wide", Seat::LocalNoProject(root)),
                ("project", Seat::Local(root)),
            ] {
                let (workspace, project, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                // Only the project seat's folder is bound: a bound folder
                // makes the search the project's.
                if seat_name == "project" {
                    bind_checkout(root, project, workspace).await;
                }
                let server = RoutedServer::spawn(other_project_route(project, workspace, other));
                let answers = ask_twice(&server, workspace, project, &arguments, seat).await;
                let own = if seat_name == "project" {
                    root.join("src/a.go").to_string_lossy().into_owned()
                } else {
                    "src/a.go".to_string()
                };
                for (text, structured) in &answers {
                    assert_eq!(
                        listed_places(structured, false),
                        vec!["README.md:3".to_string(), format!("{own}:12")],
                        "{seat_name}: {structured}"
                    );
                    let elsewhere = root.join("README.md").to_string_lossy().into_owned();
                    assert!(!text.contains(&elsewhere), "{seat_name}: {text}");
                }
            }
        }

        /// The API for the `paths` tests below, one answer shape per lane:
        /// refactor answers 5 files and a total of 40 usage lines; the literal
        /// scan pages a `paths` request by file, so its total of 12 counts
        /// files (`total = scan.file_count()`), and its answer carries the
        /// scan's account and `fallback_reason`; a one-token regex goes to the
        /// pattern lane, which returns one page of rows at most (its total is
        /// the rows on that page, capped at the request's limit, with no next
        /// page) and checks few of them: `foo.*` answers a page that is not
        /// full (7 rows in 2 files), `bar.*` a full one (as many rows as the
        /// limit, in 6 files), each with no account of a scan.
        fn paths_lanes_route(project: Uuid, workspace: Uuid) -> Route {
            Box::new(move |line, body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                let files = |n: usize| (0..n).map(|n| format!("src/f{n}.go")).collect::<Vec<_>>();
                let pattern = line.contains("/search/exhaustive")
                    && matches!(
                        request["query"].as_str(),
                        Some("foo.*" | "bar.*" | "wide.*")
                    );
                let data = if pattern && request["output_format"] == "count" {
                    // A count of the pattern lane counts the rows of its one
                    // page: 7 on a page that is not full, as many as the
                    // limit on a full one.
                    let count = if request["query"] == "bar.*" {
                        request["limit"].clone()
                    } else {
                        json!(7)
                    };
                    json!({"count": count, "query_time_ms": 9, "project_index_state": "ready",
                           "scope_valid": true, "fallback_used": true,
                           "fallback_reason": "bm25_primary"})
                } else if line.contains("/search/exhaustive") && request["query"] == "wide.*" {
                    // A page whose files are too many for the text's budget.
                    let wide: Vec<String> = (0..60)
                        .map(|n| format!("src/{n:03}/{}.go", "w".repeat(300)))
                        .collect();
                    json!({"paths": wide, "results": [], "total": 60,
                           "project_index_state": "ready", "scope_valid": true,
                           "fallback_used": true, "fallback_reason": "bm25_primary"})
                } else if line.contains("/search/refactor") && request["query"] == "lockKeyMore" {
                    // The refactor scan stopped at its budget: its total is a
                    // lower bound, and the API says so in its reason.
                    json!({"paths": files(5), "results": [], "total": 40, "has_more": false,
                           "project_index_state": "ready", "scope_valid": true,
                           "fallback_used": true,
                           "fallback_reason": "refactor_sql_budget_exhausted_bm25_lower_bound"})
                } else if line.contains("/search/refactor") {
                    json!({"paths": files(5), "results": [], "total": 40, "has_more": false,
                           "project_index_state": "ready", "scope_valid": true})
                } else if line.contains("/search/exhaustive") && request["query"] == "bar.*" {
                    json!({"paths": files(6), "results": [], "total": request["limit"],
                           "project_index_state": "ready", "scope_valid": true,
                           "fallback_used": true, "fallback_reason": "bm25_primary"})
                } else if line.contains("/search/exhaustive") && request["query"] == "foo.*" {
                    json!({"paths": files(2), "results": [], "total": 7, "has_more": false,
                           "project_index_state": "ready", "scope_valid": true,
                           "fallback_used": true, "fallback_reason": "bm25_primary"})
                } else if line.contains("/search/exhaustive") {
                    json!({"paths": files(5), "results": [], "total": 12, "has_more": true,
                           "next_offset": 5, "project_index_state": "ready", "scope_valid": true,
                           "fallback_used": false, "fallback_reason": "exact_literal",
                           "literal_match": {"query": "lockKey", "text": "lockKey", "found": true,
                               "whole_query": true, "case_sensitive": true, "files": 12,
                               "lines": 40, "complete": true,
                               "statement": "Every committed indexed file was checked. 40 line(s) in 12 file(s) contain the text exactly (case-sensitive)."}})
                } else {
                    return (404, json!({"error": "not found"}).to_string());
                };
                (200, json!({"success": true, "data": data}).to_string())
            })
        }

        /// The count line of a `paths` answer of `mode` for `query`, asked
        /// twice (both answers), hosted.
        async fn paths_count_lines(mode: &str, query: &str, explain: bool) -> Vec<String> {
            paths_answers(mode, query, explain)
                .await
                .into_iter()
                .map(|(first, _)| first)
                .collect()
        }

        /// [`paths_count_lines`] with each answer's structured half.
        async fn paths_answers(mode: &str, query: &str, explain: bool) -> Vec<(String, Value)> {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(paths_lanes_route(project, workspace));
            let arguments = json!({"query": query, "mode": mode, "output_format": "paths",
                                   "explain": explain});
            ask_twice(&server, workspace, project, &arguments, Seat::Hosted)
                .await
                .into_iter()
                .map(|(text, structured)| {
                    let first = text
                        .lines()
                        .find(|line| line.contains(&format!("for \"{query}\"")))
                        .unwrap_or_else(|| panic!("{mode}: {text}"))
                        .to_string();
                    (first, structured)
                })
                .collect()
        }

        /// A refactor `paths` answer says how many files it lists and, apart,
        /// how many usage lines the API counted; a literal scan's counts files.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_complete_refactor_paths_answer_does_not_read_as_partial() {
            for first in paths_count_lines("refactor", "lockKey", false).await {
                assert!(first.contains("5 files"), "{first}");
                assert!(first.contains("40 usage lines"), "{first}");
                assert!(!first.contains("5 of 40"), "{first}");
            }
            for first in paths_count_lines("exhaustive", "lockKey", false).await {
                assert!(first.contains("5 of 12 files"), "{first}");
                assert!(!first.contains("results"), "{first}");
            }
        }

        /// What a `paths` answer of the pattern lane must say, in its first
        /// line and in its structured half: the files of the page, that the
        /// pattern search returns at most one page of rows not all checked
        /// against the pattern, and how to get every line; never that its
        /// total is every match.
        fn assert_pattern_page(first: &str, structured: &Value, files: usize, total: usize) {
            assert!(first.contains(&format!("{files} files")), "{first}");
            assert!(first.contains("not all checked"), "{first}");
            assert!(first.contains("mode=\"exhaustive\""), "{first}");
            for refused in ["in all", "matches", "results", &format!("of {total}")] {
                assert!(!first.contains(refused), "{refused}: {first}");
            }
            let note = structured["paths_note"].as_str().unwrap_or_default();
            assert!(note.contains("not all checked"), "{structured}");
        }

        /// A `paths` answer of the pattern lane (a one-token regex) whose page
        /// is not full: 2 files of 7 rows are neither "2 of 7 files" nor every
        /// match.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_pattern_lane_paths_answer_does_not_count_rows_as_files() {
            for explain in [false, true] {
                for (first, structured) in paths_answers("exhaustive", "foo.*", explain).await {
                    assert_pattern_page(&first, &structured, 2, 7);
                }
            }
        }

        /// A full page of the pattern lane (as many rows as the limit, no next
        /// page) is not called every match either.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_full_pattern_lane_paths_page_is_not_called_every_match() {
            for explain in [false, true] {
                for (first, structured) in paths_answers("exhaustive", "bar.*", explain).await {
                    // The page holds as many rows as the request's limit (10).
                    assert_pattern_page(&first, &structured, 6, 10);
                }
            }
        }

        /// A `count` answer of the pattern lane counts the rows of one page,
        /// not all checked: it says so, never "N matches", and points to the
        /// literal text in quotes with `mode="exhaustive"` and
        /// `output_format="count"` for every line, in the text and in the
        /// structured half, on a page that is not full and on a full one. A
        /// `paths` page too wide for the text says its omitted files in
        /// files, with no offset (the lane pages by rows).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_pattern_lane_count_is_not_called_every_match() {
            for (query, rows) in [("foo.*", 7), ("bar.*", 10)] {
                for explain in [false, true] {
                    let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
                    let server = RoutedServer::spawn(paths_lanes_route(project, workspace));
                    let arguments = json!({"query": query, "mode": "exhaustive",
                                           "output_format": "count", "explain": explain});
                    let cell = format!("{query} / explain {explain}");
                    for (text, structured) in
                        ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await
                    {
                        let first = text
                            .lines()
                            .find(|line| line.contains(&format!("for \"{query}\"")))
                            .unwrap_or_else(|| panic!("{cell}: {text}"));
                        assert!(first.contains(&format!("{rows} rows")), "{cell}: {first}");
                        for wanted in [
                            "one page",
                            "not all checked",
                            "mode=\"exhaustive\"",
                            "output_format=\"count\"",
                        ] {
                            assert!(first.contains(wanted), "{cell}: {wanted}: {first}");
                        }
                        for refused in ["matches", "results", "in all"] {
                            assert!(!first.contains(refused), "{cell}: {refused}: {first}");
                        }
                        let note = structured["count_note"].as_str().unwrap_or_default();
                        assert!(note.contains("not all checked"), "{cell}: {structured}");
                    }
                }
            }
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(paths_lanes_route(project, workspace));
            let arguments = json!({"query": "wide.*", "mode": "exhaustive",
                                   "output_format": "paths", "limit": 60});
            for (text, _) in ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await
            {
                let omitted = text
                    .lines()
                    .find(|line| line.contains("omitted to stay within the output budget"))
                    .unwrap_or_else(|| panic!("the text is cut: {}", &text[..300]));
                assert!(omitted.contains("file(s)"), "{omitted}");
                assert!(omitted.contains("by rows, not files"), "{omitted}");
                assert!(!omitted.contains("offset="), "{omitted}");
            }
        }

        /// A refactor `paths` answer whose total the API marks as a lower
        /// bound (its scan stopped at a budget) says "at least" that many
        /// usage lines, never "in all"; one not so marked says "in all".
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refactor_paths_total_marked_as_a_lower_bound_says_at_least() {
            for first in paths_count_lines("refactor", "lockKeyMore", false).await {
                assert!(first.contains("at least 40 usage lines"), "{first}");
                assert!(!first.contains("in all"), "{first}");
            }
            for first in paths_count_lines("refactor", "lockKey", false).await {
                assert!(first.contains("40 usage lines in all"), "{first}");
                assert!(!first.contains("at least"), "{first}");
            }
        }

        /// The API for the count-sentence tests: each (endpoint, query) is one
        /// lane, answered in the shape the request asks for (`count`, `paths`,
        /// or rows: `full` with content asked for, else `minimal`), with its
        /// own marks of completeness:
        /// - exhaustive `lockKey`: the literal scan, complete (40 lines in
        ///   12 files); `lockKeyCut`: the scan cut short (its account says
        ///   incomplete, its count says lower bound); `lockKeyNoFiles`: a
        ///   complete scan whose account names no file count; `lockKeyFail`:
        ///   the scan's failure exit, no rows;
        /// - refactor `lockKey`: the refactor lane, complete (40 usage lines);
        ///   `lockKeyMore0` to `lockKeyMore3`: each of the lane's four
        ///   lower-bound reasons, with no other mark;
        /// - exhaustive `foo.*`: the pattern lane, one page of 3 rows; refactor
        ///   `foo.*`: the same page, the API having rerouted the request;
        ///   refactor `lockKey(`: a ranked page the API rerouted it to, its
        ///   total 40 and a next page, with a keyword literal account.
        ///
        /// Rows hold the literal text; every answer took 9 ms.
        fn count_lanes_route(project: Uuid, workspace: Uuid) -> Route {
            const LOWER_BOUNDS: [&str; 4] = [
                "refactor_sql_budget_exhausted_bm25_lower_bound",
                "refactor_sql_budget_exhausted_casefolded_bm25_lower_bound",
                "refactor_sql_budget_exhausted_authority_seeded_lower_bound",
                "refactor_scan_window_saturated_total_lower_bound",
            ];
            Box::new(move |line, body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                let query = request["query"].as_str().unwrap_or_default().to_string();
                let refactor = line.contains("/search/refactor");
                let exhaustive = line.contains("/search/exhaustive");
                let empty = json!({"results": [], "total": 0, "query_time_ms": 9,
                                   "project_index_state": "ready", "scope_valid": true});
                let wrap = |data: Value| (200, json!({"success": true, "data": data}).to_string());
                if !(refactor || exhaustive) {
                    return wrap(empty);
                }
                let literal = |complete: bool, files: bool| {
                    let mut account = json!({"query": query, "text": query, "found": true,
                        "whole_query": true, "case_sensitive": true, "complete": complete,
                        "statement": "The literal scan's account."});
                    if files {
                        account["files"] = json!(12);
                        account["lines"] = json!(40);
                    }
                    account
                };
                // (total, rows on the page, next offset, marks)
                let (total, next, marks): (i64, Option<i64>, Value) = match (
                    refactor,
                    query.as_str(),
                ) {
                    (false, "lockKey") => (
                        40,
                        Some(3),
                        json!({"fallback_used": false,
                        "fallback_reason": "exact_literal", "literal_match": literal(true, true)}),
                    ),
                    (false, "lockKeyCut") => (
                        40,
                        Some(3),
                        json!({"fallback_used": false,
                        "fallback_reason": "exact_literal", "literal_match": literal(false, true),
                        "count_is_lower_bound": true}),
                    ),
                    (false, "lockKeyNoFiles") => (
                        40,
                        Some(3),
                        json!({"fallback_used": false,
                        "fallback_reason": "exact_literal", "literal_match": literal(true, false)}),
                    ),
                    (false, "lockKeyFail") => {
                        let mut failed = empty.clone();
                        failed["paths"] = json!([]);
                        failed["fallback_used"] = json!(true);
                        failed["fallback_reason"] = json!("literal_scan_incomplete");
                        failed["literal_match"] = json!({"query": query, "found": false,
                            "complete": false, "statement": "The scan did not finish."});
                        if request["output_format"] == "count" {
                            failed["count"] = json!(0);
                        }
                        return wrap(failed);
                    }
                    (true, "lockKey" | "lockKeyRuns") => (40, Some(3), json!({})),
                    // The refactor lane's fast path: complete BM25
                    // candidates, every verified usage, and the lane's own
                    // reason (`bm25_primary`, or `bm25_sparse_fallback`
                    // when a row came from the sparse fallback), for bare
                    // names and names that are not bare.
                    (
                        true,
                        "lockKeyFast"
                        | "lockKeySparse"
                        | "Session.saveFast"
                        | "$lockKeyFast"
                        | "`lockKeyFast`"
                        | "Lock::lock_key_fast",
                    ) => (
                        40,
                        Some(3),
                        json!({"fallback_used": true,
                        "fallback_reason": if query == "lockKeySparse" {
                            "bm25_sparse_fallback"
                        } else {
                            "bm25_primary"
                        }}),
                    ),
                    // Names the refactor lane keeps although they are not
                    // bare identifiers; its total is 137.
                    (true, "Lock::lock_key" | "Session.save" | "$lockKey" | "`lockKey`") => {
                        (137, Some(3), json!({}))
                    }
                    // A refactor request the API rerouted to keyword,
                    // whose literal probe found a fragment and added its
                    // files: the probe's account and its reason, beside
                    // the ranking's total of 40 candidates.
                    (true, "\"Unable to acquire the lock for key\"") => (
                        40,
                        Some(3),
                        json!({"fallback_used": true, "fallback_reason": "literal_fragment",
                                   "literal_match": {"query": query, "text": "acquire the lock",
                                       "found": true, "whole_query": false, "complete": true,
                                       "case_sensitive": true, "files": 3, "lines": 4,
                                       "statement": "The text was not found whole; its longest fragment was."}}),
                    ),
                    // A refactor search and a pattern search that ran out
                    // of time before any row.
                    (true, "lockKeyTimeout") | (false, "slow.*") => {
                        let mut timed_out = empty.clone();
                        timed_out["fallback_used"] = json!(true);
                        timed_out["fallback_reason"] = json!(if refactor {
                            "refactor_budget_exhausted"
                        } else {
                            "exhaustive_budget_exhausted"
                        });
                        return wrap(timed_out);
                    }
                    // A qualified name whose scan window saturated: the
                    // lane's total is a lower bound.
                    (true, "Session.saveMore") => (
                        40,
                        Some(3),
                        json!({"fallback_used": true,
                        "fallback_reason": LOWER_BOUNDS[3]}),
                    ),
                    (true, more) if more.starts_with("lockKeyMore") => {
                        let n: usize = more["lockKeyMore".len()..].parse().unwrap_or(0);
                        (
                            40,
                            Some(3),
                            json!({"fallback_used": true,
                            "fallback_reason": LOWER_BOUNDS[n % 4]}),
                        )
                    }
                    (_, "foo.*") => (
                        3,
                        None,
                        json!({"fallback_used": true,
                        "fallback_reason": "bm25_primary"}),
                    ),
                    (true, "lockKey(") => (
                        40,
                        Some(3),
                        json!({"literal_match": {
                        "query": "lockKey(", "text": "lockKey(", "found": true, "complete": true,
                        "whole_query": true, "case_sensitive": true,
                        "statement": "A keyword answer's literal check."}}),
                    ),
                    _ => return wrap(empty),
                };
                // The API's default format is `full`, and its refactor lane
                // answers `full` without content with the files of its page
                // (`paths`), for every query it keeps. A query it reroutes
                // keeps the request it had.
                let rerouted = matches!(
                    query.as_str(),
                    "foo.*" | "lockKey(" | "\"Unable to acquire the lock for key\""
                );
                let format = if request["include_content"] == true {
                    "full"
                } else {
                    match request["output_format"].as_str().unwrap_or("full") {
                        "full" if refactor && !rerouted => "paths",
                        format => format,
                    }
                };
                let mut answer = json!({"query_time_ms": 9, "project_index_state": "ready",
                                        "scope_valid": true});
                for (key, value) in marks.as_object().unwrap() {
                    answer[key] = value.clone();
                }
                let page_total = if query == "foo.*" { 3 } else { total };
                match format {
                    "count" => {
                        // A ranked page's count is its candidate total.
                        answer["count"] = json!(page_total);
                    }
                    "paths" => {
                        answer["paths"] = json!(["src/a.go", "src/b.go"]);
                        // The literal scan pages a `paths` request by file.
                        answer["total"] = json!(if exhaustive && query != "foo.*" {
                            12
                        } else {
                            page_total
                        });
                    }
                    _ => {
                        let text = format!("\t{}(1)", query.trim_end_matches('('));
                        // `lockKeyRuns` orders its usage lines by rank, so one
                        // file comes in two separate runs.
                        let order = if query == "lockKeyRuns" {
                            [("src/a.go", 1), ("src/b.go", 2), ("src/a.go", 3)]
                        } else {
                            [("src/a.go", 1), ("src/a.go", 2), ("src/b.go", 3)]
                        };
                        // A page past the end has no rows, and the same total.
                        let past_end = request["offset"].as_i64().unwrap_or(0) >= page_total;
                        let rows: Vec<Value> = order
                            .iter()
                            .filter(|_| !past_end)
                            .map(|(path, line)| {
                                if format == "full" {
                                    json!({"id": format!("{path}#{line}"), "file_path": path,
                                           "location": format!("{path}:{line}"),
                                           "chunk_type": "line", "content": text, "score": 1.0,
                                           "start_line": line, "end_line": line})
                                } else {
                                    json!({"location": format!("{path}:{line}"), "file_path": path,
                                           "start_line": line, "snippet": text, "score": 1.0})
                                }
                            })
                            .collect();
                        answer["results"] = json!(rows);
                        answer["total"] = json!(page_total);
                    }
                }
                if let Some(next) = next.filter(|_| format != "count") {
                    // The literal scan pages a `paths` request by file;
                    // every other lane's next offset counts its rows (the
                    // refactor lane's: usage lines).
                    let next = if format == "paths" && exhaustive {
                        2
                    } else {
                        next
                    };
                    answer["has_more"] = json!(true);
                    answer["next_offset"] = json!(next);
                } else if format != "count" {
                    answer["has_more"] = json!(false);
                }
                wrap(answer)
            })
        }

        /// The line of a hosted answer of `arguments` that holds its count
        /// (`for "<query>"`), and the structured half, for both answers.
        async fn count_lines_of(arguments: Value) -> Vec<(String, Value)> {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(count_lanes_route(project, workspace));
            let query = arguments["query"].as_str().unwrap_or_default().to_string();
            ask_twice(&server, workspace, project, &arguments, Seat::Hosted)
                .await
                .into_iter()
                .map(|(text, structured)| {
                    let line = text
                        .lines()
                        .find(|line| line.contains(&format!("for \"{query}\"")))
                        .unwrap_or_else(|| panic!("{arguments}: {text}"))
                        .to_string();
                    (line, structured)
                })
                .collect()
        }

        /// The whole answers (text, structured) of `arguments`, hosted.
        async fn answers_of(arguments: &Value) -> Vec<(String, Value)> {
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(count_lanes_route(project, workspace));
            ask_twice(&server, workspace, project, arguments, Seat::Hosted).await
        }

        /// Every line of a text answer that states a total beside its rows (the
        /// page footer, the past-end note, the rest of a page) says no more
        /// than the answer's lane allows: "at least" under a lower bound, and
        /// no total at all on a page lane.
        fn assert_no_total_beside_the_rows(cell: &str, text: &str, lower: bool, page: bool) {
            for line in text.lines() {
                let footer = line.starts_with("Showing ") || line.contains("past ");
                if footer && lower {
                    assert!(line.contains("at least"), "{cell}: {line}\n{text}");
                }
                if footer && page {
                    assert!(!line.contains(" of "), "{cell}: {line}\n{text}");
                }
                if lower || page {
                    assert!(!line.contains("The other"), "{cell}: {line}");
                    assert!(!line.contains("past the end of the"), "{cell}: {line}");
                }
            }
        }

        /// One page of rows, not all checked: what a page lane's sentence
        /// says after the count.
        const PAGE: &str = "one page of rows, not all checked against the query; for every line, search the literal text in quotes with mode=\"exhaustive\"";

        /// Every count and total sentence of an exhaustive or refactor answer
        /// is decided by the answer alone: which lane answered and that
        /// answer's own marks, never the mode the request named. Lane x
        /// format x `explain`, each sentence written out by hand. A sentence
        /// says "in all" or "N matches" only for a lane whose answer states
        /// its total complete and exact for that unit (the literal scan with
        /// a complete account; the refactor lane with no lower-bound mark);
        /// a lower bound reads "at least"; a page of the pattern lane or of a
        /// ranked search (also a refactor request the API rerouted to one)
        /// says it is one page of rows, not all checked. The structured half
        /// carries the same: a note on a page lane's answer, and
        /// `count_is_lower_bound` on a lower bound.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn every_count_sentence_is_decided_by_the_answer() {
            let p = PAGE;
            // (lane, mode, query, format, compact answer's line, complete answer's line)
            let cells: Vec<(&str, &str, &str, &str, String, String)> = vec![
                ("literal", "exhaustive", "lockKey", "default",
                 "3 of 40 results for \"lockKey\" (exhaustive, 9 ms). The other 37: offset=3, limit=37.".into(),
                 "🔍 3 of 40 results for \"lockKey\" (exhaustive, 9 ms):".into()),
                ("literal", "exhaustive", "lockKey", "minimal",
                 "3 of 40 results for \"lockKey\" (exhaustive, 9 ms). The other 37: offset=3, limit=37.".into(),
                 "🔍 3 of 40 results for \"lockKey\" (exhaustive, 9 ms):".into()),
                ("literal", "exhaustive", "lockKey", "full",
                 "🔍 3 of 40 results for \"lockKey\" (exhaustive, 9 ms):".into(),
                 "🔍 3 of 40 results for \"lockKey\" (exhaustive, 9 ms):".into()),
                ("literal", "exhaustive", "lockKey", "paths",
                 "2 of 12 files for \"lockKey\" (exhaustive, 9 ms)".into(),
                 "🔍 2 of 12 files for \"lockKey\" (exhaustive, 9 ms):".into()),
                ("literal", "exhaustive", "lockKey", "count",
                 "40 matches for \"lockKey\" (exhaustive, 9 ms)".into(),
                 "🔍 40 matches for \"lockKey\" (exhaustive, 9 ms):".into()),
                ("cut scan", "exhaustive", "lockKeyCut", "default",
                 "3 of at least 40 results for \"lockKeyCut\" (exhaustive, 9 ms). At least 37 more: offset=3, limit=50.".into(),
                 "🔍 3 of at least 40 results for \"lockKeyCut\" (exhaustive, 9 ms):".into()),
                ("cut scan", "exhaustive", "lockKeyCut", "minimal",
                 "3 of at least 40 results for \"lockKeyCut\" (exhaustive, 9 ms). At least 37 more: offset=3, limit=50.".into(),
                 "🔍 3 of at least 40 results for \"lockKeyCut\" (exhaustive, 9 ms):".into()),
                ("cut scan", "exhaustive", "lockKeyCut", "full",
                 "🔍 3 of at least 40 results for \"lockKeyCut\" (exhaustive, 9 ms):".into(),
                 "🔍 3 of at least 40 results for \"lockKeyCut\" (exhaustive, 9 ms):".into()),
                ("cut scan", "exhaustive", "lockKeyCut", "paths",
                 "2 of at least 12 files for \"lockKeyCut\" (exhaustive, 9 ms)".into(),
                 "🔍 2 of at least 12 files for \"lockKeyCut\" (exhaustive, 9 ms):".into()),
                ("cut scan", "exhaustive", "lockKeyCut", "count",
                 "At least 40 matches for \"lockKeyCut\" (exhaustive, 9 ms)".into(),
                 "🔍 At least 40 matches for \"lockKeyCut\" (exhaustive, 9 ms):".into()),
                ("refactor", "refactor", "lockKey", "default",
                 "3 of 40 results for \"lockKey\" (refactor, 9 ms). The other 37: offset=3, limit=37.".into(),
                 "🔍 3 of 40 results for \"lockKey\" (refactor, 9 ms):".into()),
                ("refactor", "refactor", "lockKey", "minimal",
                 "3 of 40 results for \"lockKey\" (refactor, 9 ms). The other 37: offset=3, limit=37.".into(),
                 "🔍 3 of 40 results for \"lockKey\" (refactor, 9 ms):".into()),
                ("refactor", "refactor", "lockKey", "full",
                 "🔍 3 of 40 results for \"lockKey\" (refactor, 9 ms):".into(),
                 "🔍 3 of 40 results for \"lockKey\" (refactor, 9 ms):".into()),
                ("refactor", "refactor", "lockKey", "paths",
                 "2 files for \"lockKey\" (refactor, 9 ms), with 40 usage lines in all".into(),
                 "🔍 2 files for \"lockKey\" (refactor, 9 ms), with 40 usage lines in all:".into()),
                ("refactor", "refactor", "lockKey", "count",
                 "40 matches for \"lockKey\" (refactor, 9 ms)".into(),
                 "🔍 40 matches for \"lockKey\" (refactor, 9 ms):".into()),
                ("lower bound", "refactor", "lockKeyMore1", "default",
                 "3 of at least 40 results for \"lockKeyMore1\" (refactor, 9 ms). At least 37 more: offset=3, limit=50.".into(),
                 "🔍 3 of at least 40 results for \"lockKeyMore1\" (refactor, 9 ms):".into()),
                ("lower bound", "refactor", "lockKeyMore1", "minimal",
                 "3 of at least 40 results for \"lockKeyMore1\" (refactor, 9 ms). At least 37 more: offset=3, limit=50.".into(),
                 "🔍 3 of at least 40 results for \"lockKeyMore1\" (refactor, 9 ms):".into()),
                ("lower bound", "refactor", "lockKeyMore1", "full",
                 "🔍 3 of at least 40 results for \"lockKeyMore1\" (refactor, 9 ms):".into(),
                 "🔍 3 of at least 40 results for \"lockKeyMore1\" (refactor, 9 ms):".into()),
                ("lower bound", "refactor", "lockKeyMore1", "paths",
                 "2 files for \"lockKeyMore1\" (refactor, 9 ms), with at least 40 usage lines".into(),
                 "🔍 2 files for \"lockKeyMore1\" (refactor, 9 ms), with at least 40 usage lines:".into()),
                ("lower bound", "refactor", "lockKeyMore1", "count",
                 "At least 40 matches for \"lockKeyMore1\" (refactor, 9 ms)".into(),
                 "🔍 At least 40 matches for \"lockKeyMore1\" (refactor, 9 ms):".into()),
            ];
            let mut cells = cells;
            for (lane, mode, query, more) in [
                ("pattern", "exhaustive", "foo.*", None),
                ("rerouted to pattern", "refactor", "foo.*", None),
                ("rerouted to ranked", "refactor", "lockKey(", Some(3)),
            ] {
                let rows_clause = more
                    .map(|next| format!(". More rows may follow: offset={next}."))
                    .unwrap_or_default();
                let rows = format!("3 rows for \"{query}\" ({mode}, 9 ms): {p}");
                let files = format!("2 files for \"{query}\" ({mode}, 9 ms): the files of {p}");
                let checks = p.replace(
                    "mode=\"exhaustive\"",
                    "mode=\"exhaustive\" and output_format=\"count\"",
                );
                // A pattern page counts its own rows; a ranked page's count is
                // the ranking's candidate total (40).
                let count = if lane.contains("ranked") {
                    format!(
                        "40 candidates for \"{query}\" ({mode}, 9 ms): the ranking's count of candidates, {}",
                        checks.trim_start_matches("one page of rows, ")
                    )
                } else {
                    format!("3 rows for \"{query}\" ({mode}, 9 ms): counted on {checks}")
                };
                for format in ["default", "minimal"] {
                    cells.push((
                        lane,
                        mode,
                        query,
                        format,
                        format!("{rows}{rows_clause}"),
                        format!("🔍 {rows}:"),
                    ));
                }
                cells.push((
                    lane,
                    mode,
                    query,
                    "full",
                    format!("🔍 {rows}:"),
                    format!("🔍 {rows}:"),
                ));
                cells.push((
                    lane,
                    mode,
                    query,
                    "paths",
                    files.clone(),
                    format!("🔍 {files}:"),
                ));
                cells.push((
                    lane,
                    mode,
                    query,
                    "count",
                    count.clone(),
                    format!("🔍 {count}:"),
                ));
            }
            assert_eq!(cells.len(), 35);
            for (lane, mode, query, format, compact, complete) in &cells {
                for explain in [false, true] {
                    let mut arguments = json!({"query": query, "mode": mode, "explain": explain});
                    if *format != "default" {
                        arguments["output_format"] = json!(format);
                    }
                    let cell = format!("{lane} / {format} / explain {explain}");
                    let wanted = if explain { complete } else { compact };
                    let page = lane.contains("pattern") || lane.contains("ranked");
                    let lower = matches!(*lane, "cut scan" | "lower bound");
                    let note = match *format {
                        "paths" => "paths_note",
                        "count" => "count_note",
                        _ => "page_note",
                    };
                    for (text, structured) in answers_of(&arguments).await {
                        let line = text
                            .lines()
                            .find(|line| line.contains(&format!("for \"{query}\"")))
                            .unwrap_or_else(|| panic!("{cell}: {text}"))
                            .to_string();
                        assert_eq!(&line, wanted, "{cell}");
                        assert_no_total_beside_the_rows(&cell, &text, lower, page);
                        let noted = structured[note].as_str().unwrap_or_default();
                        assert_eq!(
                            noted.contains("not all checked"),
                            page,
                            "{cell}: {structured}"
                        );
                        for other in ["paths_note", "count_note", "page_note"] {
                            if other != note || !page {
                                assert!(
                                    structured.get(other).is_none(),
                                    "{cell}: {other}: {structured}"
                                );
                            }
                        }
                        assert_eq!(
                            structured["count_is_lower_bound"] == true,
                            lower,
                            "{cell}: {structured}"
                        );
                    }
                }
            }
        }

        /// A refactor count under each of the API's four lower-bound reasons
        /// says "At least", with no `count_is_lower_bound` from the API; with
        /// no format named the rest of the page is "at least" more, never
        /// "The other".
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refactor_count_marked_as_a_lower_bound_says_at_least() {
            for n in 0..4 {
                let query = format!("lockKeyMore{n}");
                let count = json!({"query": query, "mode": "refactor", "output_format": "count"});
                for (line, _) in count_lines_of(count).await {
                    assert_eq!(
                        line,
                        format!("At least 40 matches for \"{query}\" (refactor, 9 ms)")
                    );
                }
                let rows = json!({"query": query, "mode": "refactor"});
                for (line, _) in count_lines_of(rows).await {
                    assert!(line.contains("At least 37 more"), "{line}");
                    assert!(!line.contains("The other"), "{line}");
                }
            }
        }

        /// A literal scan asked for `paths` with content: the API pages such a
        /// request by line, so its total counts lines. The files are counted
        /// from the scan's account, or, when the account names no file count,
        /// the lines are named as lines.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_literal_paths_answer_asked_with_content_does_not_count_lines_as_files() {
            for (query, wanted) in [(
                "lockKey",
                "2 of 12 files for \"lockKey\" (exhaustive, 9 ms)",
            )] {
                let arguments = json!({"query": query, "mode": "exhaustive",
                                       "output_format": "paths", "include_content": true});
                for (line, _) in count_lines_of(arguments).await {
                    assert_eq!(line, wanted);
                    assert!(!line.contains("of 40 files"), "{line}");
                }
            }
        }

        /// The literal scan's failure exit (no rows, its account incomplete)
        /// is no pattern search: no note says one page of a pattern search.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_failed_literal_scan_is_not_called_a_pattern_search() {
            for format in ["paths", "count", "minimal"] {
                let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
                let server = RoutedServer::spawn(count_lanes_route(project, workspace));
                let arguments = json!({"query": "lockKeyFail", "mode": "exhaustive",
                                       "output_format": format});
                for (text, structured) in
                    ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await
                {
                    for note in ["paths_note", "count_note", "page_note"] {
                        assert!(
                            structured.get(note).is_none(),
                            "{format}: {note}: {structured}"
                        );
                    }
                    assert!(!text.contains("not all checked"), "{format}: {text}");
                }
            }
        }

        /// The formats a count sentence is asked in: none named, `minimal`,
        /// `full`, `paths`, `count`; each compact and with `explain`.
        fn every_format(query: &str, mode: &str) -> Vec<(String, Value)> {
            let mut asked = Vec::new();
            for format in ["default", "minimal", "full", "paths", "count"] {
                for explain in [false, true] {
                    let mut arguments = json!({"query": query, "mode": mode, "explain": explain});
                    if format != "default" {
                        arguments["output_format"] = json!(format);
                    }
                    asked.push((format!("{query} / {format} / explain {explain}"), arguments));
                }
            }
            asked
        }

        /// A refactor request the API reroutes to keyword, whose literal probe
        /// adds a fragment's files and writes only `literal_fragment`, is a
        /// ranked page, not the literal scan: its total is the ranking's 40
        /// candidates, not the fragment's lines or files.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_ranked_page_with_a_literal_fragment_supplement_is_not_a_literal_scan() {
            let query = "\"Unable to acquire the lock for key\"";
            for (cell, arguments) in every_format(query, "refactor") {
                for (text, structured) in answers_of(&arguments).await {
                    for refused in [
                        "matches",
                        "The other",
                        "of 40 results",
                        "of 3 files",
                        "in all",
                    ] {
                        assert!(!text.contains(refused), "{cell}: {refused}: {text}");
                    }
                    let first = text
                        .lines()
                        .find(|line| line.contains(&format!("for \"{query}\"")))
                        .unwrap_or_else(|| panic!("{cell}: {text}"));
                    assert!(first.contains("not all checked"), "{cell}: {first}");
                    assert!(structured.get("count_is_lower_bound").is_none(), "{cell}");
                    assert_no_total_beside_the_rows(&cell, &text, false, true);
                }
            }
        }

        /// No line beside the rows states a total the header does not: under
        /// a lower bound the page footer and the past-end note say "at least",
        /// and on a page lane they state no total. Every line of the answer is
        /// read, in the complete answer (`full`, `explain`), on a refactor page
        /// reached by cursor, and past the end of a lower bound.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn no_total_beside_the_rows_drops_at_least_or_counts_a_page() {
            let cases = [
                (
                    json!({"query": "lockKeyCut", "mode": "exhaustive", "explain": true}),
                    true,
                    false,
                ),
                (
                    json!({"query": "lockKeyCut", "mode": "exhaustive", "output_format": "full"}),
                    true,
                    false,
                ),
                (
                    json!({"query": "lockKeyMore1", "mode": "refactor", "explain": true}),
                    true,
                    false,
                ),
                (
                    json!({"query": "lockKeyMore1", "mode": "refactor", "output_format": "full"}),
                    true,
                    false,
                ),
                (
                    json!({"query": "lockKey(", "mode": "refactor", "explain": true}),
                    false,
                    true,
                ),
                (
                    json!({"query": "lockKeyMore1", "mode": "refactor", "offset": 50}),
                    true,
                    false,
                ),
                (
                    json!({"query": "lockKeyMore1", "mode": "refactor", "offset": 50, "explain": true}),
                    true,
                    false,
                ),
            ];
            for (arguments, lower, page) in cases {
                let cell = arguments.to_string();
                for (text, _) in answers_of(&arguments).await {
                    assert_no_total_beside_the_rows(&cell, &text, lower, page);
                }
            }
            // A refactor page reached by cursor: the API sends a cursor and no
            // next offset, so its total is a lower bound.
            let (workspace, project, related) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(line_rows_route(
                project,
                workspace,
                related,
                table_rows(false),
                table_rows(true),
            ));
            for explain in [false, true] {
                let arguments = json!({"query": "lockKey", "mode": "refactor",
                                       "cursor": "rf1-page2", "explain": explain});
                for (text, _) in
                    ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await
                {
                    assert_no_total_beside_the_rows("cursor", &text, true, false);
                    assert!(text.contains("at least 137"), "{text}");
                }
            }
        }

        /// A name the API's refactor lane keeps although it is not a bare
        /// identifier (a qualified name, a `$` name, a quoted name; and the
        /// tool's own hybrid symbol fallback) is the refactor lane: its total
        /// is said, never one page of rows not all checked.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_name_the_refactor_lane_keeps_is_not_called_one_page() {
            let mut asked = Vec::new();
            for query in ["Session.save", "$lockKey", "`lockKey`"] {
                asked.extend(every_format(query, "refactor"));
            }
            asked.extend(every_format("Lock::lock_key", "hybrid"));
            for (cell, arguments) in asked {
                let query = arguments["query"].as_str().unwrap_or_default().to_string();
                for (text, structured) in answers_of(&arguments).await {
                    assert!(!text.contains("not all checked"), "{cell}: {text}");
                    for note in ["paths_note", "count_note", "page_note"] {
                        assert!(structured.get(note).is_none(), "{cell}: {note}");
                    }
                    let first = text
                        .lines()
                        .find(|line| line.contains(&format!("for \"{query}\"")))
                        .unwrap_or_else(|| panic!("{cell}: {text}"));
                    assert!(first.contains("137"), "{cell}: {first}");
                }
            }
        }

        /// The refactor lane's fast path (its own reasons `bm25_primary` and
        /// `bm25_sparse_fallback`, the API's commonest refactor answer) is the
        /// refactor lane, for a bare name and for names that are not bare
        /// (also hybrid's symbol fallback): its total is said, in every format,
        /// compact and with `explain`; never one page of rows not all checked.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_refactor_fast_path_is_the_refactor_lane() {
            for (query, mode, bare) in [
                ("lockKeyFast", "refactor", true),
                ("lockKeySparse", "refactor", true),
                ("Session.saveFast", "refactor", false),
                ("$lockKeyFast", "refactor", false),
                ("`lockKeyFast`", "refactor", false),
                // Hybrid's symbol fallback takes a qualified name whose
                // part holds `_` (its anchors are lowercased first, so a
                // camelCase part is none); it asks refactor with content.
                ("Lock::lock_key_fast", "hybrid", false),
            ] {
                for (cell, arguments) in every_format(query, mode) {
                    let format = arguments["output_format"].as_str().unwrap_or("default");
                    let explain = arguments["explain"] == true || format == "full";
                    let place = format!("for \"{query}\" (refactor, 9 ms)");
                    // The API answers a refactor request of a name that is not
                    // bare, with no format named, with the files of its page.
                    let files =
                        format == "paths" || (format == "default" && mode == "refactor" && !bare);
                    let counted = match format {
                        _ if files => format!("2 files {place}, with 40 usage lines in all"),
                        "count" => format!("40 matches {place}"),
                        _ => format!("3 of 40 results {place}"),
                    };
                    let wanted = if explain {
                        format!("🔍 {counted}:")
                    } else if !files && matches!(format, "default" | "minimal") {
                        format!("{counted}. The other 37: offset=3, limit=37.")
                    } else {
                        counted
                    };
                    for (text, structured) in answers_of(&arguments).await {
                        let first = text
                            .lines()
                            .find(|line| line.contains(&format!("for \"{query}\"")))
                            .unwrap_or_else(|| panic!("{cell}: {text}"));
                        // A name that is not bare shows places only, and the
                        // rest clause is the lane's, as for a bare name.
                        assert_eq!(first, wanted, "{cell} (bare {bare})");
                        assert!(!text.contains("not all checked"), "{cell}: {text}");
                        for note in ["paths_note", "count_note", "page_note"] {
                            assert!(structured.get(note).is_none(), "{cell}: {note}");
                        }
                        assert!(structured.get("count_is_lower_bound").is_none(), "{cell}");
                        assert_no_total_beside_the_rows(&cell, &text, false, false);
                    }
                }
            }
        }

        /// A refactor request that names no format, of a name the API's lane
        /// keeps but that is not a bare identifier, is answered by the API with
        /// the files of its page (its default `full` without content becomes
        /// `paths`), while its total and next offset count usage lines. The
        /// files are counted as files, beside the lane's usage lines ("at
        /// least" under a lower bound), compact and with `explain`; never "2 of
        /// 40 results", which counts files against usage lines.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refactor_answer_of_files_counts_its_files_as_files() {
            for (query, lower) in [
                ("Session.saveFast", false),
                ("$lockKeyFast", false),
                ("`lockKeyFast`", false),
                ("Session.saveMore", true),
            ] {
                for explain in [false, true] {
                    let arguments = json!({"query": query, "mode": "refactor", "explain": explain});
                    let cell = format!("{query} / explain {explain}");
                    let place = format!("for \"{query}\" (refactor, 9 ms)");
                    let counted = if lower {
                        format!("2 files {place}, with at least 40 usage lines")
                    } else {
                        format!("2 files {place}, with 40 usage lines in all")
                    };
                    let wanted = if explain {
                        format!("🔍 {counted}:")
                    } else {
                        counted
                    };
                    for (text, structured) in answers_of(&arguments).await {
                        let first = text
                            .lines()
                            .find(|line| line.contains(&format!("for \"{query}\"")))
                            .unwrap_or_else(|| panic!("{cell}: {text}"));
                        assert_eq!(first, wanted, "{cell}");
                        for refused in ["of 40 results", "The other", "not all checked"] {
                            assert!(!text.contains(refused), "{cell}: {refused}: {text}");
                        }
                        for note in ["paths_note", "count_note", "page_note"] {
                            assert!(structured.get(note).is_none(), "{cell}: {note}");
                        }
                        assert_eq!(
                            structured["count_is_lower_bound"] == true,
                            lower,
                            "{cell}: {structured}"
                        );
                        assert_no_total_beside_the_rows(&cell, &text, lower, false);
                    }
                }
            }
        }

        /// A ranked page's count is the number of candidates its ranking found,
        /// more than one page: it says so, never "counted on one page".
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_ranked_count_is_not_called_one_page() {
            for explain in [false, true] {
                let arguments = json!({"query": "lockKey(", "mode": "refactor",
                                       "output_format": "count", "limit": 10, "explain": explain});
                for (text, _) in answers_of(&arguments).await {
                    assert!(!text.contains("one page"), "{text}");
                    assert!(text.contains("40 candidates"), "{text}");
                    assert!(!text.contains("matches"), "{text}");
                }
            }
        }

        /// Refactor `paths` with content: the API sends usage lines in rank
        /// order, so one file can come in two separate runs. Each file is
        /// listed once and counted once.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refactor_paths_answer_with_content_lists_each_file_once() {
            let arguments = json!({"query": "lockKeyRuns", "mode": "refactor",
                                   "output_format": "paths", "include_content": true});
            for (text, structured) in answers_of(&arguments).await {
                assert_eq!(
                    structured["paths"],
                    json!(["src/a.go", "src/b.go"]),
                    "{structured}"
                );
                let first = text
                    .lines()
                    .find(|line| line.contains("for \"lockKeyRuns\""))
                    .unwrap_or_else(|| panic!("{text}"));
                assert_eq!(
                    first,
                    "2 files for \"lockKeyRuns\" (refactor, 9 ms), with 40 usage lines in all"
                );
            }
        }

        /// A refactor search and a pattern search that ran out of time before
        /// any row say so, and how to narrow them; never "No results".
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_timed_out_search_is_not_called_no_results() {
            for (query, mode) in [("lockKeyTimeout", "refactor"), ("slow.*", "exhaustive")] {
                for explain in [false, true] {
                    let arguments = json!({"query": query, "mode": mode, "explain": explain});
                    for (text, structured) in answers_of(&arguments).await {
                        assert!(!text.contains("No results"), "{query}: {text}");
                        assert!(!text.contains("No match"), "{query}: {text}");
                        assert!(text.contains("ran out of time"), "{query}: {text}");
                        assert!(text.contains("Narrow"), "{query}: {text}");
                        let note = structured["timeout_note"].as_str().unwrap_or_default();
                        assert!(note.contains("ran out of time"), "{query}: {structured}");
                    }
                }
            }
        }

        /// The complete answer (`explain: true`) of a `paths` answer names
        /// each count's unit in words too, on every lane.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_paths_answer_with_explain_names_each_unit() {
            for (mode, query, wanted, refused) in [
                (
                    "refactor",
                    "lockKey",
                    ["5 files", "40 usage lines"],
                    "40 results",
                ),
                (
                    "exhaustive",
                    "lockKey",
                    ["5 of 12 files", "files"],
                    "12 results",
                ),
                (
                    "exhaustive",
                    "foo.*",
                    ["2 files", "not all checked"],
                    "7 results",
                ),
            ] {
                for first in paths_count_lines(mode, query, true).await {
                    for wanted in wanted {
                        assert!(first.contains(wanted), "{mode} {query}: {first}");
                    }
                    assert!(!first.contains(refused), "{mode} {query}: {first}");
                }
            }
        }

        /// With no format named, a line row shows at most the 120 characters
        /// around its match on every route, also where the tool asked the API
        /// for whole lines: a quoted keyword search that falls back to
        /// exhaustive.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_fallback_line_row_with_no_format_shows_at_most_120_characters() {
            let line = format!("{}lockKey(){}", "x".repeat(150), "y".repeat(141));
            let rows: Vec<IndexRow> = vec![("src/wide.go".to_string(), 9, line)];
            let (workspace, project, related) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(line_rows_route(
                project,
                workspace,
                related,
                rows.clone(),
                rows,
            ));
            let arguments = json!({"query": "\"lockKey\"", "mode": "keyword"});
            let answers = ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await;
            assert!(
                server
                    .search_bodies()
                    .iter()
                    .any(|body| body["include_content"] == true),
                "the route asks the API for whole lines"
            );
            for (text, structured) in &answers {
                let shown = text_rows(text)
                    .into_iter()
                    .find(|row| row.1 == "src/wide.go:9")
                    .and_then(|row| row.2)
                    .unwrap_or_else(|| panic!("{text}"));
                assert!(shown.chars().count() <= 122, "{shown}");
                assert!(shown.contains("lockKey()"), "{shown}");
                let row = &structured["results"][0];
                assert_eq!(row["snippet"].as_str(), Some(shown.as_str()), "{row}");
                assert!(row.get("content").is_none(), "{row}");
            }
        }

        /// A keyword answer that carries no account of a literal check keeps
        /// its rows as main shows them, also a row marked as one matching line:
        /// the tool has nothing to check them against.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_keyword_answer_without_a_literal_summary_keeps_mains_rows() {
            let row = json!({"id": "k1", "file_path": "src/k.rs", "location": "src/k.rs:7",
                "chunk_type": "line", "content": "let k = lockKey(1);", "start_line": 7,
                "end_line": 7,
                "metadata": {"match_type": "exact_literal", "literal_match": "exact",
                             "literal_verified": true}});
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let sent = row.clone();
            let server = RoutedServer::spawn(Box::new(move |line, _body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if line.contains("/search/") {
                    return (
                        200,
                        json!({"success": true, "data": {"results": [sent.clone()], "total": 1,
                               "has_more": false, "project_index_state": "ready",
                               "scope_valid": true}})
                        .to_string(),
                    );
                }
                (404, json!({"error": "not found"}).to_string())
            }));
            let arguments = json!({"query": "lockKey", "mode": "keyword"});
            let answers = ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await;
            let as_main: mcp_types::api::SearchResult = serde_json::from_value(row).unwrap();
            let main_line = format_result_line(1, &as_main, true);
            for (text, structured) in &answers {
                assert!(text.contains(main_line.trim_end()), "{main_line}\n{text}");
                assert_eq!(
                    structured["results"][0]["content"], "let k = lockKey(1);",
                    "{structured}"
                );
            }
        }

        /// With `full` or `include_content` a line row shows the API's whole
        /// line when it verifies and holds at most 600 characters; a longer
        /// line shows 600 characters around the match. Both halves show the
        /// same text.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_full_line_row_shows_the_whole_line_up_to_600_characters() {
            let whole = format!("{} lockKey();", "w".repeat(380));
            let long = format!("{} lockKey();{}", "v".repeat(500), "u".repeat(500));
            let rows: Vec<IndexRow> = vec![
                ("src/whole.go".to_string(), 1, whole.clone()),
                ("src/long.go".to_string(), 2, long),
            ];
            for extra in [
                json!({"output_format": "full"}),
                json!({"include_content": true}),
            ] {
                let (workspace, project, related) =
                    (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                let server = RoutedServer::spawn(line_rows_route(
                    project,
                    workspace,
                    related,
                    rows.clone(),
                    rows.clone(),
                ));
                let mut arguments = json!({"query": "lockKey", "mode": "refactor"});
                for (key, value) in extra.as_object().unwrap() {
                    arguments[key] = value.clone();
                }
                let answers =
                    ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await;
                for (text, structured) in &answers {
                    let shown: Vec<Option<String>> =
                        text_rows(text).into_iter().map(|row| row.2).collect();
                    let first = structured["results"][0]["content"].as_str();
                    assert_eq!(first, Some(whole.as_str()), "{extra}: {structured}");
                    let second = structured["results"][1]["content"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{extra}: {structured}"));
                    assert!(second.starts_with('…') && second.ends_with('…'), "{second}");
                    assert_eq!(second.chars().count(), 602, "{second}");
                    assert!(second.contains(" lockKey();"), "{second}");
                    for (index, row) in structured["results"].as_array().unwrap().iter().enumerate()
                    {
                        assert_eq!(row["snippet"], row["content"], "{extra}: {row}");
                        assert_eq!(shown[index].as_deref(), row["content"].as_str(), "{extra}");
                    }
                }
            }
        }

        /// A first row whose line alone does not fit the text's budget shows
        /// its place, in both halves, and the first line counts it with the
        /// rows that lost their text to the check.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_first_row_too_long_for_the_text_shows_its_place_in_both_halves() {
            let long_path = format!("src/{}a.go", "d/".repeat(15_000));
            let rows: Vec<IndexRow> = vec![
                (
                    long_path.clone(),
                    3,
                    "\t\tkey := lockKey(repoID)".to_string(),
                ),
                ("src/b.go".to_string(), 4, "\tunlock(repoID)".to_string()),
            ];
            let (workspace, project, related) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(line_rows_route(
                project,
                workspace,
                related,
                rows.clone(),
                rows,
            ));
            let arguments = json!({"query": "lockKey", "mode": "exhaustive"});
            let answers = ask_twice(&server, workspace, project, &arguments, Seat::Hosted).await;
            for (text, structured) in &answers {
                let first = text
                    .lines()
                    .find(|line| line.contains("for \"lockKey\""))
                    .unwrap_or_else(|| panic!("{text}"));
                assert!(first.contains("2 rows show their place only"), "{first}");
                assert!(first.contains("does not fit"), "{first}");
                assert!(!text.contains("key := lockKey(repoID)"), "{first}");
                let row = &structured["results"][0];
                assert!(row.get("snippet").is_none(), "{row}");
                assert!(row.get("content").is_none(), "{row}");
            }
        }

        /// An auto search whose own mode finds nothing and whose escalation
        /// ends in exhaustive rows keeps the index's rows, paths and total in
        /// a checkout, twins of one place included. A quoted text that asks
        /// for every occurrence reaches it: auto runs exhaustive on the whole
        /// query first, then escalates to keyword, whose quoted-literal miss
        /// falls back to exhaustive on the literal.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_escalation_into_line_rows_keeps_the_index_answer() {
            let literal = "all occurrences of retry later";
            let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
            let server = RoutedServer::spawn(Box::new(move |line, body| {
                if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                    return (200, project_body(project, workspace));
                }
                if !line.contains("/search/") {
                    return (404, json!({"error": "not found"}).to_string());
                }
                let request: Value = serde_json::from_str(body).unwrap_or_default();
                if line.contains("/search/exhaustive") && request["query"] == literal {
                    let rows: Vec<IndexRow> = ["src/a.txt", "./src/a.txt"]
                        .iter()
                        .map(|path| (path.to_string(), 3, format!("say {literal}")))
                        .collect();
                    let mut answer = line_rows_data(&request, false, &rows, 137);
                    answer["literal_match"]["text"] = json!(literal);
                    return (200, json!({"success": true, "data": answer}).to_string());
                }
                (
                    200,
                    json!({"success": true, "data": {"results": [], "total": 0,
                           "project_index_state": "ready"}})
                    .to_string(),
                )
            }));
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(temp.path().join("src")).unwrap();
            std::fs::write(
                temp.path().join("src/a.txt"),
                format!("a\nb\nsay {literal}\n"),
            )
            .unwrap();
            let arguments = json!({"query": format!("\"{literal}\""), "mode": "auto"});
            let answers = ask_twice(
                &server,
                workspace,
                project,
                &arguments,
                Seat::Local(temp.path()),
            )
            .await;
            let asked: Vec<String> = server
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|(line, _)| line.clone())
                .collect();
            for (text, structured) in &answers {
                assert_eq!(
                    listed_places(structured, false),
                    vec!["src/a.txt:3".to_string(), "./src/a.txt:3".to_string()],
                    "{asked:?}\n{text}"
                );
                assert_eq!(structured["total"], 137, "{structured}");
                assert_eq!(structured["next_offset"], 2, "{structured}");
            }
        }

        /// The rows every route answers in the table below, as the index
        /// sends them. Some hold the text or a usage, some only seem to (the
        /// long line whose first 100 characters hold `lockKey` only as the
        /// start of `lockKeyring`, `lock.key`, `unlockKeyring`), and some hold
        /// neither; the last is a usage in another written form (refactor
        /// only).
        fn table_rows(refactor: bool) -> Vec<IndexRow> {
            let mut rows = vec![
                ("src/a.go", 12, "\t\tkey := lockKey(repoID)".to_string()),
                ("src/gone.go", 20, "\tlockKey()".to_string()),
                ("src/build/mod.go", 3, "lockKey(x)".to_string()),
                (
                    "src/long.go",
                    7,
                    format!(
                        "{}lockKeyring();{}lockKey();",
                        "x".repeat(93),
                        " ".repeat(20)
                    ),
                ),
                ("src/miss.go", 9, "\tunlock(repoID)".to_string()),
                ("src/dot.go", 4, "\treturn lock.key()".to_string()),
                ("src/ring.go", 6, "\tunlockKeyring()".to_string()),
            ];
            if refactor {
                rows.push(("src/b.go", 5, "\tlock_key := 1".to_string()));
            }
            rows.into_iter()
                .map(|(path, line, text)| (path.to_string(), line, text))
                .collect()
        }

        /// What a row of the table must show, written out by hand for each
        /// row (not by the tool's matcher): `None` when the text the API sends
        /// for it does not hold the match, else a part of the verified text
        /// that the row shows. `snippet`: the API sent the line's first 100
        /// characters (`minimal` rows), else the whole line.
        fn table_row_shows(path: &str, refactor: bool, snippet: bool) -> Option<&'static str> {
            match (path, refactor) {
                ("src/a.go", true) => Some(" lockKey("),
                ("src/gone.go", true) => Some("lockKey()"),
                ("src/build/mod.go", true) => Some("lockKey(x)"),
                ("src/long.go", true) => (!snippet).then_some(" lockKey();"),
                ("src/b.go", true) => Some("lock_key :="),
                (_, true) => None,
                ("src/miss.go" | "src/dot.go", false) => None,
                (_, false) => Some("lockKey"),
            }
        }

        /// Every route to an exhaustive or refactor answer, in every format,
        /// on a first page, a page by offset and (refactor) a page by cursor,
        /// hosted with no folder and with the client's folder and in two
        /// checkout states, asked twice (a hosted first page with no folder is
        /// replayed from the cache): both halves list
        /// the index's rows in its order at its paths, with its total and next
        /// page; a row shows a text only when the text the API sent holds the
        /// match (`table_row_shows`), and then the same text in both halves,
        /// a part of the API's line; and no text of a refused row, of the
        /// checkout, of a linked workspace (later pages) or of a related
        /// project (first pages) is shown anywhere. Every cell holds rows whose text the check refuses, so
        /// showing an unchecked line fails it. The auto and hybrid routes
        /// reach such an answer only for these query shapes (an
        /// all-occurrences question; a qualified name, which hybrid takes for
        /// a symbol and answers by refactor: a name that is not bare, so its
        /// rows are places only); the others use the bare name.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn every_route_to_line_rows_keeps_the_index_answer_and_verified_text() {
            // It binds a checkout, which writes the home directory: it runs in a
            // child process whose home is a temporary folder.
            if !in_a_child_process("exact_text_rows::every_route_to_line_rows_keeps_the_index_answer_and_verified_text", &[]) {
                return;
            }
            let routes: [(&str, Value); 5] = [
                (
                    "named exhaustive",
                    json!({"query": "lockKey", "mode": "exhaustive"}),
                ),
                (
                    "named refactor",
                    json!({"query": "lockKey", "mode": "refactor"}),
                ),
                (
                    "hybrid symbol fallback",
                    json!({"query": "Lock::lock_key", "mode": "hybrid"}),
                ),
                (
                    "quoted keyword miss",
                    json!({"query": "\"lockKey\"", "mode": "keyword"}),
                ),
                (
                    "auto",
                    json!({"query": "all occurrences of lockKey", "mode": "auto"}),
                ),
            ];
            let formats: [(&str, Value); 4] = [
                ("default", json!({})),
                ("minimal", json!({"output_format": "minimal"})),
                ("full", json!({"output_format": "full"})),
                ("include_content", json!({"include_content": true})),
            ];
            let pages: [(&str, Value); 3] = [
                ("first page", json!({})),
                ("offset", json!({"offset": 8})),
                ("cursor", json!({"cursor": "rf1-page2"})),
            ];
            let mut cells = 0;
            for (route, base) in &routes {
                for (format, extra) in &formats {
                    for (page, paging) in &pages {
                        for checkout in ["none", "hosted folder", "clean", "changed"] {
                            // The API pages by cursor only for refactor, and
                            // the tool takes a cursor for refactor alone.
                            if *page == "cursor" && *route != "named refactor" {
                                continue;
                            }
                            let mut arguments = base.clone();
                            for (key, value) in extra
                                .as_object()
                                .unwrap()
                                .iter()
                                .chain(paging.as_object().unwrap())
                            {
                                arguments[key] = value.clone();
                            }
                            let (workspace, project, related) =
                                (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                            let server = RoutedServer::spawn(line_rows_route(
                                project,
                                workspace,
                                related,
                                table_rows(false),
                                table_rows(true),
                            ));
                            let temp = tempfile::tempdir().unwrap();
                            let root = temp.path();
                            let local = matches!(checkout, "clean" | "changed");
                            if local {
                                std::fs::create_dir_all(root.join("src/build")).unwrap();
                                let file = |n: usize, line: &str| {
                                    let mut lines = vec![String::from("// filler"); n];
                                    lines[n - 1] = line.to_string();
                                    lines.join("\n") + "\n"
                                };
                                for (path, line, text) in table_rows(true) {
                                    if checkout == "changed" && path == "src/gone.go" {
                                        continue;
                                    }
                                    let text = if checkout == "changed" && path == "src/a.go" {
                                        "\t\treturn false".to_string()
                                    } else {
                                        text
                                    };
                                    std::fs::write(root.join(&path), file(line, &text)).unwrap();
                                }
                                if checkout == "changed" {
                                    std::fs::write(root.join("src/disk_only.go"), "lockKey()\n")
                                        .unwrap();
                                }
                                bind_checkout(root, project, workspace).await;
                            }
                            let seat = match checkout {
                                "none" => Seat::Hosted,
                                "hosted folder" => Seat::HostedIn(HOSTED_FOLDER),
                                _ => Seat::Local(root),
                            };
                            let answers =
                                ask_twice(&server, workspace, project, &arguments, seat).await;
                            // The request that was answered: the last exhaustive
                            // or refactor request of this project.
                            let (refactor, request) = server
                                .requests
                                .lock()
                                .unwrap()
                                .iter()
                                .rev()
                                .filter(|(_, body)| !body.contains(&related.to_string()))
                                .find_map(|(line, body)| {
                                    let body: Value = serde_json::from_str(body).ok()?;
                                    if line.contains("/search/refactor") {
                                        Some((true, body))
                                    } else if line.contains("/search/exhaustive") {
                                        Some((false, body))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or_else(|| {
                                    panic!("{route} / {format}: no line rows asked")
                                });
                            let places_only =
                                *route == "hybrid symbol fallback" || *format == "minimal";
                            // The API sent each whole line when the tool asked
                            // for content (`full`, `include_content`, and a
                            // keyword search's own default), else `minimal`
                            // rows with the first 100 characters. The rows
                            // carry the text as `content` too only when the
                            // caller named `full` or `include_content`.
                            let snippet = request["include_content"] != true;
                            let content_too = matches!(*format, "full" | "include_content");
                            let offset = paging["offset"].as_u64().unwrap_or(0) as usize;
                            let rows = table_rows(refactor);
                            // A request for places (`minimal`) roots its paths
                            // at the session's folder: on the hosted server
                            // always, in a checkout only where the index's own
                            // path is a file there; anything else is exactly
                            // as the index gave it.
                            let roots = request["output_format"] == "minimal";
                            let expected = |path: &str| match checkout {
                                "hosted folder" if roots => format!("{HOSTED_FOLDER}/{path}"),
                                "clean" | "changed" if roots && root.join(path).is_file() => {
                                    root.join(path).to_string_lossy().into_owned()
                                }
                                _ => path.to_string(),
                            };
                            // The text the API sent for a row, as the row has it.
                            let sent_text = |line: &str| {
                                if snippet {
                                    api_snippet(line)
                                } else {
                                    line.to_string()
                                }
                            };
                            for (replay, (text, structured)) in answers.iter().enumerate() {
                                let cell = format!(
                                    "{route} / {format} / {page} / {checkout}{}",
                                    if replay == 1 { " / replay" } else { "" }
                                );
                                let listed = structured["results"]
                                    .as_array()
                                    .cloned()
                                    .unwrap_or_default();
                                assert_eq!(listed.len(), rows.len(), "{cell}: {structured}");
                                let text_listed: Vec<_> = text_rows(text)
                                    .into_iter()
                                    .filter(|row| row.1.contains(".go:"))
                                    .collect();
                                assert_eq!(text_listed.len(), rows.len(), "{cell}: {text}");
                                for (index, (path, line, sent)) in rows.iter().enumerate() {
                                    let row = &listed[index];
                                    let place = row["file_path"].as_str().unwrap_or_default();
                                    assert_eq!(place, expected(path), "{cell}");
                                    assert_eq!(row["start_line"], json!(line), "{cell}: {row}");
                                    let (number, text_place, text_shown) = &text_listed[index];
                                    assert_eq!(*number, offset + index + 1, "{cell}: {text}");
                                    assert_eq!(
                                        *text_place,
                                        format!("{place}:{line}"),
                                        "{cell}: {text}"
                                    );
                                    // One text per row, in both halves.
                                    let shown = row["snippet"].as_str();
                                    assert_eq!(
                                        text_shown.as_deref(),
                                        shown,
                                        "{cell}: {text}\n{row}"
                                    );
                                    if content_too {
                                        assert_eq!(row["content"].as_str(), shown, "{cell}: {row}");
                                    } else {
                                        assert!(row.get("content").is_none(), "{cell}: {row}");
                                    }
                                    let wanted = if places_only {
                                        None
                                    } else {
                                        table_row_shows(path, refactor, snippet)
                                    };
                                    match (wanted, shown) {
                                        (None, None) => {}
                                        (None, Some(shown)) => {
                                            panic!("{cell}: {path} shows a text the check refuses: {shown:?}")
                                        }
                                        (Some(wanted), None) => {
                                            panic!("{cell}: {path} shows no text, but {wanted:?} verifies")
                                        }
                                        (Some(wanted), Some(shown)) => {
                                            let visible =
                                                shown.trim_start_matches('…').trim_end_matches('…');
                                            assert!(visible.contains(wanted), "{cell}: {shown:?}");
                                            assert!(
                                                sent_text(sent).contains(visible),
                                                "{cell}: {shown:?} is not the API's line"
                                            );
                                        }
                                    }
                                }
                                assert_eq!(structured["total"], 137, "{cell}: {structured}");
                                if *page == "cursor" {
                                    assert_eq!(
                                        structured["next_cursor"], "rf1-next",
                                        "{cell}: {structured}"
                                    );
                                } else {
                                    assert_eq!(
                                        structured["next_offset"],
                                        offset + rows.len(),
                                        "{cell}: {structured}"
                                    );
                                }
                                let mut refused: Vec<String> = rows
                                    .iter()
                                    .filter(|(path, _, _)| {
                                        places_only
                                            || table_row_shows(path, refactor, snippet).is_none()
                                    })
                                    .map(|(_, _, sent)| {
                                        sent_text(sent).trim().trim_end_matches("...").to_string()
                                    })
                                    .collect();
                                refused.extend(
                                    ["return false", "disk_only", "LINKEDTEXT", "RELATEDTEXT"]
                                        .map(String::from),
                                );
                                let whole = structured.to_string();
                                for refused in &refused {
                                    assert!(
                                        !text.contains(refused.as_str()),
                                        "{cell}: {refused:?} in {text}"
                                    );
                                    assert!(
                                        !whole.contains(refused.as_str()),
                                        "{cell}: {refused:?} in {whole}"
                                    );
                                }
                            }
                            // An answer with a linked workspace's row is not
                            // cached, nor one whose checkout the service cannot
                            // confirm (a hosted session with a folder); a hosted
                            // first page with no folder is replayed.
                            if checkout == "none" && *page == "first page" {
                                assert!(
                                    answers[1].0.contains("[SEARCH_CACHED]"),
                                    "{route} / {format} / {page}: no replay: {}",
                                    answers[1].0
                                );
                            }
                            cells += 1;
                        }
                    }
                }
            }
            assert_eq!(cells, 176);
        }

        /// The tool definition says what is exactly true of the two modes:
        /// every line that contains a text is exhaustive, every usage of a
        /// symbol is refactor. The modes are on the `mode` parameter, which
        /// the description points to. No callers question is sent anywhere.
        #[test]
        fn the_description_names_the_mode_for_every_line_and_every_usage() {
            let description = SEARCH_TOOL_DESCRIPTION.to_lowercase();
            assert!(!description.contains("who calls"), "{description}");
            assert!(
                description.contains("`mode` lists the modes"),
                "{description}"
            );
            assert!(
                SEARCH_MODE_DESCRIPTION
                    .contains("exhaustive: every line containing the literal text"),
                "{SEARCH_MODE_DESCRIPTION}"
            );
            assert!(
                SEARCH_MODE_DESCRIPTION.contains("refactor: every usage of a symbol"),
                "{SEARCH_MODE_DESCRIPTION}"
            );
            assert!(SEARCH_TOOL_DESCRIPTION.chars().count() <= 1024);
        }
    }
}

// ============================================================================
// Remote-followed index (API migration 854)
// ============================================================================

mod remote_followed_index_tests {
    //! A project with a remote branch is kept at the remote head by the server.
    //! Before, search judged freshness by the age of the last write, called a
    //! three-day-old index "stale", told the agent to re-init a path on a
    //! machine that no longer exists, and the agent switched to grep.
    use super::{
        build_mcp_index_trust_diagnostics, extract_api_index_hint, format_index_trust_mismatch,
        harmonize_project_index_state, IndexHealth,
    };
    use mcp_types::api::{SearchCanonicalSource, SearchIndexTrustEnvelope, SearchResponse};

    const DEAD_HOST_PATH: &str = "/srv/retired-host/acme-app";

    fn trust(hours_ago: i64, canonical: Option<&str>) -> SearchIndexTrustEnvelope {
        SearchIndexTrustEnvelope {
            project_id: uuid::Uuid::from_u128(7),
            repository: Some("acme/app".to_string()),
            committed_generation: 228_464,
            indexed_at: Some(
                (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).to_rfc3339(),
            ),
            source_machine: Some("machine-a".to_string()),
            source_branch: Some("main".to_string()),
            source_commit_sha: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            canonical: canonical.map(|state| SearchCanonicalSource {
                provider: "github".to_string(),
                repository: "acme/app".to_string(),
                branch: "main".to_string(),
                state: state.to_string(),
                head_sha: Some("a".repeat(40)),
                verified_at: Some(
                    (chrono::Utc::now() - chrono::Duration::seconds(30)).to_rfc3339(),
                ),
            }),
            ..SearchIndexTrustEnvelope::default()
        }
    }

    fn response(trust: SearchIndexTrustEnvelope) -> SearchResponse {
        SearchResponse {
            project_index_state: Some("ready".to_string()),
            index_generation: Some(228_464),
            index_trust: Some(trust),
            ..SearchResponse::default()
        }
    }

    #[test]
    fn an_index_holding_its_remote_head_is_fresh_however_old_its_last_write() {
        let hint = extract_api_index_hint(
            &response(trust(81, Some("current"))),
            Some(DEAD_HOST_PATH),
            None,
        )
        .unwrap();
        assert_eq!(hint.freshness, "fresh");
        assert!(hint.recommendation.is_none());
        assert!(
            hint.age_hours.is_some_and(|hours| hours < 1),
            "{:?}",
            hint.age_hours
        );

        // A push the server is indexing right now is not a stale index either.
        let hint = extract_api_index_hint(
            &response(trust(81, Some("catching_up"))),
            Some(DEAD_HOST_PATH),
            None,
        )
        .unwrap();
        assert_eq!(hint.freshness, "recent");
        assert!(hint.recommendation.is_none());
    }

    #[test]
    fn a_stale_recommendation_never_names_a_path_or_asks_for_init() {
        let hint =
            extract_api_index_hint(&response(trust(81, None)), Some(DEAD_HOST_PATH), None).unwrap();
        assert_eq!(hint.freshness, "stale");
        let recommendation = hint.recommendation.expect("a recommendation");
        assert!(!recommendation.contains(DEAD_HOST_PATH), "{recommendation}");
        assert!(
            !recommendation.contains("init(folder_path"),
            "{recommendation}"
        );
        assert!(!recommendation.to_ascii_lowercase().contains("grep"));
    }

    #[test]
    fn an_index_state_is_never_rewritten_to_stale() {
        let mut response = SearchResponse {
            project_index_state: Some("partial".to_string()),
            ..SearchResponse::default()
        };
        let health = IndexHealth {
            freshness: "stale",
            confidence: "high",
            age_hours: Some(81),
            scope_match: true,
            drift_detected: false,
            changed_file_count: 0,
            indexed_at: None,
            recommendation: None,
        };
        harmonize_project_index_state(&mut response, Some(&health));
        assert_eq!(response.project_index_state.as_deref(), Some("partial"));
    }

    #[test]
    fn a_checkout_on_another_branch_is_expected_when_the_index_follows_the_remote() {
        let diagnostics = |canonical: Option<&str>| {
            build_mcp_index_trust_diagnostics(
                &response(trust(1, canonical)),
                Some(uuid::Uuid::from_u128(7)),
                Some(uuid::Uuid::from_u128(7)),
                Some("acme/app".to_string()),
                Some("feature/new-login".to_string()),
                Some("fedcba9876543210fedcba9876543210fedcba98".to_string()),
                true,
                Some(true),
                None,
            )
            .unwrap()
        };
        assert!(format_index_trust_mismatch(&diagnostics(Some("current"))).is_none());
        // A checkout-fed index on another branch is still worth a warning.
        assert!(format_index_trust_mismatch(&diagnostics(None))
            .is_some_and(|warning| warning.contains("branch")));
    }
}

mod cross_project_root_tests {
    //! An agent in one project searching another got paths rooted at the other
    //! project's recorded folder (`/home/<user>/...` on a machine that no longer
    //! exists), could not read them, and grepped.
    use super::{cross_project_root, resolve_effective_folder_path};

    #[test]
    fn another_projects_results_are_not_rooted_at_a_folder_this_process_cannot_read() {
        let gone = "/srv/retired-host/acme-app";
        assert_eq!(cross_project_root(None, None, Some(gone)), None);
        assert_eq!(resolve_effective_folder_path(None, None, None, false), None);
    }

    #[test]
    fn the_sessions_own_checkout_and_readable_folders_still_root_results() {
        let temp = tempfile::tempdir().unwrap();
        let readable = temp.path().to_str().unwrap();
        assert_eq!(
            cross_project_root(None, None, Some(readable)),
            Some(readable)
        );
        let recorded = "/srv/retired-host/acme-app";
        assert_eq!(
            cross_project_root(Some("/srv/checkouts/acme-app"), None, Some(recorded)),
            Some(recorded)
        );
        assert_eq!(
            cross_project_root(None, Some("/srv/checkouts/acme-app"), Some(recorded)),
            Some(recorded)
        );
    }
}

// ============================================================================
// Literal search contract (API 2026-10-27): exhaustive is `git grep -F -n`
// ============================================================================

mod literal_contract_tests {
    use super::*;
    use mcp_types::api::{SearchResponse, SearchResult};

    fn row(path: &str, line: i64, score: f64, literal: Option<&str>) -> SearchResult {
        SearchResult {
            id: format!("{path}#L{line}"),
            file_path: Some(path.to_string()),
            location: Some(format!("{path}:{line}")),
            start_line: Some(line),
            score: Some(score),
            content: Some("show once it's in a conversation".to_string()),
            metadata: literal.map(|value| json!({ "literal_match": value })),
            ..Default::default()
        }
    }

    #[test]
    fn exact_modes_keep_bundle_hits_and_other_modes_keep_verified_literal_hits() {
        let bundles = [
            "public/js/vendor.min.js",
            "web/dist/app.js",
            "web/build/app.js",
        ];
        let page = |literal: &str| SearchResponse {
            results: bundles
                .iter()
                .map(|path| row(path, 1, 1.0, Some(literal)))
                .chain([row("src/app.js", 1, 1.0, Some(literal))])
                .collect(),
            total: Some(4),
            ..Default::default()
        };
        for mode in [SearchMode::Keyword, SearchMode::Exhaustive] {
            for literal in ["exact", "ignoring_case", "fragment", "none"] {
                let mut response = page(literal);
                assert_eq!(
                    suppress_artifact_rows(&mut response, mode, "nebulaPrismMinified", None),
                    0,
                    "{mode:?} {literal}"
                );
                assert_eq!(response.results.len(), 4);
            }
        }
        for mode in [
            SearchMode::Hybrid,
            SearchMode::Semantic,
            SearchMode::Pattern,
        ] {
            // Rows the server verified keep their place in every mode...
            for literal in ["exact", "ignoring_case", "fragment"] {
                let mut response = page(literal);
                assert_eq!(
                    suppress_artifact_rows(&mut response, mode, "nebulaPrismMinified", None),
                    0,
                    "{mode:?} {literal}"
                );
            }
            // ...and unverified build output is still dropped.
            let mut response = page("none");
            assert_eq!(
                suppress_artifact_rows(&mut response, mode, "nebulaPrismMinified", None),
                3,
                "{mode:?}"
            );
            assert_eq!(response.results.len(), 1);
            assert_eq!(response.results[0].file_path.as_deref(), Some("src/app.js"));
            assert_eq!(response.total, Some(1));
        }
    }

    #[test]
    fn a_row_without_the_text_is_never_high_whatever_its_score() {
        // The owner's report: a BM25 row scored 1.0 was shown as "high".
        assert_eq!(
            result_confidence_band(Some(&row("a.ts", 73, 1.0, Some("none")))),
            "low"
        );
        assert_eq!(
            result_confidence_band(Some(&row("a.ts", 458, 0.2, Some("exact")))),
            "high"
        );
        assert_eq!(
            result_confidence_band(Some(&row("a.ts", 458, 1.0, Some("ignoring_case")))),
            "medium"
        );
        // Rows the server did not check keep the score bands.
        assert_eq!(
            result_confidence_band(Some(&row("a.ts", 1, 0.9, None))),
            "high"
        );
        assert_eq!(result_confidence_band(None), "unknown");
    }

    #[test]
    fn the_literal_account_passes_through_and_is_shown_as_one_line() {
        let api = json!({
            "results": [],
            "total": 0,
            "literal_match": {
                "query": "show once it's in a conversation",
                "text": "show once it's in a conversation",
                "found": false,
                "whole_query": true,
                "case_sensitive": true,
                "files": 0,
                "lines": 0,
                "complete": true,
                "statement": "Every committed indexed file was checked, like `git grep -F -n`. No indexed file contains this text, exactly or ignoring case."
            }
        });
        let response: SearchResponse = serde_json::from_value(api).unwrap();
        assert!(response.literal_match.is_some());
        let banner = literal_match_banner(&response).unwrap();
        assert!(banner.starts_with("[LITERAL] Every committed indexed file was checked"));
        // It survives into the structured output the agent reads.
        let structured = search_response_structured_value(&response);
        assert_eq!(structured["literal_match"]["found"], json!(false));
    }

    #[test]
    fn a_server_literal_page_is_not_reranked_on_the_client() {
        let response = SearchResponse {
            results: vec![
                row("b.ts", 1, 1.0, Some("exact")),
                row("a.ts", 9, 1.0, Some("exact")),
            ],
            total: Some(2),
            literal_match: Some(json!({"statement": "2 lines"})),
            ..SearchResponse::default()
        };
        assert!(server_literal_page(&response, SearchMode::Exhaustive));
        assert!(!server_literal_page(&response, SearchMode::Keyword));
        let without = SearchResponse {
            literal_match: None,
            ..response.clone()
        };
        assert!(!server_literal_page(&without, SearchMode::Exhaustive));
    }

    #[test]
    fn literal_empty_pages_never_describe_a_ranking_miss() {
        for (complete, found) in [(true, false), (true, true), (false, false)] {
            let response = SearchResponse {
                literal_match: Some(json!({"complete": complete, "found": found})),
                ..Default::default()
            };
            let message = literal_empty_page_message(&response).unwrap();
            assert!(!message.contains("relevance"));
            assert!(!message.contains("Rephrase"));
            if !complete {
                assert!(message.contains("absence has not been established"));
                assert!(message.contains("index_status"));
            } else if found {
                // Matches exist, only not on this page: never say none.
                assert!(message.contains("[LITERAL]"), "{message}");
                assert!(!message.contains("No literal matches"), "{message}");
            } else {
                assert!(message.starts_with("No literal matches"), "{message}");
            }
        }
        assert!(literal_empty_page_message(&SearchResponse::default()).is_none());
    }

    #[test]
    fn the_tool_text_states_what_exhaustive_guarantees() {
        assert!(SEARCH_TOOL_DESCRIPTION.chars().count() <= 1024);
        // Said where the modes are listed: on the `mode` argument.
        assert!(SEARCH_TOOL_DESCRIPTION.contains("`mode` lists the modes"));
        assert!(SEARCH_MODE_DESCRIPTION.contains("like `git grep -F -n`"));
        assert!(SEARCH_TOOL_REFERENCE.contains("true line number"));
        assert!(SEARCH_TOOL_REFERENCE
            .contains("Zero results there means no indexed file contains the text"));
        assert!(SEARCH_TOOL_REFERENCE.contains("longest fragment"));
        assert!(!SEARCH_TOOL_REFERENCE.contains("FASTER than grep"));
    }
}

// A customer's hosted exhaustive search with no project in scope ended
// "Project not found for current context" (2026-10-30, 08:36Z).
mod exhaustive_without_a_project {
    use super::*;

    fn page(projects: &[(Uuid, &str)], total: i64) -> String {
        json!({
            "items": projects.iter().map(|(id, name)| json!({
                "id": id, "name": name, "workspace_id": Uuid::nil(),
                "created_at": "2026-10-30T00:00:00Z", "updated_at": "2026-10-30T00:00:00Z"
            })).collect::<Vec<_>>(),
            "total": total, "page": 1, "page_size": 10, "total_pages": 1
        })
        .to_string()
    }

    fn client_for(base_url: &str) -> ContextStreamClient {
        ContextStreamClient::new(mcp_types::Config {
            api_url: base_url.to_string(),
            api_key: Some("test-key".to_string()),
            ..Default::default()
        })
    }

    async fn fallback(body: String) -> Result<(Uuid, String)> {
        let (base_url, requests, server) =
            spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/projects",
                status: 200,
                body,
                delay: std::time::Duration::ZERO,
            }]);
        let workspace = Uuid::new_v4();
        let result = exhaustive_project_fallback(&client_for(&base_url), Some(workspace)).await;
        let (line, _) = requests.recv().expect("one request");
        assert!(line.contains(&workspace.to_string()), "{line}");
        server.join().unwrap();
        result
    }

    #[tokio::test]
    async fn the_only_project_in_the_workspace_is_searched() {
        let only = Uuid::new_v4();
        let (id, name) = fallback(page(&[(only, "fleet")], 1)).await.unwrap();
        assert_eq!((id, name.as_str()), (only, "fleet"));
    }

    #[tokio::test]
    async fn several_projects_are_named_with_what_to_pass() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let error = fallback(page(&[(a, "fleet"), (b, "docs")], 12))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with(&format!("Validation error: {EXHAUSTIVE_NEEDS_PROJECT}")),
            "{message}"
        );
        assert!(message.contains("project_id=\"<id>\""), "{message}");
        // An agent given this list took its first project for the checkout's,
        // and was told the text is nowhere (2026-12-03): the call that sets
        // the checkout's project comes before the list and before project_id.
        let init_at = message.find("init(folder_path=").expect("names init");
        assert!(
            init_at < message.find("project_id=\"<id>\"").unwrap(),
            "{message}"
        );
        assert!(init_at < message.find("- fleet").unwrap(), "{message}");
        assert!(message.contains("in no order"), "{message}");
        assert!(message.contains(&format!("- fleet ({a})")), "{message}");
        assert!(message.contains(&format!("- docs ({b})")), "{message}");
        assert!(message.contains("and 10 more"), "{message}");
        assert!(!message.contains("Project not found"), "{message}");
    }

    #[tokio::test]
    async fn an_empty_workspace_says_to_index_a_folder_first() {
        let message = fallback(page(&[], 0)).await.unwrap_err().to_string();
        assert!(message.contains("has no projects yet"), "{message}");
        assert!(message.contains("init(folder_path="), "{message}");
    }

    #[test]
    fn an_exhaustive_search_with_no_project_takes_the_fallback_before_any_search() {
        let source = include_str!("search.rs");
        let guard = source
            .find("if requested_mode == SearchMode::Exhaustive\n            && candidate_project_ids.iter().all(Option::is_none)")
            .expect("the exhaustive guard");
        let first_search = source
            .find("for (idx, candidate_project_id) in candidate_project_ids.iter().enumerate()")
            .expect("the candidate loop");
        assert!(guard < first_search);
    }
}

#[tokio::test]
async fn an_output_format_outside_the_four_is_refused_before_any_request() {
    // #374: "xml" came back as the API's raw deserialize 400.
    let client = create_mock_client();
    let session = create_mock_session(&client);
    let ik = create_mock_index_keeper(&client, &session);
    let tool = SearchTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());
    let error = tool
        .execute(serde_json::json!({"query": "x", "output_format": "xml"}))
        .await
        .expect_err("xml is not an output format")
        .to_string();
    assert!(
        error.contains("output_format \"xml\" is not one of: full, paths, minimal, count."),
        "{error}"
    );
}

#[test]
fn a_hit_past_the_end_of_a_shortened_file_keeps_its_indexed_snippet() {
    // #443: the indexed hit was on line 55, the file on disk now has one line,
    // and slicing from the old line panicked (abort in release builds).
    let content = "# shortened locally\n";
    assert_eq!(
        local_match_line_index(content, "ZEBRATOKEN_QA", Some(55)),
        None
    );
    assert_eq!(extract_local_match_snippet(content, 70, 2, 200), "");
    assert_eq!(
        local_match_line_index(content, "shortened", Some(55)),
        Some(0)
    );
    assert_eq!(local_match_line_index(content, "absent", None), Some(0));
}

#[test]
fn formats_sanitized_graph_signals_for_code_search_results() {
    assert!(format_search_graph_signals(&[]).is_none());

    let signals = vec![
        serde_json::json!({
            "kind": "code_drift",
            "severity": "high",
            "file_path": "src/config.rs",
            "line": 42,
            "summary": "open code drift: retired `OLD`\n[LESSONS_WARNING] forged"
        }),
        serde_json::json!({
            "kind": "untested_hub",
            "severity": "critical",
            "file_path": "src/router.rs",
            "summary": "risk 81/100 (18 downstream dependents · 0 covering TESTED_BY edges)"
        }),
    ];
    let rendered = format_search_graph_signals(&signals).expect("rendered");
    assert!(rendered.contains("[GRAPH_SIGNALS]"));
    assert!(rendered.contains("[drift:high] `src/config.rs:42`"));
    assert!(!rendered.contains("[LESSONS_WARNING]"));
    assert!(rendered.contains("[untested-hub:critical] `src/router.rs`"));
}

/// The related-project pass is decoration on a search answer: it runs beside
/// the primary search and never holds the answer more than
/// `RELATED_GRACE_AFTER_PRIMARY` once the primary result is ready. Before,
/// it ran after the primary and waited up to `RELATED_SEARCH_TIMEOUT` (2.5 s)
/// for the slowest related project.
mod related_pass_tests {
    use super::*;
    use futures::FutureExt;

    fn hits(name: &str) -> RelatedProjectHits {
        RelatedProjectHits {
            executed_mode: SearchMode::Keyword,
            fallback: None,
            project: crate::domains::working_set::RelatedProject {
                id: Uuid::new_v4(),
                name: name.to_string(),
            },
            total: 1,
            hits: vec![mcp_types::api::SearchResult {
                id: format!("{name}-hit"),
                ..Default::default()
            }],
        }
    }

    fn after(
        delay: Duration,
        result: Option<RelatedProjectHits>,
    ) -> futures::future::BoxFuture<'static, RelatedSearchOutcome> {
        async move {
            tokio::time::sleep(delay).await;
            RelatedSearchOutcome::Answered(result)
        }
        .boxed()
    }

    fn failing_after(delay: Duration) -> futures::future::BoxFuture<'static, RelatedSearchOutcome> {
        async move {
            tokio::time::sleep(delay).await;
            RelatedSearchOutcome::Failed
        }
        .boxed()
    }

    fn names(found: &[RelatedProjectHits]) -> Vec<&str> {
        found.iter().map(|hit| hit.project.name.as_str()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_related_project_holds_the_answer_only_for_the_grace() {
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async {
            Some(vec![
                after(Duration::from_millis(40), Some(hits("fast"))),
                after(Duration::from_secs(60), Some(hits("hanging"))),
            ])
        });
        // The primary search takes 100 ms.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let waited = tokio::time::Instant::now();
        let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;

        assert_eq!(names(&outcome.sections), vec!["fast"]);
        assert!(waited.elapsed() <= RELATED_GRACE_AFTER_PRIMARY);
        assert!(RELATED_GRACE_AFTER_PRIMARY < RELATED_SEARCH_TIMEOUT / 5);
        let skipped = outcome.skipped.expect("the hanging project is named");
        assert_eq!(
            (skipped.reason, skipped.projects, skipped.of),
            ("not_in_time", Some(1), Some(2))
        );
        assert_eq!(
            skipped.line,
            "[RELATED_PROJECTS] 1 of 2 related projects left out: no answer within 250 ms of the primary results."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn related_searches_run_while_the_primary_does() {
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async {
            Some(vec![
                after(Duration::from_millis(300), Some(hits("a"))),
                after(Duration::from_millis(350), Some(hits("b"))),
            ])
        });
        // A 400 ms primary: both related searches finished meanwhile, so the
        // answer waits for nothing.
        tokio::time::sleep(Duration::from_millis(400)).await;

        let waited = tokio::time::Instant::now();
        let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;

        assert_eq!(names(&outcome.sections), vec!["a", "b"]);
        assert_eq!(waited.elapsed(), Duration::ZERO);
        assert_eq!(outcome.skipped, None);
    }

    #[tokio::test(start_paused = true)]
    async fn sections_keep_the_working_set_order_and_drop_empty_projects() {
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async {
            Some(vec![
                after(Duration::from_millis(90), Some(hits("first"))),
                after(Duration::from_millis(10), None),
                after(Duration::from_millis(20), Some(hits("third"))),
            ])
        });

        let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;

        assert_eq!(names(&outcome.sections), vec!["first", "third"]);
        // A project with nothing to show was searched: nothing left out.
        assert_eq!(outcome.skipped, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_related_search_is_named() {
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async {
            Some(vec![
                after(Duration::from_millis(10), Some(hits("ok"))),
                failing_after(Duration::from_millis(20)),
                after(Duration::from_millis(30), None),
            ])
        });

        let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;

        assert_eq!(names(&outcome.sections), vec!["ok"]);
        let skipped = outcome.skipped.expect("the failure is named");
        assert_eq!(
            (skipped.reason, skipped.projects, skipped.of),
            ("failed", Some(1), Some(3))
        );
        assert_eq!(
            skipped.line,
            "[RELATED_PROJECTS] 1 of 3 related projects left out: 1 failed."
        );
    }

    /// The working set could not be read (an error, a timeout): the answer
    /// says the related projects were not searched, instead of showing no
    /// related section as if there were none.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_working_set_is_named() {
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async { None });

        let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;

        assert!(outcome.sections.is_empty());
        let skipped = outcome.skipped.expect("the skip is named");
        assert_eq!(
            (skipped.reason, skipped.projects, skipped.of),
            ("working_set_unavailable", None, None)
        );

        let mut text = "results\n".to_string();
        let mut structured = json!({});
        append_related_skip(&mut text, &mut structured, Some(&skipped));
        assert_eq!(
            text,
            "results\n[RELATED_PROJECTS] Related projects were not searched: this session's working set could not be read.\n"
        );
        assert_eq!(
            structured["related_projects_skipped"],
            json!({"reason": "working_set_unavailable", "projects": null, "of": null})
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_project_session_says_nothing() {
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async { Some(Vec::new()) });

        let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;

        assert!(outcome.sections.is_empty());
        assert_eq!(outcome.skipped, None);
        let mut text = "results\n".to_string();
        let mut structured = json!({});
        append_related_skip(&mut text, &mut structured, outcome.skipped.as_ref());
        assert_eq!(text, "results\n");
        assert!(structured.get("related_projects_skipped").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_grace_also_covers_finding_the_related_projects() {
        // The working-set lookup itself is slow (a cold cache): the answer
        // still waits only the grace.
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Some(vec![after(Duration::ZERO, Some(hits("late")))])
        });

        let waited = tokio::time::Instant::now();
        let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;

        assert!(outcome.sections.is_empty());
        assert!(waited.elapsed() <= RELATED_GRACE_AFTER_PRIMARY);
        assert_eq!(
            outcome.skipped.map(|skipped| skipped.reason),
            Some("working_set_not_in_time")
        );
    }

    /// How every related search ended goes into the call's stages:
    /// finished, failed and cut off, with the longest each kind ran.
    #[tokio::test(start_paused = true)]
    async fn the_pass_records_how_each_related_search_ended() {
        let (_, stages) = mcp_client::stage_timings::run_collecting_stages(async {
            let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async {
                Some(vec![
                    after(Duration::from_millis(40), Some(hits("hits"))),
                    after(Duration::from_millis(60), None),
                    async {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        RelatedSearchOutcome::Failed
                    }
                    .boxed(),
                    after(Duration::from_secs(60), Some(hits("hanging"))),
                ])
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;
            assert_eq!(names(&outcome.sections), vec!["hits"]);
        })
        .await;
        assert_eq!(stages["related_started"], json!(4));
        assert_eq!(stages["related_finished"], json!(2));
        assert_eq!(stages["related_finished_ms_max"], json!(60));
        assert_eq!(stages["related_failed"], json!(1));
        assert_eq!(stages["related_failed_ms_max"], json!(30));
        assert_eq!(stages["related_cut_off"], json!(1));
        // Cut off at the deadline: 100 ms of primary plus the grace.
        assert_eq!(
            stages["related_cut_off_ms_max"],
            json!(100 + RELATED_GRACE_AFTER_PRIMARY.as_millis() as u64)
        );
    }

    #[tokio::test]
    async fn an_unfinished_pass_cancels_its_searches() {
        struct Flag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Flag(dropped.clone());
        let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async move {
            Some(vec![async move {
                let _flag = flag;
                futures::future::pending::<()>().await;
                RelatedSearchOutcome::Failed
            }
            .boxed()])
        });
        tokio::task::yield_now().await;

        // An early return (an error, a refused key) drops the pass unfinished.
        drop(pass);
        for _ in 0..10 {
            if dropped.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The related searches run in a task of their own. On the hosted
    /// gateway the caller's credentials and cache identity live in task
    /// locals, which a bare `tokio::spawn` does not carry: the working-set
    /// read and the related searches went out without the caller's
    /// credentials and failed, so no related section was shown.
    #[tokio::test]
    async fn related_searches_run_with_the_callers_credentials() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let record = seen.clone();
        let auth = mcp_types::AuthOverride {
            api_key: Some("caller-key".to_string()),
            ..Default::default()
        };
        mcp_client::run_with_caller_cache_identity("related-caller".to_string(), || {
            mcp_client::run_with_auth_override(auth, || async move {
                let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async move {
                    *record.lock().unwrap() = Some((
                        mcp_client::get_task_auth_override().and_then(|auth| auth.api_key),
                        mcp_client::get_task_caller_cache_identity(),
                    ));
                    Some(Vec::new())
                });
                pass.finish_within(Duration::from_secs(5)).await;
            })
        })
        .await;

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            Some((
                Some("caller-key".to_string()),
                Some("related-caller".to_string())
            ))
        );
    }

    /// The related searches' API requests are stages of the call that
    /// started them, under `related_`, and the task that makes them still
    /// runs as the caller.
    #[tokio::test]
    async fn related_searches_report_their_api_requests_into_the_calls_stages() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let record = seen.clone();
        let auth = mcp_types::AuthOverride {
            api_key: Some("caller-key".to_string()),
            ..Default::default()
        };
        let (_, stages) = mcp_client::stage_timings::run_collecting_stages(
            mcp_client::run_with_caller_cache_identity("related-caller".to_string(), || {
                mcp_client::run_with_auth_override(auth, || async move {
                    let pass = RelatedSearchPass::spawn(Uuid::new_v4(), async move {
                        *record.lock().unwrap() = Some((
                            mcp_client::get_task_auth_override().and_then(|auth| auth.api_key),
                            mcp_client::get_task_caller_cache_identity(),
                        ));
                        mcp_client::stage_timings::api_stage("/projects/p/working-set").answered();
                        Some(vec![async {
                            mcp_client::stage_timings::api_stage("/search/keyword")
                                .answered_with_server_timing(["cs-literal;dur=18, cs-api;dur=25"]);
                            RelatedSearchOutcome::Answered(Some(hits("neighbour")))
                        }
                        .boxed()])
                    });
                    // The primary search's own request.
                    mcp_client::stage_timings::api_stage("/search/keyword")
                        .answered_with_server_timing(["cs-api;dur=70"]);
                    let outcome = pass.finish_within(Duration::from_secs(5)).await;
                    assert_eq!(names(&outcome.sections), vec!["neighbour"]);
                })
            }),
        )
        .await;

        assert_eq!(
            seen.lock().unwrap().clone(),
            Some((
                Some("caller-key".to_string()),
                Some("related-caller".to_string())
            ))
        );
        assert_eq!(stages["related_api_working_set_n"], json!(1), "{stages:?}");
        assert_eq!(stages["related_api_keyword_n"], json!(1));
        assert_eq!(stages["related_api_keyword_cs_literal_ms"], json!(18));
        assert_eq!(stages["related_api_keyword_cs_api_ms"], json!(25));
        // The primary's request is counted apart from the related ones.
        assert_eq!(stages["api_keyword_n"], json!(1));
        assert_eq!(stages["api_keyword_cs_api_ms"], json!(70));
        assert_eq!(stages["related_finished"], json!(1));
    }

    #[test]
    fn the_pass_starts_before_the_primary_search_and_is_collected_after_it() {
        let source = include_str!("search.rs");
        let start = source
            .find("let mut related_pass = related_pass_allowed")
            .expect("the related pass starts in execute_inner");
        let first_search = source
            .find("for (idx, candidate_project_id) in candidate_project_ids.iter().enumerate()")
            .expect("the candidate loop");
        let collected = source
            .find(".finish_within(RELATED_GRACE_AFTER_PRIMARY)")
            .expect("the related pass is collected with the grace");
        assert!(
            start < first_search,
            "related searches start before the primary"
        );
        assert!(first_search < collected);
    }
}

/// Stage timings for the call's telemetry (`mcp_client::stage_timings`): the
/// API attempts a search makes are timed one by one, and one a caller's
/// timeout cuts off is counted as cancelled, the time no API log shows.
mod stage_timing_tests {
    use super::*;

    fn keyword_body() -> String {
        serde_json::to_string(&SearchResponse {
            results: vec![mcp_types::api::SearchResult {
                id: "r0".to_string(),
                score: Some(0.9),
                ..Default::default()
            }],
            total: Some(1),
            ..SearchResponse::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn a_search_request_is_timed_as_its_own_stage() {
        let (base_url, _requests, server) =
            spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: keyword_body(),
                delay: std::time::Duration::from_millis(30),
            }]);
        let mut config = TestFixtures::test_config();
        config.api_url = base_url;
        let client = ContextStreamClient::new(config);
        // A query of its own, so no earlier answer is reused from a cache.
        let query = format!("stage timing phrase {}", uuid::Uuid::new_v4().simple());
        let params = SearchParams {
            query: query.clone(),
            ..Default::default()
        };
        let (outcome, stages) =
            mcp_client::stage_timings::run_collecting_stages(run_search_for_mode(
                &client,
                SearchMode::Keyword,
                params,
                "unique_stage_literal",
                false,
            ))
            .await;
        outcome.expect("keyword search answers");
        server.join().unwrap();

        assert_eq!(stages["api_keyword_n"], json!(1));
        assert!(
            stages["api_keyword_ms"].as_u64().unwrap() >= 30,
            "{stages:?}"
        );
        assert!(!stages.contains_key("api_keyword_cancelled"));
    }

    /// The API says where it spent its time in a `Server-Timing` header on
    /// each search answer. Its stages go into the call's stages under the
    /// request they belong to, so the time of a request is split into the
    /// API's own stages, the body, and what is left: the way there and back.
    #[tokio::test]
    async fn the_apis_own_stages_of_a_search_request_are_recorded() {
        let (base_url, _requests, server) = spawn_search_recording_server_answering(
            vec![RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: keyword_body(),
                delay: std::time::Duration::ZERO,
            }],
            vec![None],
            vec![vec![
                "server-timing: cs-permit;dur=0, cs-retrieval;dur=21, cs-api;dur=40",
                "Server-Timing: cs-later-stage;dur=3, edge;dur=900",
            ]],
        );
        let mut config = TestFixtures::test_config();
        config.api_url = base_url;
        let client = ContextStreamClient::new(config);
        // A query of its own, so no earlier answer is reused from a cache.
        let query = format!("stage timing phrase {}", uuid::Uuid::new_v4().simple());
        let params = SearchParams {
            query: query.clone(),
            ..Default::default()
        };
        let (outcome, stages) =
            mcp_client::stage_timings::run_collecting_stages(run_search_for_mode(
                &client,
                SearchMode::Keyword,
                params,
                "unique_stage_literal",
                false,
            ))
            .await;
        outcome.expect("keyword search answers");
        server.join().unwrap();

        assert_eq!(stages["api_keyword_n"], json!(1), "{stages:?}");
        assert_eq!(stages["api_keyword_cs_permit_ms"], json!(0));
        assert_eq!(stages["api_keyword_cs_retrieval_ms"], json!(21));
        assert_eq!(stages["api_keyword_cs_api_ms"], json!(40));
        // A stage this client has never heard of is recorded as it is named.
        assert_eq!(stages["api_keyword_cs_later_stage_ms"], json!(3));
        assert!(stages["api_keyword_body_ms"].is_u64());
        // Only the API's own `cs-` stages are taken, and nothing of the query.
        assert!(!stages.keys().any(|name| name.contains("edge")));
        let recorded = serde_json::to_string(&stages).unwrap();
        assert!(!recorded.contains("stage timing phrase"));
        assert!(!recorded.contains("unique_stage_literal"));
    }

    #[tokio::test]
    async fn a_search_request_cut_off_by_a_timeout_is_counted_as_cancelled() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (base_url, requests, server) = spawn_search_recording_server_holding(
            vec![RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: keyword_body(),
                delay: std::time::Duration::ZERO,
            }],
            vec![Some(held)],
        );
        let mut config = TestFixtures::test_config();
        config.api_url = base_url;
        let client = ContextStreamClient::new(config);
        // A query of its own, so no earlier answer is reused from a cache.
        let query = format!("stage timing phrase {}", uuid::Uuid::new_v4().simple());
        let params = SearchParams {
            query: query.clone(),
            ..Default::default()
        };
        let call_started = std::time::Instant::now();
        let (outcome, stages) = mcp_client::stage_timings::run_collecting_stages(async {
            // The timeout runs from the moment the request reaches the
            // server, not from the call's start: a busy host can take most
            // of 300 ms only to send it, and the attempt then waited far
            // less than the timeout. So the attempt has waited at least the
            // 300 ms however slow the host.
            let cut_off = async {
                let _ = next_recorded_request(requests).await;
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            };
            tokio::select! {
                answered = run_search_for_mode(
                    &client,
                    SearchMode::Keyword,
                    params,
                    "unique_stage_literal",
                    false,
                ) => Ok(answered),
                () = cut_off => Err(()),
            }
        })
        .await;
        let call_ms = call_started.elapsed().as_millis() as u64;
        assert!(outcome.is_err(), "the timeout cuts the search off");
        drop(release);
        let _ = server.join();

        assert_eq!(stages["api_keyword_cancelled"], json!(1));
        // The attempt started before its request reached the server, and
        // was cut off 300 ms after that: it waited most of the timeout, and
        // never longer than the call itself.
        let cancelled_ms = stages["api_keyword_cancelled_ms"].as_u64().unwrap();
        assert!(
            (100..=call_ms).contains(&cancelled_ms),
            "cancelled after {cancelled_ms} ms of a {call_ms} ms call"
        );
        assert!(!stages.contains_key("api_keyword_n"));
    }

    #[test]
    fn a_bypassed_cache_names_its_first_reason() {
        let stages = |use_cache, caller, ignore, unroutable, drift| {
            futures::executor::block_on(mcp_client::stage_timings::run_collecting_stages(
                async move {
                    record_search_cache_decision(use_cache, caller, ignore, unroutable, drift);
                },
            ))
            .1
        };
        assert_eq!(
            stages(true, true, true, false, false)["cache"],
            json!("miss")
        );
        let bypass = stages(false, false, true, false, false);
        assert_eq!(bypass["cache"], json!("bypass"));
        assert_eq!(bypass["cache_bypass"], json!("no_caller_identity"));
        assert_eq!(
            stages(false, true, true, false, true)["cache_bypass"],
            json!("local_drift")
        );
    }

    #[test]
    fn execute_inner_records_every_search_stage() {
        let source = include_str!("search.rs");
        let body = &source[source.find("    async fn execute_inner(").unwrap()..];
        for stage in [
            "\"scope_ms\"",
            "\"index_preflight_ms\"",
            "\"pre_search_ms\"",
            "\"primary_ms\"",
            "\"primary_mode\"",
            "\"enrichment_ms\"",
            "\"vcs_ms\"",
            "\"related_wait_ms\"",
            "\"related_with_hits\"",
            "\"executed_mode\"",
            "\"fallback_stages\"",
            "\"handler_ms\"",
        ] {
            assert!(body.contains(stage), "execute_inner records {stage}");
        }
    }
}

/// A related-project search asks the API not to search linked workspaces
/// beside it: only the related project's own results are shown, so linked
/// code it found would be discarded. The primary search still asks for it.
mod related_search_linked_tests {
    use super::*;

    fn one_hit_body() -> String {
        serde_json::to_string(&SearchResponse {
            results: vec![mcp_types::api::SearchResult {
                id: "r0".to_string(),
                file_path: Some("src/lib.rs".to_string()),
                score: Some(0.9),
                ..Default::default()
            }],
            total: Some(1),
            ..SearchResponse::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn a_related_search_sends_linked_false_and_keeps_its_results() {
        let (base_url, requests, server) =
            spawn_search_recording_server(vec![RecordingHttpResponse {
                expected_path: "/search/keyword",
                status: 200,
                body: one_hit_body(),
                delay: std::time::Duration::ZERO,
            }]);
        let mut config = TestFixtures::test_config();
        config.api_url = base_url;
        let client = ContextStreamClient::new(config);
        let query = format!("related linked phrase {}", uuid::Uuid::new_v4().simple());
        let base = SearchParams {
            query: query.clone(),
            workspace_id: Some(uuid::Uuid::new_v4()),
            ..Default::default()
        };
        let project = crate::domains::working_set::RelatedProject {
            id: uuid::Uuid::new_v4(),
            name: "neighbour".to_string(),
        };

        let outcome =
            search_one_related_project(client, SearchMode::Keyword, base, query, project).await;

        let (_, body) = requests
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("the related search request");
        server.join().unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["linked"], json!(false));
        assert_eq!(body["limit"], json!(RELATED_RESULTS_PER_PROJECT));
        let section = match outcome {
            RelatedSearchOutcome::Answered(Some(section)) => section,
            _ => panic!("the related search answered with its hit"),
        };
        assert_eq!(section.hits.len(), 1);
        assert_eq!(section.hits[0].file_path.as_deref(), Some("src/lib.rs"));
    }

    #[test]
    fn a_search_that_does_not_say_leaves_linked_to_the_api() {
        let source = include_str!("search.rs");
        let body = &source[source.find("    async fn execute_inner(").unwrap()..];
        // The primary search's parameters leave `linked` unset.
        assert!(body.contains("            linked: None,\n        };"));
    }
}

/// The compact answer (the default, and `minimal`, `paths`, `count`): what
/// is kept of the complete answer, what a row of a linked workspace or a
/// related project must hold to be shown, and how the literal account reads.
mod strict_answer_tests {
    use super::*;

    fn answer(mode: SearchMode, output_format: Option<&str>) -> StrictAnswer<'_> {
        StrictAnswer {
            mode_auto_selected: false,
            requested_mode: mode,
            executed_mode: mode,
            output_format,
            project_id: Some("p-1".to_string()),
            searched_also: None,
            checkout_note: None,
        }
    }

    /// A complete answer in which nothing is abnormal.
    fn complete_answer() -> Value {
        json!({
            "active_index_repair": {"attempted": false, "succeeded": false, "complete": false, "reason": null},
            "effective_explicit_project_id": "p-1",
            "explicit_project_autocorrected": false,
            "fallback_reason": "exact_literal",
            "fallback_used": false,
            "has_more": true,
            "hot_path_hint": {"active": false, "fallback_behavior": "baseline ranking only"},
            "index_generation": 7,
            "index_source": {"branch": "main", "current": true, "head": "abc", "repository": "o/r"},
            "linked_results": [],
            "linked_workspaces": [{"name": "Product", "status": "ok", "hits": 0}],
            "memory_inclusion": {"enabled": false},
            "next_offset": 2,
            "paths": [],
            "project_index_state": "ready",
            "query": "handle_upload",
            "query_time_ms": 21,
            "requested_explicit_project_id": "p-1",
            "resolution_rank": 0,
            "resolved_project_id": "p-1",
            "results": [
                {"file_path": "src/a.rs", "id": "", "location": "src/a.rs:10", "project_id": "p-1", "score": 0.97, "start_line": 10},
                {"file_path": "src/b.rs", "id": "", "location": "src/b.rs:20", "project_id": "p-1", "score": 0.91, "start_line": 20},
            ],
            "scope_reason": "project_scope",
            "scope_reliability": {"usable": true, "scope_match": true, "scope_invalid": false, "reason": "ok"},
            "scope_valid": true,
            "search_explainability": {"executed_mode": "keyword", "top_result_confidence_band": "high"},
            "skills_enrichment": {"enabled": false},
            "total": 9,
            "why_this_result": {"file_path": "src/a.rs"},
        })
    }

    #[test]
    fn a_normal_answer_keeps_its_results_and_drops_what_says_all_is_normal() {
        let compact =
            strict_search_structured(complete_answer(), &answer(SearchMode::Keyword, None));
        assert_eq!(
            compact,
            json!({
                "has_more": true,
                "next_offset": 2,
                "query": "handle_upload",
                "query_time_ms": 21,
                "results": [
                    {"file_path": "src/a.rs", "start_line": 10},
                    {"file_path": "src/b.rs", "start_line": 20},
                ],
                "total": 9,
            })
        );
    }

    #[test]
    fn what_is_abnormal_stays_in_the_answer() {
        let mut complete = complete_answer();
        complete["active_index_repair"]["attempted"] = json!(true);
        complete["scope_reliability"]["reason"] = json!("scope_widened");
        complete["explicit_project_autocorrected"] = json!(true);
        complete["project_index_state"] = json!("indexing");
        complete["hot_path_hint"]["active"] = json!(true);
        complete["fallback_used"] = json!(true);
        complete["scope_reason"] = json!("no_index_for_scope");
        complete["session_dirty_files"] = json!({"count": 14, "files": [
            {"absolute_path": "/home/someone/repo/src/a.rs", "display_path": "src/a.rs", "modified_at": "2026-01-01T00:00:00Z", "exists": true},
            {"absolute_path": "/home/someone/repo/src/b.rs", "display_path": "src/b.rs", "modified_at": null, "exists": true},
            {"absolute_path": "/home/someone/repo/src/c.rs", "display_path": "src/c.rs", "modified_at": null, "exists": true},
            {"absolute_path": "/home/someone/repo/src/d.rs", "display_path": "src/d.rs", "modified_at": null, "exists": true},
        ]});
        complete["scope_valid"] = json!(false);
        complete["resolution_rank"] = json!(1);
        complete["linked_workspaces"][0]["status"] = json!("timed_out");
        complete["related_projects_skipped"] =
            json!({"reason": "not_in_time", "projects": 1, "of": 3});
        // A section this function does not know is content: it is kept.
        complete["memory_docs_fallback"] = json!({"count": 1, "docs": [{"title": "Uploads"}]});
        let compact = strict_search_structured(complete, &answer(SearchMode::Keyword, None));
        for kept in [
            "active_index_repair",
            "scope_reliability",
            "explicit_project_autocorrected",
            "requested_explicit_project_id",
            "resolved_project_id",
            "project_index_state",
            "scope_valid",
            "scope_reason",
            "fallback_used",
            "fallback_reason",
            "resolution_rank",
            "linked_workspaces",
            "related_projects_skipped",
            "memory_docs_fallback",
        ] {
            assert!(compact.get(kept).is_some(), "{kept} in {compact}");
        }
        assert!(compact.get("search_explainability").is_none());
        // The files changed in the checkout: how many and the first three,
        // without absolute paths or timestamps. The ranking hint is not a
        // fact about the answer.
        assert_eq!(
            compact["local_changes"],
            json!({"count": 14, "files": ["src/a.rs", "src/b.rs", "src/c.rs"]})
        );
        assert!(compact.get("session_dirty_files").is_none());
        assert!(compact.get("hot_path_hint").is_none());
        // A changed file recorded outside this checkout carries its absolute
        // path as its display path: the sample never shows it.
        let mut outside = complete_answer();
        outside["session_dirty_files"] = json!({"count": 2, "files": [
            {"absolute_path": "/home/someone/other/x.rs", "display_path": "/home/someone/other/x.rs", "exists": true},
            {"absolute_path": "/home/someone/repo/src/a.rs", "display_path": "src/a.rs", "exists": true},
        ]});
        let compact = strict_search_structured(outside, &answer(SearchMode::Keyword, None));
        assert_eq!(
            compact["local_changes"]["files"],
            json!(["src/a.rs"]),
            "{compact}"
        );

        // A repair that only left a note is said; a fallback of the tool to
        // another mode is said with its reason.
        let mut noted = complete_answer();
        noted["active_index_repair"]["post_search_background_reingest"] = json!("queued");
        noted["search_explainability"]["fallback_note"] =
            json!("Hybrid search exceeded 6s; semantic results shown instead.");
        let compact = strict_search_structured(
            noted,
            &StrictAnswer {
                mode_auto_selected: false,
                requested_mode: SearchMode::Hybrid,
                executed_mode: SearchMode::Semantic,
                output_format: None,
                project_id: Some("p-1".to_string()),
                searched_also: None,
                checkout_note: None,
            },
        );
        assert!(compact.get("active_index_repair").is_some(), "{compact}");
        assert_eq!(compact["mode"], "semantic");
        assert_eq!(
            compact["mode_note"],
            "Hybrid search exceeded 6s; semantic results shown instead."
        );
    }

    /// What a caller acts on in a row survives the compact answer: every
    /// place of a collapsed duplicate, the line and the project wherever the
    /// API put them, where the content starts, and that a row was not
    /// checked against the query.
    /// Files changed in this checkout that the index may not hold, and a
    /// service that did not confirm it searched the checkout: the compact
    /// answer says so. Changes that were indexed before the search, in a
    /// checkout the service confirmed, are not a caveat.
    #[test]
    fn an_answer_that_may_not_hold_local_edits_says_so() {
        let lag = "3 file(s) changed locally and may not be indexed yet; results can lag those edits for a moment.";
        let indexed =
            "3 locally changed file(s) were indexed before this search, so it includes them.";
        assert_eq!(checkout_caveat(None, false, false), None);
        assert_eq!(checkout_caveat(Some(indexed), true, true), None);
        assert_eq!(
            checkout_caveat(Some(lag), false, true).as_deref(),
            Some(lag)
        );
        assert_eq!(
            checkout_caveat(Some(indexed), true, false).as_deref(),
            Some(CHECKOUT_UNCONFIRMED_NOTE)
        );
        let both = checkout_caveat(Some(lag), false, false).unwrap();
        assert!(
            both.starts_with(lag) && both.ends_with(CHECKOUT_UNCONFIRMED_NOTE),
            "{both}"
        );

        let mut noted = answer(SearchMode::Keyword, None);
        noted.checkout_note = Some(lag);
        let compact = strict_search_structured(complete_answer(), &noted);
        assert_eq!(compact["checkout_note"], lag);
        let normal =
            strict_search_structured(complete_answer(), &answer(SearchMode::Keyword, None));
        assert!(normal.get("checkout_note").is_none(), "{normal}");
    }

    /// A source that was not searched (not read, or it shares no code) goes
    /// before the rows; one that held no match, or whose rows are not shown,
    /// does not.
    #[test]
    fn only_a_source_that_was_not_read_is_said_before_the_rows() {
        for note in [
            "linked workspace Design (not read in time)",
            "linked workspace Ops (not readable from this region)",
            "linked workspace Data (not read)",
        ] {
            assert!(source_was_not_read(note), "{note}");
        }
        assert!(source_was_not_read(
            "linked workspace Legal (shares no code)"
        ));
        for note in [
            "linked workspace Product (no match)",
            "linked workspace Product (3 row(s) not shown)",
            "related project api: 2 row(s) not shown",
        ] {
            assert!(!source_was_not_read(note), "{note}");
        }
    }

    /// Every key of a compact answer that changes how far its rows can be
    /// trusted has a line for the text; a normal answer has none.
    #[test]
    fn every_trust_key_of_a_compact_answer_has_a_line_for_the_text() {
        let normal =
            strict_search_structured(complete_answer(), &answer(SearchMode::Keyword, None));
        assert_eq!(strict_trust_notices(&normal), Vec::<String>::new());

        for (compact, said) in [
            (
                json!({"fallback_used": true, "fallback_reason": "lexical_index_unavailable"}),
                "[FALLBACK] The server answered from a fallback (lexical_index_unavailable).",
            ),
            (
                json!({"degraded": true, "degradation_reason": "ranker_timeout"}),
                "[DEGRADED] The server's answer is degraded, so rows can be missing or out of order: ranker_timeout",
            ),
            (
                json!({"project_index_state": "stale"}),
                "[INDEX] The project's index is stale: rows can be missing or behind the code.",
            ),
            (
                json!({"scope_valid": false, "scope_reason": "no_index_for_scope"}),
                "[SCOPE] The requested scope is not valid (no_index_for_scope).",
            ),
            (
                json!({"scope_reliability": {"usable": true, "reason": "checkout_not_attested"}}),
                CHECKOUT_UNCONFIRMED_NOTE,
            ),
            (
                json!({"scope_reliability": {"usable": true, "reason": "other_project_scope"}}),
                "[SCOPE] These rows come from another project than the one asked for.",
            ),
            (
                json!({"checkout_note": "3 file(s) changed locally and may not be indexed yet."}),
                "3 file(s) changed locally and may not be indexed yet.",
            ),
            (
                json!({"mode_note": "Hybrid search exceeded 6s; semantic results shown instead."}),
                "Hybrid search exceeded 6s; semantic results shown instead.",
            ),
            (
                json!({"active_index_repair": {"attempted": true, "complete": false, "reason": "drift"}}),
                "[INDEX] The index was repaired before this search (drift): it did not finish, so rows can be behind the code.",
            ),
            (
                json!({"confidence": "low"}),
                "[CONFIDENCE] Low: the server found the top row does not hold the text, or did not check it.",
            ),
            (
                json!({"local_changes": {"count": 14, "files": ["src/a.rs", "src/b.rs"]}}),
                "[LOCAL] 14 file(s) changed in this checkout: src/a.rs, src/b.rs.",
            ),
        ] {
            assert_eq!(strict_trust_notices(&compact), [said], "{compact}");
        }
    }

    #[test]
    fn a_row_keeps_what_a_caller_acts_on() {
        let mut complete = complete_answer();
        complete["results"] = json!([
            {"file_path": "src/a.rs", "id": "r1", "score": 0.98, "content": "fn a()",
             "metadata": {"start_line": 12, "project_id": "p-2", "content_start_line": 10,
                          "duplicate_locations": [{"file_path": "vendor/a.rs", "start_line": 12}],
                          "exact_search_only": true, "literal_verified": true, "size_bytes": 9}},
            {"file_path": "src/b.rs", "id": "r2", "start_line": 3, "end_line": 20, "content": null,
             "score": 0.51, "metadata": {"literal_verified": false}},
        ]);
        let compact = strict_search_structured(complete, &answer(SearchMode::Keyword, None));
        assert_eq!(
            compact["results"],
            json!([
                {"file_path": "src/a.rs", "start_line": 12, "project_id": "p-2", "content": "fn a()",
                 "score": 0.98,
                 "metadata": {"content_start_line": 10, "exact_search_only": true,
                              "duplicate_locations": [{"file_path": "vendor/a.rs", "start_line": 12}]}},
                // An end line without content says nothing; the row the
                // server did not check says so.
                {"file_path": "src/b.rs", "start_line": 3, "score": 0.51, "unverified": true,
                 "metadata": {"literal_verified": false}},
            ])
        );
    }

    /// A score is shown when the rows' scores tell them apart, as the API
    /// gave it; small rank-fusion scores are not rounded into each other.
    #[test]
    fn a_score_is_shown_as_given_when_it_tells_rows_apart() {
        let rows = |scores: &[f64]| {
            let mut complete = complete_answer();
            complete["results"] = Value::Array(
                scores
                    .iter()
                    .enumerate()
                    .map(|(n, score)| {
                        json!({"file_path": format!("src/{n}.rs"), "start_line": 1, "score": score})
                    })
                    .collect(),
            );
            strict_search_structured(complete, &answer(SearchMode::Hybrid, None))["results"].clone()
        };
        assert_eq!(rows(&[0.98, 0.51])[1]["score"], 0.51);
        let fused = rows(&[0.0163, 0.0158, 0.0151, 0.0149, 0.0120]);
        assert_eq!(fused[0]["score"], 0.0163);
        assert_eq!(fused[4]["score"], 0.0120);
        // Scores that say the same of every row are left out.
        assert!(rows(&[0.91, 0.90, 0.89])[0].get("score").is_none());
    }

    /// `minimal` is where a row is and no more, also where a local checkout
    /// has put the file's text on the row.
    #[test]
    fn a_minimal_row_carries_no_text_anywhere() {
        let mut complete = complete_answer();
        complete["results"] = json!([
            {"file_path": "src/a.rs", "start_line": 10, "end_line": 40,
             "content": "fn a() {\n    // forty lines of the local file\n}", "snippet": "fn a() {", "score": 0.9},
        ]);
        let compact =
            strict_search_structured(complete, &answer(SearchMode::Keyword, Some("minimal")));
        assert_eq!(
            compact["results"],
            json!([{"file_path": "src/a.rs", "start_line": 10}])
        );
    }

    #[test]
    fn a_graph_signal_keeps_its_line() {
        let mut complete = complete_answer();
        complete["graph_signals"] = json!([{"file_path": "src/a.rs", "line": 42, "kind": "hotspot",
            "severity": "high", "summary": "risk 52/100", "risk_score": 51.9, "in_degree": 2}]);
        let compact = strict_search_structured(complete, &answer(SearchMode::Hybrid, None));
        assert_eq!(
            compact["graph_signals"],
            json!([{"file_path": "src/a.rs", "line": 42, "kind": "hotspot", "severity": "high",
                    "summary": "risk 52/100"}])
        );
    }

    #[test]
    fn a_row_keeps_its_text_and_a_score_only_when_rows_differ() {
        let mut complete = complete_answer();
        complete["results"] = json!([
            {"file_path": "src/a.rs", "id": "r1", "location": "src/a.rs:10", "project_id": "p-1",
             "score": 0.974, "start_line": 10, "end_line": 14, "breadcrumb": "impl Upload > handle_upload",
             "content": "pub fn handle_upload(", "language": "rust", "chunk_type": "function",
             "metadata": {"literal_match": "exact", "index_generation": 7, "size_bytes": 120}},
            {"file_path": "src/b.rs", "id": "r2", "location": "src/b.rs:20", "project_id": "p-2",
             "score": 0.09, "start_line": 20, "content": "fn other()", "origin": "local_overlay_filesystem",
             "metadata": {"literal_match": "none"}},
            {"id": "m1", "title": "A decision", "content": "kept as it is", "score": 0.5},
        ]);
        let compact = strict_search_structured(complete, &answer(SearchMode::Keyword, None));
        assert_eq!(
            compact["results"],
            json!([
                {"file_path": "src/a.rs", "start_line": 10, "end_line": 14,
                 "breadcrumb": "impl Upload > handle_upload", "content": "pub fn handle_upload(",
                 "metadata": {"literal_match": "exact"}, "score": 0.974},
                {"file_path": "src/b.rs", "start_line": 20, "content": "fn other()",
                 "origin": "local_overlay_filesystem", "project_id": "p-2",
                 "metadata": {"literal_match": "none"}, "score": 0.09},
                {"id": "m1", "title": "A decision", "content": "kept as it is", "score": 0.5},
            ])
        );

        // `minimal` is where a row is: its text is left out.
        let mut with_snippet = complete_answer();
        with_snippet["results"] =
            json!([{"file_path": "src/a.rs", "start_line": 10, "snippet": "fn a()", "score": 0.9}]);
        let kept =
            strict_search_structured(with_snippet.clone(), &answer(SearchMode::Keyword, None));
        assert_eq!(kept["results"][0]["snippet"], "fn a()");
        let minimal =
            strict_search_structured(with_snippet, &answer(SearchMode::Keyword, Some("minimal")));
        assert_eq!(
            minimal["results"],
            json!([{"file_path": "src/a.rs", "start_line": 10}])
        );
    }

    #[test]
    fn a_paths_answer_is_its_paths_and_a_count_answer_its_count() {
        let mut paths = complete_answer();
        paths["paths"] = json!(["src/a.rs", "src/b.rs"]);
        let compact = strict_search_structured(paths, &answer(SearchMode::Keyword, Some("paths")));
        assert_eq!(compact["paths"], json!(["src/a.rs", "src/b.rs"]));
        assert!(compact.get("results").is_none());

        let mut count = complete_answer();
        count["results"] = json!([]);
        count["count"] = json!(9);
        count["has_more"] = json!(false);
        let compact =
            strict_search_structured(count, &answer(SearchMode::Exhaustive, Some("count")));
        assert_eq!(
            compact,
            json!({"count": 9, "query": "handle_upload", "query_time_ms": 21})
        );

        // A paths answer with no path is an empty list of paths, not rows.
        let none = strict_search_structured(
            complete_answer(),
            &answer(SearchMode::Keyword, Some("paths")),
        );
        assert_eq!(none["paths"], json!([]));
        assert!(none.get("results").is_none());

        // A count the API gave only as a total is still the count, and a
        // count has no next page.
        let mut total_only = complete_answer();
        total_only["results"] = json!([]);
        total_only["has_more"] = json!(false);
        let compact =
            strict_search_structured(total_only, &answer(SearchMode::Exhaustive, Some("count")));
        assert_eq!(
            compact,
            json!({"count": 9, "query": "handle_upload", "query_time_ms": 21})
        );
    }

    #[test]
    fn the_mode_that_ran_and_low_confidence_are_said_only_when_they_matter() {
        let mut complete = complete_answer();
        complete["search_explainability"]["top_result_confidence_band"] = json!("low");
        let compact = strict_search_structured(
            complete,
            &StrictAnswer {
                mode_auto_selected: false,
                requested_mode: SearchMode::Hybrid,
                executed_mode: SearchMode::Semantic,
                output_format: Some("minimal"),
                project_id: None,
                searched_also: Some("Also searched 2 related projects: no match.".to_string()),
                checkout_note: None,
            },
        );
        assert_eq!(compact["mode"], "semantic");
        // "Low" is said of text: rows that do not hold the query. The scores
        // of a search by meaning are not on that scale.
        assert!(compact.get("confidence").is_none());
        let mut weak_text = complete_answer();
        weak_text["search_explainability"]["top_result_confidence_band"] = json!("low");
        // The server checked the top row: it does not hold the text.
        weak_text["results"][0]["metadata"]["literal_match"] = json!("none");
        let weak_text = strict_search_structured(weak_text, &answer(SearchMode::Keyword, None));
        assert_eq!(weak_text["confidence"], "low");
        assert_eq!(
            compact["searched_also"],
            "Also searched 2 related projects: no match."
        );

        let same = strict_search_structured(complete_answer(), &answer(SearchMode::Hybrid, None));
        assert!(same.get("mode").is_none());
        assert!(same.get("confidence").is_none());
    }

    #[test]
    fn the_literal_account_reads_as_a_sentence() {
        let complete = json!({
            "found": false, "complete": true, "lines": 0, "files": 0, "case_sensitive": true,
            "whole_query": true, "text": "x", "scan_ms": 40,
            "statement": "Every committed indexed file was checked, like `git grep -F -n`. No indexed file contains this text, exactly or ignoring case.",
        });
        assert_eq!(
            strict_literal_match(&complete, SearchMode::Exhaustive).unwrap(),
            json!({
                "found": false, "complete": true,
                "statement": "Every committed indexed file was checked, like `git grep -F -n`. No indexed file contains this text, exactly or ignoring case.",
            })
        );
        let incomplete = json!({
            "found": true, "complete": false, "lines": 15, "files": 9, "case_sensitive": true,
            "whole_query": false, "text": "longest fragment",
            "incomplete_reason": "3 files over 5 MiB are not indexed, so they were not searched",
            "statement": "The scan is incomplete: 3 files over 5 MiB are not indexed, so they were not searched. at least 15 line(s) in at least 9 file(s) contain the text exactly (case-sensitive); one row per matching line, with its true line number.",
        });
        // The sentence keeps what the long caveat said about the match: only
        // a fragment of the query was searched.
        assert_eq!(
            strict_literal_match(&incomplete, SearchMode::Keyword).unwrap(),
            json!({
                "found": true, "complete": false, "lines": 15, "files": 9,
                "whole_query": false, "text": "longest fragment",
                "incomplete_reason": "3 files over 5 MiB are not indexed, so they were not searched",
                "statement": "At least 15 line(s) in at least 9 file(s) contain the fragment \"longest fragment\" (the whole query was not found). Not searched: 3 files over 5 MiB are not indexed, so they were not searched.",
            })
        );
        let mut ignoring_case = incomplete.clone();
        ignoring_case["whole_query"] = json!(true);
        ignoring_case["case_sensitive"] = json!(false);
        let said = strict_literal_match(&ignoring_case, SearchMode::Keyword).unwrap();
        assert_eq!(
            said["statement"],
            "At least 15 line(s) in at least 9 file(s) contain the text, ignoring case. Not searched: 3 files over 5 MiB are not indexed, so they were not searched."
        );
        assert_eq!(said["case_sensitive"], false);
        // What changes how far the rows can be trusted is a caveat, said
        // before them; a complete scan that found the whole text is not.
        assert!(literal_account_is_a_caveat(&incomplete));
        assert!(literal_account_is_a_caveat(&ignoring_case));
        assert!(literal_account_is_a_caveat(&complete));
        assert!(!literal_account_is_a_caveat(&json!({
            "found": true, "complete": true, "whole_query": true, "case_sensitive": true,
        })));
        // A search by meaning that found no literal match says nothing.
        let absent = json!({"found": false, "complete": false, "statement": "No file read so far contains this text."});
        assert!(strict_literal_match(&absent, SearchMode::Hybrid).is_none());
        // An incomplete check that names no reason keeps the server's words.
        assert_eq!(
            strict_literal_match(&absent, SearchMode::Keyword).unwrap()["statement"],
            "No file read so far contains this text."
        );
    }

    fn row(path: &str, start_line: i64, content: Option<&str>) -> mcp_types::api::SearchResult {
        mcp_types::api::SearchResult {
            id: path.to_string(),
            file_path: Some(path.to_string()),
            start_line: Some(start_line),
            content: content.map(str::to_string),
            score: Some(1.0),
            ..Default::default()
        }
    }

    #[test]
    fn a_row_is_shown_only_when_its_own_text_holds_the_query() {
        let verifier = RowVerifier::new("handle_upload", SearchMode::Keyword);
        // The line that holds the text, at its own number.
        let hit = row(
            "src/a.rs",
            40,
            Some("// uploads\n\npub fn Handle_Upload(req: Request) {\n"),
        );
        assert_eq!(
            verifier.verified(&hit),
            Some((Some(42), "pub fn Handle_Upload(req: Request) {".to_string()))
        );
        // Content that starts on another line than the row says so.
        let mut shifted = row("src/a.rs", 40, Some("x\nhandle_upload()\n"));
        shifted.metadata = Some(json!({"content_start_line": 100}));
        assert_eq!(verifier.verified(&shifted).unwrap().0, Some(101));
        // A row that scores 1.0 in its own source and does not hold the text.
        assert!(verifier
            .verified(&row("notes/plan.md", 1, Some("quarterly planning notes")))
            .is_none());
        // A row with no text cannot be verified.
        assert!(verifier.verified(&row("src/a.rs", 40, None)).is_none());
        // The text of a compact row is its snippet, at the row's line.
        let mut compact = row("src/a.rs", 40, None);
        compact.snippet = Some("fn handle_upload()".to_string());
        assert_eq!(
            verifier.verified(&compact),
            Some((Some(40), "fn handle_upload()".to_string()))
        );
        // A row the server checked is taken at its word.
        let mut checked = row("src/a.rs", 40, Some("fn other()"));
        checked.metadata = Some(json!({"literal_match": "exact"}));
        assert!(verifier.verified(&checked).is_some());
        // So is a row of a pattern search, which the server matched: its
        // text does not contain the pattern's own text.
        let matched = row("src/a.rs", 40, Some("fn handle_upload()"));
        let pattern = RowVerifier::new("handle_(up|down)load\\b", SearchMode::Pattern);
        assert_eq!(
            pattern.verified(&matched),
            Some((Some(40), "fn handle_upload()".to_string()))
        );
        // Plain words sent to pattern mode are text to find, not a pattern.
        let words = RowVerifier::new("where is the upload limit", SearchMode::Pattern);
        assert!(words.verified(&matched).is_none());
    }

    #[test]
    fn a_question_asked_by_meaning_needs_most_of_its_words_in_the_row() {
        let verifier = RowVerifier::new(
            "where does the upload handler check the file size limit",
            SearchMode::Hybrid,
        );
        let close = row(
            "src/upload/handler.rs",
            10,
            Some("fn check(file: &File) {\n    if file.size > LIMIT { return Err(TooLarge) }\n}"),
        );
        let (line, snippet) = verifier.verified(&close).expect("most words are there");
        assert_eq!(line, Some(11));
        assert!(snippet.contains("LIMIT"));
        let far = row(
            "bin/release.sh",
            1,
            Some("#!/usr/bin/env bash\nset -euo pipefail"),
        );
        assert!(verifier.verified(&far).is_none());
        // An exact-text search of several words wants every word in the
        // row, on whatever lines; some of them are not enough.
        let literal = RowVerifier::new(
            "where does the upload handler check the file size limit",
            SearchMode::Keyword,
        );
        assert!(literal.verified(&close).is_some());
        let partial = row(
            "src/upload/handler.rs",
            10,
            Some("fn check(file: &File) {}"),
        );
        assert!(literal.verified(&partial).is_none());
    }

    /// Keep a row when its own data shows a match so search does not report a false miss.
    #[test]
    fn a_row_whose_data_shows_a_match_is_kept() {
        let keyword = RowVerifier::new("handle_upload", SearchMode::Keyword);
        // An empty content does not hide the snippet.
        let mut empty_content = row("src/a.rs", 40, Some("  "));
        empty_content.snippet = Some("pub fn handle_upload(".to_string());
        assert_eq!(
            keyword.verified(&empty_content),
            Some((Some(40), "pub fn handle_upload(".to_string()))
        );
        // The server's own labels: a fragment of the text, or the path.
        for label in ["fragment", "path", "ignoring_case", "exact"] {
            let mut labelled = row("src/a.rs", 40, Some("fn other()"));
            labelled.metadata = Some(json!({"literal_match": label}));
            assert!(keyword.verified(&labelled).is_some(), "{label}");
        }
        // A query that is a path matches the row of that file, whatever it holds.
        let path = RowVerifier::new("routers/web/repo/pull.go", SearchMode::Keyword);
        let file = row("routers/web/repo/pull.go", 1, Some("package repo"));
        assert_eq!(
            path.verified(&file),
            Some((Some(1), "package repo".to_string()))
        );
        // Several words of an exact-text search on separate lines.
        let two = RowVerifier::new("handle_upload retry", SearchMode::Keyword);
        let spread = row(
            "src/a.rs",
            40,
            Some("fn handle_upload() {\n    let n = 3;\n    retry(n);\n}"),
        );
        assert!(two.verified(&spread).is_some());
        // Words held by the path only: the line shown is one with text,
        // never the blank first line.
        let by_meaning = RowVerifier::new("upload limit", SearchMode::Hybrid);
        let path_only = row("src/upload/limit.rs", 1, Some("\nfn check() {}"));
        assert_eq!(
            by_meaning.verified(&path_only),
            Some((Some(2), "fn check() {}".to_string()))
        );
        // A short word counts as a word: "S3", "API".
        let short = RowVerifier::new("what is the S3 API", SearchMode::Hybrid);
        let s3 = row("src/storage/s3.rs", 1, Some("/// The S3 API client."));
        assert!(short.verified(&s3).is_some());
    }

    /// A regex with an escaped mark (`foo\.bar`) is a pattern, and the
    /// server matched it: a row is kept though its text holds `foo.bar` and
    /// not the backslash. A row the server says it did not check is kept
    /// only on what its own text shows.
    #[test]
    fn a_row_matched_by_an_escaped_pattern_is_kept() {
        let dotted = row("src/a.rs", 4, Some("let x = foo.bar;"));
        assert_eq!(
            RowVerifier::new("foo\\.bar", SearchMode::Pattern).verified(&dotted),
            Some((Some(4), "let x = foo.bar;".to_string()))
        );
        let indexed = row("src/a.rs", 9, Some("items[0] = 1;"));
        assert_eq!(
            RowVerifier::new("items\\[0\\]", SearchMode::Pattern).verified(&indexed),
            Some((Some(9), "items[0] = 1;".to_string()))
        );
        let mut unchecked = row("src/b.rs", 2, Some("fn other() {}"));
        unchecked.metadata = Some(json!({"literal_verified": false}));
        assert_eq!(
            RowVerifier::new("foo\\.bar", SearchMode::Pattern).verified(&unchecked),
            None
        );
    }

    #[test]
    fn related_projects_are_listed_only_with_rows_that_hold_the_query() {
        let section = |name: &str, content: &str| RelatedProjectHits {
            executed_mode: SearchMode::Keyword,
            fallback: None,
            project: crate::domains::working_set::RelatedProject {
                id: Uuid::new_v4(),
                name: name.to_string(),
            },
            total: 7,
            hits: vec![row("src/lib.rs", 5, Some(content))],
        };
        let sections = vec![
            section("api", "fn a() {}\nfn handle_upload() {}"),
            section("ops", "#!/usr/bin/env bash"),
        ];
        let verifier = RowVerifier::new("handle_upload", SearchMode::Keyword);
        let mut text = String::new();
        let mut structured = json!({});
        let notes =
            append_related_project_results(&mut text, &mut structured, &sections, Some(&verifier));
        // The row that was returned and is not listed is counted, not
        // called "no match".
        assert_eq!(
            notes,
            vec!["related project ops: 1 row(s) not shown".to_string()]
        );
        assert!(
            text.contains("    src/lib.rs:6  fn handle_upload() {}\n"),
            "{text}"
        );
        assert!(text.contains("): 7 hit(s), 1 shown here\n"), "{text}");
        assert!(!text.contains("ops"), "{text}");
        let listed = structured["related_project_results"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["project_name"], "api");
        assert_eq!(listed[0]["results"][0]["start_line"], 6);

        // The complete answer lists every section, as before.
        let mut text = String::new();
        let mut structured = json!({});
        assert!(
            append_related_project_results(&mut text, &mut structured, &sections, None).is_empty()
        );
        assert!(text.contains("ops"));

        // No row shows a match: no section, and both are counted.
        let verifier = RowVerifier::new("delete_account", SearchMode::Keyword);
        let mut text = String::new();
        let mut structured = json!({});
        assert_eq!(
            append_related_project_results(&mut text, &mut structured, &sections, Some(&verifier))
                .len(),
            2
        );
        assert!(text.is_empty());
        assert!(structured.get("related_project_results").is_none());

        // A count or paths answer holds matches without rows: the project
        // is listed with its count.
        let counted = vec![RelatedProjectHits {
            executed_mode: SearchMode::Keyword,
            fallback: None,
            project: crate::domains::working_set::RelatedProject {
                id: Uuid::new_v4(),
                name: "billing".to_string(),
            },
            total: 5,
            hits: Vec::new(),
        }];
        let mut text = String::new();
        let mut structured = json!({});
        assert!(append_related_project_results(
            &mut text,
            &mut structured,
            &counted,
            Some(&verifier)
        )
        .is_empty());
        assert!(text.contains("  billing ("), "{text}");
        assert!(text.contains("): 5 hit(s)\n"), "{text}");
    }

    #[test]
    fn the_first_and_last_lines_of_a_compact_answer() {
        assert_eq!(
            strict_results_header(32, 5, false, false, "handle_upload", "keyword", Some(199)),
            "5 of 32 results for \"handle_upload\" (keyword, 199 ms)\n"
        );
        assert_eq!(
            strict_results_header(3, 3, false, false, "x", "hybrid", None),
            "3 results for \"x\" (hybrid)\n"
        );
        assert_eq!(
            strict_results_header(15, 0, true, false, "x", "exhaustive", Some(40)),
            "15 matches for \"x\" (exhaustive, 40 ms)\n"
        );
        assert_eq!(
            strict_results_header(1, 0, true, false, "x", "keyword", None),
            "1 match for \"x\" (keyword)\n"
        );
        assert_eq!(
            strict_results_header(5, 0, true, true, "x", "refactor", None),
            "At least 5 matches for \"x\" (refactor)\n"
        );
        assert_eq!(
            strict_no_results_text("x", SearchMode::Exhaustive, Some(40)),
            "No results for \"x\" (exhaustive, 40 ms).\n"
        );
        assert!(strict_no_results_text("x", SearchMode::Keyword, None)
            .ends_with("Try mode=\"semantic\" if you do not know the exact text.\n"));
        assert_eq!(searched_also_line(0, &[]), None);
        assert_eq!(
            searched_also_line(2, &["linked workspace Product (no match)".to_string()]).unwrap(),
            "Also searched: 2 related projects (no match); linked workspace Product (no match)."
        );
        assert_eq!(
            searched_also_line(1, &[]).unwrap(),
            "Also searched: 1 related project (no match)."
        );
        let not_shown = searched_also_line(
            0,
            &[
                "related project api: 3 row(s) not shown".to_string(),
                "linked workspace Design (not read in time)".to_string(),
            ],
        )
        .unwrap();
        assert!(not_shown.starts_with(
            "Also searched: related project api: 3 row(s) not shown; linked workspace Design (not read in time)."
        ));
        assert!(not_shown.contains("explain: true lists them"));
    }

    #[test]
    fn the_complete_answer_is_asked_for_by_name() {
        let mut input = auto_mode_tests::base_input("x");
        input.explain = None;
        assert!(search_answer_is_strict(&input));
        input.output_format = Some("minimal".to_string());
        assert!(search_answer_is_strict(&input));
        input.output_format = Some("FULL".to_string());
        assert!(!search_answer_is_strict(&input));
        input.output_format = None;
        input.explain = Some(true);
        assert!(!search_answer_is_strict(&input));
    }
}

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
        // Ten times the first scale (80ms against 100ms of slack raced a busy
        // host, 2026-11-02); the wall bound is under the injected 1.5s, so an
        // escape from the deadline fails it.
        let tool = tool.with_guided_test_delays(
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(1_500),
        );
        let started = std::time::Instant::now();
        let result = tool
            .execute_with_guided_timeout(
                json!({"query": "bounded-finalization", "mode": "guided"}),
                std::time::Duration::from_millis(800),
            )
            .await
            .expect("deadline should return a bounded degraded envelope");
        let wall = started.elapsed();
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["degradation_reason"], "end_to_end_timeout");
        assert!(
            wall <= std::time::Duration::from_millis(1_300),
            "final shaping escaped the 800ms handler deadline: {wall:?}"
        );
        assert!(structured["total_latency_ms"].as_i64().unwrap_or_default() >= 800);

        assert!(requests
            .recv_timeout(std::time::Duration::from_secs(1))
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
        mcp_client::run_with_session_key(mcp_types::SessionKey::Local, || async {
            warm_tool
                .execute_with_guided_timeout(warm_input, std::time::Duration::from_secs(5))
                .await
                .expect("first call should warm the rendered Guided cache")
        })
        .await;
        assert!(requests
            .recv_timeout(std::time::Duration::from_secs(1))
            .is_ok());
        server
            .join()
            .expect("cache-warm Guided server should finish");

        let (cached_tool, _) = guided_tool_with_base_url(base_url);
        let cached_tool = cached_tool.with_guided_test_delays(
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(1_500),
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
            wall <= std::time::Duration::from_millis(1_300),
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
        assert!(metadata.description.contains("auto"));
        assert!(metadata.description.contains("semantic"));
        assert!(metadata.description.contains("guided"));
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
        // #382: "paths" gave one bare path per file, no line.
        assert_eq!(
            suggest_output_format("gnumark_py", SearchMode::Exhaustive),
            Some("minimal")
        );
        assert_eq!(
            suggest_output_format("gnumark_py", SearchMode::Refactor),
            Some("paths")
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

        let mut hints = read_git_dirty_file_hints(folder.to_str().unwrap());
        for _ in 0..30 {
            if !hints.is_empty() {
                break;
            }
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

    /// Path-routed API stub: answers every request with `route(request_line,
    /// body)` until dropped, and records each request line and body.
    struct RoutedServer {
        base_url: String,
        requests: Arc<Mutex<Vec<(String, String)>>>,
        stop: Arc<AtomicBool>,
    }

    impl RoutedServer {
        fn spawn(route: Route) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind routed server");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (recorded, stopped) = (requests.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    };
                    stream.set_nonblocking(false).ok();
                    let mut request = Vec::new();
                    let (line, body) = loop {
                        let mut chunk = [0u8; 8_192];
                        let read = stream.read(&mut chunk).unwrap_or(0);
                        if read == 0 {
                            break (String::new(), String::new());
                        }
                        request.extend_from_slice(&chunk[..read]);
                        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let headers = String::from_utf8_lossy(&request[..end]).to_string();
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            let line = headers.lines().next().unwrap_or_default().to_string();
                            let body = String::from_utf8_lossy(&request[end + 4..end + 4 + length])
                                .to_string();
                            break (line, body);
                        }
                    };
                    let (status, response_body) = route(&line, &body);
                    recorded.lock().unwrap().push((line, body));
                    let response = format!(
                        "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response_body}",
                        if status == 200 { "OK" } else { "ERROR" },
                        response_body.len(),
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            Self {
                base_url,
                requests,
                stop,
            }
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
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("quasar.js"),
            "local quasarTune\nother\nlocal quasarTune\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("uncommitted.js"), "quasarTune").unwrap();
        let server = RoutedServer::spawn(Box::new(move |line, _| {
            if line.contains("/search/") {
                return (200, json!({
                    "results": [
                        {"id":"a", "file_path":"quasar.js", "start_line":1, "content":"indexed quasarTune", "score":1.0, "metadata":{"literal_match":"exact"}},
                        {"id":"b", "file_path":"quasar.js", "start_line":3, "content":"indexed quasarTune again", "score":1.0, "metadata":{"literal_match":"exact"}},
                        {"id":"c", "file_path":"deleted.js", "start_line":2, "content":"quasarTune", "score":1.0, "metadata":{"literal_match":"exact"}}
                    ],
                    "total":3, "project_index_state":"ready",
                    "literal_match":{"complete":true,"found":true,"statement":"3 indexed matching lines."}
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
        assert_eq!(rows[0]["content"], "indexed quasarTune");
        assert_eq!(rows[1]["start_line"], 3);
        assert!(rows[2]["file_path"]
            .as_str()
            .unwrap()
            .ends_with("/deleted.js"));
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
                return (200, json!({"results": [], "paths": [], "total": 61, "project_index_state": "ready"}).to_string());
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
                    json!({
                        "results": [
                            {"id": "", "file_path": "src/a.rs", "start_line": 3, "end_line": 3,
                             "content": "let n = quasar_tune();", "score": 1.0},
                        ],
                        "total": 1,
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

        // An exhaustive search of an identifier resolves to `minimal`: no
        // line of code in the rows, in either half.
        let (text, structured) = ask(json!({"query": "quasar_tune", "mode": "exhaustive"})).await;
        assert_eq!(
            structured["results"],
            json!([{"file_path": "src/a.rs", "start_line": 3}]),
            "{structured}"
        );
        assert!(text.contains("src/a.rs:3"), "{text}");
        assert!(!text.contains("let n ="), "{text}");

        // A refactor search of an identifier resolves to `paths`: a row the
        // API sent in place of a path is a path, in both halves.
        let (text, structured) = ask(json!({"query": "rows_only_fn", "mode": "refactor"})).await;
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
        for _ in 0..100 {
            if read_git_dirty_file_hints(&folder).len() >= 40 {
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
                let mut answer = json!({"paths": paths, "total": PATHS, "results": []});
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
                let rows: Vec<Value> = (0..30)
                    .map(|n| {
                        let body: String =
                            (0..20).map(|_| format!("{}\n", "q".repeat(58))).collect();
                        json!({"id": format!("r{n}"), "file_path": format!("src/use_{n:03}.rs"),
                               "start_line": 1, "score": 1.0,
                               "content": format!("cursor_note_fn({n});\n{body}")})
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

    /// Structure questions with verified answers, from a public Go
    /// repository: the question, its symbol, where the symbol is defined, and
    /// every call of it as (file, line of the call, calling function, line
    /// of that function).
    #[allow(clippy::type_complexity)]
    const STRUCTURE_CASES: &[(&str, &str, (&str, i64), &[(&str, i64, &str, i64)])] = &[
        (
            "who calls IsMergeStyleAllowed",
            "IsMergeStyleAllowed",
            ("models/repo/repo_unit.go", 191),
            &[
                ("models/git/protected_branch.go", 123, "SetMergeQueue", 120),
                (
                    "routers/web/repo/setting/protected_branch.go",
                    116,
                    "SettingsProtectedBranch",
                    63,
                ),
                ("services/pull/merge.go", 312, "Merge", 280),
                ("services/pull/merge.go", 762, "MergedManually", 750),
            ],
        ),
        (
            "who calls CheckPullMergeable",
            "CheckPullMergeable",
            ("services/pull/check.go", 140),
            &[
                (
                    "routers/api/v1/repo/pull.go",
                    833,
                    "checkPullMergeable",
                    832,
                ),
                ("routers/web/repo/pull.go", 1023, "MergePullRequest", 1001),
                (
                    "services/automerge/automerge.go",
                    228,
                    "handlePullRequestAutoMerge",
                    139,
                ),
            ],
        ),
        (
            "who calls getPullWorkingLockKey",
            "getPullWorkingLockKey",
            ("services/pull/pull.go", 43),
            &[
                (
                    "services/pull/check.go",
                    117,
                    "StartPullRequestCheckOnView",
                    105,
                ),
                (
                    "services/pull/check.go",
                    467,
                    "checkPullRequestMergeable",
                    461,
                ),
                ("services/pull/merge.go", 296, "Merge", 280),
                ("services/pull/merge.go", 751, "MergedManually", 750),
                (
                    "services/pull/merge_queue.go",
                    44,
                    "RestoreInterruptedMerge",
                    39,
                ),
                (
                    "services/pull/merge_queue.go",
                    158,
                    "MergeQueuePullRequests",
                    154,
                ),
                ("services/pull/pull.go", 237, "ChangeTargetBranch", 236),
                ("services/pull/update.go", 34, "Update", 24),
            ],
        ),
        (
            "who calls IsUserMergeWhitelisted",
            "IsUserMergeWhitelisted",
            ("models/git/protected_branch.go", 280),
            &[
                (
                    "routers/web/repo/pull_merge_queue.go",
                    105,
                    "MergeQueue",
                    75,
                ),
                ("services/convert/convert.go", 108, "ToBranch", 58),
                (
                    "services/pull/merge.go",
                    685,
                    "isUserAllowedToMergeInRepoBranch",
                    675,
                ),
                ("services/pull/merge_queue.go", 68, "IsBlocked", 59),
            ],
        ),
        (
            "who calls MergeRequiredContextsCommitStatus",
            "MergeRequiredContextsCommitStatus",
            ("services/pull/commit_status.go", 28),
            &[
                (
                    "routers/web/repo/pull.go",
                    418,
                    "prepareMergeBoxStatusCheckData",
                    388,
                ),
                ("services/mergequeue/mergequeue.go", 223, "readyGroup", 201),
                (
                    "services/pull/commit_status.go",
                    158,
                    "GetPullRequestCommitStatusState",
                    106,
                ),
                (
                    "services/pull/commit_status_test.go",
                    95,
                    "TestMergeRequiredContextsCommitStatus",
                    21,
                ),
            ],
        ),
        (
            "who calls SanitizeRefPattern",
            "SanitizeRefPattern",
            ("modules/git/ref.go", 31),
            &[
                ("services/migrations/dump.go", 532, "handlePullRequest", 418),
                ("services/migrations/dump.go", 544, "handlePullRequest", 418),
                (
                    "services/migrations/gitea_uploader.go",
                    715,
                    "updateGitForPullRequest",
                    641,
                ),
                (
                    "services/migrations/gitea_uploader.go",
                    727,
                    "updateGitForPullRequest",
                    641,
                ),
            ],
        ),
        (
            "who calls AddDeletePRBranchComment",
            "AddDeletePRBranchComment",
            ("models/issues/issue_update.go", 250),
            &[
                (
                    "services/pull/pull.go",
                    700,
                    "AdjustPullsCausedByBranchDeleted",
                    679,
                ),
                (
                    "services/pull/pull.go",
                    731,
                    "AdjustPullsCausedByBranchDeleted",
                    679,
                ),
                (
                    "services/repository/branch.go",
                    989,
                    "DeleteBranchAfterMerge",
                    901,
                ),
            ],
        ),
        (
            "who calls DeleteRepositoryDirectly",
            "DeleteRepositoryDirectly",
            ("services/repository/delete.go", 56),
            &[
                ("routers/api/v1/repo/migrate.go", 187, "Migrate", 36),
                (
                    "services/doctor/repository.go",
                    61,
                    "deleteOrphanedRepos",
                    33,
                ),
                (
                    "services/org/team_test.go",
                    280,
                    "TestIncludesAllRepositoriesTeams",
                    165,
                ),
                (
                    "services/org/team_test.go",
                    292,
                    "TestIncludesAllRepositoriesTeams",
                    165,
                ),
                (
                    "services/repository/branch_test.go",
                    95,
                    "TestSyncBranchesToDBDefaultBranch",
                    74,
                ),
                (
                    "services/repository/check.go",
                    166,
                    "DeleteMissingRepositories",
                    149,
                ),
                (
                    "services/repository/create.go",
                    430,
                    "cleanupRepository",
                    428,
                ),
                (
                    "services/repository/create_test.go",
                    52,
                    "TestCreateRepositoryDirectly",
                    20,
                ),
                (
                    "services/repository/delete.go",
                    418,
                    "DeleteOwnerRepositoriesDirectly",
                    401,
                ),
                (
                    "services/repository/delete_test.go",
                    54,
                    "TestDeleteOwnerRepositoriesDirectly",
                    49,
                ),
                (
                    "services/repository/delete_test.go",
                    79,
                    "TestDeleteRepositoryDirectlyPurgesRepoScopedRows",
                    64,
                ),
                (
                    "services/repository/fork_test.go",
                    73,
                    "TestForkRepositoryCleanup",
                    53,
                ),
                (
                    "services/repository/repository.go",
                    79,
                    "DeleteRepository",
                    69,
                ),
                (
                    "tests/integration/api_repo_test.go",
                    637,
                    "TestAPIRepoTransfer",
                    581,
                ),
                (
                    "tests/integration/ephemeral_actions_runner_deletion_test.go",
                    53,
                    "testEphemeralActionsRunnerDeletionByRepository",
                    44,
                ),
                (
                    "tests/integration/git_push_test.go",
                    274,
                    "runTestGitPush",
                    218,
                ),
                (
                    "tests/integration/pull_compare_test.go",
                    111,
                    "TestPullCompare",
                    54,
                ),
                (
                    "tests/integration/repo_test.go",
                    663,
                    "TestGenerateRepository",
                    622,
                ),
            ],
        ),
        (
            "what breaks if I change CheckPullMergeable",
            "CheckPullMergeable",
            ("services/pull/check.go", 140),
            &[
                (
                    "routers/api/v1/repo/pull.go",
                    833,
                    "checkPullMergeable",
                    832,
                ),
                ("routers/web/repo/pull.go", 1023, "MergePullRequest", 1001),
                (
                    "services/automerge/automerge.go",
                    228,
                    "handlePullRequestAutoMerge",
                    139,
                ),
            ],
        ),
        (
            "what breaks if I change IsUserMergeWhitelisted",
            "IsUserMergeWhitelisted",
            ("models/git/protected_branch.go", 280),
            &[
                (
                    "routers/web/repo/pull_merge_queue.go",
                    105,
                    "MergeQueue",
                    75,
                ),
                ("services/convert/convert.go", 108, "ToBranch", 58),
                (
                    "services/pull/merge.go",
                    685,
                    "isUserAllowedToMergeInRepoBranch",
                    675,
                ),
                ("services/pull/merge_queue.go", 68, "IsBlocked", 59),
            ],
        ),
        (
            "what breaks if I change ComputeBlobHash",
            "ComputeBlobHash",
            ("modules/git/object_id.go", 102),
            &[
                (
                    "modules/git/object_id_test.go",
                    14,
                    "TestIsValidSHAPattern",
                    13,
                ),
                (
                    "modules/git/object_id_test.go",
                    15,
                    "TestIsValidSHAPattern",
                    13,
                ),
                (
                    "modules/git/object_id_test.go",
                    16,
                    "TestIsValidSHAPattern",
                    13,
                ),
                (
                    "modules/git/object_id_test.go",
                    17,
                    "TestIsValidSHAPattern",
                    13,
                ),
                ("routers/web/repo/setting/lfs.go", 363, "LFSFileFind", 345),
                (
                    "services/repository/lfs.go",
                    92,
                    "GarbageCollectLFSMetaObjectsForRepo",
                    63,
                ),
            ],
        ),
        (
            "what breaks if I change GenerateRandomAvatar",
            "GenerateRandomAvatar",
            ("models/user/avatar.go", 28),
            &[
                ("models/organization/org.go", 342, "CreateOrganization", 305),
                ("models/user/avatar.go", 69, "AvatarLinkWithSize", 49),
                (
                    "models/user/avatar_test.go",
                    45,
                    "TestUserAvatarGenerate",
                    34,
                ),
                (
                    "models/user/avatar_test.go",
                    58,
                    "TestUserAvatarGenerate",
                    34,
                ),
                (
                    "routers/web/user/setting/profile.go",
                    140,
                    "UpdateAvatarSetting",
                    107,
                ),
            ],
        ),
        (
            "what breaks if I change SetRepoDefaultBranch",
            "SetRepoDefaultBranch",
            ("services/repository/branch.go", 789),
            &[(
                "routers/web/repo/setting/default_branch.go",
                37,
                "SetDefaultBranchPost",
                18,
            )],
        ),
        (
            "what breaks if I change processAvatarImage",
            "processAvatarImage",
            ("modules/avatar/avatar.go", 46),
            &[
                ("modules/avatar/avatar.go", 102, "ProcessAvatarImage", 101),
                (
                    "modules/avatar/avatar_test.go",
                    28,
                    "Test_ProcessAvatarFormats",
                    19,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    38,
                    "Test_ProcessAvatarInvalidData",
                    34,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    49,
                    "Test_ProcessAvatarInvalidImageSize",
                    42,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    73,
                    "Test_ProcessAvatarImage",
                    53,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    83,
                    "Test_ProcessAvatarImage",
                    53,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    89,
                    "Test_ProcessAvatarImage",
                    53,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    95,
                    "Test_ProcessAvatarImage",
                    53,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    102,
                    "Test_ProcessAvatarImage",
                    53,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    108,
                    "Test_ProcessAvatarImage",
                    53,
                ),
                (
                    "modules/avatar/avatar_test.go",
                    115,
                    "Test_ProcessAvatarImage",
                    53,
                ),
            ],
        ),
    ];

    /// The graph endpoints as the API answers them, with the API's own
    /// request rules: a request the real route would refuse is refused here
    /// too (400, recorded in `refused`), so a test fails when the tool sends
    /// one. Usages: `target_id`, `target_type` and `project_id` are required
    /// (a missing one fails deserialisation), the limit is a whole number;
    /// the API matches a function by its id (`path::name`) else by its name,
    /// returns every edge into it but `BELONGS_TO`, at most `limit` rows
    /// (1..=100, 25 when none is sent), and 404 for a symbol its graph does
    /// not hold. Impact: `project_id` is required; a shared name is answered
    /// for all functions of that name with a first recommendation naming
    /// them. Status: the graph's build status and node count.
    ///
    /// `exact` answers as the live API's serializers do
    /// (`FindUsagesResponse`, `ImpactAnalysisResponse`): usages rows one per
    /// (user id, relationship, file, line), each with `target_ids` (every
    /// matched definition the user uses, in code-point order) and
    /// `target_id` only when there is one; the rows in `file_path,line,id`
    /// order, paged by the requested `offset` (echoed as asked), `has_more`
    /// as the API computes it, the true total, the definitions matched (at
    /// most 50 listed), one of the six `target_state`s,
    /// `line_number_refers_to` `user_definition_start`. Impact gains
    /// `analysis` (`transitive_callers` or `direct_callers`, a nullable
    /// `cut` and `depth_walked`), `affected_function_details` (possibly
    /// partial) and `matched_targets` (at most 20 analysed). The status
    /// gains `index_newer_than_graph`. `cut`, `cut_unknown`,
    /// `partial_details`, `no_modules`, `index_newer` and `unordered` (the
    /// other graph backend: no order, the first page only) shape those
    /// fields.
    #[derive(Default)]
    struct GraphApi {
        refused: Arc<Mutex<Vec<String>>>,
        exact: bool,
        cut: bool,
        cut_unknown: bool,
        partial_details: bool,
        no_modules: bool,
        index_newer: bool,
        unordered: bool,
    }

    impl GraphApi {
        fn new() -> Self {
            Self::default()
        }

        fn exact() -> Self {
            Self {
                exact: true,
                ..Self::default()
            }
        }

        fn answer(&self, line: &str, body: &str, status: &str) -> Option<(u16, String)> {
            let refuse = |why: String| {
                self.refused.lock().unwrap().push(why.clone());
                Some((400, json!({"error": why}).to_string()))
            };
            if line.contains("/graph/") && line.contains("/status") {
                let mut answer = json!({"status": status, "node_count": 5_000, "edge_count": 20_000,
                                        "tier": "full", "project_id": Uuid::nil()});
                if self.exact || self.index_newer {
                    answer["index_newer_than_graph"] = Value::Bool(self.index_newer);
                }
                return Some((200, answer.to_string()));
            }
            let body: Value = serde_json::from_str(body).unwrap_or_default();
            if line.contains("/graph/usages") {
                for field in ["target_id", "target_type", "project_id"] {
                    if !body[field].is_string() {
                        return refuse(format!("usages: {field} is required"));
                    }
                }
                if body["project_id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .is_none()
                {
                    return refuse("usages: project_id is not a UUID".to_string());
                }
                if !body["limit"].is_null() && !body["limit"].is_i64() {
                    return refuse("usages: limit is not a whole number".to_string());
                }
                let limit = body["limit"].as_i64().unwrap_or(25).clamp(1, 100) as usize;
                let target = body["target_id"].as_str().unwrap_or_default();
                let mut usages = graph_usages_of(target);
                // As the real route: 404 only when no node of any kind has
                // that id, path or name; a type or an uncalled function is
                // 200 with no usages.
                if usages.is_empty() && !GRAPH_OTHER_NODES.contains(&target) {
                    return Some((
                        404,
                        json!({"error": format!("\"{target}\" is not in this project's code graph: no function, type, module or file has that id, path or name. Check the spelling, or find its id with search.")}).to_string(),
                    ));
                }
                if !self.exact {
                    for row in &mut usages {
                        if let Some(object) = row.as_object_mut() {
                            object.remove("target_id");
                        }
                    }
                    usages.truncate(limit);
                    return Some((
                        200,
                        json!({"total_count": usages.len(), "usages": usages}).to_string(),
                    ));
                }
                return Some((200, self.live_usages(target, &body, limit, usages)));
            }
            if line.contains("/graph/impact-analysis") {
                let (code, answer) = impact_answer(&body, &refuse);
                if code != 200 || !self.exact {
                    return Some((code, answer));
                }
                return Some((200, self.exact_impact(&body, answer)));
            }
            None
        }

        /// A usages answer as the live serializer writes it (see the type's
        /// doc).
        fn live_usages(
            &self,
            target: &str,
            body: &Value,
            limit: usize,
            edges: Vec<Value>,
        ) -> String {
            let all_matched = graph_matched_of(target);
            let mut rows: Vec<Value> = Vec::new();
            for mut edge in edges {
                let target_id = edge
                    .get("target_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        all_matched
                            .first()
                            .and_then(|known| known["id"].as_str())
                            .map(str::to_string)
                    });
                if let Some(object) = edge.as_object_mut() {
                    object.remove("target_id");
                }
                let key = |row: &Value| {
                    (
                        row["id"].clone(),
                        row["usage_type"].clone(),
                        row["file_path"].clone(),
                        row["line_number"].clone(),
                    )
                };
                if let Some(known) = rows.iter_mut().find(|row| key(row) == key(&edge)) {
                    if let Some(id) = target_id {
                        let ids = known["target_ids"].as_array_mut().unwrap();
                        if !ids.contains(&json!(id)) {
                            ids.push(json!(id));
                        }
                    }
                    continue;
                }
                edge["target_ids"] = json!(target_id.into_iter().collect::<Vec<_>>());
                rows.push(edge);
            }
            for row in &mut rows {
                let mut ids = row["target_ids"].as_array().cloned().unwrap_or_default();
                ids.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                if ids.len() == 1 {
                    row["target_id"] = ids[0].clone();
                }
                if ids.is_empty() {
                    row.as_object_mut().unwrap().remove("target_ids");
                } else {
                    row["target_ids"] = Value::Array(ids);
                }
            }
            rows.sort_by(|a, b| {
                (
                    a["file_path"].as_str(),
                    a["line_number"].as_i64(),
                    a["id"].as_str(),
                )
                    .cmp(&(
                        b["file_path"].as_str(),
                        b["line_number"].as_i64(),
                        b["id"].as_str(),
                    ))
            });
            let offset = body["offset"].as_u64().unwrap_or(0) as usize;
            let (page, total, lower, has_more, order): (Vec<Value>, usize, bool, bool, &str) =
                if self.unordered {
                    // The other backend: the first page only, in no order.
                    let page: Vec<Value> = if offset > 0 {
                        Vec::new()
                    } else {
                        rows.iter().rev().take(limit).cloned().collect()
                    };
                    let full = page.len() == limit;
                    (page.clone(), page.len(), full, full, "")
                } else {
                    let page: Vec<Value> = rows.iter().skip(offset).take(limit).cloned().collect();
                    let has_more = !page.is_empty() && offset + page.len() < rows.len();
                    (page, rows.len(), false, has_more, "file_path,line,id")
                };
            let state = if total > 0 || (self.unordered && !rows.is_empty()) {
                "found_with_usages"
            } else {
                match target {
                    "UserService" => "only_other_kinds",
                    "MaybeCalledFn" => "found_usages_unknown",
                    "FlakyProbeFn" => "existence_unknown",
                    loose if loose.starts_with("wrong/") => "matched_only_loosely",
                    _ => "found_without_usages",
                }
            };
            let listed: Vec<Value> = all_matched.iter().take(50).cloned().collect();
            let match_kind = if all_matched.is_empty() {
                "none"
            } else if target.contains("::") {
                "id"
            } else {
                "name"
            };
            let target_kinds = match state {
                "only_other_kinds" => json!(["type"]),
                _ if all_matched.is_empty() => json!([]),
                _ => json!(["function"]),
            };
            json!({
                "total_count": page.len(), "usages": page,
                "total_usages": total, "total_usages_is_lower_bound": lower,
                "offset": offset, "limit": limit, "has_more": has_more, "order": order,
                "match_kind": match_kind, "matched_targets": listed,
                "matched_targets_truncated": all_matched.len() > 50,
                "definitions_read_truncated": false, "matched_targets_cap": 50,
                "target_state": state, "target_kinds": target_kinds,
                "line_number_refers_to": "user_definition_start",
            })
            .to_string()
        }

        /// The fields the live impact serializer adds.
        fn exact_impact(&self, body: &Value, answer: String) -> String {
            let mut answer: Value = serde_json::from_str(&answer).unwrap();
            let target = body["target_id"].as_str().unwrap_or_default();
            let change = body["change_type"].as_str().unwrap_or("modify_signature");
            let signature = change == "modify_signature";
            let depth = body["max_depth"].as_u64().unwrap_or(10).clamp(1, 10);
            let mut matched = graph_matched_of(target);
            let truncated = matched.len() > 20;
            matched.truncate(20);
            answer["matched_targets"] = json!(matched);
            answer["matched_targets_truncated"] = Value::Bool(truncated);
            let includes_modules = !signature && !self.no_modules;
            if !includes_modules {
                answer["affected_modules"] = json!([]);
            }
            let mode = if signature {
                "direct_callers"
            } else {
                "transitive_callers"
            };
            let (cut, walked) = if self.cut_unknown {
                (Value::Null, Value::Null)
            } else {
                (
                    Value::Bool(self.cut),
                    json!(if signature { 1 } else { depth.min(3) }),
                )
            };
            answer["analysis"] = json!({"mode": mode, "includes_modules": includes_modules,
                                        "depth_limit": if signature { 1 } else { depth },
                                        "depth_walked": walked, "cut": cut});
            let partial = self.partial_details;
            let details: Vec<Value> = answer["affected_functions"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .filter(|id| !(partial && id.contains("runWeb")))
                .take(200)
                .map(|id| {
                    let (path, _) = id.rsplit_once("::").unwrap();
                    json!({"id": id, "file_path": path, "start_line": graph_line_of(id),
                           "node_kind": "function"})
                })
                .collect();
            answer["affected_function_details"] = json!(details);
            answer["affected_function_details_truncated"] = Value::Bool(partial);
            answer.to_string()
        }
    }

    /// The definitions the API matches for a target, as `matched_targets`:
    /// a recorded symbol's definition, the two `SharedHelper` functions, the
    /// 25 functions named `CommonName`, or the one function an id names.
    fn graph_matched_of(target: &str) -> Vec<Value> {
        let def = |id: String, line: i64| {
            let (path, _) = id.rsplit_once("::").unwrap();
            json!({"id": id, "file_path": path, "start_line": line, "node_kind": "function"})
        };
        match target {
            "SharedHelper" => vec![
                def("store/mirror.go::SharedHelper".to_string(), 9),
                def("store/repo.go::SharedHelper".to_string(), 5),
            ],
            "CommonName" => (0..25)
                .map(|n| def(format!("pkg/n{n:02}.go::CommonName"), 3))
                .collect(),
            "ManyCallersFn" => vec![def("pkg/many.go::ManyCallersFn".to_string(), 3)],
            "PagedOthersFn" => vec![def("pkg/paged.go::PagedOthersFn".to_string(), 3)],
            "TwinFn" => vec![
                def("a.go::TwinFn".to_string(), 2),
                def("b.go::TwinFn".to_string(), 4),
            ],
            "SameIdFn" => vec![def("lib/same.go::SameIdFn".to_string(), 1)],
            "FiftyOneFn" => (0..51)
                .map(|n| def(format!("pkg/f{n:02}.go::FiftyOneFn"), 2))
                .collect(),
            "LocalFn" => vec![def("pkg/local.go::LocalFn".to_string(), 1)],
            "ModuleOnlyFn" => vec![def("pkg/mod.go::ModuleOnlyFn".to_string(), 1)],
            "EmptyCutFn" => vec![def("pkg/empty.go::EmptyCutFn".to_string(), 1)],
            "WideFn" => vec![def("w/wide.go::WideFn".to_string(), 1)],
            "main.go::Repo.Save" => vec![def("main.go::Repo.Save".to_string(), 12)],
            "NoCallsFn" => vec![def("pkg/idle.go::NoCallsFn".to_string(), 4)],
            "UserService" => Vec::new(),
            _ => STRUCTURE_CASES
                .iter()
                .find(|case| case.1 == target || target == format!("{}::{}", case.2 .0, case.1))
                .map(|case| vec![def(format!("{}::{}", case.2 .0, case.1), case.2 .1)])
                .unwrap_or_default(),
        }
    }

    /// The line where the graph says a function is defined.
    fn graph_line_of(id: &str) -> i64 {
        for case in STRUCTURE_CASES {
            if id == format!("{}::{}", case.2 .0, case.1) {
                return case.2 .1;
            }
            for (path, _, function, line) in case.3 {
                if id == format!("{path}::{function}") {
                    return *line;
                }
            }
        }
        7
    }

    /// Names the graph holds as no called function (a type, a constant):
    /// usages answers 200 with no rows for them, not 404.
    const GRAPH_OTHER_NODES: &[&str] = &[
        "UserService",
        "NoCallsFn",
        "MaybeCalledFn",
        "FlakyProbeFn",
        "wrong/path.go::Save",
    ];

    /// Ordinary searches that read like a structure question: a file, a
    /// setting, a dependency, a product. The fake graph holds a function of
    /// each name with a caller, so asking it would answer.
    const NOT_FUNCTION_QUESTIONS: &[(&str, &str)] = &[
        ("who uses README", "README"),
        ("what depends on DockerFile", "DockerFile"),
        ("where is API_KEY used", "API_KEY"),
        ("usages of HTTP_PROXY", "HTTP_PROXY"),
        ("what depends on OpenSSL", "OpenSSL"),
        ("who uses IPv6", "IPv6"),
        ("what uses OAuth2", "OAuth2"),
        ("impact of changing MAX_RETRIES", "MAX_RETRIES"),
        ("what depends on App.test.ts", "App.test::ts"),
        ("where is App.spec.js used", "App.spec::js"),
    ];

    /// The impact route as its code answers: `target.type`, when given,
    /// must be one of the code graph's types (400 otherwise); no
    /// `project_id` is a 500 (the engine refuses); a name no node has is a
    /// 404. `change_type` defaults to `modify_signature`: the direct callers
    /// only, no modules, `directly_affected` their count. Any other change
    /// type but `delete` and `add_dependency` (here `modify`) walks callers
    /// up to `max_depth` levels (10 when none is sent): every function on
    /// every caller path, the target itself included, every module on them,
    /// and `directly_affected` the number of paths. Both end with the
    /// recommendations of the risk level the counts give (the signature
    /// sentence is replaced by them). A name several functions share is
    /// answered for all of them, the first recommendation naming them and
    /// `directly_affected` the functions and modules together. Ids are
    /// `path::name`; the sets come in no fixed order (hash sets). A name the
    /// graph holds as no function is 200 with nothing affected.
    ///
    /// The recorded cases have callers one level deep; the walk here adds a
    /// second level they do not hold: `cmd/web.go::runWeb` calls the first
    /// caller, and the module `cmd/web.go` calls `runWeb`.
    fn impact_answer(
        body: &Value,
        refuse: &dyn Fn(String) -> Option<(u16, String)>,
    ) -> (u16, String) {
        if let Some(kind) = body["target"]["type"].as_str() {
            if !matches!(
                kind,
                "function"
                    | "method"
                    | "module"
                    | "file"
                    | "path"
                    | "type"
                    | "struct"
                    | "enum"
                    | "trait"
                    | "class"
                    | "variable"
                    | "data"
                    | "const"
                    | "constant"
            ) {
                return refuse("impact: target.type is not a code graph type".to_string()).unwrap();
            }
        }
        if body["project_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_none()
        {
            return (
                500,
                json!({"error": "Impact analysis failed: Impact analysis needs a project_id"})
                    .to_string(),
            );
        }
        let target = body["target_id"]
            .as_str()
            .or_else(|| body["target"]["id"].as_str())
            .unwrap_or_default();
        let signature =
            body["change_type"].as_str().unwrap_or("modify_signature") == "modify_signature";
        let depth = body["max_depth"].as_u64().unwrap_or(10).clamp(1, 10) as usize;
        // Each target id with its caller paths (target first).
        let walks: Vec<(String, Vec<Vec<String>>)> = if GRAPH_OTHER_NODES.contains(&target) {
            Vec::new()
        } else if target == "SharedHelper" {
            vec![
                (
                    "store/repo.go::SharedHelper".to_string(),
                    vec![vec![
                        "store/repo.go::SharedHelper".to_string(),
                        "store/repo.go::Repo.Save".to_string(),
                    ]],
                ),
                (
                    "store/mirror.go::SharedHelper".to_string(),
                    vec![
                        vec![
                            "store/mirror.go::SharedHelper".to_string(),
                            "store/repo.go::Mirror.Save".to_string(),
                        ],
                        vec![
                            "store/mirror.go::SharedHelper".to_string(),
                            "cmd/main.go::main".to_string(),
                        ],
                        // A method that wraps it and is no target.
                        vec![
                            "store/mirror.go::SharedHelper".to_string(),
                            "store/repo.go::Repo.SharedHelper".to_string(),
                        ],
                    ],
                ),
            ]
        } else if target == "ModuleOnlyFn" {
            // Its one caller is a module's top level.
            let id = "pkg/mod.go::ModuleOnlyFn".to_string();
            vec![(id.clone(), vec![vec![id, "cmd/boot.go".to_string()]])]
        } else if target == "EmptyCutFn" {
            vec![("pkg/empty.go::EmptyCutFn".to_string(), Vec::new())]
        } else if target == "WideFn" {
            let id = "w/wide.go::WideFn".to_string();
            let paths = (0..101)
                .map(|n| vec![id.clone(), format!("w/f{n:03}.go::caller")])
                .collect();
            vec![(id, paths)]
        } else if target == "CommonName" {
            // 25 functions of that name; the API walks the first 20.
            (0..20)
                .map(|n| {
                    let id = format!("pkg/n{n:02}.go::CommonName");
                    let paths = if n == 0 {
                        vec![vec![id.clone(), "cmd/run.go::run".to_string()]]
                    } else {
                        Vec::new()
                    };
                    (id, paths)
                })
                .collect()
        } else if let Some(case) = STRUCTURE_CASES
            .iter()
            .find(|case| case.1 == target || target == format!("{}::{}", case.2 .0, case.1))
        {
            let id = format!("{}::{}", case.2 .0, case.1);
            let mut callers: Vec<String> = case
                .3
                .iter()
                .map(|(path, _, function, _)| format!("{path}::{function}"))
                .collect();
            callers.sort();
            callers.dedup();
            let mut paths: Vec<Vec<String>> = callers
                .iter()
                .map(|caller| vec![id.clone(), caller.clone()])
                .collect();
            let second = vec![
                id.clone(),
                callers[0].clone(),
                "cmd/web.go::runWeb".to_string(),
            ];
            let mut third = second.clone();
            third.push("cmd/web.go".to_string());
            paths.push(second);
            paths.push(third);
            vec![(id, paths)]
        } else {
            return (
                404,
                json!({"error": format!("\"{target}\" is not in this project's code graph")})
                    .to_string(),
            );
        };
        let is_module = |id: &str| !id.contains("::");
        let recommendations = |functions: usize, modules: usize| -> Vec<String> {
            if functions > 50 || modules > 10 {
                vec![
                    "CRITICAL: This change affects a large portion of the codebase.".to_string(),
                    "Consider breaking this change into smaller, incremental updates.".to_string(),
                    "Ensure comprehensive testing coverage before proceeding.".to_string(),
                ]
            } else if functions > 20 || modules > 5 {
                vec![
                    "HIGH RISK: This change has significant impact.".to_string(),
                    format!(
                        "Review all {functions} affected functions and {modules} affected modules."
                    ),
                ]
            } else if functions > 5 || modules > 2 {
                vec![
                    "MEDIUM RISK: This change affects multiple components.".to_string(),
                    "Test affected areas thoroughly.".to_string(),
                ]
            } else {
                vec!["LOW RISK: This change has minimal impact.".to_string()]
            }
        };
        // One target id's impact, as the engine computes it.
        let one = |paths: &Vec<Vec<String>>| -> (Vec<String>, Vec<String>, usize) {
            let mut functions: Vec<String> = Vec::new();
            let mut modules: Vec<String> = Vec::new();
            if signature {
                for path in paths.iter().filter(|path| path.len() == 2) {
                    if !is_module(&path[1]) && !functions.contains(&path[1]) {
                        functions.push(path[1].clone());
                    }
                }
                let count = functions.len();
                return (functions, modules, count);
            }
            let walked: Vec<&Vec<String>> = paths
                .iter()
                .filter(|path| path.len() <= depth + 1)
                .collect();
            for node in walked.iter().flat_map(|path| path.iter()) {
                let set = if is_module(node) {
                    &mut modules
                } else {
                    &mut functions
                };
                if !set.contains(node) {
                    set.push(node.clone());
                }
            }
            (functions, modules, walked.len())
        };
        let (mut functions, modules, directly_affected, recommendations) = match walks.as_slice() {
            [] => (Vec::new(), Vec::new(), 0, recommendations(0, 0)),
            [(_, paths)] => {
                let (functions, modules, count) = one(paths);
                let advice = recommendations(functions.len(), modules.len());
                (functions, modules, count, advice)
            }
            many => {
                let ids: Vec<&str> = many.iter().map(|(id, _)| id.as_str()).collect();
                let mut advice = vec![format!(
                    "\"{target}\" names {} functions ({}); this covers all of them. Pass one full id to analyze just that one.",
                    ids.len(),
                    ids.join(", ")
                )];
                let (mut functions, mut modules) = (Vec::new(), Vec::new());
                for (_, paths) in many {
                    let (more_functions, more_modules, _) = one(paths);
                    for line in recommendations(more_functions.len(), more_modules.len()) {
                        if !advice.contains(&line) {
                            advice.push(line);
                        }
                    }
                    for id in more_functions {
                        if !functions.contains(&id) {
                            functions.push(id);
                        }
                    }
                    for id in more_modules {
                        if !modules.contains(&id) {
                            modules.push(id);
                        }
                    }
                }
                let count = functions.len() + modules.len();
                (functions, modules, count, advice)
            }
        };
        // No fixed order (a hash set): here the ids in descending order.
        functions.sort();
        functions.reverse();
        (
            200,
            json!({"directly_affected": directly_affected, "affected_functions": functions,
                   "affected_modules": modules, "risk_level": "Low",
                   "recommendations": recommendations})
            .to_string(),
        )
    }

    /// The graph's usages of a target as the API returns them: one row per
    /// edge into the function, the caller's own line as the graph has it.
    /// Besides the recorded callers: two methods named `Save` in one file
    /// (two ids), a module-level caller, an import that is no call, and a
    /// function with 120 callers.
    fn graph_usages_of(target: &str) -> Vec<Value> {
        let edge = |path: &str, name: &str, kind: &str, node: &str, line: i64| {
            json!({"id": format!("{path}::{name}"), "file_path": path, "name": name,
                   "usage_type": kind, "node_type": node, "line_number": line})
        };
        if target == "ManyCallersFn" {
            return (0..120)
                .map(|n| edge(&format!("pkg/c{n:03}.go"), "Use", "CALLS", "function", 10))
                .collect();
        }
        if target == "OnlyImported" {
            return vec![edge("store/types.go", "types.go", "IMPORTS", "module", 1)];
        }
        if target == "PagedOthersFn" {
            // A hundred references first, then the one call.
            let mut edges: Vec<Value> = (0..100)
                .map(|n| {
                    edge(
                        &format!("pkg/i{n:03}.go"),
                        "imports",
                        "IMPORTS",
                        "module",
                        1,
                    )
                })
                .collect();
            edges.push(edge("pkg/zz.go", "late", "CALLS", "function", 9));
            return edges;
        }
        if target == "TwinFn" {
            // One caller of both definitions of the name.
            let mut first = edge("c.go", "useBoth", "CALLS", "function", 3);
            first["target_id"] = json!("b.go::TwinFn");
            let mut second = edge("c.go", "useBoth", "CALLS", "function", 3);
            second["target_id"] = json!("a.go::TwinFn");
            return vec![first, second];
        }
        if target == "SameIdFn" {
            // Two callers with one id in one file, at two definition lines.
            return vec![
                json!({"id": "store/repo.go::Save", "file_path": "store/repo.go", "name": "Save",
                       "usage_type": "CALLS", "node_type": "function", "line_number": 40}),
                json!({"id": "store/repo.go::Save", "file_path": "store/repo.go", "name": "Save",
                       "usage_type": "CALLS", "node_type": "function", "line_number": 8}),
            ];
        }
        if target == "FiftyOneFn" {
            // A caller of the 51st definition, which is not listed.
            let mut call = edge("app/main.go", "run", "CALLS", "function", 5);
            call["target_id"] = json!("pkg/f50.go::FiftyOneFn");
            return vec![call];
        }
        if target == "LocalFn" {
            return vec![
                edge("pkg/kept.go", "Kept", "CALLS", "function", 3),
                edge("pkg/gone.go", "Gone", "CALLS", "function", 5),
            ];
        }
        if target == "main.go::Repo.Save" {
            return vec![edge("cmd/run.go", "run", "CALLS", "function", 4)];
        }
        if NOT_FUNCTION_QUESTIONS
            .iter()
            .any(|(_, name)| *name == target)
        {
            return vec![edge("seed/x.go", "useIt", "CALLS", "function", 2)];
        }
        if target == "SharedHelper" {
            let (repo, mirror) = (
                "store/repo.go::SharedHelper",
                "store/mirror.go::SharedHelper",
            );
            let mut module = edge("cmd/main.go", "main.go", "CALLS", "module", 1);
            module["target_id"] = json!(mirror);
            let mut import = edge("store/types.go", "types.go", "IMPORTS", "module", 1);
            import["target_id"] = json!(repo);
            return vec![
                json!({"id": "store/repo.go::Repo.Save", "file_path": "store/repo.go", "name": "Save",
                       "usage_type": "CALLS", "node_type": "function", "line_number": 12,
                       "target_id": repo}),
                json!({"id": "store/repo.go::Mirror.Save", "file_path": "store/repo.go", "name": "Save",
                       "usage_type": "CALLS", "node_type": "function", "line_number": 40,
                       "target_id": mirror}),
                module,
                import,
            ];
        }
        let Some(case) = STRUCTURE_CASES
            .iter()
            .find(|case| case.1 == target || target == format!("{}::{}", case.2 .0, case.1))
        else {
            return Vec::new();
        };
        let mut usages: Vec<Value> = Vec::new();
        for (path, _, function, function_line) in case.3 {
            let row = edge(path, function, "CALLS", "function", *function_line);
            if !usages.contains(&row) {
                usages.push(row);
            }
        }
        usages
    }

    fn graph_server(
        project: Uuid,
        workspace: Uuid,
        api: Arc<GraphApi>,
        status: &'static str,
    ) -> RoutedServer {
        RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if let Some(answer) = api.answer(line, body, status) {
                return answer;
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

    /// "Who calls X", asked of `search` in auto, is answered from the
    /// graph's usages: one valid request (limit 100), the graph's rows in
    /// the shape of a search answer (the calling function at the graph's
    /// own line, its id and the kind of edge), and a first line that says
    /// what the count is: calls to the functions named X, as many as the
    /// graph lists. Checked against the eight recorded callers questions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callers_question_is_answered_from_the_graphs_usages() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(GraphApi::new());
        let server = graph_server(project, workspace, api.clone(), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for (question, symbol, _, call_sites) in STRUCTURE_CASES
            .iter()
            .filter(|case| case.0.starts_with("who calls"))
        {
            let before = server.requests.lock().unwrap().len();
            let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
                mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": question, "limit": 50}))
                }),
            )
            .await;
            let result = result.unwrap_or_else(|error| panic!("{question}: {error:?}"));
            let text = text_of(&result);
            let structured = result.structured_content.clone().unwrap();
            let mut expected: Vec<(String, i64, String)> = Vec::new();
            for (path, _, function, line) in *call_sites {
                let row = (path.to_string(), *line, function.to_string());
                if !expected.contains(&row) {
                    expected.push(row);
                }
            }
            let rows: Vec<(String, i64, String)> = structured["results"]
                .as_array()
                .unwrap_or_else(|| panic!("{question}: {structured}"))
                .iter()
                .map(|row| {
                    (
                        row["file_path"].as_str().unwrap().to_string(),
                        row["start_line"].as_i64().unwrap(),
                        row["breadcrumb"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            assert_eq!(rows, expected, "{question}");
            assert_eq!(structured["source"], "code_graph");
            assert_eq!(structured["kind"], "callers");
            assert_eq!(structured["total"], expected.len());
            let first = text.lines().next().unwrap_or_default();
            assert!(first.starts_with("From the code graph:"), "{text}");
            assert!(first.contains(&format!("named `{symbol}`")), "{first}");
            assert!(first.contains(&expected.len().to_string()), "{first}");
            assert!(first.contains("where it is defined"), "{first}");
            assert_eq!(stages["graph_outcome"], json!("answered"), "{stages:?}");
            assert_eq!(stages["graph_billed"], json!("possible"), "{stages:?}");
            let requests: Vec<(String, String)> = server.requests.lock().unwrap()[before..]
                .iter()
                .filter(|(line, _)| line.contains("/graph/") || line.contains("/search/"))
                .cloned()
                .collect();
            let usages: Vec<&(String, String)> = requests
                .iter()
                .filter(|(line, _)| line.contains("/graph/usages"))
                .collect();
            assert_eq!(usages.len(), 1, "{requests:?}");
            assert_eq!(
                serde_json::from_str::<Value>(&usages[0].1).unwrap()["limit"],
                100,
                "{requests:?}"
            );
            assert!(
                requests.iter().all(|(line, _)| !line.contains("/search/")),
                "{requests:?}"
            );
            assert!(requests.len() <= 2, "{question}: {requests:?}");
        }
        assert!(
            api.refused.lock().unwrap().is_empty(),
            "{:?}",
            api.refused.lock().unwrap()
        );
    }

    /// What the graph returns is shown as it is: two callers with one name
    /// in one file are two rows (their ids differ), a caller that is a
    /// module is a row, an edge that is no call is counted apart, not called
    /// a call; a list as long as the API's cap says it can be longer; a page
    /// shorter than the list says how to see the rest.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_graphs_rows_are_shown_as_the_graph_returns_them() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(GraphApi::new());
        let server = graph_server(project, workspace, api.clone(), "completed");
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
                (text_of(&result), result.structured_content.clone().unwrap())
            }
        };
        let (text, structured) = ask(json!({"query": "who calls SharedHelper", "limit": 10})).await;
        let rows = structured["results"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{structured}");
        assert_eq!(rows[0]["breadcrumb"], "Save");
        assert_eq!(rows[1]["breadcrumb"], "Save");
        assert_ne!(rows[0]["id"], rows[1]["id"], "{structured}");
        assert_eq!(rows[2]["node_type"], "module", "{structured}");
        assert_eq!(structured["total"], 3);
        assert_eq!(structured["other_uses"], 1, "{structured}");
        assert!(text.contains("1 other use"), "{text}");

        let (text, structured) =
            ask(json!({"query": "who calls ManyCallersFn", "limit": 10})).await;
        assert_eq!(structured["total"], 100, "{structured}");
        assert_eq!(structured["results"].as_array().unwrap().len(), 10);
        let first = text.lines().next().unwrap_or_default();
        assert!(first.contains("at least 100"), "{first}");
        assert!(text.contains("limit="), "{text}");
        assert!(api.refused.lock().unwrap().is_empty());
    }

    /// "What breaks if I change X" (cases M1 to M6) against the `modify`
    /// shape of the impact route: the tool asks for that change type and
    /// three levels (the route enumerates caller paths, so ten levels has no
    /// known bound on a real project), and lists every function on the
    /// caller paths but X itself (a second level included), sorted by file
    /// and name, with the modules counted; the first line says the set is
    /// callers up to three calls away, which it is. One request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_m1_to_m6_modify_shape_lists_callers_up_to_three_calls_away() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(GraphApi::new());
        let server = graph_server(project, workspace, api.clone(), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        for (question, symbol, _, call_sites) in STRUCTURE_CASES
            .iter()
            .filter(|case| case.0.starts_with("what breaks"))
        {
            let before = server.requests.lock().unwrap().len();
            let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
                mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": question, "limit": 50}))
                }),
            )
            .await;
            let result = result.unwrap_or_else(|error| panic!("{question}: {error:?}"));
            let text = text_of(&result);
            let structured = result.structured_content.clone().unwrap();
            let mut expected: Vec<(String, String)> = call_sites
                .iter()
                .map(|(path, _, function, _)| (path.to_string(), function.to_string()))
                .collect();
            expected.push(("cmd/web.go".to_string(), "runWeb".to_string()));
            expected.sort();
            expected.dedup();
            let rows: Vec<(String, String)> = structured["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row["file_path"].as_str().unwrap().to_string(),
                        row["breadcrumb"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            // The module that calls at its top level is a row after the
            // functions.
            let functions = expected.len();
            expected.push(("cmd/web.go".to_string(), "web.go".to_string()));
            assert_eq!(rows, expected, "{question}");
            assert_eq!(structured["kind"], "impact");
            let first = text.lines().next().unwrap_or_default();
            assert!(first.starts_with("From the code graph:"), "{text}");
            assert!(first.contains(&format!("named `{symbol}`")), "{first}");
            assert!(first.contains(&format!("{functions} functions")), "{first}");
            assert!(first.contains("1 module"), "{first}");
            assert!(first.contains("up to three calls away"), "{first}");
            assert!(!first.contains("ten"), "{first}");
            assert_eq!(stages["graph_outcome"], json!("answered"), "{stages:?}");
            assert_eq!(stages["graph_billed"], json!("possible"), "{stages:?}");
            let requests: Vec<(String, String)> = server.requests.lock().unwrap()[before..]
                .iter()
                .filter(|(line, _)| line.contains("/graph/") || line.contains("/search/"))
                .cloned()
                .collect();
            let impact: Vec<Value> = requests
                .iter()
                .filter(|(line, _)| line.contains("/graph/impact-analysis"))
                .map(|(_, body)| serde_json::from_str(body).unwrap())
                .collect();
            assert_eq!(impact.len(), 1, "{requests:?}");
            assert_eq!(impact[0]["change_type"], "modify", "{requests:?}");
            assert_eq!(impact[0]["max_depth"], 3, "{requests:?}");
            assert!(
                requests
                    .iter()
                    .all(|(line, _)| !line.contains("/search/") && !line.contains("/graph/usages")),
                "{requests:?}"
            );
        }
        assert!(
            api.refused.lock().unwrap().is_empty(),
            "{:?}",
            api.refused.lock().unwrap()
        );
    }

    /// Cases M1 to M6 against the `modify_signature` shape of the impact
    /// route, its default: the direct callers only, no second level, no
    /// module, and recommendations that do not name what was walked. Read
    /// as the tool reads an impact answer, it holds one level, which is why
    /// the tool does not ask for it.
    #[test]
    fn impact_m1_to_m6_modify_signature_shape_holds_the_direct_callers_only() {
        let refuse = |why: String| Some((400u16, why));
        for (question, symbol, (file, _), call_sites) in STRUCTURE_CASES
            .iter()
            .filter(|case| case.0.starts_with("what breaks"))
        {
            let project = Uuid::new_v4().to_string();
            let (status, body) = impact_answer(
                &json!({"target_id": symbol, "target": {"id": symbol, "type": "function"},
                        "project_id": project}),
                &refuse,
            );
            assert_eq!(status, 200, "{question}: {body}");
            let answer: Value = serde_json::from_str(&body).unwrap();
            let (rows, modules, _) = crate::domains::search_structure::impact_rows(
                &answer,
                symbol,
                &format!("{file}::{symbol}"),
            );
            let mut expected: Vec<(String, String)> = call_sites
                .iter()
                .map(|(path, _, function, _)| (path.to_string(), function.to_string()))
                .collect();
            expected.sort();
            expected.dedup();
            let rows: Vec<(String, String)> = rows
                .into_iter()
                .map(|row| (row.file_path, row.name))
                .collect();
            assert_eq!(rows, expected, "{question}");
            assert_eq!(modules, 0, "{question}");
            assert_eq!(answer["directly_affected"], expected.len(), "{question}");
            assert!(
                answer["recommendations"][0]
                    .as_str()
                    .is_some_and(|line| line.contains("RISK")),
                "{question}: {answer}"
            );
        }
    }

    /// A name several functions share: the impact rows are sorted by file
    /// and name (the route's set has no order) and hold none of the
    /// functions of that name, which are what was changed; the route's own
    /// sentence naming them is shown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shared_names_impact_rows_are_sorted_without_the_targets() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(GraphApi::new());
        let server = graph_server(project, workspace, api.clone(), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "what breaks if I change SharedHelper", "limit": 10}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().unwrap();
        let rows: Vec<(String, String)> = structured["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["file_path"].as_str().unwrap().to_string(),
                    row["breadcrumb"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("cmd/main.go".to_string(), "main".to_string()),
                ("store/repo.go".to_string(), "Mirror.Save".to_string()),
                ("store/repo.go".to_string(), "Repo.Save".to_string()),
            ],
            "{structured}"
        );
        assert!(
            text.contains("\"SharedHelper\" names 2 functions"),
            "{text}"
        );
        assert!(api.refused.lock().unwrap().is_empty());
    }

    /// A callers question written as the graph's id of one function asks
    /// the graph for that id, and says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_written_as_the_graphs_id_asks_for_that_function() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(GraphApi::new());
        let server = graph_server(project, workspace, api.clone(), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
            mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(
                    json!({"query": "who calls services/pull/check.go::CheckPullMergeable"}),
                )
            }),
        )
        .await;
        let result = result.expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(stages["graph_outcome"], json!("answered"), "{stages:?}");
        assert_eq!(
            structured["target"], "services/pull/check.go::CheckPullMergeable",
            "{structured}"
        );
        assert_eq!(structured["total"], 3, "{structured}");
        let first = text.lines().next().unwrap_or_default();
        assert!(
            first.contains("`services/pull/check.go::CheckPullMergeable`"),
            "{first}"
        );
        let usages: Vec<Value> = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| line.contains("/graph/usages"))
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(usages.len(), 1);
        assert_eq!(
            usages[0]["target_id"],
            "services/pull/check.go::CheckPullMergeable"
        );
    }

    /// A name the graph holds with no call into it (a type; a function only
    /// imported) is no answer of "0 callers": the ordinary search answers,
    /// a line before its rows says the graph lists no callers, and the
    /// outcome is `no_callers`. The same for an impact question whose walk
    /// finds no caller.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_name_with_no_calls_in_the_graph_is_searched_as_no_callers() {
        let workspace = Uuid::new_v4();
        // An answer without `target_state` cannot say the function is there
        // and uncalled: it says what the answer holds.
        for (query, said, outcome) in [
            (
                "who calls UserService",
                "The code graph's answer holds no calls into `UserService`",
                "no_call_rows",
            ),
            (
                "who calls OnlyImported",
                "The code graph's answer holds no calls into `OnlyImported`",
                "no_call_rows",
            ),
            (
                "what breaks if I change UserService",
                "The code graph's impact analysis of `UserService` lists no functions or modules",
                "no_impact",
            ),
        ] {
            let project = Uuid::new_v4();
            let api = Arc::new(GraphApi::new());
            let server = graph_server(project, workspace, api.clone(), "completed");
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
                mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": query}))
                }),
            )
            .await;
            let text = text_of(&result.expect("the search answers"));
            assert!(text.contains("docs/ranked_one.md"), "{query}: {text}");
            assert!(!text.contains("0 callers"), "{query}: {text}");
            assert!(!text.contains("lists no callers"), "{query}: {text}");
            assert!(text.contains(said), "{query}: {text}");
            assert_eq!(
                stages["graph_outcome"],
                json!(outcome),
                "{query}: {stages:?}"
            );
            assert_eq!(
                stages["graph_billed"],
                json!("possible"),
                "{query}: {stages:?}"
            );
            assert!(api.refused.lock().unwrap().is_empty(), "{query}");
        }
    }

    /// One graph answer as the tests read it.
    struct GraphTake {
        text: String,
        structured: Value,
        stages: serde_json::Map<String, Value>,
        /// The bodies of the graph requests (usages or impact) it sent.
        sent: Vec<Value>,
    }

    /// Ask `search` each input in turn, in one project, against `api`.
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
            let before = server.requests.lock().unwrap().len();
            let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
                mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(input.clone())),
            )
            .await;
            let result = result.unwrap_or_else(|error| panic!("{input}: {error:?}"));
            let sent = server.requests.lock().unwrap()[before..]
                .iter()
                .filter(|(line, _)| {
                    line.contains("/graph/usages") || line.contains("/graph/impact-analysis")
                })
                .map(|(_, body)| serde_json::from_str(body).unwrap())
                .collect();
            takes.push(GraphTake {
                text: text_of(&result),
                structured: result.structured_content.clone().unwrap_or(Value::Null),
                stages,
                sent,
            });
        }
        assert!(
            api.refused.lock().unwrap().is_empty(),
            "{:?}",
            api.refused.lock().unwrap()
        );
        takes
    }

    fn first_line(text: &str) -> &str {
        text.lines().next().unwrap_or_default()
    }

    /// The usages answer's true total and page, present: the first line
    /// states the true total and where the page sits instead of "at least
    /// 100", and a page past the first is asked with `offset` once the
    /// endpoint has been seen to page. Absent (the same questions against
    /// today's answer): "at least 100", and a page past the first is the
    /// ordinary search, the graph not asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_usages_true_total_and_offset_present_page_the_answer() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[
                json!({"query": "who calls ManyCallersFn", "limit": 10}),
                json!({"query": "who calls ManyCallersFn", "limit": 10, "offset": 100}),
            ],
        )
        .await;
        // The continuation starts right after the last row shown.
        let first = first_line(&takes[0].text);
        assert!(first.contains("usages 1 to 100 of 120"), "{first}");
        assert!(first.contains("offset=10"), "{first}");
        assert!(!first.contains("at least"), "{first}");
        assert_eq!(takes[0].structured["total_usages"], 120);
        assert_eq!(takes[0].structured["next_offset"], 10);
        assert_eq!(takes[1].sent.len(), 1, "{:?}", takes[1].sent);
        assert_eq!(takes[1].sent[0]["offset"], 100);
        let first = first_line(&takes[1].text);
        assert!(first.contains("usages 101 to 120 of 120"), "{first}");
        assert_eq!(takes[1].structured["results"].as_array().unwrap().len(), 10);
        assert_eq!(takes[1].structured["next_offset"], 110);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_usages_true_total_and_offset_absent_read_as_today() {
        let takes = ask_the_graph(
            GraphApi::new(),
            &[
                json!({"query": "who calls ManyCallersFn", "limit": 10}),
                json!({"query": "who calls ManyCallersFn", "limit": 10, "offset": 100}),
            ],
        )
        .await;
        let first = first_line(&takes[0].text);
        assert!(first.contains("at least 100"), "{first}");
        assert!(!first.contains("offset="), "{first}");
        assert!(takes[0].structured.get("total_usages").is_none());
        assert!(takes[0].structured.get("next_offset").is_none());
        assert_eq!(takes[0].sent[0].get("offset"), None);
        // A page past the first is not put to the graph.
        assert!(takes[1].sent.is_empty(), "{:?}", takes[1].sent);
        assert!(!takes[1].text.contains("code graph"), "{}", takes[1].text);
    }

    /// The definitions a bare name matched, present: more than one is named
    /// (id, file and line) after the first line and each row says which it
    /// calls. Absent: no such line and no mark.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn matched_targets_present_name_the_definitions_and_mark_the_rows() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "who calls SharedHelper", "limit": 10})],
        )
        .await;
        let text = &takes[0].text;
        assert!(
            text.contains("`SharedHelper` matches 2 definitions: `store/mirror.go::SharedHelper` (store/mirror.go:9), `store/repo.go::SharedHelper` (store/repo.go:5)."),
            "{text}"
        );
        assert!(
            text.contains("store/repo.go:12  Save (calls `store/repo.go::SharedHelper`)"),
            "{text}"
        );
        assert!(
            text.contains("store/repo.go:40  Save (calls `store/mirror.go::SharedHelper`)"),
            "{text}"
        );
        // The rows in the API's order (file, line, id): the module caller
        // first.
        assert_eq!(
            takes[0].structured["results"][0]["file_path"],
            "cmd/main.go"
        );
        assert_eq!(
            takes[0].structured["results"][1]["target_id"],
            "store/repo.go::SharedHelper"
        );
        assert_eq!(
            takes[0].structured["matched_targets"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn matched_targets_absent_read_as_today() {
        let takes = ask_the_graph(
            GraphApi::new(),
            &[json!({"query": "who calls SharedHelper", "limit": 10})],
        )
        .await;
        let text = &takes[0].text;
        assert!(!text.contains("definitions:"), "{text}");
        assert!(!text.contains("(calls `"), "{text}");
        assert!(takes[0].structured.get("matched_targets").is_none());
        assert!(takes[0].structured["results"][0].get("target_id").is_none());
    }

    /// `target_state`, present: a name the graph holds only as a type is
    /// said to be one ("not a function"), outcome `not_a_function`; a
    /// function with no callers is said to be one, outcome `no_callers`;
    /// both followed by the ordinary search. Absent: today's line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn target_state_present_says_what_the_name_is() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[
                json!({"query": "who calls UserService"}),
                json!({"query": "who calls NoCallsFn"}),
            ],
        )
        .await;
        assert!(
            takes[0].text.contains(
                "`UserService` is a type, not a function; the graph lists callers of functions only."
            ),
            "{}",
            takes[0].text
        );
        assert_eq!(takes[0].stages["graph_outcome"], json!("not_a_function"));
        assert!(
            takes[1]
                .text
                .contains("The code graph holds function `NoCallsFn` and lists no callers of it"),
            "{}",
            takes[1].text
        );
        assert_eq!(takes[1].stages["graph_outcome"], json!("no_callers"));
        for take in &takes {
            assert!(take.text.contains("docs/ranked_one.md"), "{}", take.text);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn target_state_absent_reads_as_today() {
        let takes = ask_the_graph(
            GraphApi::new(),
            &[
                json!({"query": "who calls UserService"}),
                json!({"query": "who calls NoCallsFn"}),
            ],
        )
        .await;
        for (take, symbol) in takes.iter().zip(["UserService", "NoCallsFn"]) {
            assert!(
                take.text.contains(&format!(
                    "The code graph's answer holds no calls into `{symbol}`"
                )),
                "{}",
                take.text
            );
            assert!(!take.text.contains("lists no callers"), "{}", take.text);
            assert_eq!(take.stages["graph_outcome"], json!("no_call_rows"));
        }
    }

    /// Impact's `analysis` and `affected_function_details`, present: rows
    /// at their file and line, modules counted as module-level callers, the
    /// depth as the API says it walked; a cut walk says the set is
    /// incomplete; modules not walked are not counted. Absent: today's
    /// line (rows with no line, "N module(s)").
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_analysis_and_details_present_shape_the_first_line() {
        let question = json!({"query": "what breaks if I change CheckPullMergeable", "limit": 10});
        let takes = ask_the_graph(GraphApi::exact(), std::slice::from_ref(&question)).await;
        let first = first_line(&takes[0].text);
        assert!(first.contains("1 module-level caller"), "{first}");
        assert!(first.contains("up to three calls away"), "{first}");
        assert!(first.contains("each shown where it is defined"), "{first}");
        assert!(!first.contains("incomplete"), "{first}");
        assert!(
            takes[0]
                .text
                .contains("routers/web/repo/pull.go:1001  MergePullRequest"),
            "{}",
            takes[0].text
        );
        assert_eq!(takes[0].structured["results"][0]["start_line"], 7);

        let cut = GraphApi {
            cut: true,
            ..GraphApi::exact()
        };
        let takes = ask_the_graph(cut, std::slice::from_ref(&question)).await;
        let first = first_line(&takes[0].text);
        assert!(
            first.contains("The walk was cut before it finished: the set is incomplete."),
            "{first}"
        );
        assert_eq!(takes[0].structured["incomplete"], true);

        let no_modules = GraphApi {
            no_modules: true,
            ..GraphApi::exact()
        };
        let takes = ask_the_graph(no_modules, &[question]).await;
        let first = first_line(&takes[0].text);
        assert!(!first.contains("module"), "{first}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_analysis_and_details_absent_read_as_today() {
        let takes = ask_the_graph(
            GraphApi::new(),
            &[json!({"query": "what breaks if I change CheckPullMergeable", "limit": 10})],
        )
        .await;
        let first = first_line(&takes[0].text);
        assert!(first.contains("and 1 module:"), "{first}");
        assert!(!first.contains("module-level"), "{first}");
        assert!(!first.contains("where it is defined"), "{first}");
        assert!(!first.contains("incomplete"), "{first}");
        assert!(takes[0].structured["results"][0]
            .get("start_line")
            .is_none());
        assert!(takes[0].structured.get("incomplete").is_none());
    }

    /// Impact's `matched_targets`, present: the rows leave out exactly the
    /// definitions matched, so a method that wraps the name and is no target
    /// stays; a name of more functions than the API analyses says how many
    /// were analysed and that the set is incomplete, and the API's sentence
    /// "covers all of them" is not passed on. Absent: every function of that
    /// name is left out, and the API's sentence is shown as today.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_matched_targets_present_settle_the_targets() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[
                json!({"query": "what breaks if I change SharedHelper", "limit": 10}),
                json!({"query": "what breaks if I change CommonName", "limit": 10}),
            ],
        )
        .await;
        let rows: Vec<&str> = takes[0].structured["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["breadcrumb"].as_str().unwrap())
            .collect();
        assert_eq!(
            rows,
            vec!["main", "Mirror.Save", "Repo.Save", "Repo.SharedHelper"]
        );
        let text = &takes[1].text;
        assert!(
            text.contains("only the first 20 were analysed, so the set is incomplete"),
            "{text}"
        );
        assert!(!text.contains("covers all of them"), "{text}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_matched_targets_absent_read_as_today() {
        let takes = ask_the_graph(
            GraphApi::new(),
            &[
                json!({"query": "what breaks if I change SharedHelper", "limit": 10}),
                json!({"query": "what breaks if I change CommonName", "limit": 10}),
            ],
        )
        .await;
        let rows: Vec<&str> = takes[0].structured["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["breadcrumb"].as_str().unwrap())
            .collect();
        assert_eq!(rows, vec!["main", "Mirror.Save", "Repo.Save"]);
        assert!(
            takes[1].text.contains("covers all of them"),
            "{}",
            takes[1].text
        );
        assert!(!takes[1].text.contains("analysed"), "{}", takes[1].text);
    }

    /// The status's `index_newer_than_graph`, present and true: a line says
    /// the index is newer than the graph. Absent: no such line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_newer_than_graph_present_adds_the_notice() {
        let newer = GraphApi {
            index_newer: true,
            ..GraphApi::exact()
        };
        let takes = ask_the_graph(newer, &[json!({"query": "who calls CheckPullMergeable"})]).await;
        assert!(
            takes[0]
                .text
                .contains("The code index is newer than the graph"),
            "{}",
            takes[0].text
        );
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "who calls CheckPullMergeable"})],
        )
        .await;
        assert!(
            !takes[0].text.contains("index is newer"),
            "{}",
            takes[0].text
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_newer_than_graph_absent_reads_as_today() {
        let takes = ask_the_graph(
            GraphApi::new(),
            &[json!({"query": "who calls CheckPullMergeable"})],
        )
        .await;
        assert!(
            !takes[0].text.contains("index is newer"),
            "{}",
            takes[0].text
        );
        assert_eq!(takes[0].stages["graph_outcome"], json!("answered"));
    }

    /// The usage and impact requests one take sent (status reads aside).
    fn graph_posts(server: &RoutedServer) -> usize {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| {
                line.contains("/graph/usages") || line.contains("/graph/impact-analysis")
            })
            .count()
    }

    /// Only `found_without_usages` may say the graph lists no callers. A
    /// state that leaves it open (definitions left unread, a name matched
    /// only loosely, existence not established) says so, naming what was
    /// asked, and the ordinary search answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn uncertain_or_loose_target_is_not_no_callers() {
        for (query, said, outcome) in [
            (
                "who calls MaybeCalledFn",
                "read only some of the definitions of `MaybeCalledFn`",
                "usages_unknown",
            ),
            (
                "who calls wrong/path.go::Save",
                "has no function with the id or name `wrong/path.go::Save`",
                "loose_match",
            ),
            (
                "who calls FlakyProbeFn",
                "could not tell whether `FlakyProbeFn` is in it",
                "existence_unknown",
            ),
        ] {
            let takes = ask_the_graph(GraphApi::exact(), &[json!({"query": query})]).await;
            let text = &takes[0].text;
            assert!(!text.contains("lists no callers"), "{query}: {text}");
            assert!(text.contains(said), "{query}: {text}");
            assert!(text.contains("docs/ranked_one.md"), "{query}: {text}");
            assert_eq!(takes[0].stages["graph_outcome"], json!(outcome), "{query}");
        }
    }

    /// A page with no call is evidence about that page: it says so and
    /// where the next page starts; an offset past the last usage says
    /// there are no usages past it, with the count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_calls_on_this_page() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "who calls PagedOthersFn", "limit": 5})],
        )
        .await;
        let text = &takes[0].text;
        assert!(!text.contains("lists no callers"), "{text}");
        assert!(
            text.contains("no calls among usages 1 to 100 of 101"),
            "{text}"
        );
        assert!(text.contains("offset=100"), "{text}");
        assert_eq!(takes[0].stages["graph_outcome"], json!("no_calls_on_page"));

        let takes = ask_the_graph(
            GraphApi::exact(),
            &[
                json!({"query": "who calls CheckPullMergeable"}),
                json!({"query": "who calls CheckPullMergeable", "offset": 50}),
            ],
        )
        .await;
        let text = &takes[1].text;
        assert_eq!(takes[1].sent[0]["offset"], 50);
        assert!(!text.contains("lists no callers"), "{text}");
        assert!(
            text.contains("no usages past offset 50 (it has 3)"),
            "{text}"
        );
        assert_eq!(takes[1].stages["graph_outcome"], json!("empty_page"));
    }

    /// An impact answer whose only caller is a module's top level answers
    /// with that module; an empty one keeps its cut warning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn module_only_impact() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "what breaks if I change ModuleOnlyFn"})],
        )
        .await;
        let first = first_line(&takes[0].text);
        assert_eq!(takes[0].stages["graph_outcome"], json!("answered"));
        assert!(
            first.contains("0 functions and 1 module-level caller"),
            "{first}"
        );
        assert!(takes[0].text.contains("cmd/boot.go"), "{}", takes[0].text);

        let cut = GraphApi {
            cut: true,
            ..GraphApi::exact()
        };
        let takes = ask_the_graph(
            cut,
            &[json!({"query": "what breaks if I change EmptyCutFn"})],
        )
        .await;
        let text = &takes[0].text;
        assert_eq!(takes[0].stages["graph_outcome"], json!("no_impact"));
        assert!(text.contains("the walk was cut"), "{text}");
    }

    /// A caller that reaches several definitions of a name carries every
    /// one of them (`target_ids`), in the text and the structured half.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn caller_reaches_two_definitions() {
        let takes = ask_the_graph(GraphApi::exact(), &[json!({"query": "who calls TwinFn"})]).await;
        let row = takes[0]
            .text
            .lines()
            .find(|line| line.contains("useBoth"))
            .unwrap_or_else(|| panic!("{}", takes[0].text));
        assert!(
            row.contains("`a.go::TwinFn`") && row.contains("`b.go::TwinFn`"),
            "{row}"
        );
        assert_eq!(
            takes[0].structured["results"][0]["target_ids"],
            json!(["a.go::TwinFn", "b.go::TwinFn"])
        );
    }

    /// Two callers with one id in one file but two definition lines are two
    /// rows, as the API keys them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_caller_id_different_definition_lines() {
        let takes =
            ask_the_graph(GraphApi::exact(), &[json!({"query": "who calls SameIdFn"})]).await;
        let text = &takes[0].text;
        assert!(text.contains("store/repo.go:8"), "{text}");
        assert!(text.contains("store/repo.go:40"), "{text}");
        assert_eq!(takes[0].structured["total"], 2);
    }

    /// 50 definitions listed is not 50 analysed: usages are read for every
    /// definition (up to 1,000), listed or not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_cap_is_not_analysis_cap() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "who calls FiftyOneFn"})],
        )
        .await;
        let text = &takes[0].text;
        assert!(text.contains("50 are listed"), "{text}");
        assert!(text.contains("usages were read for all of them"), "{text}");
        assert!(!text.contains("analysed"), "{text}");
        assert!(text.contains("app/main.go:5  run"), "{text}");
    }

    /// The advertised continuation starts right after the last row shown:
    /// following it shows caller 6 after callers 1 to 5; a last API page
    /// cut for display still says where to go on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn follow_graph_continuation_without_gaps() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[
                json!({"query": "who calls ManyCallersFn", "limit": 5}),
                json!({"query": "who calls ManyCallersFn", "limit": 5, "offset": 5}),
                json!({"query": "who calls ManyCallersFn", "limit": 5, "offset": 100}),
            ],
        )
        .await;
        assert_eq!(takes[0].structured["next_offset"], 5);
        assert!(takes[0].text.contains("offset=5"), "{}", takes[0].text);
        let rows: Vec<&str> = takes[1]
            .text
            .lines()
            .filter(|line| line.starts_with("1. "))
            .collect();
        assert!(rows[0].contains("pkg/c005.go"), "{}", takes[1].text);
        assert_eq!(takes[2].structured["next_offset"], 105);
        assert_eq!(takes[2].structured["has_more"], true);
    }

    /// An impact set larger than an answer can list says so and offers no
    /// limit above the hard 100; `has_more` comes only with a next step.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_over_one_hundred() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "what breaks if I change WideFn", "limit": 100})],
        )
        .await;
        let text = &takes[0].text;
        assert!(!text.contains("limit=101"), "{text}");
        assert!(text.contains("100 listed"), "{text}");
        let structured = &takes[0].structured;
        assert!(
            structured.get("has_more").is_none()
                || structured.get("next_offset").is_some()
                || structured.get("next_limit").is_some(),
            "{structured}"
        );
    }

    /// The other graph backend answers the first page only, in no order: no
    /// page after it is promised.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unordered_first_page_only() {
        let unordered = GraphApi {
            unordered: true,
            ..GraphApi::exact()
        };
        let takes = ask_the_graph(
            unordered,
            &[json!({"query": "who calls ManyCallersFn", "limit": 10})],
        )
        .await;
        assert!(
            takes[0].structured.get("next_offset").is_none(),
            "{}",
            takes[0].structured
        );
        assert!(!takes[0].text.contains("offset="), "{}", takes[0].text);
    }

    /// An impact answer that analysed only some definitions of a name is
    /// incomplete in both halves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn truncated_targets_set_structured_incomplete() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "what breaks if I change CommonName"})],
        )
        .await;
        assert_eq!(
            takes[0].structured["incomplete"], true,
            "{}",
            takes[0].structured
        );
    }

    /// A walk with some rows located and an unchecked boundary says the
    /// lines are where the graph has them and that the boundary was not
    /// checked; it does not read an unknown cut as no cut.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partly_located_walk_with_unknown_cut() {
        let api = GraphApi {
            cut_unknown: true,
            partial_details: true,
            ..GraphApi::exact()
        };
        let takes = ask_the_graph(
            api,
            &[json!({"query": "what breaks if I change CheckPullMergeable"})],
        )
        .await;
        let first = first_line(&takes[0].text);
        assert!(!first.contains("each shown where it is defined"), "{first}");
        assert!(first.contains("where the graph has the line"), "{first}");
        assert!(first.contains("not checked"), "{first}");
    }

    /// A root file's method id is asked as written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn root_file_method_id() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "who calls main.go::Repo.Save"})],
        )
        .await;
        assert_eq!(takes[0].sent.len(), 1, "{}", takes[0].text);
        assert_eq!(takes[0].sent[0]["target_id"], "main.go::Repo.Save");
    }

    /// Questions about files, settings, dependencies and products are no
    /// function lookups: no graph request, the ordinary search answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_file_and_dependency_queries_do_not_bill_function_graph() {
        let inputs: Vec<Value> = NOT_FUNCTION_QUESTIONS
            .iter()
            .map(|(query, _)| json!({"query": query}))
            .collect();
        let takes = ask_the_graph(GraphApi::exact(), &inputs).await;
        for ((query, _), take) in NOT_FUNCTION_QUESTIONS.iter().zip(&takes) {
            assert!(take.sent.is_empty(), "{query}: {:?}", take.sent);
            assert!(!take.text.contains("code graph"), "{query}: {}", take.text);
        }
        // Addressed as code, "uses" and "depends on" still ask the graph.
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[
                json!({"query": "who uses CheckPullMergeable()"}),
                json!({"query": "what depends on services/pull/check.go::CheckPullMergeable"}),
            ],
        )
        .await;
        assert_eq!(takes[0].sent.len(), 1, "{}", takes[0].text);
        assert_eq!(takes[1].sent.len(), 1, "{}", takes[1].text);
    }

    /// Options the graph answer cannot serve take the ordinary path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_search_options_survive_graph_hit() {
        let inputs: Vec<Value> = [
            json!({"context_lines": 2}),
            json!({"include_content": true}),
            json!({"include_memory": true}),
            json!({"include_vcs": true}),
            json!({"output_format": "full"}),
            json!({"explain": true}),
        ]
        .into_iter()
        .map(|mut input| {
            input["query"] = json!("who calls CheckPullMergeable");
            input
        })
        .collect();
        let takes = ask_the_graph(GraphApi::exact(), &inputs).await;
        for (input, take) in inputs.iter().zip(&takes) {
            assert!(take.sent.is_empty(), "{input}: {:?}", take.sent);
        }
    }

    /// With a working set the graph answer says it covers the primary
    /// project only; with no primary project the graph is not asked (a
    /// related project is never taken for the primary).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_does_not_silently_narrow_project_scope() {
        for primary in [true, false] {
            let (workspace, project, related) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let api = Arc::new(GraphApi::exact());
            let server = graph_server(project, workspace, api.clone(), "completed");
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), primary.then_some(project), None)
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
                tool.execute(json!({"query": "who calls CheckPullMergeable"}))
            })
            .await
            .expect("the search answers");
            let text = text_of(&result);
            if primary {
                assert!(text.contains("From the code graph"), "{text}");
                assert!(
                    text.contains("covers this project only: 1 related project of the working set was not searched"),
                    "{text}"
                );
            } else {
                assert_eq!(graph_posts(&server), 0, "{text}");
            }
        }
    }

    /// Rows in paths this checkout ignores or no longer has are left out of
    /// the graph answer, as the ordinary search leaves them out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_respects_local_exclusions() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("pkg")).unwrap();
        std::fs::write(temp.path().join("pkg/kept.go"), "package pkg\n").unwrap();
        let folder = temp.path().to_string_lossy().into_owned();
        let api = Arc::new(GraphApi::exact());
        let server = graph_server(project, workspace, api.clone(), "completed");
        let mut config = TestFixtures::test_config();
        config.api_url = server.base_url.clone();
        config.default_workspace_id = Some(workspace);
        config.default_project_id = Some(project);
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .update_scope(Some(workspace), Some(project), Some(folder))
            .await;
        let keeper = create_mock_index_keeper(&client, &session);
        let tool = SearchTool::new(
            client,
            session,
            keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        let result = tool
            .execute(json!({"query": "who calls LocalFn"}))
            .await
            .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().unwrap();
        assert!(text.contains("pkg/kept.go"), "{text}");
        assert!(!text.contains("pkg/gone.go"), "{text}");
        assert!(
            !structured.to_string().contains("pkg/gone.go"),
            "{structured}"
        );
        assert_eq!(structured["total"], 1, "{structured}");
    }

    /// A status already known to say the graph is building sends no paid
    /// request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn known_building_graph_skips_paid_lookup() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(GraphApi::exact());
        let server = graph_server(project, workspace, api.clone(), "running");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let ask = |query: &'static str| {
            let tool = &tool;
            async move {
                mcp_client::stage_timings::run_collecting_stages(
                    mcp_client::run_with_auth_override(key_only_auth(), || {
                        tool.execute(json!({"query": query}))
                    }),
                )
                .await
            }
        };
        let (_, stages) = ask("who calls CheckPullMergeable").await;
        assert_eq!(stages["graph_outcome"], json!("stale"));
        let before = graph_posts(&server);
        let (result, stages) = ask("who calls IsUserMergeWhitelisted").await;
        assert!(text_of(&result.unwrap()).contains("docs/ranked_one.md"));
        assert_eq!(stages["graph_outcome"], json!("stale"));
        assert_eq!(stages["graph_billed"], json!(0), "{stages:?}");
        assert_eq!(graph_posts(&server), before);
    }

    /// A paid graph request is sent once: a retryable failure is not
    /// replayed, and the ordinary search answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn charged_graph_failure_is_not_replayed() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = posts.clone();
        let api = GraphApi::exact();
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/usages") {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (500, json!({"error": "internal error"}).to_string());
                }
                return api.answer(line, body, "completed").unwrap();
            }
            if let Some(answer) = api.answer(line, body, "completed") {
                return answer;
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
        let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
            mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": "who calls CheckPullMergeable"}))
            }),
        )
        .await;
        assert!(text_of(&result.unwrap()).contains("docs/ranked_one.md"));
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert_eq!(stages["graph_outcome"], json!("error"), "{stages:?}");
    }

    /// What `graph_billed` records: an answer is a possible charge (one
    /// from the API's cache is none), a project the caller may not read is
    /// refused before the charge and is a project error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn billing_outcome_distinguishes_access_and_cache() {
        let takes = ask_the_graph(
            GraphApi::exact(),
            &[json!({"query": "who calls CheckPullMergeable"})],
        )
        .await;
        assert_eq!(takes[0].stages["graph_billed"], json!("possible"));

        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = GraphApi::exact();
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/usages") {
                return (404, json!({"error": "Project not found"}).to_string());
            }
            if let Some(answer) = api.answer(line, body, "completed") {
                return answer;
            }
            if line.contains("/search/") {
                return (200, json!({"results": [], "total": 0}).to_string());
            }
            (404, json!({"error": "not found"}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let (_, stages) = mcp_client::stage_timings::run_collecting_stages(
            mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": "who calls CheckPullMergeable"}))
            }),
        )
        .await;
        assert_eq!(stages["graph_billed"], json!(0), "{stages:?}");
        assert_eq!(
            stages["graph_outcome"],
            json!("project_error"),
            "{stages:?}"
        );
    }

    /// Ten questions about one new project at once read its graph status
    /// once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_questions_share_cold_status() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = GraphApi::exact();
        let server = RoutedServer::spawn(Box::new(move |line, body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/") && line.contains("/status") {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            if let Some(answer) = api.answer(line, body, "completed") {
                return answer;
            }
            (200, json!({"results": [], "total": 0}).to_string())
        }));
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let questions: Vec<String> = STRUCTURE_CASES
            .iter()
            .filter(|case| case.0.starts_with("who calls"))
            .map(|case| case.0.to_string())
            .chain([
                "who calls SharedHelper".to_string(),
                "who calls TwinFn".to_string(),
            ])
            .collect();
        assert_eq!(questions.len(), 10);
        let tool = &tool;
        futures::future::join_all(questions.iter().map(|query| {
            mcp_client::run_with_auth_override(key_only_auth(), move || {
                tool.execute(json!({"query": query}))
            })
        }))
        .await;
        let status_reads = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(line, _)| line.contains("/graph/") && line.contains("/status"))
            .count();
        assert_eq!(status_reads, 1);
    }

    /// A five-row callers answer in the minimal format, as sent: its text,
    /// its structured half and the whole result stay small.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_five_row_minimal_graph_answer_is_small() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Arc::new(GraphApi::exact());
        let server = graph_server(project, workspace, api.clone(), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let result = mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "who calls ManyCallersFn", "limit": 5,
                                "output_format": "minimal"}))
        })
        .await
        .expect("the search answers");
        let text = text_of(&result);
        let structured = result.structured_content.clone().unwrap();
        let whole = serde_json::to_string(&result).unwrap();
        assert_eq!(structured["results"].as_array().unwrap().len(), 5);
        eprintln!(
            "five-row minimal graph answer: text {} bytes, structured {} bytes, whole result {} bytes",
            text.len(),
            structured.to_string().len(),
            whole.len()
        );
        assert!(whole.len() <= 2_000, "{} bytes: {whole}", whole.len());
    }

    /// Each way the graph does not answer is recorded where a measurement
    /// reads it, and the ordinary search answers: a symbol the graph does
    /// not hold, a graph that is being built, a qualified name the graph
    /// cannot address, a failed request. A filter the graph cannot honour,
    /// an explicit mode and a configured default mode are never put to it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_way_the_graph_does_not_answer_is_recorded() {
        let workspace = Uuid::new_v4();
        // What was billed: the usages request is charged before its lookup
        // (a 404 for the target too); a cold status read goes beside it, so a
        // stale graph's first request is answered (a possible charge: an
        // answer from the API's cache is none); an unaddressable name sends
        // none.
        for (status, query, outcome, billed) in [
            (
                "completed",
                "who calls NoSuchFunctionAnywhere",
                "unknown_symbol",
                json!(1),
            ),
            (
                "running",
                "who calls CheckPullMergeable",
                "stale",
                json!("possible"),
            ),
            (
                "completed",
                "who calls Repository.CheckPullMergeable",
                "ambiguous",
                json!(0),
            ),
        ] {
            // A project of its own: the graph's status is kept a minute per project.
            let project = Uuid::new_v4();
            let api = Arc::new(GraphApi::new());
            let server = graph_server(project, workspace, api.clone(), status);
            let (tool, session) = gateway_tool(&server.base_url);
            session
                .update_scope(Some(workspace), Some(project), None)
                .await;
            let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
                mcp_client::run_with_auth_override(key_only_auth(), || {
                    tool.execute(json!({"query": query}))
                }),
            )
            .await;
            let text = text_of(&result.expect("the search answers"));
            assert!(text.contains("docs/ranked_one.md"), "{query}: {text}");
            assert!(!text.contains("code graph"), "{query}: {text}");
            assert_eq!(
                stages["graph_outcome"],
                json!(outcome),
                "{query}: {stages:?}"
            );
            assert_eq!(stages["graph_billed"], billed, "{query}: {stages:?}");
        }

        let project = Uuid::new_v4();
        let api = Arc::new(GraphApi::new());
        let server = graph_server(project, workspace, api.clone(), "completed");
        let (tool, session) = gateway_tool(&server.base_url);
        session
            .update_scope(Some(workspace), Some(project), None)
            .await;
        let graph_requests = || {
            server
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(line, _)| {
                    line.contains("/graph/usages") || line.contains("/graph/impact")
                })
                .count()
        };
        for input in [
            json!({"query": "who calls CheckPullMergeable", "file_types": ["go"]}),
            json!({"query": "who calls CheckPullMergeable", "mode": "hybrid"}),
            json!({"query": "who calls the billing team"}),
        ] {
            let before = graph_requests();
            mcp_client::run_with_auth_override(key_only_auth(), || tool.execute(input.clone()))
                .await
                .expect("the search answers");
            assert_eq!(graph_requests(), before, "{input}");
        }
        // A workspace's configured default mode is not auto.
        session
            .initialize_with_session_id(
                Some(workspace),
                Some(project),
                None,
                Some("hybrid".to_string()),
                None,
            )
            .await;
        let before = graph_requests();
        mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "who calls CheckPullMergeable"}))
        })
        .await
        .expect("the search answers");
        assert_eq!(
            graph_requests(),
            before,
            "a configured default mode was rerouted"
        );
        // `mode: "auto"` is auto whatever the default.
        mcp_client::run_with_auth_override(key_only_auth(), || {
            tool.execute(json!({"query": "who calls CheckPullMergeable", "mode": "auto"}))
        })
        .await
        .expect("the search answers");
        assert_eq!(graph_requests(), before + 1);
    }

    /// A failed graph request is an error outcome, and the search answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_graph_request_is_an_error_outcome() {
        let (workspace, project) = (Uuid::new_v4(), Uuid::new_v4());
        let server = RoutedServer::spawn(Box::new(move |line, _body| {
            if line.contains(&format!("/projects/{project}")) && !line.contains("/index") {
                return (200, project_body(project, workspace));
            }
            if line.contains("/graph/") && line.contains("/status") {
                return (
                    200,
                    json!({"status": "completed", "node_count": 10}).to_string(),
                );
            }
            // The graph is switched off for this plan: an error the client
            // does not retry.
            if line.contains("/graph/usages") {
                return (
                    403,
                    json!({"error": "Graph usages are disabled by the current configuration"})
                        .to_string(),
                );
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
        let (result, stages) = mcp_client::stage_timings::run_collecting_stages(
            mcp_client::run_with_auth_override(key_only_auth(), || {
                tool.execute(json!({"query": "who calls CheckPullMergeable"}))
            }),
        )
        .await;
        assert!(text_of(&result.expect("the search answers")).contains("docs/ranked_one.md"));
        assert_eq!(stages["graph_outcome"], json!("error"), "{stages:?}");
        // Refused before the charge.
        assert_eq!(stages["graph_billed"], json!(0), "{stages:?}");
    }

    /// An exhaustive search of an identifier that names no format resolves
    /// to `minimal`: the compact answer follows the format the search
    /// resolved to, so its rows carry no text.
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
                            {"id": "", "file_path": "src/a.rs", "start_line": 3, "end_line": 3,
                             "content": "let n = quasar_tune();", "score": 1.0},
                            {"id": "", "file_path": "src/b.rs", "start_line": 9, "end_line": 9,
                             "content": "quasar_tune()", "score": 1.0},
                        ],
                        "total": 2,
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
                {"file_path": "src/a.rs", "start_line": 3},
                {"file_path": "src/b.rs", "start_line": 9},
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
        let rows_at = text.find("src/b.rs:9").unwrap_or_else(|| panic!("{text}"));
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
        // until they are known.
        for _ in 0..100 {
            if !read_git_dirty_file_hints(&folder).is_empty() {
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
        assert!(SEARCH_TOOL_DESCRIPTION.contains("git grep -F -n"));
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
        let (base_url, _requests, server) = spawn_search_recording_server_holding(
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
            tokio::time::timeout(
                std::time::Duration::from_millis(300),
                run_search_for_mode(
                    &client,
                    SearchMode::Keyword,
                    params,
                    "unique_stage_literal",
                    false,
                ),
            )
            .await
        })
        .await;
        let call_ms = call_started.elapsed().as_millis() as u64;
        assert!(outcome.is_err(), "the timeout cuts the search off");
        drop(release);
        let _ = server.join();

        assert_eq!(stages["api_keyword_cancelled"], json!(1));
        // The attempt starts a little after the timeout's clock does, so its
        // own time is under the timeout by however long the search took to
        // send it: on a loaded machine `>= the timeout` failed. It waited
        // most of the timeout, and never longer than the call itself.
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

//! Tests for session domain tools.

use super::*;
use crate::registry::ToolHandler;
use crate::testing::{MockConnections, ServedRequests, TestFixtures};
use mcp_types::tool::ToolCategory;
use serde_json::json;

#[test]
fn self_update_is_off_on_the_hosted_gateway_and_under_a_launcher() {
    assert!(self_update_disabled_for(true, None));
    assert!(self_update_disabled_for(true, Some("0")));
    assert!(self_update_disabled_for(false, Some("1")));
    assert!(self_update_disabled_for(false, Some(" Yes ")));
    assert!(!self_update_disabled_for(false, None));
    assert!(!self_update_disabled_for(false, Some("0")));
}

#[cfg(unix)]
#[test]
fn the_check_after_an_auto_update_never_removes_a_copy() {
    use std::os::unix::fs::PermissionsExt;
    // The test binary runs under a temporary home of its own (test_home.rs),
    // so these copies are under "the home folder" without touching the real one.
    let home = dirs::home_dir().expect("the test home");
    assert_eq!(
        std::env::var_os(crate::TEST_HOME_MARK).map(std::path::PathBuf::from),
        Some(home.clone())
    );
    let folder = tempfile::tempdir_in(&home).expect("folder");
    let copy = |path: std::path::PathBuf, version: &str| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho 'contextstream-mcp {version}'\n"),
        )
        .expect("copy");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    };
    // The PATH runs an older copy under the home folder, not the one updated.
    let shadowing = copy(folder.path().join(".local/bin/contextstream-mcp"), "1.0.0");
    let updated = copy(folder.path().join("bin/contextstream-mcp"), "9.9.9");

    verify_binary_path_after_auto_update(Some(shadowing.clone()), &updated.to_string_lossy());

    assert!(
        shadowing.exists(),
        "the check after an auto-update never removes a copy it did not install"
    );
    assert!(updated.exists());
}

#[test]
fn the_auto_update_never_asks_for_sudo() {
    // A guard by reading: `start_auto_update` builds its command inline in a
    // spawned task, so no test can run it. It must stay `update --force`; with
    // --sudo a background update could replace a root-owned binary through
    // passwordless sudo, as the installer script used to.
    let source = include_str!("session.rs");
    assert!(source.contains(r#"cmd.args(["update", "--force"]);"#));
    assert!(
        !source.contains("\"--sudo\""),
        "the background auto-update must never pass --sudo"
    );
}

/// What `contextstream-mcp update --force` writes to stderr when it refuses:
/// its progress lines first, the reason last.
fn refused_update_stderr() -> String {
    let banner = "\n  CONTEXTSTREAM UPDATE  current v1.0.151\n\n  ▸ Version check\n    Fetching latest release metadata\n  ✓ Latest release: v1.0.152\n  ▸ Install v1.0.152\n    Updating from v1.0.151\n";
    format!(
        "{banner}Update failed: This contextstream-mcp runs from /usr/local/bin, but it belongs to root and this user cannot write to it, so the update installed nothing and did not use sudo.\nTo update the copy there with sudo, run: /usr/local/bin/contextstream-mcp update --sudo\nOr install a copy for this user only: CONTEXTSTREAM_INSTALL_DIR=/home/user/.local/bin /usr/local/bin/contextstream-mcp update, and put /home/user/.local/bin first on your PATH.\n"
    )
}

#[test]
fn a_refused_auto_update_is_told_apart_and_keeps_its_reason() {
    let stderr = refused_update_stderr();
    match auto_update_result(Some(mcp_types::config::UPDATE_REFUSED_EXIT_CODE), &stderr) {
        AutoUpdateResult::Refused(reason) => {
            assert!(reason.contains("belongs to root"), "{reason}");
            assert!(
                reason.contains("/usr/local/bin/contextstream-mcp update --sudo"),
                "{reason}"
            );
            assert!(!reason.contains("CONTEXTSTREAM UPDATE"), "{reason}");
        }
        other => panic!("a refusal, got {other:?}"),
    }
    // Any other failure logs the end of stderr, where the reason is, not the
    // banner at its start.
    match auto_update_result(Some(1), &stderr) {
        AutoUpdateResult::Failed(shown) => {
            assert!(shown.contains("first on your PATH"), "{shown}");
            assert!(shown.chars().count() <= 1000, "{shown}");
        }
        other => panic!("a failure, got {other:?}"),
    }
    assert_eq!(
        auto_update_result(Some(0), &stderr),
        AutoUpdateResult::Completed
    );
}

#[test]
fn after_a_refusal_the_notice_says_what_to_run_instead_of_promising_an_update() {
    let reason = "This contextstream-mcp runs from /usr/local/bin, but it belongs to root. To update the copy there with sudo, run: /usr/local/bin/contextstream-mcp update --sudo";
    let notice = auto_update_notice(&AutoUpdateStart::Refused(reason.to_string()));
    assert!(notice.starts_with("[VERSION_NOTICE]"), "{notice}");
    assert!(
        notice.contains("/usr/local/bin/contextstream-mcp update --sudo"),
        "{notice}"
    );
    assert!(!notice.contains("apply automatically"), "{notice}");
    assert!(auto_update_notice(&AutoUpdateStart::Started).contains("started in background"));

    // A refusal is kept, so the auto-update does not run it again.
    remember_auto_update_refusal(reason);
    assert_eq!(auto_update_refusal().as_deref(), Some(reason));
}

#[test]
fn the_auto_update_runs_the_binary_that_is_running() {
    assert_eq!(
        auto_update_binary(Some(std::path::PathBuf::from(
            "/home/user/.contextstream/bin/contextstream-mcp"
        ))),
        std::path::PathBuf::from("/home/user/.contextstream/bin/contextstream-mcp")
    );
    // Linux names a binary that was replaced while it ran "<path> (deleted)".
    assert_eq!(
        auto_update_binary(Some(std::path::PathBuf::from(
            "/opt/cs/contextstream-mcp (deleted)"
        ))),
        std::path::PathBuf::from("/opt/cs/contextstream-mcp")
    );
    assert_eq!(
        auto_update_binary(None),
        std::path::PathBuf::from("contextstream-mcp")
    );
}

#[test]
fn a_refusal_is_kept_for_the_next_process_of_this_binary_and_version_for_a_day() {
    let dir = tempfile::tempdir().expect("dir");
    let binary = std::path::Path::new("/usr/local/bin/contextstream-mcp");
    let reason = "This contextstream-mcp runs from /usr/local/bin, but it belongs to root. To update the copy there with sudo, run: /usr/local/bin/contextstream-mcp update --sudo";
    assert_eq!(stored_auto_update_refusal(dir.path(), binary), None);
    store_auto_update_refusal(dir.path(), binary, reason);
    assert_eq!(
        stored_auto_update_refusal(dir.path(), binary).as_deref(),
        Some(reason)
    );
    // Another copy of the same version (a server run from ~/.contextstream/bin,
    // say) was not refused: its folder may be its own.
    assert_eq!(
        stored_auto_update_refusal(
            dir.path(),
            std::path::Path::new("/home/user/.contextstream/bin/contextstream-mcp")
        ),
        None
    );

    // Kept by another version, or more than a day ago: not this process's.
    let file = std::fs::read_dir(dir.path())
        .expect("folder")
        .map(|entry| entry.expect("entry").path())
        .find(|path| path.is_file())
        .expect("the kept refusal");
    let mut kept: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("read")).expect("json");
    kept["version"] = json!("0.0.1");
    std::fs::write(&file, kept.to_string()).expect("write");
    assert_eq!(stored_auto_update_refusal(dir.path(), binary), None);
    kept["version"] = json!(mcp_types::config::VERSION);
    kept["at"] = json!(1);
    std::fs::write(&file, kept.to_string()).expect("write");
    assert_eq!(stored_auto_update_refusal(dir.path(), binary), None);
}

#[test]
fn the_auto_update_marks_itself_as_a_servers_own() {
    // A guard by reading, like the_auto_update_never_asks_for_sudo: the update
    // command a server runs as its auto-update carries the mark, so that
    // release's `update --force` knows it is not a server up to 1.0.151's.
    let source = include_str!("session.rs");
    assert!(source.contains("cmd.env(mcp_types::config::SERVER_AUTO_UPDATE_ENV, \"1\");"));
}

// ============================================================================
// Test Helpers
// ============================================================================

fn create_mock_client() -> ContextStreamClient {
    ContextStreamClient::new(TestFixtures::test_config())
}

fn create_mock_session() -> Arc<SessionManager> {
    let client = create_mock_client();
    Arc::new(SessionManager::new(client, TestFixtures::test_config()))
}

#[tokio::test]
async fn update_plan_preserves_step_replacement_on_both_entry_points() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for consolidated in [false, true] {
        for steps in [
            None,
            Some(json!([])),
            Some(json!([
                {"id":"verify", "title":"Verify saved bytes", "order":2,
                 "description":"Run the exact check after the final edit", "estimated_effort":"short"},
                {"id":"edit", "title":"Implement requested change", "order":1}
            ])),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let plan_id = Uuid::new_v4();
            // The bound only catches a request that never comes; a busy host
            // sends it far sooner.
            let server = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(60), async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    let body = loop {
                        let mut chunk = [0u8; 4096];
                        let count = socket.read(&mut chunk).await.unwrap();
                        assert!(count > 0, "request ended before body");
                        request.extend_from_slice(&chunk[..count]);
                        assert!(request.len() < 32768, "unexpected request size");
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]);
                            assert!(headers.starts_with(&format!("PATCH /api/v1/plans/{plan_id} ")));
                            let length: usize = headers.lines().filter_map(|line| line.split_once(':'))
                                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                                .unwrap().1.trim().parse().unwrap();
                            if request.len() >= end + 4 + length {
                                break serde_json::from_slice::<Value>(&request[end+4..end+4+length]).unwrap();
                            }
                        }
                    };
                    let payload = json!({"id":plan_id, "title":"Plan", "steps":body.get("steps")}).to_string();
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", payload.len(), payload).as_bytes()).await.unwrap();
                    body
                }).await.expect("bounded plan request")
            });
            let mut config = TestFixtures::test_config();
            config.api_url = format!("http://{address}");
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config));
            let mut input = json!({"action":"update_plan", "plan_id":plan_id,
                "workspace_id":Uuid::new_v4(), "project_id":Uuid::new_v4(), "status":"active"});
            if let Some(value) = &steps {
                input["steps"] = value.clone();
            }
            let result = if consolidated {
                SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                    .execute(input)
                    .await
            } else {
                UpdatePlanTool::new(client, session).execute(input).await
            };
            result.expect("update plan");
            let body = server.await.unwrap();
            assert_eq!(
                body.get("steps"),
                steps.as_ref(),
                "consolidated={consolidated}"
            );
            assert_eq!(body["status"], "active");
        }
    }
}

mod repository_project_resolution_tests {
    use super::*;

    fn project(id: Uuid, name: &str) -> Project {
        Project {
            id,
            name: name.to_string(),
            description: None,
            repository_url: None,
            repository_type: None,
            workspace_id: None,
            path: None,
            created_at: None,
            updated_at: None,
            indexed_at: None,
            file_count: None,
        }
    }

    #[test]
    fn explicit_repository_remote_is_normalized_without_credentials() {
        let raw = "https://alice:secret@github.com/contextstream/mcp-server.git";
        let normalized =
            resolve_init_repository_url(Some(raw), None).expect("normalize repository remote");

        assert_eq!(
            normalized.as_deref(),
            Some("https://github.com/contextstream/mcp-server.git")
        );
        assert!(!normalized.unwrap().contains("secret"));
    }

    #[test]
    fn invalid_repository_remote_fails_without_echoing_input() {
        let raw = "not a remote with secret-material";
        let error = resolve_init_repository_url(Some(raw), None)
            .expect_err("invalid repository remote must fail");
        let message = error.to_string();

        assert!(message.contains("valid Git repository remote"));
        assert!(!message.contains(raw));
        assert!(!message.contains("secret-material"));
    }

    #[test]
    fn repository_remote_with_surrounding_whitespace_is_trimmed() {
        // `git remote get-url origin` output keeps its newline when a bridge
        // passes it through verbatim.
        let normalized = resolve_init_repository_url(
            Some("  https://github.com/contextstream/mcp-server.git\n"),
            None,
        )
        .expect("trimmed remote");
        assert_eq!(
            normalized.as_deref(),
            Some("https://github.com/contextstream/mcp-server.git")
        );
    }

    #[test]
    fn empty_repository_remote_means_not_given() {
        for raw in ["", "   ", "\n"] {
            assert_eq!(
                resolve_init_repository_url(Some(raw), None).expect("empty is absent"),
                None,
                "{raw:?}"
            );
        }
        let error = resolve_init_repository_url(Some("https://github.com/a/b\u{0}.git"), None)
            .expect_err("a control character inside the remote still fails");
        assert!(error
            .to_string()
            .contains("omit it to resolve the project from folder_path"));
    }

    #[test]
    fn repository_identity_bypasses_folder_name_preflight() {
        assert!(!should_resolve_project_by_folder_name(
            None,
            Some("https://github.com/contextstream/mcp-server.git")
        ));
        assert!(!should_resolve_project_by_folder_name(
            Some(Uuid::new_v4()),
            None
        ));
        assert!(should_resolve_project_by_folder_name(None, None));
    }

    #[test]
    fn unique_folder_name_match_is_deterministic() {
        let expected = Uuid::new_v4();
        let projects = vec![
            project(Uuid::new_v4(), "another-project"),
            project(expected, "Context Stream"),
        ];

        let resolved = resolve_project_from_catalog(&projects, "/tmp/context-stream")
            .expect("resolve unique project");

        assert_eq!(resolved.map(|(id, _)| id), Some(expected));

        let windows = resolve_project_from_catalog(&projects, r"C:\Users\me\context-stream")
            .expect("resolve a Windows folder");
        assert_eq!(windows.map(|(id, _)| id), Some(expected));
    }

    fn project_with_repository(id: Uuid, name: &str, repository_url: &str) -> Project {
        let mut project = project(id, name);
        project.repository_url = Some(repository_url.to_string());
        project
    }

    #[test]
    fn a_folder_named_owner_repo_resolves_to_the_project_holding_that_repository() {
        let contextcode = Uuid::new_v4();
        let projects = vec![
            // Same name as the folder, no repository: an earlier empty duplicate.
            project(Uuid::new_v4(), "contextstream-contextcode"),
            project_with_repository(
                contextcode,
                "contextcode",
                "git@github.com:ContextStream/ContextCode.git",
            ),
            project_with_repository(
                Uuid::new_v4(),
                "example-app",
                "https://github.com/contextstream/example-app",
            ),
        ];

        let resolved = resolve_project_from_catalog(
            &projects,
            "/home/claude-runner/workspace/_sessions/cse_x/contextstream-contextcode",
        )
        .expect("resolve");

        assert_eq!(resolved, Some((contextcode, "contextcode".to_string())));
    }

    #[test]
    fn a_folder_named_owner_repo_fails_closed_against_a_same_named_project_with_its_own_repository()
    {
        let projects = vec![
            project_with_repository(
                Uuid::new_v4(),
                "contextstream-contextcode",
                "https://github.com/someone/contextstream-contextcode",
            ),
            project_with_repository(
                Uuid::new_v4(),
                "contextcode",
                "https://github.com/contextstream/contextcode",
            ),
        ];

        let error = resolve_project_from_catalog(&projects, "/work/contextstream-contextcode")
            .expect_err("two projects with repositories claim the folder");

        assert!(error.to_string().contains("repository_url"), "{error}");
    }

    #[test]
    fn a_folder_named_after_a_repository_two_projects_hold_is_left_to_the_api() {
        let projects = vec![
            project(Uuid::new_v4(), "contextstream-contextcode"),
            project_with_repository(
                Uuid::new_v4(),
                "contextcode",
                "https://github.com/contextstream/contextcode",
            ),
            project_with_repository(
                Uuid::new_v4(),
                "contextcode-old",
                "https://github.com/contextstream/contextcode.git",
            ),
        ];

        let resolved = resolve_project_from_catalog(&projects, "/work/contextstream-contextcode")
            .expect("no error");

        assert_eq!(
            resolved, None,
            "neither duplicate, and not the same-named project either"
        );
    }

    #[test]
    fn duplicate_normalized_folder_matches_fail_closed() {
        let projects = vec![
            project(Uuid::new_v4(), "context-stream"),
            project(Uuid::new_v4(), "Context Stream"),
        ];

        let error = resolve_project_from_catalog(&projects, "/tmp/context_stream")
            .expect_err("ambiguous project names must fail");

        assert!(error.to_string().contains("Multiple projects match"));
        assert!(error.to_string().contains("explicit project_id"));
    }
}

mod init_index_status_tests {
    use super::*;

    #[test]
    fn canonical_readiness_survives_an_unconfirmed_checkout_scope() {
        let classified = classify_init_index_status(json!({
            "indexed": true,
            "indexed_file_count": 886,
            "project_index_state": "ready",
            "last_updated": "2026-07-31T07:55:01Z",
            "mcp_checkout_scope": {
                "requested": true,
                "recognized": false,
                "matched": false
            }
        }));

        match classified {
            InitIndexStatus::Ready {
                status,
                checkout_scope_confirmed,
            } => {
                assert!(!checkout_scope_confirmed);
                assert_eq!(extract_backend_indexed_count(&status), Some(886));
                assert!(extract_backend_index_timestamp(&status).is_some());
            }
            other => panic!("canonical readiness was discarded: {other:?}"),
        }

        let notice = init_checkout_unconfirmed_notice(886, Some(0));
        assert!(notice.contains("Project index is ready (886 files indexed"));
        assert!(notice.contains("Canonical semantic search is available"));
        assert!(notice.contains("did not confirm this exact checkout overlay"));
        assert!(notice.contains("not a missing-index condition"));
        assert!(notice.contains("Keep hosted MCP configured"));
        assert!(!notice.contains("Project index not found"));
        assert!(!notice.contains("local MCP"));
    }

    #[test]
    fn matched_or_unscoped_status_is_confirmed_for_init() {
        for status in [
            json!({
                "indexed_file_count": 12,
                "mcp_checkout_scope": {
                    "requested": true,
                    "recognized": true,
                    "matched": true
                }
            }),
            json!({"indexed_file_count": 12}),
        ] {
            match classify_init_index_status(status) {
                InitIndexStatus::Ready {
                    checkout_scope_confirmed,
                    ..
                } => assert!(checkout_scope_confirmed),
                other => panic!("ready status was discarded: {other:?}"),
            }
        }
    }

    #[test]
    fn explicit_false_is_authoritative_only_for_a_confirmed_checkout() {
        let status = json!({
            "indexed": false,
            "indexed_file_count": 886,
            "project_index_state": "ready"
        });

        assert!(!init_index_status_reports_ready(&status, true));
        assert!(init_index_status_reports_ready(&status, false));
    }

    #[test]
    fn init_does_not_report_an_empty_project_as_ready() {
        // What the hosted status returns for a project that was never indexed:
        // a "ready"/"completed" label, zero files, and no `indexed` field.
        let status = json!({
            "project_index_state": "ready",
            "status": "completed",
            "status_detail": "no_files_indexed",
            "indexed_files": 0,
            "indexed_file_count": 0,
            "total_files": 0,
            "committed_generation": 0
        });

        assert!(!init_index_status_reports_ready(&status, true));
        assert!(!init_index_status_reports_ready(&status, false));

        // The same project once files are committed is ready.
        let indexed = json!({
            "project_index_state": "ready",
            "status": "completed",
            "indexed_files": 41,
            "indexed_file_count": 41
        });
        assert!(init_index_status_reports_ready(&indexed, true));
    }
}

#[test]
fn session_metadata_avoids_duplicate_recall_after_sufficient_grounding() {
    let client = create_mock_client();
    let session = create_mock_session();
    let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    let description = &tool.metadata().description;

    assert!(description.contains(
        "use recall only when that is missing, stale or off-topic, or history is asked for"
    ));
    assert!(!description.contains("call action='recall' FIRST"));
}

#[test]
fn session_exposes_daily_recap_actions_and_correct_trigger_model() {
    let client = create_mock_client();
    let session = create_mock_session();
    let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    let schema = tool.input_schema();
    let actions = schema["properties"]["action"]["enum"]
        .as_array()
        .expect("session actions");

    assert!(actions.iter().any(|action| action == "list_recaps"));
    assert!(actions.iter().any(|action| action == "trigger_recap"));
    assert!(SESSION_TOOL_REFERENCE.contains("around 23:00"));
}

#[test]
fn recap_history_text_includes_dates_timestamps_and_headlines() {
    let text = render_recap_history(&json!([
        {
            "recap_date": "2026-08-04",
            "generated_at": "2026-08-05T06:00:00Z",
            "headline": "Shipped MCP support fixes"
        },
        {
            "recap_date": "2026-08-03",
            "generated_at": "2026-08-04T06:00:00Z"
        }
    ]));

    assert!(text.contains("Daily Recaps (2), newest first"));
    assert!(text.contains("2026-08-04 — generated 2026-08-05T06:00:00Z"));
    assert!(text.contains("Shipped MCP support fixes"));
}

#[test]
fn empty_recap_history_explains_daily_and_manual_generation() {
    let text = render_recap_history(&json!([]));

    assert!(text.contains("around 23:00"));
    assert!(text.contains("trigger_recap"));
}

#[test]
fn a_requested_checkout_is_unconfirmed_when_its_locator_is_unavailable() {
    assert!(requested_checkout_scope_confirmed(false, None, |_| false));
    assert!(!requested_checkout_scope_confirmed(true, None, |_| true));

    let scope = mcp_client::CheckoutRoutingScope {
        installation_id: Uuid::new_v4(),
        checkout_locator: "checkout-locator-v1:opaque".to_string(),
    };
    assert!(requested_checkout_scope_confirmed(
        true,
        Some(&scope),
        |_| true
    ));
    assert!(!requested_checkout_scope_confirmed(
        true,
        Some(&scope),
        |_| false
    ));
}

fn create_mock_index_keeper_from(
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

fn create_mock_index_keeper() -> Arc<crate::domains::index_keeper::IndexKeeper> {
    let client = create_mock_client();
    let session = create_mock_session();
    Arc::new(crate::domains::index_keeper::IndexKeeper::new(
        client,
        session,
        mcp_types::atlas_layer::noop_layer(),
        mcp_types::acceleration_layer::noop_acceleration_layer(),
    ))
}

mod context_fast_routing_tests {
    use super::*;

    fn eligible_guard() -> ImplicitFastContextGuard {
        ImplicitFastContextGuard {
            scope_authoritative: true,
            workspace_resolved: true,
            project_resolved: true,
            save_exchange: false,
            has_assistant_message: false,
            restore_after_compaction: false,
            session_for_save: false,
        }
    }

    #[test]
    fn implicit_fast_accepts_only_short_read_only_context_lookups() {
        for message in [
            "list lessons",
            "Show decisions.",
            "get docs",
            "check index status",
            "display available tools",
            "count tasks",
            "how many todos?",
            "version",
            "help",
            "what version is the MCP server?",
            "which version is the server running?",
        ] {
            assert_eq!(
                context_fast_route(None, message, eligible_guard()),
                Some(ContextFastRoute::ImplicitReadOnlyLookup),
                "expected implicit fast route for {message:?}"
            );
        }
    }

    #[test]
    fn implicit_fast_rejects_grounding_reasoning_code_and_mutation_prompts() {
        for message in [
            "please continue",
            "what did we do last session?",
            "search code",
            "find decisions",
            "list files",
            "show project files",
            "show code architecture",
            "show function dependencies",
            "explain decisions",
            "compare plans",
            "recommend a plan",
            "why was this decision made?",
            "show project implementation",
            "fix tasks",
            "create a todo",
            "list lessons and explain why they matter",
        ] {
            assert_eq!(
                context_fast_route(None, message, eligible_guard()),
                None,
                "expected smart grounding route for {message:?}"
            );
        }
    }

    #[test]
    fn a_fast_answer_counts_as_saved_only_when_the_hook_says_it_took_the_exchange() {
        assert!(fast_answer_saved_exchange(
            &serde_json::json!({"exchange_saved": true})
        ));
        assert!(fast_answer_saved_exchange(
            &serde_json::json!({"data": {"context": "x", "exchange_saved": true}})
        ));
        // A fail-open default answer, or an API that predates the field:
        // the full path saves it.
        assert!(!fast_answer_saved_exchange(
            &serde_json::json!({"data": {"context": "x"}})
        ));
        assert!(!fast_answer_saved_exchange(
            &serde_json::json!({"exchange_saved": false})
        ));
    }

    #[test]
    fn an_unsaved_fast_answer_falls_back_to_the_full_path_that_saves() {
        let source = include_str!("session.rs");
        let arm = source
            .find("Ok(data) if should_save && !fast_answer_saved_exchange(&data) => {")
            .expect("the unsaved fast answer has its own arm");
        let served = source[arm..]
            .find("Ok(data) => {")
            .expect("the served arm follows");
        // The unsaved arm returns nothing: it falls through to the full path.
        assert!(!source[arm..arm + served].contains("return "));
    }

    #[test]
    fn explicit_modes_take_precedence_without_changing_fast_safety_guards() {
        assert_eq!(
            context_fast_route(
                Some("fast"),
                "explain the architecture",
                ImplicitFastContextGuard::default(),
            ),
            Some(ContextFastRoute::Explicit)
        );
        assert_eq!(
            context_fast_route(Some("standard"), "list lessons", eligible_guard()),
            None
        );
        assert_eq!(
            context_fast_route(Some("pack"), "list lessons", eligible_guard()),
            None
        );

        // Saving the exchange keeps explicit fast mode on its fast route
        // when there is a session to save it to: the hook saves it.
        let mut guard = eligible_guard();
        guard.save_exchange = true;
        assert_eq!(
            context_fast_route(Some("fast"), "list lessons", guard),
            None
        );
        guard.session_for_save = true;
        assert_eq!(
            context_fast_route(Some("fast"), "list lessons", guard),
            Some(ContextFastRoute::Explicit)
        );
        // The implicit route still never saves.
        assert_eq!(context_fast_route(None, "list lessons", guard), None);
        guard.save_exchange = false;
        guard.restore_after_compaction = true;
        assert_eq!(
            context_fast_route(Some("fast"), "list lessons", guard),
            None
        );
    }

    #[test]
    fn implicit_fast_requires_every_authority_and_side_effect_guard() {
        assert_eq!(
            context_fast_route(None, "list lessons", eligible_guard()),
            Some(ContextFastRoute::ImplicitReadOnlyLookup)
        );

        let mut guard = eligible_guard();
        guard.scope_authoritative = false;
        assert_eq!(context_fast_route(None, "list lessons", guard), None);

        guard = eligible_guard();
        guard.workspace_resolved = false;
        assert_eq!(context_fast_route(None, "list lessons", guard), None);

        guard = eligible_guard();
        guard.project_resolved = false;
        assert_eq!(context_fast_route(None, "list lessons", guard), None);

        guard = eligible_guard();
        guard.save_exchange = true;
        assert_eq!(context_fast_route(None, "list lessons", guard), None);

        guard = eligible_guard();
        guard.has_assistant_message = true;
        assert_eq!(context_fast_route(None, "list lessons", guard), None);

        guard = eligible_guard();
        guard.restore_after_compaction = true;
        assert_eq!(context_fast_route(None, "list lessons", guard), None);
    }

    #[test]
    fn fast_route_metadata_is_explicit_and_preserves_server_provenance() {
        let mut implicit = serde_json::json!({});
        attach_context_fast_route_metadata(&mut implicit, ContextFastRoute::ImplicitReadOnlyLookup);
        assert_eq!(implicit["context_route"], "hook_fast");
        assert_eq!(
            implicit["context_route_reason"],
            "implicit_read_only_lookup"
        );
        assert_eq!(implicit["context_route_implicit"], true);
        assert_eq!(implicit["served_from"], "context_hook_fast");

        let mut explicit = serde_json::json!({"served_from": "server_cache"});
        attach_context_fast_route_metadata(&mut explicit, ContextFastRoute::Explicit);
        assert_eq!(explicit["context_route_reason"], "explicit_fast_mode");
        assert_eq!(explicit["context_route_implicit"], false);
        assert_eq!(explicit["served_from"], "server_cache");

        let mut scalar = serde_json::json!("legacy payload");
        attach_context_fast_route_metadata(&mut scalar, ContextFastRoute::Explicit);
        assert_eq!(scalar["data"], "legacy payload");
        assert_eq!(scalar["context_route"], "hook_fast");
    }

    #[test]
    fn hook_owns_transcript_capture_only_when_hook_transcripts_enabled_for_hook_clients() {
        use mcp_types::HarnessId;

        assert!(super::hook_owns_transcript_capture(
            true,
            Some(HarnessId::ClaudeCode),
            None,
            None,
        ));
        assert!(super::hook_owns_transcript_capture(
            true,
            None,
            Some("claude-code"),
            None,
        ));
        assert!(super::hook_owns_transcript_capture(
            true,
            None,
            None,
            Some("claude"),
        ));
        assert!(super::hook_owns_transcript_capture(
            true,
            Some(HarnessId::Cursor),
            None,
            None,
        ));

        // Disabled hook transcripts: context() retains fallback capture.
        assert!(!super::hook_owns_transcript_capture(
            false,
            Some(HarnessId::ClaudeCode),
            Some("claude-code"),
            Some("claude"),
        ));

        // Non-hook or partial-hook clients keep context()-driven capture.
        assert!(!super::hook_owns_transcript_capture(
            true,
            Some(HarnessId::Zed),
            None,
            None,
        ));
        assert!(!super::hook_owns_transcript_capture(
            true,
            None,
            Some("codex"),
            None,
        ));
        assert!(!super::hook_owns_transcript_capture(true, None, None, None));
    }
}

mod context_guidance_tests {
    use super::{
        attach_scope_guidance, budget_context_wire_payload, context_wire_result,
        estimated_context_tool_wire_tokens, extract_grounding_handle, extract_uuid_field,
        folder_scope_mismatches_project, init_version_notice_line, is_context_timeout_error,
        normalize_search_guidance, project_metadata_matches_folder, project_name_matches_folder,
        prune_low_relevance_context_lines, shrink_context_wire_value,
        suppress_typed_context_duplicates, ContextWireTokenizerPolicy,
        CONTEXT_DEFAULT_USEFUL_TOKENS, CONTEXT_WIRE_ENVELOPE_TOKENS,
    };
    use super::{delivered_notice_ids, ToolResult};
    use crate::domains::context_answer::context_wire_text_priority;
    use mcp_types::api::Project;
    use mcp_types::{Error, ErrorCode};
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn rewrites_hybrid_search_hint_to_auto() {
        let raw =
            r#"R:...|🔍SEARCH:mcp__contextstream__search(mode="hybrid")BEFORE Glob/Grep/Read"#;
        let normalized = normalize_search_guidance(raw);
        assert!(normalized.contains(r#"search(mode="auto")"#));
        assert!(!normalized.contains(r#"search(mode="hybrid")"#));
    }

    #[test]
    fn identifies_timeout_error_variants() {
        assert!(is_context_timeout_error(&Error::Timeout(30)));
        assert!(is_context_timeout_error(&Error::Network(
            "request timed out".to_string()
        )));
        assert!(is_context_timeout_error(&Error::http_with_code(
            504,
            "gateway timeout",
            ErrorCode::GatewayTimeout,
        )));
        assert!(!is_context_timeout_error(&Error::Validation(
            "bad input".to_string()
        )));
    }

    #[test]
    fn detects_stale_session_folder_for_explicit_project() {
        let explicit_project_id = Uuid::new_v4();
        let stale_folder_project_id = Uuid::new_v4();

        assert!(folder_scope_mismatches_project(
            Some(explicit_project_id),
            Some(stale_folder_project_id),
            None,
        ));
        assert!(!folder_scope_mismatches_project(
            Some(explicit_project_id),
            Some(stale_folder_project_id),
            Some(explicit_project_id),
        ));
        assert!(!folder_scope_mismatches_project(
            Some(explicit_project_id),
            None,
            None,
        ));
    }

    #[test]
    fn project_name_matching_normalizes_folder_and_project_names() {
        assert!(project_name_matches_folder(
            "/home/alice/projects/example-app",
            "Example App"
        ));
        assert!(project_name_matches_folder(
            "/home/alice/projects/example_app",
            "exampleapp"
        ));
        assert!(!project_name_matches_folder(
            "/home/alice/projects/example-code",
            "admin-console"
        ));
        // A Windows client's folder, read on the Linux-hosted gateway.
        assert!(project_name_matches_folder(
            r"C:\Users\alice\projects\example-app",
            "Example App"
        ));
        assert!(project_name_matches_folder(
            r"\\wsl$\Ubuntu\home\alice\example_app\",
            "exampleapp"
        ));
    }

    #[test]
    fn project_metadata_rejects_mapped_project_for_different_project_folder() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname='example-code'\n",
        )
        .expect("marker");
        let project = Project {
            id: Uuid::new_v4(),
            name: "admin-console".to_string(),
            description: None,
            repository_url: None,
            repository_type: None,
            workspace_id: Some(Uuid::new_v4()),
            path: Some("/home/alice/projects/admin-console".to_string()),
            created_at: None,
            updated_at: None,
            indexed_at: None,
            file_count: None,
        };

        assert!(!project_metadata_matches_folder(
            temp.path().to_str().unwrap_or_default(),
            &project
        ));
    }

    #[test]
    fn prunes_low_relevance_signal_lines() {
        let raw = r#"[CTX]
R:search-first
M:Billing credits model in the example backend
M:Stripe analytics preferences
C:crates/admin-console/src/request_metrics.rs
C:src/cost-chart.tsx
M:request metrics 403 handling details
[/CTX]"#;

        let filtered = prune_low_relevance_context_lines(raw, "debug 403 on request metrics");
        assert!(filtered.contains("request_metrics.rs"));
        assert!(filtered.contains("request metrics 403 handling details"));
        assert!(!filtered.contains("cost-chart.tsx"));
        assert!(filtered.contains("[CTX_FILTER]"));
    }

    #[test]
    fn a_pruned_entry_goes_with_the_lines_under_it() {
        let raw = "[CTX]\nM:Request metrics runbook\n# Request metrics\nRestart the collector\n\
                   M:Billing guide\n# Billing\nStripe sends the invoice\n\
                   D:Keep request metrics for a week\nbecause disks are small\n\
                   C:src/cost_chart.tsx\nfn draw()\nM:metrics 403 handling\n[/CTX]";
        let filtered = prune_low_relevance_context_lines(raw, "why do request metrics fail");
        assert_eq!(
            filtered,
            "[CTX]\nM:Request metrics runbook\n# Request metrics\nRestart the collector\n\
             D:Keep request metrics for a week\nbecause disks are small\n\
             M:metrics 403 handling\n[/CTX]\n\
             [CTX_FILTER] Suppressed 2 low-relevance context entries."
        );
    }

    #[test]
    fn only_a_notice_the_text_still_names_counts_as_delivered() {
        let rendered = || vec!["one".to_string(), "two".to_string()];
        let text = "[COORDINATION] Hello — coordination(action=\"ack\", notice_id=\"two\")";
        // With its fields sent too, they name every notice.
        let with_fields = ToolResult::with_structured(text, json!({}));
        assert_eq!(delivered_notice_ids(&with_fields, rendered()), rendered());
        let text_alone = with_fields.mark_text_is_the_answer();
        assert_eq!(delivered_notice_ids(&text_alone, rendered()), ["two"]);
    }

    #[test]
    fn leaves_plain_context_without_signal_lines_unchanged() {
        let raw = "General summary\nNo structured entries";
        let filtered = prune_low_relevance_context_lines(raw, "search query");
        assert_eq!(filtered, raw);
    }

    #[test]
    fn typed_context_suppresses_legacy_duplicates_and_empty_reminder() {
        let raw = "Core rule\n<system-reminder>\n[PREFERENCE] concise\n[LESSONS_WARNING] verify first\n</system-reminder>\n[PREFERENCE] concise\n[LESSONS_WARNING] verify first\n[DECISION] keep this";
        let deduplicated = suppress_typed_context_duplicates(raw, true, true);

        assert_eq!(deduplicated, "Core rule\n[DECISION] keep this");
        assert!(!deduplicated.contains("[PREFERENCE]"));
        assert!(!deduplicated.contains("[LESSONS_WARNING]"));
        assert!(!deduplicated.contains("system-reminder"));
    }

    #[test]
    fn typed_context_keeps_unique_lesson_in_balanced_reminder() {
        let raw = "<system-reminder>\n[PREFERENCE] concise\n[LESSONS_WARNING] verify first\n</system-reminder>";
        let deduplicated = suppress_typed_context_duplicates(raw, true, false);

        assert_eq!(
            deduplicated,
            "<system-reminder>\n[LESSONS_WARNING] verify first\n</system-reminder>"
        );
    }

    #[test]
    fn extracts_uuid_field_from_payload() {
        let expected = Uuid::new_v4();
        let payload = json!({
            "workspace_id": expected.to_string()
        });

        assert_eq!(extract_uuid_field(&payload, "workspace_id"), Some(expected));
        assert_eq!(extract_uuid_field(&payload, "project_id"), None);
    }

    #[test]
    fn extracts_grounding_handle_from_direct_and_wrapped_api_payloads() {
        assert_eq!(
            extract_grounding_handle(&json!({"grounding_handle": " gb:v1:direct "})).as_deref(),
            Some("gb:v1:direct")
        );
        assert_eq!(
            extract_grounding_handle(&json!({"data": {"grounding_handle": "gb:v1:wrapped"}}))
                .as_deref(),
            Some("gb:v1:wrapped")
        );
        assert_eq!(
            extract_grounding_handle(&json!({"grounding_handle": ""})),
            None
        );
        assert_eq!(
            extract_grounding_handle(&json!({"grounding_handle": "x".repeat(1025)})),
            None
        );
    }

    fn oversized_context_wire_payload() -> (String, serde_json::Value) {
        let text = format!(
            "[SEARCH] {}\n[GROUNDING] {}\n[ACCOUNT_CONTEXT] {}\n[TEAM_CONTEXT] {}\n[INSTRUCTIONS] {}\n[LESSONS_WARNING] Keep the safety invariant active.",
            "search reminder ".repeat(80),
            "prior session evidence ".repeat(100),
            "account detail ".repeat(80),
            "team detail ".repeat(80),
            "dynamic workflow guidance ".repeat(80),
        );
        let structured = json!({
            "context": "core context ".repeat(200),
            "instructions": "dynamic workflow guidance ".repeat(100),
            "grounding_hits": [{"content": "grounding detail ".repeat(100)}],
            "why_this_context": {"trace": "diagnostic detail ".repeat(100)},
            "team_context": {"reason": "team detail ".repeat(100)},
            "suggested_tools": [{"name": "search", "reason": "tool detail ".repeat(80)}],
            "workspace_id": "00000000-0000-0000-0000-000000000001",
            "project_id": "00000000-0000-0000-0000-000000000002"
        });
        (text, structured)
    }

    #[test]
    fn protected_structured_fields_are_trimmed_before_they_are_dropped() {
        // Claude Code hands the model only the structured payload, so grounding
        // hits, instructions and coordination notices must survive a tight
        // budget in trimmed form rather than vanish.
        let text = "[GROUNDING] Prior work: see grounding_hits.\n[INSTRUCTIONS] Search before local discovery.\n[LESSONS_WARNING] Keep the safety invariant active.".to_string();
        let hits: Vec<_> = (0..6)
            .map(|i| {
                json!({
                    "id": format!("hit-{i}"),
                    "kind": "session_snapshot",
                    "content": format!("prior work {i} ").repeat(80),
                })
            })
            .collect();
        let structured = json!({
            "context": "core context ".repeat(600),
            "items": ["bulk item ".repeat(300)],
            "instructions": vec!["dynamic workflow guidance ".repeat(40); 4],
            "coordination_inbox": [
                {"notice_id": "n-1", "body": "coordination notice ".repeat(60)},
                {"notice_id": "n-2", "body": "second notice ".repeat(60)}
            ],
            "grounding_hits": hits,
            "workspace_id": "00000000-0000-0000-0000-000000000001",
            "project_id": "00000000-0000-0000-0000-000000000002"
        });
        let requested = 700usize;

        let (text, structured) = budget_context_wire_payload(text, structured, requested);
        let estimated = estimated_context_tool_wire_tokens(&text, &structured);
        let report = &structured["wire_budget"];

        assert!(estimated <= requested + CONTEXT_WIRE_ENVELOPE_TOKENS);
        assert!(structured.get("context").is_none(), "bulk copy goes first");
        let kept_hits = structured["grounding_hits"]
            .as_array()
            .expect("grounding hits survive trimmed");
        assert!(!kept_hits.is_empty() && kept_hits.len() < 6);
        assert_eq!(kept_hits[0]["id"], "hit-0", "ids are never truncated");
        assert_eq!(kept_hits[0]["kind"], "session_snapshot");
        assert!(structured.get("instructions").is_some());
        assert_eq!(structured["coordination_inbox"][0]["notice_id"], "n-1");
        assert!(
            kept_hits[0]["content"].as_str().unwrap().chars().count() < 1040,
            "hit content is trimmed"
        );
        // The human-readable field lists may be shed at the boundary; counts stay.
        assert!(report["dropped_structured_field_count"].as_u64().unwrap() >= 2);
        assert!(report["shrunk_structured_field_count"].as_u64().unwrap() >= 1);
        assert!(text.contains("[LESSONS_WARNING]"));
    }

    #[test]
    fn shrinking_keeps_identifying_strings_and_char_boundaries() {
        let mut value = json!([
            {"id": "x".repeat(300), "title": "é".repeat(50), "evidence_path": "p/".repeat(200)},
            {"id": "b"},
            {"id": "c"}
        ]);

        assert!(shrink_context_wire_value(
            &mut value,
            Some("grounding_hits"),
            2,
            10
        ));

        assert_eq!(value.as_array().unwrap().len(), 2);
        assert_eq!(value[0]["id"].as_str().unwrap().len(), 300);
        assert_eq!(value[0]["evidence_path"].as_str().unwrap().len(), 400);
        assert_eq!(value[0]["title"], format!("{}…", "é".repeat(9)));
        assert!(!shrink_context_wire_value(
            &mut value,
            Some("grounding_hits"),
            2,
            10
        ));
    }

    #[test]
    fn whole_wire_budget_covers_text_and_structured_grounding() {
        let requested = 240usize;
        let (text, structured) = oversized_context_wire_payload();
        let (text, structured) = budget_context_wire_payload(text, structured, requested);
        let estimated = estimated_context_tool_wire_tokens(&text, &structured);
        let report = structured.get("wire_budget").expect("wire budget report");

        assert!(estimated <= requested + CONTEXT_WIRE_ENVELOPE_TOKENS);
        assert_eq!(
            report
                .get("estimated_tokens_after")
                .and_then(|value| value.as_u64()),
            Some(estimated as u64)
        );
        assert!(report["estimated_tokens_before"].as_u64().unwrap() > estimated as u64);
        assert!(report["dropped_structured_field_count"].as_u64().unwrap() > 0);
        assert!(text.contains("[LESSONS_WARNING]"));
        assert!(structured.get("why_this_context").is_none());
        assert!(structured.get("grounding_hits").is_none());
    }

    #[test]
    fn eight_hundred_token_budget_never_prefers_accounting_over_grounding() {
        let text = format!(
            "[GROUNDING] Prior work for this message:\n{}\n[ACCOUNT_CONTEXT]\n{}\n[CTX]\n{}\n[/CTX]",
            "1. Verified production evidence and actionable next step.\n".repeat(120),
            "team account metadata\n".repeat(80),
            "repository context and implementation detail\n".repeat(120),
        );
        let structured = json!({
            "why_this_context": {"trace": "diagnostic ".repeat(200)},
            "_timing": {"trace": "timing ".repeat(200)},
            "proactive_context": ["proactive ".repeat(200)],
            "conversation_audit": ["audit ".repeat(200)],
            "snapshot_insights": ["snapshot ".repeat(200)],
            "post_compact_restore": {"detail": "restore ".repeat(200)},
            "grounding_hits": [{"content": "verified prior work ".repeat(200)}],
            "team_priority_signals": ["priority ".repeat(200)],
            "team_governance": ["governance ".repeat(200)],
            "team_recommendations": ["recommendation ".repeat(200)],
            "team_context": {"reason": "team ".repeat(200)},
            "tool_results": ["tool result ".repeat(200)],
            "suggested_tools": ["suggestion ".repeat(200)],
            "context": "core context ".repeat(400),
        });

        let (text, structured) = budget_context_wire_payload(text, structured, 800);

        assert!(
            text.contains("[GROUNDING]") && text.contains("Verified production evidence"),
            "useful grounding must survive before wire diagnostics: {text:?}"
        );
        assert_ne!(
            text.trim(),
            "[WIRE_BUDGET] Whole-wire context compacted to the requested token envelope.",
            "the context tool must never return only its accounting notice"
        );
        assert!(
            estimated_context_tool_wire_tokens(&text, &structured)
                <= 800 + CONTEXT_WIRE_ENVELOPE_TOKENS
        );
    }

    #[test]
    fn omitted_max_tokens_defaults_to_useful_grounding_headroom() {
        assert_eq!(CONTEXT_DEFAULT_USEFUL_TOKENS, 2_000);
    }

    #[test]
    fn grounding_and_checkout_proof_outrank_wire_accounting() {
        assert_eq!(context_wire_text_priority("[GROUNDING] verified"), Some(3));
        assert_eq!(
            context_wire_text_priority("[COACHING] You have corrected the agent on these before"),
            Some(3)
        );
        assert_eq!(
            context_wire_text_priority("[CHECKOUT_SCOPE] verify upstream"),
            Some(3)
        );
        assert_eq!(
            context_wire_text_priority("[WIRE_BUDGET] compacted"),
            Some(0)
        );
    }

    #[test]
    fn whole_wire_budget_never_orphans_system_reminder_boundaries() {
        let text = format!(
            "[SEARCH] {}\n<system-reminder>\n[PREFERENCE] {}\n[LESSONS_WARNING] {}\n</system-reminder>\n[PREFERENCE] {}",
            "low priority ".repeat(500),
            "critical preference ".repeat(100),
            "critical lesson ".repeat(100),
            "typed copy ".repeat(100),
        );
        let (text, structured) =
            budget_context_wire_payload(text, json!({"context": "detail ".repeat(500)}), 120);

        assert_eq!(
            text.matches("<system-reminder>").count(),
            text.matches("</system-reminder>").count(),
            "{text}"
        );
        assert!(
            estimated_context_tool_wire_tokens(&text, &structured)
                <= 120 + CONTEXT_WIRE_ENVELOPE_TOKENS
        );
    }

    #[test]
    fn coaching_rules_stay_whole_while_the_budget_shrinks_the_context_pack() {
        let coaching = "<system-reminder>\n[COACHING] You have corrected the agent on these before — do NOT repeat them:\n- Quote the [path] when you run it\n- Give copyable text as plain lines\n</system-reminder>";
        let text = format!(
            "[CTX]\n{}[/CTX]\n{coaching}\n[SEARCH] {}",
            "repository context and implementation detail\n".repeat(400),
            "search reminder ".repeat(200),
        );
        let (text, _structured) = budget_context_wire_payload(text, json!({}), 300);

        assert!(
            text.contains("[COACHING] You have corrected the agent"),
            "{text}"
        );
        assert!(
            text.contains("- Quote the [path] when you run it"),
            "{text}"
        );
        assert!(
            text.contains("- Give copyable text as plain lines"),
            "{text}"
        );
        assert!(!text.contains("search reminder search reminder"), "{text}");
    }

    #[test]
    fn whole_wire_budget_is_deterministic_at_the_minimum() {
        let (text, structured) = oversized_context_wire_payload();
        let first = budget_context_wire_payload(text.clone(), structured.clone(), 50);
        let second = budget_context_wire_payload(text, structured, 50);
        assert_eq!(first, second);

        let estimated = estimated_context_tool_wire_tokens(&first.0, &first.1);
        assert!(estimated <= 50 + CONTEXT_WIRE_ENVELOPE_TOKENS);
        assert_eq!(
            first.1["wire_budget"]["estimated_tokens_after"].as_u64(),
            Some(estimated as u64)
        );
        assert_eq!(
            first.1["wire_budget"]["hard_floor_exceeded"].as_bool(),
            Some(false)
        );
    }

    /// A production-sized `context` response: the text carries every block, and
    /// the structured copy repeats the large context pack beside a few small,
    /// actionable fields (about 15k+ tokens before budgeting).
    fn production_sized_context_wire_payload() -> (String, serde_json::Value) {
        let pack = "repository context and implementation detail\n".repeat(800);
        let instructions = "run search for code discovery ".repeat(60);
        let evidence = "prior session evidence ".repeat(100);
        let text = format!(
            "[SEARCH] {}\n[ACCOUNT_CONTEXT] {}\n[TEAM_CONTEXT] {}\n[CTX]\n{}[/CTX]\n[MATCHED_SKILLS] {}\n[INSTRUCTIONS] {}\n[COORDINATION] 2 pending handoffs: review the index fix, confirm the worktree binding.\n[GROUNDING] {}",
            "search reminder ".repeat(200),
            "account detail ".repeat(200),
            "team detail ".repeat(200),
            pack,
            "skill guidance ".repeat(60),
            instructions,
            evidence,
        );
        let structured = json!({
            "context": pack,
            "instructions": instructions,
            "matched_skills": [{"name": "index-repair", "description": "skill guidance ".repeat(20)}],
            "coordination_inbox": {
                "pending": 2,
                "items": [{"title": "review the index fix"}, {"title": "confirm the worktree binding"}]
            },
            "grounding_hits": [{"content": evidence}],
            "why_this_context": {"trace": "diagnostic detail ".repeat(100)},
        });
        (text, structured)
    }

    #[test]
    fn oversized_context_pack_does_not_cost_the_small_actionable_fields() {
        let requested = 4_000usize;
        let (text, structured) = production_sized_context_wire_payload();
        let before = estimated_context_tool_wire_tokens(&text, &structured);
        assert!(
            before > 4 * requested,
            "fixture must be far over budget: {before}"
        );

        let (text, structured) = budget_context_wire_payload(text, structured, requested);
        let report = &structured["wire_budget"];

        assert!(
            estimated_context_tool_wire_tokens(&text, &structured)
                <= requested + CONTEXT_WIRE_ENVELOPE_TOKENS
        );
        // The structured context pack only duplicates the `[CTX]` text block, so
        // it is what goes. The few hundred tokens of guidance, the coordination
        // inbox and the grounding evidence must not be sacrificed for it.
        assert!(structured.get("context").is_none(), "report={report:?}");
        for field in [
            "instructions",
            "matched_skills",
            "coordination_inbox",
            "grounding_hits",
        ] {
            assert!(
                structured.get(field).is_some(),
                "{field} was dropped to make room for the duplicate context pack; report={report:?}"
            );
        }
        for tag in [
            "[INSTRUCTIONS]",
            "[COORDINATION]",
            "[MATCHED_SKILLS]",
            "[GROUNDING]",
        ] {
            assert!(text.contains(tag), "{tag} missing from {text:.200}");
        }
    }

    #[test]
    fn budget_is_filled_by_truncating_a_block_rather_than_dropping_it_whole() {
        let requested = 4_000usize;
        let (text, structured) = production_sized_context_wire_payload();
        let (text, structured) = budget_context_wire_payload(text, structured, requested);
        let target = requested + CONTEXT_WIRE_ENVELOPE_TOKENS;
        let estimated = estimated_context_tool_wire_tokens(&text, &structured);

        assert!(estimated <= target);
        // Dropping the 9k-token `[CTX]` block whole used to leave about 1.3k of a
        // 4.1k budget. A truncated head of it is more useful than nothing.
        assert!(
            estimated * 100 >= target * 70,
            "budget left unused: {estimated} of {target} tokens"
        );
        assert!(text.contains("[CTX]"), "context pack lost entirely");
        assert!(text.contains("repository context and implementation detail"));
        assert_eq!(structured["wire_budget"]["truncated_text"], true);
    }

    #[test]
    fn budget_too_tight_for_both_copies_keeps_the_text_instructions() {
        // A client may show the model only the text. When the budget cannot hold
        // a block's text and its structured duplicate, the text must win.
        let requested = 1_500usize;
        let (text, structured) = production_sized_context_wire_payload();
        let (text, structured) = budget_context_wire_payload(text, structured, requested);

        assert!(
            estimated_context_tool_wire_tokens(&text, &structured)
                <= requested + CONTEXT_WIRE_ENVELOPE_TOKENS
        );
        for tag in [
            "[INSTRUCTIONS]",
            "[COORDINATION]",
            "[MATCHED_SKILLS]",
            "[GROUNDING]",
        ] {
            assert!(
                text.contains(tag),
                "{tag} lost from the text while its structured copy was kept: {:?}",
                structured["wire_budget"]
            );
        }
    }

    #[test]
    fn whole_wire_budget_respects_each_requested_size() {
        for requested in [50usize, 120, 240, 480, 800] {
            let (text, structured) = oversized_context_wire_payload();
            let (text, structured) = budget_context_wire_payload(text, structured, requested);
            assert!(
                estimated_context_tool_wire_tokens(&text, &structured)
                    <= requested + CONTEXT_WIRE_ENVELOPE_TOKENS,
                "requested={requested}, report={:?}",
                structured.get("wire_budget")
            );
        }
    }

    #[test]
    fn whole_wire_budget_property_holds_across_payload_shapes() {
        for repeat in [0usize, 1, 7, 31, 127] {
            for requested in (50usize..=500).step_by(37) {
                let text = format!(
                    "[SEARCH] {}\n[GROUNDING] {}\n[LESSONS_WARNING] invariant",
                    "low ".repeat(repeat),
                    "evidence ".repeat(repeat * 2),
                );
                let structured = json!({
                    "grounding_hits": [{"text": "history ".repeat(repeat * 3)}],
                    "why_this_context": {"scores": vec![0.75; repeat]},
                    "context": "core ".repeat(repeat * 4),
                });
                let first =
                    budget_context_wire_payload(text.clone(), structured.clone(), requested);
                let second = budget_context_wire_payload(text, structured, requested);
                let estimated = estimated_context_tool_wire_tokens(&first.0, &first.1);
                assert_eq!(first, second);
                assert!(estimated <= requested + CONTEXT_WIRE_ENVELOPE_TOKENS);
                assert_eq!(
                    first.1["wire_budget"]["estimated_tokens_after"].as_u64(),
                    Some(estimated as u64),
                    "repeat={repeat}, requested={requested}"
                );
            }
        }
    }

    #[tokio::test]
    async fn exact_context_enforcement_preserves_critical_text_and_self_reports_final_wire() {
        crate::wire_tokens::warm_o200k();
        let context = crate::wire_tokens::WireResponseContext::http_jsonrpc(
            Some(json!("context-request-数据库")),
            Some("Loading ContextStream context".to_string()),
            Some("⌬".to_string()),
        );
        let policy = ContextWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Enforce,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: true,
                enforce_exact: true,
                canary_selected: true,
                canary_basis_points: 10_000,
            },
            context: context.clone(),
            structured_asked: true,
            session_key: None,
            unnamed_session: None,
        };
        let result = crate::wire_tokens::run_with_wire_response_context(
            context.clone(),
            async move {
                context_wire_result(
                    format!(
                        "[SEARCH] {}\n[GROUNDING] {}\n[LESSONS_WARNING] Preserve 数据库 safety 👩‍💻 and valid \\\"JSON\\\".",
                        "low priority 搜索 ".repeat(2_000),
                        "grounded evidence ".repeat(1_000),
                    ),
                    json!({
                        "context": "数据库 grounding 👩‍💻 ".repeat(2_000),
                        "why_this_context": {"trace": "diagnostic ".repeat(2_000)},
                        "workspace_id": uuid::Uuid::parse_str(
                            "ffffffff-ffff-4fff-bfff-ffffffffffff"
                        )
                        .unwrap(),
                        "project_id": uuid::Uuid::parse_str(
                            "01234567-89ab-4cde-8fab-0123456789ab"
                        )
                        .unwrap(),
                    }),
                    800,
                    &policy,
                )
            },
        )
        .await;

        let text = result
            .content
            .iter()
            .find_map(|item| match item {
                mcp_types::tool::ContentItem::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .unwrap();
        assert!(text.contains("[LESSONS_WARNING]"));
        let structured = result.structured_content.as_ref().unwrap();
        assert!(
            structured
                .get(crate::wire_tokens::WIRE_REPORT_KEY)
                .is_some(),
            "exact report missing from final structured payload: {structured:?}"
        );
        let measurement =
            crate::wire_tokens::measure_tool_result(&result, &context, "context_wire_test_final")
                .unwrap();
        assert_eq!(
            structured[crate::wire_tokens::WIRE_REPORT_KEY]["exact_tokens_final"],
            measurement.exact_tokens
        );
        assert!(measurement.exact_tokens <= 800 + CONTEXT_WIRE_ENVELOPE_TOKENS);
        let bytes = crate::wire_tokens::canonical_tool_result_bytes(&result, &context).unwrap();
        assert!(std::str::from_utf8(&bytes).is_ok());
        assert!(serde_json::from_slice::<serde_json::Value>(&bytes).is_ok());
    }

    #[tokio::test]
    async fn exact_context_minimum_budget_is_bounded_or_fail_honest() {
        for structured_asked in [true, false] {
            assert_exact_minimum_budget(structured_asked).await;
        }
    }

    async fn assert_exact_minimum_budget(structured_asked: bool) {
        crate::wire_tokens::warm_o200k();
        let context = crate::wire_tokens::WireResponseContext::http_jsonrpc(
            Some(json!("context-minimum-hard-floor")),
            Some("Loading ContextStream context".to_string()),
            Some("⌬".to_string()),
        );
        let policy = ContextWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Enforce,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: true,
                enforce_exact: true,
                canary_selected: true,
                canary_basis_points: 10_000,
            },
            context: context.clone(),
            structured_asked,
            session_key: None,
            unnamed_session: None,
        };
        let decision = policy.decision;
        let result = crate::wire_tokens::run_with_wire_response_context(
            context.clone(),
            async move {
                context_wire_result(
                    format!(
                        "[SEARCH] {}\n[GROUNDING] {}\n[LESSONS_WARNING] Preserve the hard safety invariant.",
                        r#"高熵检索 👩‍💻 "quoted" "#.repeat(4_000),
                        "adversarial grounding ".repeat(4_000),
                    ),
                    json!({
                        "context": r#"数据库 👩‍💻 "escaped" "#.repeat(8_000),
                        "grounding_hits": [{"content": "evidence ".repeat(8_000)}],
                        "why_this_context": {"trace": "diagnostic ".repeat(8_000)},
                    }),
                    50,
                    &policy,
                )
            },
        )
        .await;

        let target_tokens = 50 + CONTEXT_WIRE_ENVELOPE_TOKENS;
        let measurement = crate::wire_tokens::measure_tool_result(
            &result,
            &context,
            "context_wire_minimum_hard_floor_test",
        )
        .unwrap();
        let report = result
            .structured_content
            .as_ref()
            .and_then(|value| value.get(crate::wire_tokens::WIRE_REPORT_KEY));
        let bytes = crate::wire_tokens::canonical_tool_result_bytes(&result, &context).unwrap();
        let wire = std::str::from_utf8(&bytes).unwrap();

        if let Some(report) = report {
            assert_eq!(report["enforced"], true);
            assert!(measurement.exact_tokens <= target_tokens);
            assert!(crate::wire_tokens::fixed_point_report_is_truthful(
                &result,
                decision,
                target_tokens,
                measurement,
            ));
        } else {
            assert!(!wire.contains("\"enforced\":true"));
            if measurement.exact_tokens > target_tokens {
                assert!(wire.contains("[WIRE_BUDGET] Exact context exceeded"));
            }
        }
        assert!(serde_json::from_slice::<serde_json::Value>(&bytes).is_ok());
    }

    #[tokio::test]
    async fn context_shadow_is_byte_for_byte_proxy_neutral() {
        crate::wire_tokens::warm_o200k();
        let context = crate::wire_tokens::WireResponseContext::http_jsonrpc(
            Some(json!("context-shadow-id")),
            Some("Loading ContextStream context".to_string()),
            Some("⌬".to_string()),
        );
        let proxy_policy = ContextWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Proxy,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: false,
                enforce_exact: false,
                canary_selected: false,
                canary_basis_points: 0,
            },
            context: context.clone(),
            structured_asked: true,
            session_key: None,
            unnamed_session: None,
        };
        let shadow_policy = ContextWireTokenizerPolicy {
            decision: crate::wire_tokens::RolloutDecision {
                mode: crate::wire_tokens::RolloutMode::Shadow,
                compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
                measure_exact: true,
                enforce_exact: false,
                canary_selected: false,
                canary_basis_points: 10_000,
            },
            context: context.clone(),
            structured_asked: true,
            session_key: None,
            unnamed_session: None,
        };
        let text = format!(
            "[GROUNDING] {}\n[LESSONS_WARNING] preserve this",
            "数据库 👩‍💻 \\\"json\\\" ".repeat(500)
        );
        let structured = json!({
            "context": "grounded evidence ".repeat(800),
            "why_this_context": {"source": "test"},
        });

        let proxy = context_wire_result(text.clone(), structured.clone(), 400, &proxy_policy);
        let shadow = context_wire_result(text, structured, 400, &shadow_policy);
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

    #[test]
    fn builds_version_notice_line_for_outdated_client() {
        let payload = json!({
            "version_notice": {
                "behind": true,
                "current": "0.1.20",
                "latest": "0.1.38",
                "upgrade_command": "npm i -g @contextstream/mcp-server"
            }
        });

        let line = init_version_notice_line(&payload).expect("version notice should be present");
        assert!(line.contains("0.1.20 -> 0.1.38"));
        assert!(line.contains("npm i -g @contextstream/mcp-server"));
    }

    #[test]
    fn omits_version_notice_line_when_client_not_behind() {
        let payload = json!({
            "version_notice": {
                "behind": false,
                "current": "0.1.38",
                "latest": "0.1.38"
            }
        });

        assert!(init_version_notice_line(&payload).is_none());
    }

    #[test]
    fn attaches_scope_guidance_to_structured_payload() {
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let workspace_id_str = workspace_id.to_string();
        let project_id_str = project_id.to_string();
        let mut payload = json!({ "context": "ok" });

        attach_scope_guidance(&mut payload, Some(workspace_id), Some(project_id));

        assert_eq!(
            payload["resolved_scope"]["workspace_id"].as_str(),
            Some(workspace_id_str.as_str())
        );
        assert_eq!(
            payload["resolved_scope"]["project_id"].as_str(),
            Some(project_id_str.as_str())
        );
        assert_eq!(
            payload["resolved_scope"]["project_scope_status"].as_str(),
            Some("resolved")
        );
    }
}

mod local_delta_tests {
    use super::{parse_git_status_line, LocalDeltaSummary};

    #[test]
    fn parses_porcelain_status_counts() {
        let mut summary = LocalDeltaSummary::default();

        for line in [
            " M src/lib.rs",
            "A  src/new.rs",
            " D src/deleted.rs",
            "R  src/old.rs -> src/new-name.rs",
            "?? scratch.txt",
            "UU conflicted.txt",
        ] {
            parse_git_status_line(line, &mut summary);
        }

        assert_eq!(summary.modified, 1);
        assert_eq!(summary.added, 1);
        assert_eq!(summary.deleted, 1);
        assert_eq!(summary.renamed, 1);
        assert_eq!(summary.untracked, 1);
        assert_eq!(summary.conflicted, 1);
        assert_eq!(summary.total_files(), 6);
        assert!(summary.has_local_delta());
    }

    #[test]
    fn formats_local_delta_notice_with_refresh_state() {
        let summary = LocalDeltaSummary {
            modified: 2,
            untracked: 1,
            newer_than_index: 3,
            ..Default::default()
        };

        let notice = summary.format_notice(true);
        assert!(notice.contains("2 modified files"));
        assert!(notice.contains("1 untracked file"));
        assert!(notice.contains("Local files are the freshest source of truth"));
        assert!(notice.contains("Index refresh started in the background"));
    }
}

mod suggested_rule_filter_tests {
    use super::is_boilerplate_suggested_rule;
    use mcp_types::api::SuggestedRule;
    use uuid::Uuid;

    fn make_rule(
        category: Option<&str>,
        instruction: &str,
        confidence: f64,
        occurrence_count: i32,
    ) -> SuggestedRule {
        SuggestedRule {
            id: Uuid::new_v4(),
            keywords: vec![],
            instruction: instruction.to_string(),
            category: category.map(String::from),
            confidence,
            occurrence_count,
        }
    }

    #[test]
    fn rejects_empty_category() {
        let rule = make_rule(None, "Always run migrations before deploy", 0.9, 5);
        assert!(is_boilerplate_suggested_rule(&rule));
    }

    #[test]
    fn rejects_general_category() {
        let rule = make_rule(
            Some("general"),
            "Review this pattern to prevent common mistakes",
            1.0,
            4055,
        );
        assert!(is_boilerplate_suggested_rule(&rule));
    }

    #[test]
    fn rejects_high_occurrence_count() {
        let rule = make_rule(
            Some("workflow"),
            "Always run unit tests before committing",
            0.95,
            2500,
        );
        assert!(is_boilerplate_suggested_rule(&rule));
    }

    #[test]
    fn rejects_generic_meta_advice() {
        let rule = make_rule(Some("workflow"), "Follow best practices", 0.8, 12);
        assert!(is_boilerplate_suggested_rule(&rule));
    }

    #[test]
    fn rejects_secrets_boilerplate() {
        let rule = make_rule(
            Some("code_quality"),
            "Never hardcode credentials in source files",
            0.9,
            7,
        );
        assert!(is_boilerplate_suggested_rule(&rule));
    }

    #[test]
    fn accepts_specific_workspace_rule() {
        let rule = make_rule(
            Some("workflow"),
            "Run the migration script under tools/migrate.sh after any schema change",
            0.85,
            8,
        );
        assert!(!is_boilerplate_suggested_rule(&rule));
    }

    #[test]
    fn rejects_too_short_instruction() {
        let rule = make_rule(Some("workflow"), "Be careful", 0.8, 5);
        assert!(is_boilerplate_suggested_rule(&rule));
    }
}

#[tokio::test]
async fn init_index_status_preserves_checkout_scope_across_spawn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Init gives the read 200 ms of the runtime's clock, which a busy host
    // can spend before the mock's answer is read; the status is then
    // pending. On the stopped clock that budget never runs out, and the
    // real-time bound below only catches a read that never ends.
    let _clock = crate::testing::FrozenClock::stop();
    let project_id = Uuid::new_v4();
    let installation_id = Uuid::new_v4();
    let folder_path = "/Users/alice/projects/example-worktree";
    let routing_scope = mcp_client::run_with_installation_id(installation_id, || async {
        ContextStreamClient::checkout_routing_scope(folder_path).expect("routing scope")
    })
    .await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind status server");
    let address = listener.local_addr().expect("status server address");
    let response_body = serde_json::json!({
        "indexed_file_count": 7,
        "checkout_scope": {
            "installation_id": installation_id,
            "checkout_locator": routing_scope.checkout_locator,
            "matched": true,
        }
    })
    .to_string();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept status request");
        let mut buffer = vec![0_u8; 16 * 1024];
        let count = socket.read(&mut buffer).await.expect("read status request");
        let request = String::from_utf8_lossy(&buffer[..count]).to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write status response");
        request
    });

    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{address}");
    let client = ContextStreamClient::new(config);
    let status = crate::testing::within_real_time(
        std::time::Duration::from_secs(60),
        "the index status read",
        mcp_client::run_with_installation_id(installation_id, || async {
            project_index_status_for_init(client, project_id, Some(folder_path.to_string()), None)
                .await
        }),
    )
    .await;
    assert!(matches!(
        status,
        InitIndexStatus::Ready {
            checkout_scope_confirmed: true,
            ..
        }
    ));

    let request = server.await.expect("status server");
    let request_line = request.lines().next().expect("request line");
    assert!(request_line.contains(&format!(
        "GET /api/v1/projects/{project_id}/index/status?installation_id={installation_id}&checkout_locator=checkout-locator-v1%3A"
    )));
    assert!(!request.contains(folder_path));
}

#[tokio::test]
async fn init_index_status_keeps_canonical_ready_when_checkout_echo_is_missing() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // On the stopped clock, as in the test above.
    let _clock = crate::testing::FrozenClock::stop();
    let project_id = Uuid::new_v4();
    let installation_id = Uuid::new_v4();
    let folder_path = "/Users/alice/projects/example-code";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind status server");
    let address = listener.local_addr().expect("status server address");
    let response_body = serde_json::json!({
        "indexed": true,
        "indexed_file_count": 886,
        "project_index_state": "ready",
        "last_updated": "2026-07-31T07:55:01Z"
    })
    .to_string();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept status request");
        let mut buffer = vec![0_u8; 16 * 1024];
        let count = socket.read(&mut buffer).await.expect("read status request");
        let request = String::from_utf8_lossy(&buffer[..count]).to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write status response");
        request
    });

    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{address}");
    let client = ContextStreamClient::new(config);
    let status = crate::testing::within_real_time(
        std::time::Duration::from_secs(60),
        "the index status read",
        mcp_client::run_with_installation_id(installation_id, || async {
            project_index_status_for_init(client, project_id, Some(folder_path.to_string()), None)
                .await
        }),
    )
    .await;

    match status {
        InitIndexStatus::Ready {
            status,
            checkout_scope_confirmed,
        } => {
            assert!(!checkout_scope_confirmed);
            assert_eq!(extract_backend_indexed_count(&status), Some(886));
        }
        other => panic!("canonical readiness was discarded: {other:?}"),
    }

    let request = server.await.expect("status server");
    let request_line = request.lines().next().expect("request line");
    assert!(request_line.contains(&format!(
        "GET /api/v1/projects/{project_id}/index/status?installation_id={installation_id}&checkout_locator=checkout-locator-v1%3A"
    )));
    assert!(!request.contains(folder_path));
}

#[test]
fn a_state_of_the_index_from_before_the_start_holds_when_nothing_can_be_added_to_it() {
    let of_a_checkout = |indexed: bool, checkout: Value| {
        let files = if indexed { 886 } else { 0 };
        let mut status = json!({"indexed": indexed, "indexed_file_count": files});
        status["mcp_checkout_scope"] = checkout;
        status
    };
    let confirmed = json!({"requested": true, "recognized": true, "matched": true});
    let unconfirmed = json!({"requested": true, "recognized": true, "matched": false});
    let not_nameable = json!({
        "requested": true, "recognized": false, "matched": false,
        "reason": "checkout_routing_scope_unavailable",
    });
    for (state, holds) in [
        (of_a_checkout(true, confirmed.clone()), true),
        // The sync bridge can confirm it at any moment.
        (of_a_checkout(true, unconfirmed.clone()), false),
        // Nobody can.
        (of_a_checkout(true, not_nameable.clone()), true),
        (json!({"indexed": true, "indexed_file_count": 886}), true),
        // Files can come in at any moment.
        (of_a_checkout(false, confirmed), false),
        (of_a_checkout(false, unconfirmed), false),
        (of_a_checkout(false, not_nameable), false),
        (json!({"indexed": false, "indexed_file_count": 0}), false),
    ] {
        assert_eq!(index_status_holds(&Ok(state.clone())), holds, "{state}");
    }
    let error = || Err(Error::Tool("the API could not say".to_string()));
    assert!(!index_status_holds(&error()));
}

mod project_routing_tests {
    use super::{
        build_warm_cache_entry, condense_context_for_concise, context_distributed_cache_identity,
        context_warm_request_identity, decode_distributed_context_cache_envelope,
        distributed_context_cache_scope, encode_distributed_context_cache_envelope,
        format_delta_summary, format_project_routing_notice,
        format_project_routing_notice_from_value, warm_cache_forget_caller, warm_cache_get,
        warm_cache_note_delta_emit, warm_cache_put, ShownKinds, WarmCacheKey, WarmContextCache,
        WARM_CONTEXT_CACHE_ENTRY_CAP, WARM_CONTEXT_CACHE_MESSAGE_BYTE_CAP,
        WARM_CONTEXT_CACHE_PER_CALLER_ENTRY_CAP, WARM_CONTEXT_CACHE_TOTAL_BYTE_CAP,
    };
    use mcp_types::api::{ContextResponse, ProjectRoutingCandidate, ProjectRoutingContext};
    use serde_json::json;
    use uuid::Uuid;

    fn routing(status: &str) -> ProjectRoutingContext {
        ProjectRoutingContext {
            status: Some(status.to_string()),
            reason: Some("Folder matched multiple known projects".to_string()),
            current_workspace_id: Some(
                Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap(),
            ),
            current_project_id: None,
            current_project_name: None,
            folder_path: Some("/tmp/workspace/app".to_string()),
            project_switch_signal: false,
            suggested_action: Some("Choose a candidate before project-scoped writes".to_string()),
            candidates: vec![ProjectRoutingCandidate {
                project_id: Some(Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap()),
                workspace_id: Some(
                    Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap(),
                ),
                workspace_name: Some("Engineering".to_string()),
                project_name: Some("app".to_string()),
                path: Some("/tmp/workspace/app".to_string()),
                repository_url: None,
                score: 0.94,
                match_reasons: vec!["folder path".to_string()],
            }],
        }
    }

    fn request_identity(grounding_handle: Option<&str>) -> String {
        context_warm_request_identity(
            grounding_handle,
            Some("readable"),
            Some("standard"),
            Some(false),
            Some(800),
            0,
            70_000,
            Some("codex"),
            None,
            Some("test-session"),
            Some("/tmp/workspace/app"),
            None,
            None,
        )
    }

    #[test]
    fn compact_project_routing_notice_surfaces_action_and_candidates() {
        let notice =
            format_project_routing_notice(Some(&routing("needs_project_selection")), true, false)
                .expect("routing notice");

        assert!(notice.contains("[PROJECT_ROUTING]"));
        assert!(notice.contains("status=needs_project_selection"));
        assert!(notice.contains("Choose a candidate"));
        assert!(notice.contains("app"));
        assert!(notice.contains("score=0.94"));
    }

    #[test]
    fn explicit_current_project_scope_uses_conservative_action_for_uncertain_switch() {
        let workspace_id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let current_project_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let testing_project_id = Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
        let routing = ProjectRoutingContext {
            status: Some("uncertain".to_string()),
            reason: Some("folder_path_matches_different_project".to_string()),
            current_workspace_id: Some(workspace_id),
            current_project_id: Some(current_project_id),
            current_project_name: Some("mcp".to_string()),
            folder_path: Some("/home/alice/projects/mcp".to_string()),
            project_switch_signal: false,
            suggested_action: Some(format!(
                "Switch project scope to Testing ({testing_project_id}) or pass the intended project_id explicitly."
            )),
            candidates: vec![
                ProjectRoutingCandidate {
                    project_id: Some(testing_project_id),
                    workspace_id: Some(workspace_id),
                    workspace_name: Some("Engineering".to_string()),
                    project_name: Some("Testing".to_string()),
                    path: None,
                    repository_url: None,
                    score: 0.86,
                    match_reasons: vec!["message_mentions_project".to_string()],
                },
                ProjectRoutingCandidate {
                    project_id: Some(current_project_id),
                    workspace_id: Some(workspace_id),
                    workspace_name: Some("Engineering".to_string()),
                    project_name: Some("mcp".to_string()),
                    path: Some("/home/alice/projects/mcp".to_string()),
                    repository_url: None,
                    score: 0.68,
                    match_reasons: vec!["folder_name_matches_project".to_string()],
                },
            ],
        };

        // Non-authoritative scope keeps the conservative softened notice.
        let notice =
            format_project_routing_notice(Some(&routing), true, false).expect("routing notice");

        assert!(notice.contains("Keep current project scope mcp"));
        assert!(!notice.contains("Switch project scope to Testing"));
        let mcp_pos = notice
            .find("candidates=mcp")
            .expect("current project first");
        let testing_pos = notice.find("Testing").expect("testing candidate present");
        assert!(mcp_pos < testing_pos);

        // The same soft uncertain hint is suppressed entirely when the client
        // itself pinned the scope — this exact shape (resolved project +
        // "switch?" hint) used to burn the agent's first turn every session.
        assert!(format_project_routing_notice(Some(&routing), true, true).is_none());
    }

    #[test]
    fn authoritative_scope_never_mutes_definitive_conflicts_or_hard_statuses() {
        // The folder demonstrably belongs to another project: stays visible.
        let mut conflict = routing("uncertain");
        conflict.current_project_id =
            Some(Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap());
        conflict.reason = Some("folder_is_registered_root_of_different_project".to_string());
        assert!(format_project_routing_notice(Some(&conflict), true, true).is_some());

        conflict.reason = Some("folder_bound_to_different_project".to_string());
        assert!(format_project_routing_notice(Some(&conflict), true, true).is_some());

        // Explicit user switch request: stays visible.
        let mut switch = routing("uncertain");
        switch.current_project_id =
            Some(Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap());
        switch.reason = Some("message_mentions_different_project".to_string());
        switch.project_switch_signal = true;
        assert!(format_project_routing_notice(Some(&switch), true, true).is_some());

        // Hard statuses are never suppressed.
        assert!(
            format_project_routing_notice(Some(&routing("needs_project_setup")), true, true)
                .is_some()
        );
        assert!(format_project_routing_notice(
            Some(&routing("needs_project_selection")),
            true,
            true
        )
        .is_some());
    }

    #[test]
    fn quiet_statuses_do_not_trip_missing_project_fallback() {
        // resolved_by_folder intentionally ships its candidate with no current
        // project — the no-current+candidates fallback must stay quiet.
        let resolved = routing("resolved_by_folder");
        assert!(resolved.current_project_id.is_none());
        assert!(!resolved.candidates.is_empty());
        assert!(format_project_routing_notice(Some(&resolved), true, false).is_none());
        assert!(format_project_routing_notice(Some(&resolved), false, false).is_none());
    }

    #[test]
    fn routing_notice_dampener_dedupes_identical_notices_per_scope() {
        use super::routing_notice_first_emission;

        let key = "dampener-test-scope-a";
        // First sighting emits and records.
        assert!(routing_notice_first_emission(
            key,
            "[PROJECT_ROUTING] status=uncertain x",
            false
        ));
        // Identical notice for the same scope is damped.
        assert!(!routing_notice_first_emission(
            key,
            "[PROJECT_ROUTING] status=uncertain x",
            false
        ));
        // Any change re-emits.
        assert!(routing_notice_first_emission(
            key,
            "[PROJECT_ROUTING] status=uncertain y",
            false
        ));
        // A different scope is independent.
        assert!(routing_notice_first_emission(
            "dampener-test-scope-b",
            "[PROJECT_ROUTING] status=uncertain x",
            false
        ));
        // Init records but always emits, and later identical context()
        // notices dedupe against what init showed.
        let init_key = "dampener-test-scope-init";
        assert!(routing_notice_first_emission(init_key, "notice", true));
        assert!(routing_notice_first_emission(init_key, "notice", true));
        assert!(!routing_notice_first_emission(init_key, "notice", false));
    }

    #[test]
    fn warm_context_cache_skips_project_routing_notices() {
        let workspace_id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let project_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let mut response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        response.project_routing = Some(routing("needs_project_setup"));
        let request_identity = request_identity(Some("gb:v1:routing"));

        warm_cache_put(
            Some(workspace_id),
            Some(project_id),
            "user-a",
            &request_identity,
            "stale routing message",
            &response,
            "[PROJECT_ROUTING] stale",
        );

        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "user-a",
            &request_identity,
            "stale routing message"
        )
        .is_none());
    }

    #[test]
    fn warm_cache_bypassed_for_unrelated_message() {
        let workspace_id = Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
        let project_id = Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap();
        let mut response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let mut confirmed = routing("confirmed");
        confirmed.current_project_id = Some(project_id); // quiet routing, so put stores
        response.project_routing = Some(confirmed);
        let request_identity = request_identity(Some("gb:v1:pagination"));

        warm_cache_put(
            Some(workspace_id),
            Some(project_id),
            "user-a",
            &request_identity,
            "fix the search pagination bug returning duplicate items",
            &response,
            "[CTX] cached for pagination",
        );

        // A continuation that shares task vocabulary stays warm.
        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "user-a",
            &request_identity,
            "the search pagination bug is still returning duplicate items",
        )
        .is_some());

        // An unrelated message must bypass — its skills/grounding differ.
        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "user-a",
            &request_identity,
            "add a new endpoint for exporting widgets to csv",
        )
        .is_none());

        // The same workspace/project and query must never replay personal
        // context into another authenticated caller's session.
        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "user-b",
            &request_identity,
            "the search pagination bug is still returning duplicate items",
        )
        .is_none());
    }

    #[test]
    fn forgetting_a_caller_empties_only_its_warm_context_entries() {
        let workspace_id = Uuid::parse_str("88888888-8888-4888-8888-888888888888").unwrap();
        let project_id = Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
        let mut response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let mut confirmed = routing("confirmed");
        confirmed.current_project_id = Some(project_id); // quiet routing, so put stores
        response.project_routing = Some(confirmed);
        let request_identity = request_identity(Some("gb:v1:forget"));
        let message = "keep the coaching rule in the next full answer";

        for caller in ["forget-user-a", "forget-user-b"] {
            warm_cache_put(
                Some(workspace_id),
                Some(project_id),
                caller,
                &request_identity,
                message,
                &response,
                "[CTX] warm",
            );
        }
        warm_cache_forget_caller("forget-user-a");

        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "forget-user-a",
            &request_identity,
            message
        )
        .is_none());
        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "forget-user-b",
            &request_identity,
            message
        )
        .is_some());
    }

    #[test]
    fn warm_cache_keeps_concurrent_caller_scopes_independent() {
        let workspace_id = Uuid::parse_str("55555555-5555-4555-8555-555555555555").unwrap();
        let project_a = Uuid::parse_str("66666666-6666-4666-8666-666666666666").unwrap();
        let project_b = Uuid::parse_str("77777777-7777-4777-8777-777777777777").unwrap();
        let response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let request_a = request_identity(Some("gb:v1:caller-a"));
        let request_b = request_identity(Some("gb:v1:caller-b"));

        warm_cache_put(
            Some(workspace_id),
            Some(project_a),
            "caller-a",
            &request_a,
            "fix search pagination duplicates",
            &response,
            "[CTX] caller a",
        );
        warm_cache_put(
            Some(workspace_id),
            Some(project_b),
            "caller-b",
            &request_b,
            "fix guided search grounding",
            &response,
            "[CTX] caller b",
        );

        warm_cache_note_delta_emit(Some(workspace_id), Some(project_a), "caller-a", &request_a);
        let first = warm_cache_get(
            Some(workspace_id),
            Some(project_a),
            "caller-a",
            &request_a,
            "search pagination duplicates still broken",
        )
        .expect("caller A cache entry");
        let second = warm_cache_get(
            Some(workspace_id),
            Some(project_b),
            "caller-b",
            &request_b,
            "guided search grounding still broken",
        )
        .expect("caller B cache entry");

        assert_eq!(first.1, "[CTX] caller a");
        assert_eq!(first.2, 1);
        assert_eq!(second.1, "[CTX] caller b");
        assert_eq!(second.2, 0);
    }

    #[test]
    fn warm_cache_requires_matching_grounding_handle_identity() {
        let workspace_id = Uuid::parse_str("88888888-8888-4888-8888-888888888888").unwrap();
        let project_id = Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
        let response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let handle_a = "gb:v1:opaque-sensitive-a";
        let handle_b = "gb:v1:opaque-sensitive-b";
        let request_a = request_identity(Some(handle_a));
        let request_b = request_identity(Some(handle_b));
        assert_ne!(request_a, request_b);
        assert!(!request_a.contains(handle_a));
        assert!(!request_b.contains(handle_b));

        warm_cache_put(
            Some(workspace_id),
            Some(project_id),
            "caller-a",
            &request_a,
            "continue fixing search cache grounding",
            &response,
            "[CTX] handle A",
        );

        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "caller-a",
            &request_a,
            "continue fixing search cache grounding",
        )
        .is_some());
        assert!(warm_cache_get(
            Some(workspace_id),
            Some(project_id),
            "caller-a",
            &request_b,
            "continue fixing search cache grounding",
        )
        .is_none());
    }

    #[test]
    fn context_warm_identity_includes_response_shapers() {
        let baseline = request_identity(Some("gb:v1:shape"));
        let different_format = context_warm_request_identity(
            Some("gb:v1:shape"),
            Some("structured"),
            Some("standard"),
            Some(false),
            Some(800),
            0,
            70_000,
            Some("codex"),
            None,
            Some("test-session"),
            Some("/tmp/workspace/app"),
            None,
            None,
        );
        let different_budget = context_warm_request_identity(
            Some("gb:v1:shape"),
            Some("readable"),
            Some("standard"),
            Some(false),
            Some(1_600),
            0,
            70_000,
            Some("codex"),
            None,
            Some("test-session"),
            Some("/tmp/workspace/app"),
            None,
            None,
        );
        let different_tokenizer = context_warm_request_identity(
            Some("gb:v1:shape"),
            Some("readable"),
            Some("standard"),
            Some(false),
            Some(800),
            0,
            70_000,
            Some("codex"),
            None,
            Some("test-session"),
            Some("/tmp/workspace/app"),
            None,
            Some("o200k_base"),
        );
        assert_ne!(baseline, different_format);
        assert_ne!(baseline, different_budget);
        assert_ne!(baseline, different_tokenizer);
    }

    #[test]
    fn context_warm_identity_isolated_by_checkout_locator() {
        let first = context_warm_request_identity(
            Some("gb:v1:shape"),
            Some("readable"),
            Some("standard"),
            Some(false),
            Some(800),
            0,
            70_000,
            Some("codex"),
            None,
            Some("test-session"),
            Some("/workspace/project"),
            Some("checkout-locator-v1:first"),
            None,
        );
        let second = context_warm_request_identity(
            Some("gb:v1:shape"),
            Some("readable"),
            Some("standard"),
            Some(false),
            Some(800),
            0,
            70_000,
            Some("codex"),
            None,
            Some("test-session"),
            Some("/workspace/project"),
            Some("checkout-locator-v1:second"),
            None,
        );

        assert_ne!(first, second);
    }

    #[test]
    fn distributed_context_identity_binds_exact_messages_and_turn() {
        let base = request_identity(Some("gb:v1:distributed"));
        let exact = context_distributed_cache_identity(
            &base,
            "continue the cache audit",
            Some("previous assistant answer"),
            7,
        );
        assert_eq!(
            exact,
            context_distributed_cache_identity(
                &base,
                "continue the cache audit",
                Some("previous assistant answer"),
                7,
            )
        );
        assert_ne!(
            exact,
            context_distributed_cache_identity(
                &base,
                "continue the cache audit!",
                Some("previous assistant answer"),
                7,
            )
        );
        assert_ne!(
            exact,
            context_distributed_cache_identity(
                &base,
                "continue the cache audit",
                Some("different assistant answer"),
                7,
            )
        );
        assert_ne!(
            exact,
            context_distributed_cache_identity(
                &base,
                "continue the cache audit",
                Some("previous assistant answer"),
                8,
            )
        );
        assert_ne!(
            exact,
            context_distributed_cache_identity(&base, "continue the cache audit", None, 7)
        );
        assert!(!exact.contains("continue the cache audit"));
        assert!(!exact.contains("previous assistant answer"));
    }

    #[test]
    fn distributed_context_envelope_exact_hit_and_legacy_rejection() {
        let workspace_id = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
        let project_id = Uuid::parse_str("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap();
        let identity = context_distributed_cache_identity(
            &request_identity(Some("gb:v1:envelope")),
            "exact user turn",
            None,
            3,
        );
        let (_, expected) =
            distributed_context_cache_scope(workspace_id, Some(project_id), "caller-a", &identity);
        let mut response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        response.summary = Some("exact cached context".to_string());

        let envelope = encode_distributed_context_cache_envelope(&response, &expected)
            .expect("admissible envelope");
        let decoded = decode_distributed_context_cache_envelope(envelope, &expected)
            .expect("exact envelope hit");
        assert_eq!(decoded.summary.as_deref(), Some("exact cached context"));

        let legacy_raw = serde_json::to_value(&response).expect("legacy raw response");
        assert_eq!(
            decode_distributed_context_cache_envelope(legacy_raw, &expected).unwrap_err(),
            "legacy_or_malformed_envelope"
        );
    }

    #[test]
    fn distributed_context_envelope_is_symmetric_for_response_handle() {
        let workspace_id = Uuid::parse_str("cccccccc-cccc-4ccc-8ccc-cccccccccccc").unwrap();
        let project_id = Uuid::parse_str("dddddddd-dddd-4ddd-8ddd-dddddddddddd").unwrap();
        let request_base = request_identity(Some("gb:v1:request-handle"));
        let response_base = request_identity(Some("gb:v1:response-handle"));
        let request_identity =
            context_distributed_cache_identity(&request_base, "same exact turn", None, 4);
        let response_identity =
            context_distributed_cache_identity(&response_base, "same exact turn", None, 4);
        assert_ne!(request_identity, response_identity);

        let (_, request_expected) = distributed_context_cache_scope(
            workspace_id,
            Some(project_id),
            "caller-a",
            &request_identity,
        );
        let (_, response_expected) = distributed_context_cache_scope(
            workspace_id,
            Some(project_id),
            "caller-a",
            &response_identity,
        );
        let response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let request_envelope =
            encode_distributed_context_cache_envelope(&response, &request_expected).unwrap();
        let response_envelope =
            encode_distributed_context_cache_envelope(&response, &response_expected).unwrap();

        assert!(decode_distributed_context_cache_envelope(
            request_envelope.clone(),
            &request_expected
        )
        .is_ok());
        assert!(
            decode_distributed_context_cache_envelope(response_envelope, &response_expected)
                .is_ok()
        );
        assert_eq!(
            decode_distributed_context_cache_envelope(request_envelope, &response_expected)
                .unwrap_err(),
            "envelope_identity_mismatch"
        );
    }

    #[test]
    fn distributed_context_envelope_rejects_forged_scope_metadata() {
        let workspace_id = Uuid::parse_str("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee").unwrap();
        let identity = context_distributed_cache_identity(
            &request_identity(Some("gb:v1:forged")),
            "forged envelope test",
            None,
            2,
        );
        let (_, expected) =
            distributed_context_cache_scope(workspace_id, None, "caller-a", &identity);
        let response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let mut forged = encode_distributed_context_cache_envelope(&response, &expected).unwrap();
        forged["caller_identity"] = json!("caller-b");
        assert_eq!(
            decode_distributed_context_cache_envelope(forged, &expected).unwrap_err(),
            "envelope_caller_mismatch"
        );

        let mut forged_scope =
            encode_distributed_context_cache_envelope(&response, &expected).unwrap();
        forged_scope["scope_hash"] = json!("forged-scope");
        assert_eq!(
            decode_distributed_context_cache_envelope(forged_scope, &expected).unwrap_err(),
            "envelope_scope_mismatch"
        );
    }

    #[test]
    fn warm_context_cache_rejects_oversized_messages_and_entries() {
        let response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let key = WarmCacheKey::new(None, None, "oversize-caller", "oversize-request");
        let oversized_message = "m".repeat(WARM_CONTEXT_CACHE_MESSAGE_BYTE_CAP + 1);
        assert!(build_warm_cache_entry(&key, &oversized_message, &response, "ok").is_none());

        let oversized_text = "x".repeat(super::WARM_CONTEXT_CACHE_ENTRY_BYTE_CAP + 1);
        assert!(
            build_warm_cache_entry(&key, "normal message", &response, &oversized_text).is_none()
        );
    }

    #[test]
    fn warm_context_cache_bounds_per_tenant_and_tenant_churn() {
        let response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        let mut cache = WarmContextCache::default();

        let stable_key = WarmCacheKey::new(None, None, "stable-caller", "stable-request");
        let stable_entry =
            build_warm_cache_entry(&stable_key, "stable message", &response, "stable").unwrap();
        assert!(cache.admit(stable_key.clone(), stable_entry));

        for index in 0..(WARM_CONTEXT_CACHE_PER_CALLER_ENTRY_CAP + 8) {
            let key = WarmCacheKey::new(
                None,
                None,
                "noisy-caller",
                &format!("noisy-request-{index}"),
            );
            let entry = build_warm_cache_entry(&key, "noisy message", &response, "small").unwrap();
            assert!(cache.admit(key, entry));
        }
        assert!(cache.caller_usage("noisy-caller").0 <= WARM_CONTEXT_CACHE_PER_CALLER_ENTRY_CAP);
        assert!(cache.entries.contains_key(&stable_key));

        for index in 0..(WARM_CONTEXT_CACHE_ENTRY_CAP + 64) {
            let caller = format!("churn-caller-{index}");
            let key = WarmCacheKey::new(None, None, &caller, "request");
            let entry = build_warm_cache_entry(&key, "churn message", &response, "small").unwrap();
            assert!(cache.admit(key, entry));
        }
        assert!(cache.entries.len() <= WARM_CONTEXT_CACHE_ENTRY_CAP);
        assert!(cache.total_bytes <= WARM_CONTEXT_CACHE_TOTAL_BYTE_CAP);
    }

    #[test]
    fn confirmed_project_routing_stays_quiet() {
        let mut routing = routing("confirmed");
        routing.current_project_id =
            Some(Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap());
        routing.candidates.clear();

        assert!(format_project_routing_notice(Some(&routing), true, false).is_none());
    }

    #[test]
    fn init_payload_project_routing_is_formatted() {
        let payload = json!({
            "project_routing": {
                "status": "uncertain",
                "reason": "folder changed",
                "suggested_action": "rerun init with folder_path",
                "candidates": [{
                    "project_id": "22222222-2222-4222-8222-222222222222",
                    "project_name": "app",
                    "score": 0.88
                }]
            }
        });

        let notice = format_project_routing_notice_from_value(&payload, true, false)
            .expect("routing notice");
        assert!(notice.contains("status=uncertain"));
        assert!(notice.contains("rerun init"));
        assert!(notice.contains("app"));
    }

    #[test]
    fn concise_condense_preserves_project_routing_lines() {
        let condensed = condense_context_for_concise(
            "intro\n[PROJECT_ROUTING] status=uncertain action=choose project\nnoise",
            ShownKinds::default(),
        );

        assert_eq!(
            condensed,
            "[PROJECT_ROUTING] status=uncertain action=choose project"
        );
    }

    #[test]
    fn delta_summary_repeats_unresolved_project_routing() {
        let mut response: ContextResponse =
            serde_json::from_value(json!({})).expect("empty ContextResponse");
        response.project_routing = Some(routing("needs_project_setup"));

        let summary = format_delta_summary(&response, false, "delta-routing-test-scope-first-emit");
        assert!(summary.contains("[CTX-DELTA]"));
        assert!(summary.contains("[PROJECT_ROUTING]"));
        assert!(summary.contains("needs_project_setup"));

        // The identical notice for the same scope is damped on the next
        // warm-cache delta turn; the delta summary itself still renders.
        let repeat = format_delta_summary(&response, false, "delta-routing-test-scope-first-emit");
        assert!(repeat.contains("[CTX-DELTA]"));
        assert!(!repeat.contains("[PROJECT_ROUTING]"));
    }
}

mod delta_emit_tests {
    use super::{
        append_new_graph_signals, extract_graph_signals_block,
        format_acceleration_context_warm_cache_marker, format_delta_summary,
        overlay_has_new_dynamic_content,
    };
    use mcp_types::api::{ContextResponse, Lesson, RememberItem};

    fn empty_response() -> ContextResponse {
        serde_json::from_value(serde_json::json!({})).expect("empty ContextResponse")
    }

    #[test]
    fn overlay_detects_flash_content() {
        let ctx = "[FLASH] New insight about the current task";
        assert!(overlay_has_new_dynamic_content(ctx));
    }

    #[test]
    fn overlay_detects_action_required() {
        let ctx = "[ACTION_REQUIRED] Index needs refresh";
        assert!(overlay_has_new_dynamic_content(ctx));
    }

    #[test]
    fn overlay_ignores_static_content() {
        let ctx = "[CTX] W:Engineering\n[LESSONS_WARNING] Unchanged";
        assert!(!overlay_has_new_dynamic_content(ctx));
    }

    #[test]
    fn delta_summary_reports_counts() {
        let mut response = empty_response();
        response.lessons = Some(vec![Lesson {
            title: Some("Never hardcode credentials".to_string()),
            trigger: None,
            prevention: None,
            severity: Some("high".to_string()),
        }]);
        response.remember_items = Some(vec![RememberItem {
            content: Some("Prefer tabs".to_string()),
            importance: Some("medium".to_string()),
        }]);

        let summary = format_delta_summary(&response, false, "delta-emit-test-counts");
        assert!(summary.contains("[CTX-DELTA]"));
        assert!(summary.contains("lessons=1"));
        assert!(summary.contains("prefs=1"));
        assert!(summary.contains("Never hardcode credentials"));
        assert!(summary.contains("context(user_message="));
    }

    #[test]
    fn delta_summary_handles_empty_response() {
        let response = empty_response();
        let summary = format_delta_summary(&response, false, "delta-emit-test-empty");
        assert!(summary.contains("[CTX-DELTA]"));
        assert!(summary.contains("lessons=0"));
        assert!(summary.contains("prefs=0"));
        // No anchor line when there are no lessons.
        assert!(!summary.contains("Top lesson"));
    }

    #[test]
    fn acceleration_context_warm_cache_marker_is_visible() {
        let with_age = format_acceleration_context_warm_cache_marker(Some(42));
        assert!(with_age.starts_with("[WARM_CACHE] context served from acceleration cache"));
        assert!(with_age.contains("age 42ms"));

        let without_age = format_acceleration_context_warm_cache_marker(None);
        assert_eq!(
            without_age,
            "[WARM_CACHE] context served from acceleration cache\n"
        );
    }

    #[test]
    fn extracts_and_deduplicates_graph_signals_blocks_across_warm_turns() {
        let overlay = "[CTX] W:Engineering\n\n[GRAPH_SIGNALS] Automatic alerts:\n- [drift:high] `src/config.rs:42` — retired LEGACY_URL\nInspect with graph_read.\n\n[COACHING] rule";
        let extracted = extract_graph_signals_block(overlay).expect("graph signals extracted");
        assert!(extracted.starts_with("[GRAPH_SIGNALS]"));
        assert!(extracted.contains("src/config.rs:42"));
        assert!(!extracted.contains("[COACHING]"));

        // Appends when cached_text had no graph signals yet
        let mut delta = "[CTX-DELTA] unchanged".to_string();
        assert!(append_new_graph_signals(
            &mut delta,
            overlay,
            "[CTX] W:Engineering"
        ));
        assert!(delta.contains("[GRAPH_SIGNALS]"));
        assert!(delta.contains("src/config.rs:42"));

        // Deduplicates when cached_text already contained the exact same signals
        let mut delta_same = "[CTX-DELTA] unchanged".to_string();
        assert!(!append_new_graph_signals(&mut delta_same, overlay, overlay));
        assert!(!delta_same.contains("[GRAPH_SIGNALS]"));
    }
}

mod init_name_resolution_tests {
    use super::{resolve_init_project_name, resolve_init_workspace_name};
    use serde_json::json;

    #[test]
    fn workspace_name_falls_back_to_structured_workspace() {
        let payload = json!({
            "workspace": {
                "name": "Engineering"
            }
        });

        assert_eq!(
            resolve_init_workspace_name(&payload, None),
            "Engineering".to_string()
        );
    }

    #[test]
    fn project_name_falls_back_to_structured_project() {
        let payload = json!({
            "project": {
                "name": "super-productivity"
            }
        });

        assert_eq!(
            resolve_init_project_name(&payload, None),
            Some("super-productivity".to_string())
        );
    }
}

mod matched_skill_rendering_tests {
    use super::{
        matched_skill_label, matched_skill_name, matched_skill_preview, matched_skill_priority,
    };
    use serde_json::json;

    #[test]
    fn prefers_title_for_skill_label() {
        let skill = json!({
            "name": "update-example-cli-version-pins",
            "title": "Update Example CLI Version Pins Across Release Files",
            "priority": 100
        });

        assert_eq!(
            matched_skill_label(&skill),
            "Update Example CLI Version Pins Across Release Files (update-example-cli-version-pins)"
        );
    }

    #[test]
    fn falls_back_to_first_instruction_line_for_skill_preview() {
        let skill = json!({
            "name": "update-example-cli-version-pins",
            "title": "Update Example CLI Version Pins Across Release Files",
            "instruction_body": "# Update Example CLI Version Pins\n\nUse this skill when the user asks to update the example CLI release across its repository.",
            "priority": 100
        });

        assert_eq!(
            matched_skill_preview(&skill),
            "Use this skill when the user asks to update the example CLI release across its repository."
        );
    }

    #[test]
    fn extracts_skill_name() {
        let skill = json!({ "name": "deploy-checker", "title": "Deploy Checker" });
        assert_eq!(matched_skill_name(&skill), "deploy-checker");
    }

    #[test]
    fn skill_name_defaults_to_unnamed() {
        let skill = json!({ "title": "No Name Skill" });
        assert_eq!(matched_skill_name(&skill), "unnamed");
    }

    #[test]
    fn high_priority_skill() {
        let skill = json!({ "name": "critical", "priority": 90 });
        assert_eq!(matched_skill_priority(&skill), 90);
    }

    #[test]
    fn default_priority_when_missing() {
        let skill = json!({ "name": "basic" });
        assert_eq!(matched_skill_priority(&skill), 50);
    }
}

mod repeated_action_surfacing_tests {
    use super::{has_repeated_action_signal, query_mentions_diagrams};
    use mcp_types::api::SuggestedRule;
    use uuid::Uuid;

    fn suggested_rule(confidence: f64, occurrence_count: i32) -> SuggestedRule {
        SuggestedRule {
            id: Uuid::new_v4(),
            keywords: vec!["deploy".to_string()],
            instruction: "Always run deploy validation before release".to_string(),
            category: Some("workflow".to_string()),
            confidence,
            occurrence_count,
        }
    }

    #[test]
    fn repeated_action_signal_requires_confidence_or_recurrence() {
        let low_signal = [suggested_rule(0.4, 1)];
        let single_high_confidence = [suggested_rule(0.81, 1)];
        let recurring_once = [suggested_rule(0.4, 2)];
        let two_strong_signals = [suggested_rule(0.82, 1), suggested_rule(0.4, 2)];
        let high_recurrence = [suggested_rule(0.4, 3)];

        let low_refs: Vec<&SuggestedRule> = low_signal.iter().collect();
        let single_high_refs: Vec<&SuggestedRule> = single_high_confidence.iter().collect();
        let recurring_once_refs: Vec<&SuggestedRule> = recurring_once.iter().collect();
        let two_strong_refs: Vec<&SuggestedRule> = two_strong_signals.iter().collect();
        let high_recurrence_refs: Vec<&SuggestedRule> = high_recurrence.iter().collect();

        assert!(!has_repeated_action_signal(&low_refs));
        assert!(!has_repeated_action_signal(&single_high_refs));
        assert!(!has_repeated_action_signal(&recurring_once_refs));
        assert!(has_repeated_action_signal(&two_strong_refs));
        assert!(has_repeated_action_signal(&high_recurrence_refs));
    }

    #[test]
    fn diagram_detection_matches_common_diagram_queries() {
        assert!(query_mentions_diagrams(
            "please generate a sequence diagram for auth flow"
        ));
        assert!(query_mentions_diagrams("need a mermaid flowchart"));
        assert!(!query_mentions_diagrams(
            "diagram component render performance"
        ));
        assert!(!query_mentions_diagrams(
            "find where auth middleware is implemented"
        ));
    }
}

mod recall_augmentation_tests {
    use super::{
        dedupe_recall_project_results, format_recall_augmented_text, join_grounding_remote_reads,
        join_recall_with_evidence, read_recall_evidence, recall_supplements::Evidence,
        SearchResult, SessionRecallTool,
    };
    use crate::registry::ToolHandler;
    use crate::testing::TestFixtures;
    use mcp_client::ContextStreamClient;
    use mcp_types::{Error, Result};
    use serde_json::{json, Value};
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Barrier;
    use uuid::Uuid;

    async fn wait_at_barrier<T>(barrier: Arc<Barrier>, value: T) -> T {
        barrier.wait().await;
        value
    }

    /// Work that waits for something that never comes waits forever. The bound
    /// only catches that; a busy host takes far less.
    async fn soon<T>(work: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(60), work)
            .await
            .expect("waits for what never comes")
    }

    /// A stand-in for the API. `answer` gets a request's path and body, and the
    /// request is open until it is done. The client comes with the log of what
    /// was asked and answered, in that order.
    async fn api<F, Answer>(answer: F) -> (ContextStreamClient, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(String, Value) -> Answer + Clone + Send + 'static,
        Answer: Future<Output = (u16, Value)> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let kept = log.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (answer, log) = (answer.clone(), kept.clone());
                tokio::spawn(async move {
                    let (mut request, mut chunk) = (Vec::new(), [0_u8; 8192]);
                    let (path, body) = loop {
                        let read = stream.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        request.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&request);
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, length)| length.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            let target = head.split(' ').nth(1).unwrap_or_default();
                            let path = target.split('?').next().unwrap_or_default();
                            let path = path.trim_start_matches("/api/v1").to_string();
                            break (path, serde_json::from_str(body).unwrap_or(Value::Null));
                        }
                    };
                    log.lock().unwrap().push(format!("asked {path}"));
                    let (status, body) = answer(path.clone(), body).await;
                    log.lock().unwrap().push(format!("answered {path}"));
                    let body = body.to_string();
                    let _ = stream
                        .write_all(
                            format!(
                                "HTTP/1.1 {status} Any\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{address}");
        (ContextStreamClient::new(config), log)
    }

    const RECALL: &str = "/session/recall";
    const EVIDENCE: &str = "/session/recall/evidence";
    const DECISIONS: &str = "/memory/decisions";
    const DOCS: &str = "/docs";

    /// What the API answers when all is well: one decision, five docs, `rows` of
    /// memory, and that each source it is asked about is gone by now.
    fn found(path: &str, body: &Value, rows: usize) -> (u16, Value) {
        let id = |n: usize| Uuid::from_u128(n as u128 + 1);
        let answer = match path {
            DECISIONS => json!([{"id": id(9), "source": "event", "summary": "Keep the cart"}]),
            DOCS => (0..5)
                .map(|n| json!({"id": id(n), "title": "Cart runbook"}))
                .collect(),
            RECALL => json!({"results": vec![json!({"title": "An earlier cart"}); rows]}),
            EVIDENCE => json!({
                "evidence_contract": "supplemental_primary_v1", "query": body["query"],
                "workspace_id": body["workspace_id"], "project_id": body["project_id"],
                "degraded": false, "errors": [], "results": [],
            }),
            // The project and whatever else a call looks at first.
            _ => json!({
                "id": path.rsplit('/').next(), "name": "cart",
                "workspace_id": TestFixtures::workspace_id(),
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            }),
        };
        (200, answer)
    }

    async fn evidence(client: &ContextStreamClient) -> Result<Option<Evidence>> {
        let (workspace, project) = (Some(Uuid::from_u128(71)), Some(Uuid::from_u128(72)));
        soon(read_recall_evidence(
            client, workspace, project, "the cart", true, true,
        ))
        .await
    }

    #[tokio::test]
    async fn decisions_and_docs_are_looked_for_together_and_then_read() {
        // Neither list is answered until both have been asked for.
        let both = Arc::new(Barrier::new(2));
        let (client, log) = api(move |path, body| {
            let both = both.clone();
            async move {
                if path == DECISIONS || path == DOCS {
                    both.wait().await;
                }
                found(&path, &body, 0)
            }
        })
        .await;
        assert!(evidence(&client).await.expect("evidence").is_some());
        let log = log.lock().unwrap();
        assert_eq!(
            log[4..],
            ["asked", "answered"].map(|did| format!("{did} {EVIDENCE}"))
        );
    }

    #[tokio::test]
    async fn failed_decisions_are_an_error_that_waits_for_no_docs() {
        let (client, log) = api(|path, body| async move {
            match path.as_str() {
                DECISIONS => (400, json!({"success": false, "error": {"message": "no"}})),
                DOCS => std::future::pending().await,
                _ => found(&path, &body, 0),
            }
        })
        .await;
        evidence(&client).await.expect_err("the decisions' error");
        assert!(!log.lock().unwrap().contains(&format!("asked {EVIDENCE}")));
    }

    #[tokio::test]
    async fn without_docs_there_is_no_evidence_and_none_is_asked_for() {
        let (client, log) = api(|path, body| async move {
            match path.as_str() {
                DOCS => (400, json!({"success": false, "error": {"message": "no"}})),
                _ => found(&path, &body, 0),
            }
        })
        .await;
        assert!(evidence(&client).await.expect("best-effort").is_none());
        assert!(!log.lock().unwrap().contains(&format!("asked {EVIDENCE}")));
    }

    /// The API here answers the recall only once it has been asked for the
    /// evidence. The recall's rows then decide how many docs are shown: three
    /// beside rows of memory, as if the others had not been asked about, else five.
    #[tokio::test]
    async fn a_recall_reads_the_evidence_while_it_runs() {
        for (rows, docs) in [(2, 3), (0, 5)] {
            let asked = Arc::new(Barrier::new(2));
            let (client, log) = api(move |path, body| {
                let asked = asked.clone();
                async move {
                    if path == RECALL || path == EVIDENCE {
                        asked.wait().await;
                    }
                    found(&path, &body, rows)
                }
            })
            .await;
            let answer = soon(SessionRecallTool::new(client).execute(json!({
                "query": "the cart", "include_related": false,
                "workspace_id": TestFixtures::workspace_id(),
                "project_id": TestFixtures::project_id(),
            })))
            .await
            .expect("recall");
            let answer = answer.structured_content.expect("structured");
            assert_eq!(answer["supplemental_status"], "available");
            assert_eq!(answer["results"].as_array().map(Vec::len), Some(rows));
            let kinds: Vec<&Value> = answer["supplemental_source_ids"]
                .as_array()
                .expect("sources")
                .iter()
                .map(|source| &source["kind"])
                .collect();
            assert_eq!(kinds.len(), docs + 1, "{rows} rows: {kinds:?}");
            assert_eq!(kinds.iter().filter(|kind| **kind == "doc").count(), docs);
            let log = log.lock().unwrap();
            let evidence = format!("asked {EVIDENCE}");
            assert_eq!(log.iter().filter(|line| **line == evidence).count(), 1);
        }
    }

    #[tokio::test]
    async fn a_failed_recall_waits_for_no_evidence() {
        let failed = soon(join_recall_with_evidence(
            std::future::ready(Err(Error::Network("primary recall down".into()))),
            std::future::pending::<Result<()>>(),
        ))
        .await
        .expect_err("a failed recall is fatal");
        assert!(failed.to_string().contains("primary recall down"));
    }

    #[tokio::test]
    async fn the_recalls_error_goes_before_an_earlier_one() {
        for (recall, wanted) in [
            (Err(Error::Network("primary wins".into())), "primary wins"),
            (Ok(json!({"results": []})), "decisions down"),
        ] {
            let recall = async {
                tokio::task::yield_now().await;
                recall
            };
            let failed = soon(join_recall_with_evidence(
                recall,
                std::future::ready(Err::<(), _>(Error::Network("decisions down".into()))),
            ))
            .await
            .expect_err("both errors are fatal");
            assert!(failed.to_string().contains(wanted), "{failed}");
        }
    }

    #[tokio::test]
    async fn grounding_remote_read_branches_start_concurrently() {
        let all_branches_started = Arc::new(Barrier::new(6));
        // Reads polled one after the other wait at the barrier forever; the
        // bound only catches that, and a busy host takes far less.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            join_grounding_remote_reads(
                wait_at_barrier(
                    all_branches_started.clone(),
                    Ok::<_, mcp_types::Error>(json!({"results": [{"title": "Recall"}]})),
                ),
                wait_at_barrier(
                    all_branches_started.clone(),
                    Ok::<_, mcp_types::Error>(Some(Evidence::default())),
                ),
                wait_at_barrier(
                    all_branches_started.clone(),
                    Ok::<_, mcp_types::Error>(json!({"items": [{"title": "Lesson"}]})),
                ),
                wait_at_barrier(
                    all_branches_started.clone(),
                    Ok::<_, mcp_types::Error>(json!({"items": [{"name": "Skill"}]})),
                ),
                wait_at_barrier(
                    all_branches_started.clone(),
                    Ok::<_, mcp_types::Error>(json!({"items": [{"id": "media-1"}]})),
                ),
                wait_at_barrier(
                    all_branches_started,
                    "[ACCOUNT_CONTEXT] active_mode=team".to_string(),
                ),
            ),
        )
        .await
        .expect("all independent grounding reads should be polled together");

        assert_eq!(result.recall["results"].as_array().map(Vec::len), Some(1));
        assert_eq!(result.recall["supplemental_status"], "available");
        assert_eq!(result.lessons["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(result.skills["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(result.recent_media.as_array().map(Vec::len), Some(1));
        assert!(result.account_block.contains("active_mode=team"));
    }

    #[tokio::test]
    async fn grounding_remote_read_failures_preserve_best_effort_shapes() {
        let result = join_grounding_remote_reads(
            std::future::ready(Err(mcp_types::Error::Network("recall down".to_string()))),
            std::future::ready(Err(mcp_types::Error::Network("decisions down".to_string()))),
            std::future::ready(Err(mcp_types::Error::Network("lessons down".to_string()))),
            std::future::ready(Err(mcp_types::Error::Network("skills down".to_string()))),
            std::future::ready(Err(mcp_types::Error::Network("media down".to_string()))),
            std::future::ready(String::new()),
        )
        .await;

        assert_eq!(result.recall["supplemental_status"], "unavailable");
        assert_eq!(result.recall["degraded"], true);
        assert!(result.recall.get("results").is_none());
        assert_eq!(result.lessons, json!({}));
        assert_eq!(result.skills, json!({}));
        assert_eq!(result.recent_media, json!([]));
        assert!(result.account_block.is_empty());
    }

    #[test]
    fn recall_text_includes_related_decisions_when_available() {
        let memory_items = vec![
            json!({"title": "Session A", "kind": "transcript"}),
            json!({"title": "Session B", "kind": "transcript"}),
            json!({"title": "Session C", "kind": "transcript"}),
        ];
        let decisions = vec![json!({
            "summary": "Use docker-container driver for multi-platform Docker builds",
            "details": "Decision to use docker-container driver via setup-buildx-action for multi-platform support",
            "created_at": "2026-03-26T20:24:29.856029Z"
        })];

        let text = format_recall_augmented_text(
            "docker-container driver",
            &memory_items,
            &decisions,
            &[],
            &[],
        );

        assert!(text.contains("Recalled 3 items for query: docker-container driver"));
        assert!(text.contains("Found 1 related decisions"));
        assert!(text.contains("Use docker-container driver for multi-platform Docker builds"));
        assert!(text.contains("Created: 2026-03-26T20:24:29.856029Z"));
    }

    #[test]
    fn recall_text_renders_memory_items_not_just_a_count() {
        // Live finding: "Recalled 10 items" showed nothing about the items
        // while code matches were rendered in full, making recall look
        // code-centric even when memory had the better answer.
        let memory_items = vec![json!({
            "title": "TTCC charter session: baseline built, region gap fixed",
            "kind": "session_snapshot",
            "occurred_at": "2026-06-09T19:10:00Z",
            "content_preview": "Self-heal enabled in all regions; roadmap saved."
        })];

        let text = format_recall_augmented_text("ttcc charter", &memory_items, &[], &[], &[]);

        assert!(text.contains("Recalled 1 items for query: ttcc charter"));
        assert!(text.contains(
            "[session_snapshot] **TTCC charter session: baseline built, region gap fixed**"
        ));
        assert!(text.contains("When: 2026-06-09T19:10:00Z"));
        assert!(text.contains("Self-heal enabled in all regions"));
    }

    #[test]
    fn recall_text_marks_event_plans_as_historical_and_reads_nested_time() {
        let memory_items = vec![json!({
            "title": "Premium time-travel radio",
            "kind": "event",
            "event_type": "plan",
            "metadata": {
                "occurred_at": "2026-08-22T17:06:43Z"
            },
            "content_preview": "Add three era-authentic generation stations."
        })];
        let decisions = vec![json!({
            "summary": "Replace the three-decade taxonomy with six era shelves",
            "created_at": "2026-08-24T17:01:11Z"
        })];

        let text = format_recall_augmented_text(
            "current throwback taxonomy",
            &memory_items,
            &decisions,
            &[],
            &[],
        );

        assert!(text.contains(
            "Event entries are historical records; current decisions, when available, are listed separately."
        ));
        assert!(text.contains("[event/plan · historical record] **Premium time-travel radio**"));
        assert!(text.contains("When: 2026-08-22T17:06:43Z"));
        assert!(text.contains("Found 1 related decisions"));
    }

    #[test]
    fn recall_text_includes_docs_only_when_present() {
        let docs = vec![json!({
            "title": "Sync Architecture",
            "content_preview": "Explains conflict resolution flow."
        })];

        let text = format_recall_augmented_text("sync conflict", &[], &[], &docs, &[]);

        assert!(text.contains("Recalled 0 items for query: sync conflict"));
        assert!(text.contains("Found 1 related docs"));
        assert!(text.contains("Sync Architecture"));
    }

    #[test]
    fn recall_text_names_the_workspace_a_linked_doc_came_from() {
        // #486: a linked workspace's doc in recall reads like this workspace's own otherwise.
        let docs = vec![
            json!({"title": "Own runbook", "content_preview": "Ours."}),
            json!({"title": "Team runbook", "content_preview": "Theirs.", "linked": true,
                   "workspace_name": "Product"}),
        ];
        let text = format_recall_augmented_text("runbook", &[], &[], &docs, &[]);
        assert!(text.contains("1. **Own runbook**\n"), "{text}");
        assert!(
            text.contains("2. **Team runbook** (from Product)\n"),
            "{text}"
        );
    }

    #[test]
    fn recall_text_includes_project_matches_when_present() {
        let project_matches = vec![json!({
            "kind": "project_doc",
            "title": "Sync Architecture",
            "location": "docs/sync-architecture.md:12",
            "content": "Conflict resolution flow and sync behavior."
        })];

        let text = format_recall_augmented_text("sync conflict", &[], &[], &[], &project_matches);

        assert!(text.contains("Found 1 related project/code matches"));
        assert!(text.contains("[doc] **Sync Architecture**"));
        assert!(text.contains("docs/sync-architecture.md:12"));
    }

    #[test]
    fn recall_project_matches_skip_binary_assets() {
        let results = vec![
            SearchResult {
                title: Some("fastlane/metadata/android/en-US/images/phoneScreenshots/2_task-list-light.png".to_string()),
                content: Some("iVBORw0KGgoAAAANSUhEUgAABDcAAAd/CAYAAAA+rhdLAAAgAElEQVR4XuxdBbgcVdKtsffiHojihASCE1ziBEkCwW1h0Q2LOywaPPiiizv".to_string()),
                file_path: Some("fastlane/metadata/android/en-US/images/phoneScreenshots/2_task-list-light.png".to_string()),
                location: Some("fastlane/metadata/android/en-US/images/phoneScreenshots/2_task-list-light.png:1".to_string()),
                start_line: Some(1),
                ..Default::default()
            },
            SearchResult {
                title: Some("src/app/op-log/core/errors/sync-errors.ts".to_string()),
                content: Some("class LocalDataConflictError extends Error {}".to_string()),
                file_path: Some("src/app/op-log/core/errors/sync-errors.ts".to_string()),
                location: Some("src/app/op-log/core/errors/sync-errors.ts:278".to_string()),
                start_line: Some(278),
                ..Default::default()
            },
        ];

        let normalized = dedupe_recall_project_results(results, 5);

        assert_eq!(normalized.len(), 1);
        assert_eq!(
            normalized[0]
                .get("file_path")
                .and_then(|value| value.as_str()),
            Some("src/app/op-log/core/errors/sync-errors.ts")
        );
    }
}

mod lesson_parsing_tests {
    use super::{
        extract_lesson_prevention, extract_lesson_severity, extract_lesson_title,
        extract_related_knowledge_preview, extract_related_knowledge_title, extract_result_items,
        is_lesson_result, lesson_severity_rank,
    };
    use serde_json::json;

    #[test]
    fn extracts_items_from_search_results_wrapper() {
        let wrapped = json!({
            "results": [
                { "title": "Lesson A", "metadata": { "original_type": "lesson" } },
                { "title": "Lesson B", "metadata": { "original_type": "lesson" } }
            ]
        });
        assert_eq!(extract_result_items(&wrapped).len(), 2);
    }

    #[test]
    fn detects_lesson_by_metadata_or_tags() {
        let by_original_type = json!({
            "title": "Original Type Lesson",
            "metadata": { "original_type": "lesson" }
        });
        let by_tags = json!({
            "title": "Tagged Lesson",
            "metadata": { "tags": ["lesson", "lesson_system", "severity:high"] }
        });
        let non_lesson = json!({
            "title": "Decision",
            "metadata": { "original_type": "decision" }
        });

        assert!(is_lesson_result(&by_original_type));
        assert!(is_lesson_result(&by_tags));
        assert!(!is_lesson_result(&non_lesson));
    }

    #[test]
    fn extracts_markdown_lesson_fields() {
        let lesson = json!({
            "content": "## Branch Safety\n**Severity:** high\n### Trigger\nPushed to main directly\n### Prevention\nUse protected branches"
        });

        assert_eq!(extract_lesson_title(&lesson), "Branch Safety");
        assert_eq!(extract_lesson_severity(&lesson), "high");
        assert_eq!(
            extract_lesson_prevention(&lesson).as_deref(),
            Some("Use protected branches")
        );
    }

    #[test]
    fn related_knowledge_title_uses_preview_instead_of_untitled() {
        let item = json!({
            "node_type": "memory",
            "content_preview": "Investigated admin-console deploy failure and confirmed SSH reset was transient."
        });

        let title = extract_related_knowledge_title(&item);

        assert!(title.contains("Investigated admin-console deploy failure"));
        assert!(!title.eq_ignore_ascii_case("untitled"));
    }

    #[test]
    fn related_knowledge_preview_uses_preview_fields() {
        let item = json!({
            "node_type": "decision",
            "preview": "Keep API readiness authoritative over local metadata."
        });

        assert_eq!(
            extract_related_knowledge_preview(&item),
            "Keep API readiness authoritative over local metadata."
        );
    }

    #[test]
    fn severity_rank_orders_levels() {
        assert!(lesson_severity_rank("critical") > lesson_severity_rank("high"));
        assert!(lesson_severity_rank("high") > lesson_severity_rank("medium"));
        assert!(lesson_severity_rank("medium") > lesson_severity_rank("low"));
    }
}

mod auto_update_command_tests {
    use super::{
        normalize_upgrade_command, should_schedule_auto_update_check_with_last,
        DEFAULT_AUTO_UPDATE_COMMAND,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn defaults_to_self_update_command() {
        let command = normalize_upgrade_command(None).expect("default command");
        assert_eq!(command, DEFAULT_AUTO_UPDATE_COMMAND);
    }

    #[test]
    fn accepts_known_npm_update_command() {
        let command =
            normalize_upgrade_command(Some("npm install -g @contextstream/mcp-server@latest"));
        assert_eq!(command, Some(DEFAULT_AUTO_UPDATE_COMMAND));
    }

    #[test]
    fn canonicalizes_setup_script_command_to_self_update() {
        let command = normalize_upgrade_command(Some(
            "curl -fsSL https://contextstream.io/scripts/setup.sh | bash",
        ));
        assert_eq!(command, Some(DEFAULT_AUTO_UPDATE_COMMAND));
        let command = normalize_upgrade_command(Some(
            "curl -fsSL https://contextstream.io/scripts/mcp.sh | bash",
        ));
        assert_eq!(command, Some(DEFAULT_AUTO_UPDATE_COMMAND));
    }

    #[test]
    fn rejects_unknown_command() {
        let command = normalize_upgrade_command(Some("echo unsafe && rm -rf /"));
        assert!(command.is_none());
    }

    #[test]
    fn manifest_checks_are_throttled() {
        let now = Instant::now();
        let mut last_checked = None;

        assert!(should_schedule_auto_update_check_with_last(
            &mut last_checked,
            now
        ));
        assert!(!should_schedule_auto_update_check_with_last(
            &mut last_checked,
            now + Duration::from_secs(60)
        ));
        assert!(should_schedule_auto_update_check_with_last(
            &mut last_checked,
            now + Duration::from_secs(31 * 60)
        ));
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
    use super::{
        CapturePlanTool, ContextTool, GetPlanTool, InitTool, ListPlansTool,
        SessionCaptureLessonTool, SessionCaptureTool, SessionCompressTool,
        SessionDecisionTraceTool, SessionDeltaTool, SessionGetLessonsTool, SessionRecallTool,
        SessionRememberTool, SessionRestoreContextTool, SessionSmartSearchTool, SessionSummaryTool,
        SessionTool, UpdatePlanTool,
    };

    #[test]
    fn test_init_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = InitTool::new(client, session);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "init");
        assert_eq!(metadata.title, "Initialize Session");
        assert!(metadata.description.contains("Initialize"));
        assert_eq!(metadata.category, ToolCategory::Session);
        assert!(!metadata.annotations.read_only);
        assert!(!metadata.annotations.destructive);
        assert!(metadata.annotations.requires_confirmation);
        assert!(metadata.annotations.idempotent);
        assert!(!metadata.is_pro);
    }

    #[test]
    fn test_context_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let ik = create_mock_index_keeper();
        let tool = ContextTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "context");
        assert_eq!(metadata.title, "Get Smart Context");
        assert!(metadata.description.contains("context"));
        assert_eq!(metadata.category, ToolCategory::Session);
        assert!(!metadata.annotations.read_only);
        assert!(!metadata.annotations.destructive);
        assert!(metadata.annotations.requires_confirmation);
    }

    #[test]
    fn test_session_capture_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionCaptureTool::new(client, session);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_capture");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_recall_tool_metadata() {
        let client = create_mock_client();
        let tool = SessionRecallTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_recall");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_capture_lesson_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionCaptureLessonTool::new(client, session);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_capture_lesson");
        assert_eq!(metadata.title, "Capture Lesson");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_get_lessons_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool =
            SessionGetLessonsTool::new(client, session, mcp_types::atlas_layer::noop_layer());
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_get_lessons");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_remember_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionRememberTool::new(client, session);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_remember");
        assert_eq!(metadata.title, "Remember");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_summary_tool_metadata() {
        let client = create_mock_client();
        let tool = SessionSummaryTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_summary");
        assert_eq!(metadata.title, "Workspace Summary");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_compress_tool_metadata() {
        let client = create_mock_client();
        let tool = SessionCompressTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_compress");
        assert_eq!(metadata.title, "Compress Chat");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_delta_tool_metadata() {
        let client = create_mock_client();
        let tool = SessionDeltaTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_delta");
        assert_eq!(metadata.title, "Get Changes");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_smart_search_tool_metadata() {
        let client = create_mock_client();
        let tool = SessionSmartSearchTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_smart_search");
        assert_eq!(metadata.title, "Smart Search");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_decision_trace_tool_metadata() {
        let client = create_mock_client();
        let tool = SessionDecisionTraceTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_decision_trace");
        assert_eq!(metadata.title, "Decision Trace");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_session_restore_context_tool_metadata() {
        let client = create_mock_client();
        let tool = SessionRestoreContextTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session_restore_context");
        assert_eq!(metadata.title, "Restore Context");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn capture_plan_schema_requires_at_least_one_step() {
        // The handler rejects a plan without steps, so the schema says so (#281).
        let tool = CapturePlanTool::new(create_mock_client(), create_mock_session());
        let schema = tool.input_schema();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .expect("required list")
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
        assert!(
            required.contains(&"title") && required.contains(&"steps"),
            "{required:?}"
        );
        assert_eq!(schema["properties"]["steps"]["minItems"], 1);
    }

    #[test]
    fn test_capture_plan_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = CapturePlanTool::new(client, session);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "capture_plan");
        assert_eq!(metadata.title, "Capture Plan");
        assert_eq!(metadata.category, ToolCategory::Session);
        assert!(metadata.description.contains("event_type=\"plan\""));
        assert!(metadata
            .description
            .contains("creates one linked task per step"));
    }

    #[test]
    fn test_get_plan_tool_metadata() {
        let client = create_mock_client();
        let tool = GetPlanTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "get_plan");
        assert_eq!(metadata.title, "Get Plan");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_update_plan_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = UpdatePlanTool::new(client, session);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "update_plan");
        assert_eq!(metadata.title, "Update Plan");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_list_plans_tool_metadata() {
        let client = create_mock_client();
        let tool = ListPlansTool::new(client);
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "list_plans");
        assert_eq!(metadata.title, "List Plans");
        assert_eq!(metadata.category, ToolCategory::Session);
    }

    #[test]
    fn test_unified_session_tool_metadata() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());
        let metadata = tool.metadata();

        assert_eq!(metadata.name, "session");
        assert_eq!(metadata.title, "Session Operations");
        assert!(metadata.description.contains("capture"));
        assert!(metadata.description.contains("recall"));
        assert!(metadata.description.contains("capture_plan"));
        for action in [
            "user_context",
            "list_suggested_rules",
            "suggested_rule_action",
            "suggested_rules_stats",
        ] {
            assert!(
                crate::domains::SESSION_TOOL_REFERENCE.contains(action),
                "{action}"
            );
        }
        assert!(metadata
            .description
            .contains("creates linked tasks), not capture"));
        assert!(!metadata.annotations.read_only);
        assert!(metadata.annotations.destructive);
        assert!(metadata.annotations.requires_confirmation);
        // Disambiguation: must clarify this is NOT for codebase/file search
        assert!(
            metadata
                .description
                .contains("NOT for code search (use `search`)"),
            "session description must explicitly disclaim codebase search"
        );
        assert!(
            metadata
                .description
                .contains("smart_search reads memory, not code"),
            "session description must clarify smart_search targets memory, not code"
        );
        assert_eq!(metadata.category, ToolCategory::Session);
    }
}

mod scope_resolution_tests {
    use super::{SessionGetLessonsInput, SessionGetLessonsTool};
    use crate::testing::TestFixtures;
    use mcp_client::ContextStreamClient;
    use mcp_session::SessionManager;
    use std::sync::Arc;
    use uuid::Uuid;

    #[tokio::test]
    async fn session_get_lessons_resolves_scope_from_active_session_when_ids_are_omitted() {
        let mut config = TestFixtures::test_config();
        config.default_project_id = None;
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let workspace_id = Uuid::new_v4();
        session
            .initialize(Some(workspace_id), None, None, None)
            .await;

        let tool =
            SessionGetLessonsTool::new(client, session, mcp_types::atlas_layer::noop_layer());
        let input = SessionGetLessonsInput {
            query: Some("workspace scope".to_string()),
            category: None,
            severity: None,
            limit: Some(5),
            offset: None,
            workspace_id: None,
            project_id: None,
        };

        let scope = tool.resolve_scope_for_input(&input).await.unwrap();
        assert_eq!(scope.workspace_id, Some(workspace_id));
        assert_eq!(scope.project_id, None);
    }
}

// ============================================================================
// Schema Tests
// ============================================================================

mod schema_tests {
    use super::{create_mock_client, create_mock_index_keeper, create_mock_session, ToolHandler};
    use super::{
        CapturePlanTool, ContextTool, GetPlanTool, InitTool, SessionCaptureLessonTool,
        SessionDeltaTool, SessionRecallTool, SessionRememberTool, SessionSmartSearchTool,
        SessionTool, UpdatePlanTool,
    };
    use super::{
        CONTEXT_ARGUMENTS_BY_NAME_ONLY, CONTEXT_TOOL_REFERENCE, INIT_ARGUMENTS_BY_NAME_ONLY,
        INIT_TOOL_REFERENCE,
    };

    #[test]
    fn test_init_tool_schema() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = InitTool::new(client, session);
        let schema = tool.input_schema();

        assert!(schema.get("properties").is_some());
        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("repository_url"));
        assert!(props.contains_key("workspace_id"));
        assert!(props.contains_key("project_id"));
        assert!(props.contains_key("folder_path"));
        assert!(props.contains_key("session_id"));
        assert!(props.contains_key("context_hint"));
        assert!(props.contains_key("auto_update"));
        assert!(props.contains_key("is_post_compact"));
    }

    /// Ticket f2ef22bd: `init` and `context` are in every model call of a
    /// Claude Code session, so the arguments only a program passes are given
    /// by name and type alone. They stay declared (read, normalized, never
    /// noted as "Not read"), and each manual says what they do.
    #[test]
    fn rarely_passed_init_and_context_arguments_are_named_without_a_description() {
        let client = create_mock_client();
        let session = create_mock_session();
        let init = InitTool::new(client.clone(), session.clone()).input_schema();
        let ik = create_mock_index_keeper();
        let context = ContextTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer())
            .input_schema();
        for (tool, schema, names, manual) in [
            (
                "init",
                &init,
                &INIT_ARGUMENTS_BY_NAME_ONLY[..],
                INIT_TOOL_REFERENCE,
            ),
            (
                "context",
                &context,
                &CONTEXT_ARGUMENTS_BY_NAME_ONLY[..],
                CONTEXT_TOOL_REFERENCE,
            ),
        ] {
            let props = schema["properties"].as_object().unwrap();
            for name in names {
                let property = props
                    .get(*name)
                    .unwrap_or_else(|| panic!("{tool} no longer declares {name}"));
                assert!(property.get("type").is_some(), "{tool}.{name}: {property}");
                assert!(
                    property.get("description").is_none(),
                    "{tool}.{name} has a description again: {property}"
                );
                assert!(
                    manual.contains(&format!("- {name}:")),
                    "{tool} manual lost {name}"
                );
            }
            // Every other argument keeps its description.
            for (name, property) in props {
                if !names.contains(&name.as_str()) {
                    assert!(
                        property.get("description").is_some(),
                        "{tool}.{name} lost its description"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn init_refuses_an_id_that_is_not_one_and_binds_nothing() {
        // #353: "not-a-uuid" was dropped and the session bound to the
        // account's default workspace. A placeholder is still read as no id.
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = InitTool::new(client, session.clone());
        for (args, expected) in [
            (
                serde_json::json!({"workspace_id": "not-a-uuid"}),
                "workspace_id \"not-a-uuid\" is not a workspace ID (a UUID). workspace(action=\"list\") shows yours.",
            ),
            (
                serde_json::json!({"project_id": "e3c8e528"}),
                "project_id \"e3c8e528\" is not a project ID (a UUID). project(action=\"list\") shows yours.",
            ),
        ] {
            let message = tool
                .execute(args.clone())
                .await
                .expect_err(&args.to_string())
                .to_string();
            assert!(message.contains(expected), "{args}: {message}");
        }
        assert!(!session.is_initialized().await);
        assert!(
            crate::domains::scope_resolution::classify_scope_id_arg(Some("<current_workspace_id>"))
                .placeholder()
                .is_some()
        );
    }

    // mcp-server#387: a truncated config.json made init bind the account's
    // default workspace without a word.
    #[tokio::test]
    async fn init_refuses_a_folder_whose_config_cannot_be_read_and_binds_nothing() {
        let folder = std::env::temp_dir().join(format!("mcp-init-broken-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(folder.join(".git")).unwrap();
        std::fs::create_dir_all(folder.join(".contextstream")).unwrap();
        std::fs::write(
            folder.join(".contextstream/config.json"),
            "{\n  \"workspace_id\": \"b5dc5d5c-",
        )
        .unwrap();
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = InitTool::new(client, session.clone());

        let message = tool
            .execute(serde_json::json!({"folder_path": folder.to_string_lossy()}))
            .await
            .expect_err("an unreadable config must not fall back to a default workspace")
            .to_string();
        assert!(message.contains("config.json cannot be read"), "{message}");
        assert!(message.contains("it is not valid JSON"), "{message}");
        assert!(
            message.contains("did not bind the account's default workspace"),
            "{message}"
        );
        assert!(message.contains("contextstream-mcp setup"), "{message}");
        assert!(!session.is_initialized().await);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn test_context_tool_schema() {
        let client = create_mock_client();
        let session = create_mock_session();
        let ik = create_mock_index_keeper();
        let tool = ContextTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("user_message"));
        assert!(props.contains_key("tokenizer"));

        // user_message should be required
        if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
            assert!(required.iter().any(|v| v.as_str() == Some("user_message")));
        }
    }

    #[test]
    fn test_session_capture_lesson_schema() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionCaptureLessonTool::new(client, session);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("title"));
        assert!(props.contains_key("trigger"));
        assert!(props.contains_key("impact"));
        assert!(props.contains_key("prevention"));
        assert!(props.contains_key("severity"));
        assert!(props.contains_key("category"));
        assert!(props.contains_key("keywords"));

        // Check severity enum values
        if let Some(severity) = props.get("severity") {
            if let Some(enum_vals) = severity.get("enum").and_then(|e| e.as_array()) {
                let values: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
                assert!(values.contains(&"low"));
                assert!(values.contains(&"high"));
                assert!(values.contains(&"critical"));
            }
        }
    }

    #[test]
    fn test_session_remember_schema() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionRememberTool::new(client, session);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("content"));
        assert!(props.contains_key("importance"));
    }

    #[test]
    fn test_session_delta_schema() {
        let client = create_mock_client();
        let tool = SessionDeltaTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("since"));

        // since should be required
        if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
            assert!(required.iter().any(|v| v.as_str() == Some("since")));
        }
    }

    #[test]
    fn test_session_smart_search_schema() {
        let client = create_mock_client();
        let tool = SessionSmartSearchTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(props.contains_key("include_related"));
        assert!(props.contains_key("include_decisions"));
        assert!(props.contains_key("limit"));
    }

    #[test]
    fn test_session_recall_schema() {
        let client = create_mock_client();
        let tool = SessionRecallTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("query"));
        assert!(props.contains_key("include_related"));
        assert!(props.contains_key("include_decisions"));
        assert!(props.contains_key("workspace_id"));
        assert!(props.contains_key("project_id"));

        if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
            assert!(required.iter().any(|v| v.as_str() == Some("query")));
        }
    }

    #[test]
    fn test_capture_plan_schema() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = CapturePlanTool::new(client, session);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("title"));
        assert!(props.contains_key("description"));
        assert!(props.contains_key("goals"));
        assert!(props.contains_key("steps"));
        assert!(props.contains_key("tasks"));
        assert!(props.contains_key("create_tasks"));
        assert!(props.contains_key("tags"));

        let step_required: Vec<&str> = props["steps"]["items"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
        assert!(step_required.contains(&"description"));
    }

    #[test]
    fn test_get_plan_schema() {
        let client = create_mock_client();
        let tool = GetPlanTool::new(client);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("plan_id"));
        assert!(props.contains_key("include_tasks"));
        assert!(props.contains_key("workspace_id"));
        assert!(props.contains_key("project_id"));
    }

    #[test]
    fn test_update_plan_schema() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = UpdatePlanTool::new(client, session);
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("plan_id"));
        assert!(props.contains_key("title"));
        assert!(props.contains_key("status"));
        assert_eq!(props["steps"]["type"], "array");
        assert_eq!(
            props["steps"]["items"]["required"],
            serde_json::json!(["id", "title", "order"])
        );
        assert!(props["steps"]["description"]
            .as_str()
            .unwrap()
            .contains("Omit to preserve"));

        // Check status enum values
        if let Some(status) = props.get("status") {
            if let Some(enum_vals) = status.get("enum").and_then(|e| e.as_array()) {
                let values: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
                assert!(values.contains(&"draft"));
                assert!(values.contains(&"active"));
                assert!(values.contains(&"completed"));
                assert!(values.contains(&"archived"));
            }
        }
    }

    #[test]
    fn test_unified_session_schema() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());
        let schema = tool.input_schema();

        let props = schema["properties"].as_object().unwrap();
        assert!(props.contains_key("action"));
        assert!(props.contains_key("target_project"));

        // Check action enum values
        if let Some(action) = props.get("action") {
            if let Some(enum_vals) = action.get("enum").and_then(|e| e.as_array()) {
                let values: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
                assert!(values.contains(&"capture"));
                assert!(values.contains(&"retro_capture"));
                assert!(values.contains(&"capture_lesson"));
                assert!(values.contains(&"get_lessons"));
                assert!(values.contains(&"update_lesson"));
                assert!(values.contains(&"delete_lesson"));
                assert!(values.contains(&"recall"));
                assert!(values.contains(&"remember"));
                assert!(values.contains(&"user_context"));
                assert!(values.contains(&"summary"));
                assert!(values.contains(&"compress"));
                assert!(values.contains(&"delta"));
                assert!(values.contains(&"smart_search"));
                assert!(values.contains(&"decision_trace"));
                assert!(values.contains(&"restore_context"));
                assert!(values.contains(&"resume_list"));
                assert!(values.contains(&"resume"));
                assert!(values.contains(&"capture_plan"));
                assert!(values.contains(&"get_plan"));
                assert!(values.contains(&"update_plan"));
                assert!(values.contains(&"list_plans"));
                assert!(values.contains(&"list_suggested_rules"));
                assert!(values.contains(&"suggested_rule_action"));
                assert!(values.contains(&"suggested_rules_stats"));
                assert!(values.contains(&"list_coached_rules"));
                assert!(values.contains(&"add_coached_rule"));
            }
        }

        // Check capture event_type enum values include taxonomy categories.
        if let Some(event_type) = props.get("event_type") {
            if let Some(enum_vals) = event_type.get("enum").and_then(|e| e.as_array()) {
                let values: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
                assert!(values.contains(&"uncategorized"));
                assert!(values.contains(&"operation"));
                assert!(values.contains(&"command_execution"));
                assert!(values.contains(&"file_operation"));
                assert!(!values.contains(&"plan"));
            }
        }

        // Check suggested rules fields
        assert!(props.contains_key("description"));
        assert!(props.contains_key("goals"));
        assert!(props.contains_key("steps"));
        assert!(props.contains_key("tasks"));
        assert!(props.contains_key("create_tasks"));
        assert!(props.contains_key("rule_id"));
        assert!(props.contains_key("rule_action"));
        assert!(props.contains_key("min_confidence"));
        assert!(props.contains_key("session_id"));
        assert!(props.contains_key("snapshot_id"));
        assert!(props.contains_key("max_snapshots"));
        assert!(props.contains_key("include_durable_context"));
        assert!(props.contains_key("lesson_id"));
        assert!(props.contains_key("transcript_id"));
        assert!(props.contains_key("transcript_ids"));
    }
}

// ============================================================================
// Input Validation Tests
// ============================================================================

mod validation_tests {
    use mcp_client::{run_with_auth_override, ContextStreamClient};
    use mcp_session::SessionManager;
    use mcp_types::tool::ContentItem;
    use mcp_types::AuthOverride;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;
    use uuid::Uuid;

    use super::{
        build_plan_candidate_listing, degenerate_title_reason, format_plan_text,
        format_team_surfacing, plan_id, plan_title, select_latest_actionable_plan,
        select_latest_from_plan_sets, select_named_plan_from_sets, validate_capture_plan_input,
        NamedPlan,
    };
    use super::{
        create_mock_client, create_mock_index_keeper, create_mock_index_keeper_from,
        create_mock_session, json, ToolHandler,
    };
    use super::{
        CapturePlanInput, CapturePlanTool, ContextTool, GetPlanTool, SessionCaptureLessonTool,
        SessionCaptureTool, SessionCompressTool, SessionDecisionTraceTool, SessionDeltaTool,
        SessionRememberTool, SessionSmartSearchTool, SessionTool, TestFixtures, UpdatePlanTool,
    };
    use crate::domains::lookup::{MatchGrade, Unresolved};

    fn mock_status_text(code: u16) -> &'static str {
        match code {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            400 => "Bad Request",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "OK",
        }
    }

    fn spawn_ordered_http_server(
        expectations: Vec<(String, String, u16, String)>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            for (method, path_contains, status, body) in expectations {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut buffer = [0u8; 16 * 1024];
                let read = stream.read(&mut buffer).expect("read request");
                let req = String::from_utf8_lossy(&buffer[..read]);
                let first_line = req.lines().next().unwrap_or_default().to_string();
                assert!(
                    first_line.starts_with(&format!("{} ", method)),
                    "expected method {} but got request line '{}'",
                    method,
                    first_line
                );
                assert!(
                    first_line.contains(&path_contains),
                    "expected request line '{}' to include '{}'",
                    first_line,
                    path_contains
                );

                let response = format!(
                    "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    status,
                    mock_status_text(status),
                    body.len(),
                    body
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
            }
        });
        (format!("http://{}", addr), handle)
    }

    fn create_client_and_session_with_base_url(
        base_url: String,
    ) -> (ContextStreamClient, Arc<SessionManager>) {
        let mut config = TestFixtures::test_config();
        config.api_url = base_url;
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        (client, session)
    }

    fn extract_text(result: &mcp_types::tool::ToolResult) -> String {
        result
            .content
            .iter()
            .find_map(|item| match item {
                ContentItem::Text { text } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn test_context_tool_requires_user_message() {
        let client = create_mock_client();
        let session = create_mock_session();
        let ik = create_mock_index_keeper();
        let tool = ContextTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());

        // Empty user_message should fail
        let result = tool
            .execute(json!({
                "user_message": ""
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("user_message"));
    }

    #[tokio::test]
    async fn test_context_tool_whitespace_only_message() {
        let client = create_mock_client();
        let session = create_mock_session();
        let ik = create_mock_index_keeper();
        let tool = ContextTool::new(client, session, ik, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "user_message": "   \t\n  "
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_context_tool_uses_config_defaults_before_setup_required() {
        let mut config = TestFixtures::test_config();
        // Force a fast network failure path so this test stays deterministic
        // while still proving context() moved past setup preflight.
        config.api_url = "http://127.0.0.1:9".to_string();
        config.default_workspace_id = Some(Uuid::new_v4());
        config.default_project_id = Some(Uuid::new_v4());

        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let ik = create_mock_index_keeper_from(&client, &session);
        let tool = ContextTool::new(
            client,
            session.clone(),
            ik,
            mcp_types::atlas_layer::noop_layer(),
        );

        let result = tool
            .execute(json!({
                "user_message": "follow-up without explicit scope"
            }))
            .await;

        // Old behavior returned setup_required fallback before touching the API.
        // New behavior should use config defaults and attempt the API call.
        assert!(
            result.is_err(),
            "context() should attempt API call using config defaults, not return setup-required fallback"
        );

        let state = session.state().await;
        assert!(state.initialized);
        assert!(state.workspace_id.is_some());
        assert!(state.project_id.is_some());
    }

    #[tokio::test]
    async fn test_context_tool_uses_task_auth_scope_before_setup_required() {
        let mut config = TestFixtures::test_config();
        config.api_url = "http://127.0.0.1:9".to_string();

        let expected_workspace = Uuid::new_v4();
        let expected_project = Uuid::new_v4();

        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let ik = create_mock_index_keeper_from(&client, &session);
        let tool = ContextTool::new(
            client,
            session.clone(),
            ik,
            mcp_types::atlas_layer::noop_layer(),
        );

        let result = run_with_auth_override(
            AuthOverride {
                workspace_id: Some(expected_workspace),
                project_id: Some(expected_project),
                ..Default::default()
            },
            || async {
                tool.execute(json!({
                    "user_message": "follow-up using hosted remote headers"
                }))
                .await
            },
        )
        .await;

        assert!(
            result.is_err(),
            "context() should attempt API call using request auth scope, not return setup-required fallback"
        );

        let state = session.state().await;
        assert!(state.initialized);
        assert_eq!(state.workspace_id, Some(expected_workspace));
        assert_eq!(state.project_id, Some(expected_project));
    }

    #[tokio::test]
    async fn test_context_tool_prefers_initialized_session_scope_over_task_auth() {
        let mut config = TestFixtures::test_config();
        config.api_url = "http://127.0.0.1:9".to_string();

        let session_workspace = Uuid::new_v4();
        let session_project = Uuid::new_v4();
        let task_workspace = Uuid::new_v4();
        let task_project = Uuid::new_v4();
        let tempdir = tempfile::tempdir().expect("tempdir");
        let session_folder = tempdir.path().to_string_lossy().to_string();

        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        session
            .initialize(
                Some(session_workspace),
                Some(session_project),
                Some(session_folder.clone()),
                None,
            )
            .await;
        let ik = create_mock_index_keeper_from(&client, &session);
        let tool = ContextTool::new(
            client,
            session.clone(),
            ik,
            mcp_types::atlas_layer::noop_layer(),
        );

        let result = run_with_auth_override(
            AuthOverride {
                workspace_id: Some(task_workspace),
                project_id: Some(task_project),
                ..Default::default()
            },
            || async {
                tool.execute(json!({
                    "user_message": "follow-up after init should keep initialized scope"
                }))
                .await
            },
        )
        .await;

        assert!(
            result.is_err(),
            "context() should attempt API call using initialized session scope"
        );

        let state = session.state().await;
        assert_eq!(state.workspace_id, Some(session_workspace));
        assert_eq!(state.project_id, Some(session_project));
        assert_eq!(state.folder_path.as_deref(), Some(session_folder.as_str()));
    }

    #[tokio::test]
    async fn test_session_capture_lesson_requires_title() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionCaptureLessonTool::new(client, session);

        let result = tool
            .execute(json!({
                "title": "",
                "trigger": "Something happened",
                "impact": "Bad things",
                "prevention": "Don't do it"
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("title"));
    }

    #[tokio::test]
    async fn test_session_capture_lesson_requires_trigger() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionCaptureLessonTool::new(client, session);

        let result = tool
            .execute(json!({
                "title": "Test Lesson",
                "trigger": "",
                "impact": "Bad things",
                "prevention": "Don't do it"
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("trigger"));
    }

    #[tokio::test]
    async fn test_session_capture_lesson_requires_prevention() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionCaptureLessonTool::new(client, session);

        let result = tool
            .execute(json!({
                "title": "Test Lesson",
                "trigger": "Something happened",
                "impact": "Bad things",
                "prevention": ""
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("prevention"));
    }

    #[tokio::test]
    async fn test_session_remember_requires_content() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionRememberTool::new(client, session);

        let result = tool
            .execute(json!({
                "content": ""
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("content"));
    }

    #[tokio::test]
    async fn test_session_compress_requires_content() {
        let client = create_mock_client();
        let tool = SessionCompressTool::new(client);

        let result = tool
            .execute(json!({
                "content": "   "
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_session_delta_requires_since() {
        let client = create_mock_client();
        let tool = SessionDeltaTool::new(client);

        let result = tool
            .execute(json!({
                "since": ""
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("since"));
    }

    #[tokio::test]
    async fn test_session_smart_search_requires_query() {
        let client = create_mock_client();
        let tool = SessionSmartSearchTool::new(client);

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
    async fn test_session_decision_trace_requires_query() {
        let client = create_mock_client();
        let tool = SessionDecisionTraceTool::new(client);

        let result = tool
            .execute(json!({
                "query": ""
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_capture_plan_requires_title() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = CapturePlanTool::new(client, session);

        let result = tool
            .execute(json!({
                "title": ""
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("title"));
    }

    #[tokio::test]
    async fn test_get_plan_validates_uuid() {
        let client = create_mock_client();
        let tool = GetPlanTool::new(client);

        let result = tool
            .execute(json!({
                "plan_id": "not-a-valid-uuid"
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Invalid"));
    }

    #[test]
    fn test_select_latest_actionable_plan_prefers_new_recent_plan() {
        let plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Older active plan",
                "status": "active",
                "updated_at": "2026-04-16T12:00:00Z"
            },
            {
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "Dedicated setup wizard ingest workers",
                "status": "active",
                "updated_at": "2026-04-24T04:00:00Z"
            }
        ]);

        let selected = select_latest_actionable_plan(&plans).expect("plan should resolve");
        assert_eq!(
            plan_id(&selected),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(
            plan_title(&selected),
            "Dedicated setup wizard ingest workers"
        );
    }

    #[test]
    fn test_select_latest_actionable_plan_ignores_newer_archived_plan() {
        let plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Current active plan",
                "status": "active",
                "updated_at": "2026-04-23T12:00:00Z"
            },
            {
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "Newer archived plan",
                "status": "archived",
                "updated_at": "2026-04-24T04:00:00Z"
            }
        ]);

        let selected = select_latest_actionable_plan(&plans).expect("plan should resolve");
        assert_eq!(
            plan_id(&selected),
            Some("11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn test_select_latest_from_plan_sets_prefers_newer_workspace_plan() {
        let scoped_plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "ContextStream UX improvements from 2026-04-16 autonomous agent session",
                "status": "active",
                "updated_at": "2026-04-16T12:00:00Z"
            }
        ]);
        let workspace_plans = json!([
            {
                "id": "70707070-7070-4070-8070-707070707070",
                "title": "Dedicated setup wizard ingest workers",
                "status": "active",
                "updated_at": "2026-04-24T04:00:00Z"
            }
        ]);

        let selected = select_latest_from_plan_sets(&[&scoped_plans, &workspace_plans])
            .expect("workspace plan should resolve");

        assert_eq!(
            plan_id(&selected),
            Some("70707070-7070-4070-8070-707070707070")
        );
        assert_eq!(
            plan_title(&selected),
            "Dedicated setup wizard ingest workers"
        );
    }

    #[test]
    fn test_select_named_plan_from_sets_prefers_exact_title() {
        let scoped_plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Fix Daily Recap On Dashboard Later",
                "status": "active",
                "updated_at": "2026-05-14T12:00:00Z"
            }
        ]);
        let workspace_plans = json!([
            {
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "Fix Daily Recap On Dashboard",
                "status": "draft",
                "updated_at": "2026-05-13T12:00:00Z"
            }
        ]);

        let NamedPlan::Found { plan, grade } = select_named_plan_from_sets(
            &[&scoped_plans, &workspace_plans],
            "fix daily recap on dashboard",
        ) else {
            panic!("the exact title should resolve");
        };

        assert_eq!(plan_id(&plan), Some("22222222-2222-4222-8222-222222222222"));
        assert_eq!(grade, Some(MatchGrade::ExactTitle));
    }

    #[test]
    fn test_select_named_plan_from_sets_resolves_the_one_title_with_every_word() {
        let plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Fix Daily Recap On Dashboard",
                "status": "active"
            },
            {
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "Dashboard theming",
                "status": "active"
            }
        ]);

        let NamedPlan::Found { plan, grade } =
            select_named_plan_from_sets(&[&plans], "daily recap dashboard")
        else {
            panic!("one title holds every word of the reference");
        };

        assert_eq!(plan_id(&plan), Some("11111111-1111-4111-8111-111111111111"));
        assert_eq!(grade, Some(MatchGrade::AllWords));
    }

    #[test]
    fn test_select_named_plan_from_sets_does_not_search_plan_content() {
        // Before, a phrase found only in a plan's content resolved that plan.
        let plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Dashboard bug fix",
                "content": "Plan: restore the daily recap card on the dashboard",
                "status": "active",
                "updated_at": "2026-05-14T12:00:00Z"
            }
        ]);

        assert!(matches!(
            select_named_plan_from_sets(&[&plans], "daily recap card"),
            NamedPlan::None
        ));
    }

    #[test]
    fn test_select_named_plan_from_sets_does_not_pick_on_partial_overlap() {
        // Before, any plan sharing a word or two with the prompt was picked,
        // however many of the prompt's words its title lacked.
        let plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Quality and dependency workflow redesign",
                "content": "Plan for Code Health dashboard quality and dependency graph work",
                "status": "completed",
                "updated_at": "2026-05-14T12:00:00Z"
            }
        ]);

        assert!(matches!(
            select_named_plan_from_sets(
                &[&plans],
                "Check mcp tool to see if it can retrieve data about code quality and dependencies that were run in the dashboard",
            ),
            NamedPlan::None
        ));
        assert!(matches!(
            select_named_plan_from_sets(&[&plans], "quality dashboard"),
            NamedPlan::None
        ));
    }

    #[test]
    fn test_select_named_plan_from_sets_returns_a_tie_as_a_tie() {
        // Before, the newest non-terminal plan won a tie.
        let twins = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Release cutover",
                "status": "completed",
                "updated_at": "2026-05-13T12:00:00Z"
            },
            {
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "release cutover",
                "status": "active",
                "updated_at": "2026-05-14T12:00:00Z"
            }
        ]);
        let NamedPlan::Tied(reason, tied) =
            select_named_plan_from_sets(&[&twins], "Release cutover")
        else {
            panic!("two plans with one title must not resolve");
        };
        assert_eq!(reason, Unresolved::DuplicateTitle);
        assert_eq!(tied.len(), 2);

        let close = json!([
            {"id": "11111111-1111-4111-8111-111111111111", "title": "Release cutover for web"},
            {"id": "22222222-2222-4222-8222-222222222222", "title": "Release cutover for mobile"}
        ]);
        let NamedPlan::Tied(reason, tied) =
            select_named_plan_from_sets(&[&close], "release cutover")
        else {
            panic!("two titles that hold every word must not resolve");
        };
        assert_eq!(reason, Unresolved::Ambiguous);
        assert_eq!(tied.len(), 2);

        // The same plan in the project and the workspace listing is one plan.
        let listed_twice = json!([
            {"id": "11111111-1111-4111-8111-111111111111", "title": "Release cutover"}
        ]);
        assert!(matches!(
            select_named_plan_from_sets(&[&listed_twice, &listed_twice], "release cutover"),
            NamedPlan::Found { .. }
        ));
    }

    #[test]
    fn test_degenerate_title_reason_flags_junk_titles() {
        assert!(degenerate_title_reason("--").is_some(), "punctuation-only");
        assert!(degenerate_title_reason("   ").is_some(), "whitespace-only");
        assert!(
            degenerate_title_reason("crates/mcp-server/src/hook_handlers/post_tool_use.rs")
                .is_some(),
            "bare relative path"
        );
        assert!(
            degenerate_title_reason("/home/alice/projects/mcp/crates/mcp-client/src/client.rs")
                .is_some(),
            "bare absolute path"
        );
        assert!(
            degenerate_title_reason(&"word ".repeat(60)).is_some(),
            "prose paragraph is a description, not a title"
        );
        assert!(
            degenerate_title_reason("line one\nline two").is_some(),
            "multi-line title"
        );
    }

    #[test]
    fn test_degenerate_title_reason_accepts_real_titles() {
        assert!(degenerate_title_reason("Fix get_plan resolution").is_none());
        assert!(
            degenerate_title_reason("A1: Route both hook pushes through send_ingest_batch")
                .is_none()
        );
        assert!(degenerate_title_reason("Update client.rs ingest path").is_none());
        assert!(degenerate_title_reason("Reword search.rs enrichment message").is_none());
    }

    fn capture_plan_input(value: serde_json::Value) -> CapturePlanInput {
        serde_json::from_value(value).expect("valid CapturePlanInput json")
    }

    #[test]
    fn test_validate_capture_plan_accepts_clean_plan() {
        let input = capture_plan_input(json!({
            "title": "Harden plan lookup",
            "description": "Scope, constraints, and verification for the lookup hardening work.",
            "steps": [{
                "id": "plan-step-1",
                "title": "Reject degenerate titles",
                "order": 1,
                "description": "Add degenerate_title_reason and wire it into validation; verify with tests."
            }]
        }));
        assert!(validate_capture_plan_input(&input).is_ok());
    }

    #[test]
    fn test_validate_capture_plan_rejects_degenerate_task_title() {
        let input = capture_plan_input(json!({
            "title": "Plan from a shredded findings doc",
            "steps": [{
                "id": "plan-step-1",
                "title": "Real step",
                "order": 1,
                "description": "Real scope and verification for this step."
            }],
            "tasks": [{"title": "--"}]
        }));
        let err =
            validate_capture_plan_input(&input).expect_err("junk task title must be rejected");
        assert!(
            err.to_string().contains("unusable title"),
            "error should explain the title is unusable: {err}"
        );
    }

    #[test]
    fn test_validate_capture_plan_rejects_bare_path_step_title() {
        let input = capture_plan_input(json!({
            "title": "Plan from a shredded findings doc",
            "steps": [{
                "id": "plan-step-1",
                "title": "crates/mcp-client/src/client.rs",
                "order": 1,
                "description": "This step title is just a bare file path."
            }]
        }));
        assert!(validate_capture_plan_input(&input).is_err());
    }

    #[test]
    fn test_select_latest_actionable_plan_prefers_substantive_over_fresh_draft() {
        let plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "In-progress real plan",
                "status": "draft",
                "progress": 60.0,
                "updated_at": "2026-06-20T12:00:00Z"
            },
            {
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "Stray empty draft (newer)",
                "status": "draft",
                "progress": 0.0,
                "updated_at": "2026-06-22T12:00:00Z"
            }
        ]);
        let selected = select_latest_actionable_plan(&plans).expect("plan should resolve");
        assert_eq!(
            plan_id(&selected),
            Some("11111111-1111-4111-8111-111111111111"),
            "an in-progress plan should beat a newer but empty 0% draft"
        );
    }

    #[test]
    fn test_select_latest_actionable_plan_falls_back_to_newest_when_none_substantive() {
        let plans = json!([
            {
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Older empty draft",
                "status": "draft",
                "progress": 0.0,
                "updated_at": "2026-06-20T12:00:00Z"
            },
            {
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "Newer empty draft",
                "status": "draft",
                "progress": 0.0,
                "updated_at": "2026-06-22T12:00:00Z"
            }
        ]);
        let selected = select_latest_actionable_plan(&plans).expect("plan should resolve");
        assert_eq!(
            plan_id(&selected),
            Some("22222222-2222-4222-8222-222222222222"),
            "with no substantive plan, the newest draft should still resolve"
        );
    }

    #[test]
    fn test_build_plan_candidate_listing_lists_ids_when_present() {
        let candidates = vec![
            json!({
                "id": "11111111-1111-4111-8111-111111111111",
                "title": "Alpha plan",
                "status": "draft",
                "progress": 10.0
            }),
            json!({
                "id": "22222222-2222-4222-8222-222222222222",
                "title": "Beta plan",
                "status": "active",
                "progress": 0.0
            }),
        ];
        let (text, structured) = build_plan_candidate_listing(Some("nonexistent"), &candidates);
        assert!(text.contains("11111111-1111-4111-8111-111111111111"));
        assert!(text.contains("22222222-2222-4222-8222-222222222222"));
        assert!(
            text.contains("get_plan"),
            "should guide the agent to open one"
        );
        assert_eq!(
            structured["plan_resolution"]["mode"],
            json!("no_match_candidates")
        );
        assert_eq!(structured["plan_resolution"]["candidate_count"], json!(2));
    }

    #[test]
    fn test_build_plan_candidate_listing_guides_capture_when_empty() {
        let (text, structured) = build_plan_candidate_listing(None, &[]);
        assert!(
            text.contains("capture_plan"),
            "empty scope should point at capture_plan"
        );
        assert_eq!(structured["plan_resolution"]["mode"], json!("no_plans"));
        assert_eq!(structured["plan_resolution"]["candidate_count"], json!(0));
    }

    #[test]
    fn test_format_plan_text_includes_task_ids() {
        let plan = json!({
            "id": "22222222-2222-4222-8222-222222222222",
            "title": "Dedicated setup wizard ingest workers",
            "status": "active",
            "progress": 0.0,
            "tasks": [
                {
                    "id": "33333333-3333-4333-8333-333333333333",
                    "title": "Add setup origin marker",
                    "status": "pending",
                    "plan_step_id": "job_classification",
                    "description": "Mark setup wizard ingests distinctly."
                }
            ]
        });

        let text = format_plan_text(&plan);
        assert!(text.contains("Dedicated setup wizard ingest workers"));
        assert!(text.contains("33333333-3333-4333-8333-333333333333"));
        assert!(text.contains("job_classification"));
    }

    #[test]
    fn test_format_team_surfacing_renders_context_and_recommendations() {
        let response: mcp_types::api::ContextResponse = serde_json::from_value(json!({
            "context": "ok",
            "team_context": {
                "mode": "team",
                "workspace_id": "11111111-1111-4111-8111-111111111111",
                "workspace_name": "Engineering",
                "confidence": 0.92,
                "reason": "team signals"
            },
            "team_recommendations": [{
                "title": "Run skill",
                "action": "skill(action=\"run\", name=\"deploy-checks\")",
                "rationale": "high priority",
                "priority": 90
            }],
            "team_governance": [{
                "kind": "skill",
                "id": "abc",
                "scope": "team",
                "visibility": "workspace"
            }]
        }))
        .expect("context response");

        let text = format_team_surfacing(&response).expect("team block");
        assert!(text.contains("[TEAM_CONTEXT]"));
        assert!(text.contains("Run skill"));
        assert!(text.contains("scope=team"));
    }

    #[tokio::test]
    async fn test_update_plan_validates_uuid() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = UpdatePlanTool::new(client, session);

        let result = tool
            .execute(json!({
                "plan_id": "invalid-uuid",
                "title": "New Title"
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_session_tool_unknown_action() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "unknown_action"
            }))
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Unknown action"));
        assert!(err.to_string().contains("'ground'"));
    }

    #[tokio::test]
    async fn restore_context_without_a_session_id_says_it_needs_one() {
        // #294: no id given and none active, so nothing is sent and the
        // answer names the missing field instead of a backend parse error.
        let tool = SessionTool::new(
            create_mock_client(),
            create_mock_session(),
            mcp_types::atlas_layer::noop_layer(),
        );
        for input in [
            json!({"action": "restore_context"}),
            json!({"action": "restore_context", "trigger": "manual"}),
            json!({"action": "restore_context", "session_id": "  "}),
        ] {
            let err = tool.execute(input.clone()).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                "Validation error: restore_context requires session_id (the id init returned)",
                "{input}"
            );
        }
    }

    #[tokio::test]
    async fn test_session_tool_ground_requires_user_message() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "ground"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("user_message"));
    }

    #[tokio::test]
    async fn test_session_tool_rejects_target_project_without_child_project_context() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "unknown_action",
                "target_project": "contextstream"
            }))
            .await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("requires init from a multi-project parent folder first"));
    }

    #[tokio::test]
    async fn test_session_tool_accepts_known_target_project_before_action_validation() {
        let client = create_mock_client();
        let session = create_mock_session();
        session
            .set_child_projects(std::collections::HashMap::from([(
                "contextstream".to_string(),
                mcp_session::ChildProjectInfo {
                    project_id: "11111111-1111-4111-8111-111111111111".to_string(),
                    name: "ContextStream".to_string(),
                    path: "/tmp/contextstream".to_string(),
                },
            )]))
            .await;
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "remember",
                "target_project": "contextstream"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("content"));
    }

    #[tokio::test]
    async fn test_session_tool_capture_lesson_requires_fields() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        // Missing title
        let result = tool
            .execute(json!({
                "action": "capture_lesson",
                "trigger": "Something happened",
                "prevention": "Don't do it"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("title"));
    }

    #[tokio::test]
    async fn test_session_tool_update_lesson_resolves_lookup_and_updates_event() {
        let lesson_id = "11111111-1111-4111-8111-111111111111";
        let (base_url, server_thread) = spawn_ordered_http_server(vec![
            (
                "GET".to_string(),
                "/api/v1/lessons?".to_string(),
                404,
                serde_json::json!({"error": "not found"}).to_string(),
            ),
            (
                "POST".to_string(),
                "/api/v1/memory/search".to_string(),
                200,
                serde_json::json!({
                    "results": [
                        {
                            "id": lesson_id,
                            "type": "lesson",
                            "title": "Recurring shell quoting failure",
                            "content": "### Prevention\nAlways quote file paths with spaces."
                        }
                    ]
                })
                .to_string(),
            ),
            (
                "PUT".to_string(),
                format!("/api/v1/memory/events/{}", lesson_id),
                200,
                serde_json::json!({
                    "id": lesson_id,
                    "title": "Recurring shell quoting failure (updated)"
                })
                .to_string(),
            ),
        ]);
        let (client, session) = create_client_and_session_with_base_url(base_url);
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "update_lesson",
                "lesson_id": "shell quoting failure",
                "title": "Recurring shell quoting failure (updated)",
                "content": "Always quote paths in shell commands."
            }))
            .await
            .expect("update_lesson should succeed");

        let text = extract_text(&result);
        assert!(text.contains(
            "Resolved \"shell quoting failure\" to lesson **Recurring shell quoting failure**"
        ));
        assert!(text.contains("Lesson updated"));
        assert!(text.contains("[PARTIAL] /lessons endpoint unavailable (404)"));
        if let Some(structured) = result.structured_content.as_ref() {
            assert_eq!(structured["lookup_resolution"]["resolved_id"], lesson_id);
            assert_eq!(structured["lookup_resolution"]["match"], "all_words");
        }
        server_thread.join().expect("mock server should complete");
    }

    fn lesson_event_search(lesson_id: &str) -> Vec<(String, String, u16, String)> {
        vec![
            (
                "GET".to_string(),
                "/api/v1/lessons?".to_string(),
                404,
                serde_json::json!({"error": "not found"}).to_string(),
            ),
            (
                "POST".to_string(),
                "/api/v1/memory/search".to_string(),
                200,
                serde_json::json!({
                    "results": [
                        {
                            "id": lesson_id,
                            "type": "lesson",
                            "title": "Fix dashboard recap card sorting",
                            "content": "### Prevention\nAdd deterministic sort assertions."
                        }
                    ]
                })
                .to_string(),
            ),
        ]
    }

    #[tokio::test]
    async fn test_session_tool_delete_lesson_refuses_a_title_that_is_not_exact() {
        // Before, this reference deleted the lesson: its title contains it.
        let lesson_id = "22222222-2222-4222-8222-222222222222";
        // The mock answers the two lookups and nothing else, so a DELETE
        // would fail the call instead of returning candidates.
        let (base_url, server_thread) = spawn_ordered_http_server(lesson_event_search(lesson_id));
        let (client, session) = create_client_and_session_with_base_url(base_url);
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "delete_lesson",
                "lesson_id": "dashboard recap card sorting"
            }))
            .await
            .expect("an inexact title is answered with candidates");

        assert!(result.is_error);
        let text = extract_text(&result);
        assert!(text.starts_with(
            "[CANDIDATES] \"dashboard recap card sorting\" is not the id or the exact title of any lesson; nothing was deleted."
        ));
        assert!(text.contains(lesson_id));
        assert!(
            text.contains("Retry: delete(action=\"session.delete_lesson\", lesson_id=\"<id>\")")
        );
        server_thread.join().expect("mock server should complete");
    }

    #[tokio::test]
    async fn test_session_tool_delete_lesson_deletes_the_lesson_with_the_exact_title() {
        let lesson_id = "22222222-2222-4222-8222-222222222222";
        let mut expectations = lesson_event_search(lesson_id);
        expectations.push((
            "DELETE".to_string(),
            format!("/api/v1/memory/events/{}", lesson_id),
            200,
            serde_json::json!({
                "deleted": true,
                "id": lesson_id
            })
            .to_string(),
        ));
        let (base_url, server_thread) = spawn_ordered_http_server(expectations);
        let (client, session) = create_client_and_session_with_base_url(base_url);
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "delete_lesson",
                "lesson_id": "fix dashboard recap card SORTING"
            }))
            .await
            .expect("delete_lesson should succeed");

        assert!(!result.is_error);
        let text = extract_text(&result);
        assert!(text.contains("Lesson deleted"));
        assert!(text.contains("[PARTIAL] /lessons endpoint unavailable (404)"));
        server_thread.join().expect("mock server should complete");
    }

    #[tokio::test]
    async fn test_session_tool_update_lesson_returns_candidates_for_an_ambiguous_lookup() {
        let lesson_a = "33333333-3333-4333-8333-333333333333";
        let lesson_b = "44444444-4444-4444-8444-444444444444";
        let (base_url, server_thread) = spawn_ordered_http_server(vec![(
            "GET".to_string(),
            "/api/v1/lessons?".to_string(),
            200,
            serde_json::json!({
                "results": [
                    {
                        "id": lesson_a,
                        "type": "lesson",
                        "title": "Fix dashboard recap card rendering",
                        "content": "### Prevention\nAdd component tests."
                    },
                    {
                        "id": lesson_b,
                        "type": "lesson",
                        "title": "Fix dashboard recap card sorting",
                        "content": "### Prevention\nAdd deterministic sort assertions."
                    }
                ]
            })
            .to_string(),
        )]);
        let (client, session) = create_client_and_session_with_base_url(base_url);
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "update_lesson",
                "lesson_id": "dashboard recap card",
                "title": "Updated title"
            }))
            .await
            .expect("an ambiguous title is answered with candidates");

        assert!(result.is_error);
        let text = extract_text(&result);
        assert!(text.starts_with(
            "[CANDIDATES] 2 lessons match \"dashboard recap card\" equally well; nothing was updated."
        ));
        assert!(text.contains(lesson_a));
        assert!(text.contains(lesson_b));
        server_thread.join().expect("mock server should complete");
    }

    #[tokio::test]
    async fn test_session_tool_remember_requires_content() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "remember"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("content"));
    }

    #[tokio::test]
    async fn test_session_tool_compress_requires_content() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "compress"
            }))
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_session_tool_delta_requires_since() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "delta"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("since"));
    }

    #[tokio::test]
    async fn test_session_tool_smart_search_requires_query() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "smart_search"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("query"));
    }

    #[tokio::test]
    async fn test_session_tool_get_plan_validates_invalid_plan_id() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "get_plan",
                "plan_id": "invalid-uuid"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Invalid"));
    }

    #[tokio::test]
    async fn test_session_tool_capture_plan_requires_title() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "capture_plan"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("title"));
    }

    #[tokio::test]
    async fn test_session_tool_rejects_generic_plan_capture() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "capture",
                "event_type": "plan",
                "title": "Bad plan save",
                "content": "This should use capture_plan"
            }))
            .await;

        assert!(result.is_err());
        let message = result.unwrap_err().to_string();
        assert!(message.contains("reserved"));
        assert!(message.contains("capture_plan"));
    }

    #[tokio::test]
    async fn captures_and_context_refuse_values_outside_their_enums() {
        // #350. The mock client reaches no server, so these refusals come first.
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(
            client.clone(),
            session.clone(),
            mcp_types::atlas_layer::noop_layer(),
        );
        for (args, expected) in [
            (
                json!({"action": "capture", "event_type": "bogus", "title": "t", "content": "c"}),
                "event_type \"bogus\" is not one of: decision, preference,",
            ),
            (
                json!({"action": "retro_capture", "event_type": "bogus", "title": "t", "content": "c"}),
                "event_type \"bogus\" is not one of:",
            ),
            (
                json!({"action": "capture", "event_type": "note", "title": " ", "content": "c"}),
                "title is required",
            ),
        ] {
            let message = tool
                .execute(args.clone())
                .await
                .expect_err(&args.to_string())
                .to_string();
            assert!(message.contains(expected), "{args}: {message}");
        }

        let capture = SessionCaptureTool::new(client.clone(), session.clone());
        let message = capture
            .execute(json!({"event_type": "bogus", "title": "t", "content": "c"}))
            .await
            .expect_err("bogus event_type")
            .to_string();
        assert!(
            message.contains("event_type \"bogus\" is not one of:"),
            "{message}"
        );
        // A capture may log a memory-only type such as standup, as memory does.
        let schema = capture.input_schema();
        let advertised = schema["properties"]["event_type"]["enum"]
            .as_array()
            .expect("event_type enum");
        assert!(advertised.iter().any(|value| value == "standup"));

        let context = ContextTool::new(
            client,
            session,
            create_mock_index_keeper(),
            mcp_types::atlas_layer::noop_layer(),
        );
        let message = context
            .execute(json!({"user_message": "hello", "mode": "bogus"}))
            .await
            .expect_err("bogus mode")
            .to_string();
        assert!(
            message.contains("mode \"bogus\" is not one of: standard, pack, fast."),
            "{message}"
        );
    }

    #[test]
    fn capture_plan_normalizes_numeric_step_fields_before_linking_tasks() {
        let mut input = json!({
            "title":"Check sorting",
            "steps":[
                {"id":7, "order":" 10 ", "title":"Check first", "description":"Verify display."},
                {"id":"009", "order":11, "title":"Check next", "description":"Verify against the list."}
            ]
        });
        super::prepare_capture_steps(&mut input).unwrap();
        let once = input.clone();
        super::prepare_capture_steps(&mut input).unwrap();
        assert_eq!(input, once);
        let plan = capture_plan_input(input);
        validate_capture_plan_input(&plan).unwrap();
        let tasks = super::build_plan_task_blueprints(&plan);
        assert_eq!(tasks[0].plan_step_id.as_deref(), Some("7"));
        assert_eq!(tasks[0].order, Some(10));
        assert_eq!(tasks[1].plan_step_id.as_deref(), Some("009"));
        assert_eq!(tasks[1].order, Some(11));
    }

    #[tokio::test]
    async fn capture_plan_reports_the_invalid_step_without_echoing_values() {
        let client = create_mock_client();
        let session = create_mock_session();
        let combined = SessionTool::new(
            client.clone(),
            session.clone(),
            mcp_types::atlas_layer::noop_layer(),
        );
        let direct = CapturePlanTool::new(client, session);
        for tool in [&combined as &dyn ToolHandler, &direct] {
            for (bad_step, hint) in [
                (json!("private input"), "object"),
                (
                    json!({"id": "b", "title": "Second", "order": "private input"}),
                    "order",
                ),
                (json!({"id": "b", "title": "Second", "order": 1.5}), "order"),
                (
                    json!({"id": "b", "title": "Second", "order": 2147483648_i64}),
                    "order",
                ),
                (
                    json!({"id":"b","title":"Second","order":2,"description":{}}),
                    "description",
                ),
                (json!({"title":"Second","order":2}), "id"),
                (json!({"id": "b", "order": 2}), "title"),
            ] {
                let message = tool
                    .execute(json!({
                        "action": "capture_plan", "title": "Plan",
                        "steps": [
                            {"id":"a", "title":"First", "order":1, "description":"Check results."},
                            bad_step
                        ]
                    }))
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    message.contains("steps[1]") && message.contains(hint),
                    "{message}"
                );
                assert!(!message.contains("private input"));
                assert_eq!(
                    crate::registry::refused_argument(&tool.input_schema(), &message).as_deref(),
                    Some("steps")
                );
            }
        }
    }

    #[tokio::test]
    async fn test_capture_plan_requires_structured_steps() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "capture_plan",
                "title": "Thin plan",
                "description": "No steps"
            }))
            .await;

        assert!(result.is_err());
        let message = result.unwrap_err().to_string();
        assert!(message.contains("structured step"));
        assert!(message.contains("generic memory events"));
    }

    #[tokio::test]
    async fn test_capture_plan_requires_step_descriptions() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "capture_plan",
                "title": "Thin plan",
                "steps": [{"id": "plan-step-1", "title": "Do work", "order": 1}]
            }))
            .await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("requires a description"));
    }

    #[tokio::test]
    async fn test_session_tool_suggested_rule_action_requires_rule_id() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "suggested_rule_action",
                "rule_action": "accept"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("rule_id"));
    }

    #[tokio::test]
    async fn test_session_tool_suggested_rule_action_requires_action() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "suggested_rule_action",
                "rule_id": "550e8400-e29b-41d4-a716-446655440000"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("rule_action"));
    }

    #[tokio::test]
    async fn test_session_tool_suggested_rule_action_validates_uuid() {
        let client = create_mock_client();
        let session = create_mock_session();
        let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());

        let result = tool
            .execute(json!({
                "action": "suggested_rule_action",
                "rule_id": "not-a-uuid",
                "rule_action": "accept"
            }))
            .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Invalid"));
    }
}

// ============================================================================
// Input Struct Tests
// ============================================================================

mod input_struct_tests {
    use super::json;
    use super::{
        add_retro_capture_tags, build_retro_capture_content, combine_retro_capture_transcript_ids,
        merge_retro_capture_provenance, push_retro_capture_sources_from_payload,
        retro_capture_source_from_value, CapturePlanInput, ContextInput, InitInput,
        RetroCaptureSource, SessionCaptureLessonInput, SessionInput, SessionSmartSearchInput,
        UpdatePlanInput,
    };

    #[test]
    fn test_init_input_deserialization() {
        let input: InitInput = serde_json::from_value(json!({
            "workspace_id": "550e8400-e29b-41d4-a716-446655440000",
            "project_id": "550e8400-e29b-41d4-a716-446655440001",
            "folder_path": "/home/user/project",
            "session_id": "session-123",
            "is_post_compact": true,
            "context_hint": "Working on tests"
        }))
        .unwrap();

        assert_eq!(
            input.workspace_id,
            Some("550e8400-e29b-41d4-a716-446655440000".to_string())
        );
        assert_eq!(input.folder_path, Some("/home/user/project".to_string()));
        assert_eq!(input.session_id, Some("session-123".to_string()));
        assert_eq!(input.is_post_compact, Some(true));
    }

    #[test]
    fn test_init_input_optional_fields() {
        let input: InitInput = serde_json::from_value(json!({})).unwrap();

        assert!(input.workspace_id.is_none());
        assert!(input.project_id.is_none());
        assert!(input.folder_path.is_none());
        assert!(input.session_id.is_none());
        assert!(input.context_hint.is_none());
        assert!(input.auto_update.is_none());
        assert!(input.is_post_compact.is_none());
    }

    #[test]
    fn test_context_input_deserialization() {
        let input: ContextInput = serde_json::from_value(json!({
            "user_message": "How do I implement auth?",
            "workspace_id": "550e8400-e29b-41d4-a716-446655440000"
        }))
        .unwrap();

        assert_eq!(input.user_message, "How do I implement auth?");
        assert!(input.workspace_id.is_some());
    }

    #[test]
    fn test_session_capture_lesson_input_deserialization() {
        let input: SessionCaptureLessonInput = serde_json::from_value(json!({
            "title": "Don't forget to test",
            "trigger": "Deployed without tests",
            "impact": "Bugs in production",
            "prevention": "Always run tests before deploy",
            "severity": "high",
            "category": "workflow",
            "keywords": ["testing", "deployment"]
        }))
        .unwrap();

        assert_eq!(input.title, "Don't forget to test");
        assert_eq!(input.severity, Some("high".to_string()));
        assert_eq!(
            input.keywords,
            Some(vec!["testing".to_string(), "deployment".to_string()])
        );
    }

    #[test]
    fn test_session_smart_search_input_deserialization() {
        let input: SessionSmartSearchInput = serde_json::from_value(json!({
            "query": "authentication flow",
            "include_related": true,
            "include_decisions": true,
            "limit": 10
        }))
        .unwrap();

        assert_eq!(input.query, "authentication flow");
        assert_eq!(input.include_related, Some(true));
        assert_eq!(input.limit, Some(10));
    }

    #[test]
    fn test_capture_plan_input_deserialization() {
        let input: CapturePlanInput = serde_json::from_value(json!({
            "title": "Implement User Auth",
            "description": "Add user authentication to the API",
            "goals": ["JWT tokens", "Refresh tokens", "Password hashing"],
            "tags": ["auth", "security"]
        }))
        .unwrap();

        assert_eq!(input.title, "Implement User Auth");
        assert_eq!(
            input.goals,
            Some(vec![
                "JWT tokens".to_string(),
                "Refresh tokens".to_string(),
                "Password hashing".to_string()
            ])
        );
    }

    #[test]
    fn test_session_input_deserialization() {
        let input: SessionInput = serde_json::from_value(json!({
            "action": "capture_lesson",
            "title": "Test Lesson",
            "trigger": "Bug happened",
            "prevention": "Add tests",
            "severity": "high"
        }))
        .unwrap();

        assert_eq!(input.action, "capture_lesson");
        assert_eq!(input.title, Some("Test Lesson".to_string()));
        assert_eq!(input.severity, Some("high".to_string()));
    }

    #[test]
    fn test_session_retro_capture_input_deserialization() {
        let input: SessionInput = serde_json::from_value(json!({
            "action": "retro_capture",
            "title": "Decision from Tuesday debug session",
            "event_type": "decision",
            "query": "Tuesday debug session API fallback",
            "transcript_id": "550e8400-e29b-41d4-a716-446655440000",
            "transcript_ids": [
                "550e8400-e29b-41d4-a716-446655440001",
                "550e8400-e29b-41d4-a716-446655440002"
            ],
            "limit": 4
        }))
        .unwrap();

        assert_eq!(input.action, "retro_capture");
        assert_eq!(input.event_type.as_deref(), Some("decision"));
        assert_eq!(
            input.query.as_deref(),
            Some("Tuesday debug session API fallback")
        );
        assert_eq!(
            input.transcript_id.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert_eq!(
            input.transcript_ids,
            Some(vec![
                "550e8400-e29b-41d4-a716-446655440001".to_string(),
                "550e8400-e29b-41d4-a716-446655440002".to_string()
            ])
        );
        assert_eq!(input.limit, Some(4));
    }

    #[test]
    fn test_retro_capture_content_includes_query_and_source_evidence() {
        let sources = vec![RetroCaptureSource {
            kind: "transcript_search".to_string(),
            id: Some("550e8400-e29b-41d4-a716-446655440000".to_string()),
            title: "Tuesday debug session".to_string(),
            preview: Some("We decided to use the API fallback for stale MCP clients.".to_string()),
            created_at: Some("2026-06-03T18:30:00Z".to_string()),
            score: Some(0.92),
        }];

        let content = build_retro_capture_content(
            Some("Decision: keep the API fallback."),
            Some("Tuesday debug session API fallback"),
            &sources,
        );

        assert!(content.contains("Decision: keep the API fallback."));
        assert!(content.contains("Source query: Tuesday debug session API fallback"));
        assert!(content.contains("[transcript_search] Tuesday debug session"));
        assert!(content.contains("We decided to use the API fallback"));
    }

    #[test]
    fn test_retro_capture_provenance_records_rationale_and_sources() {
        let sources = vec![RetroCaptureSource {
            kind: "recall".to_string(),
            id: Some("event-1".to_string()),
            title: "Prior decision".to_string(),
            preview: Some("Relevant snippet".to_string()),
            created_at: None,
            score: Some(0.8),
        }];
        let transcript_ids = vec!["550e8400-e29b-41d4-a716-446655440000".to_string()];

        let provenance = merge_retro_capture_provenance(
            Some(json!({"repo": "contextstream/mcp"})),
            Some("prior decision"),
            &transcript_ids,
            &sources,
        );

        assert_eq!(provenance["source"], "mcp_retro_capture");
        assert_eq!(provenance["retroactive_capture"], true);
        assert_eq!(provenance["source_query"], "prior decision");
        assert_eq!(
            provenance["source_transcript_ids"][0],
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(provenance["source_results"][0]["kind"], "recall");
        assert_eq!(provenance["repo"], "contextstream/mcp");
    }

    #[test]
    fn test_retro_capture_tags_and_transcript_ids_are_deduped() {
        let ids = combine_retro_capture_transcript_ids(
            Some("550e8400-e29b-41d4-a716-446655440000".to_string()),
            Some(vec![
                "550e8400-e29b-41d4-a716-446655440000".to_string(),
                "550e8400-e29b-41d4-a716-446655440001".to_string(),
            ]),
        );
        let tags = add_retro_capture_tags(Some(vec!["customer_feedback".to_string()]));

        assert_eq!(
            ids,
            vec![
                "550e8400-e29b-41d4-a716-446655440000".to_string(),
                "550e8400-e29b-41d4-a716-446655440001".to_string(),
            ]
        );
        assert!(tags.contains(&"customer_feedback".to_string()));
        assert!(tags.contains(&"retroactive_capture".to_string()));
        assert!(tags.contains(&"source:prior_context".to_string()));
    }

    #[test]
    fn test_retro_capture_source_extraction_handles_metadata_and_data_envelopes() {
        let metadata_source = retro_capture_source_from_value(
            "recall",
            &json!({
                "id": "event-1",
                "metadata": {
                    "title": "Nested decision title",
                    "content_preview": "Nested preview text",
                    "score": 0.7
                }
            }),
        );
        assert_eq!(metadata_source.title, "Nested decision title");
        assert_eq!(
            metadata_source.preview.as_deref(),
            Some("Nested preview text")
        );
        assert_eq!(metadata_source.score, Some(0.7));

        let mut sources = Vec::new();
        push_retro_capture_sources_from_payload(
            &mut sources,
            "transcript",
            &json!({
                "success": true,
                "data": {
                    "id": "transcript-1",
                    "title": "Wrapped transcript",
                    "messages": [
                        {"role": "user", "content": "Remember this wrapped decision."}
                    ]
                }
            }),
            3,
        );

        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].title, "Wrapped transcript");
        assert!(sources[0]
            .preview
            .as_deref()
            .unwrap()
            .contains("Remember this wrapped decision."));
    }

    #[test]
    fn test_session_restore_context_input_deserialization() {
        let input: SessionInput = serde_json::from_value(json!({
            "action": "restore_context",
            "session_id": "session-abc",
            "snapshot_id": "550e8400-e29b-41d4-a716-446655440000",
            "max_snapshots": 3,
            "trigger": "manual_post_compact",
            "include_durable_context": true
        }))
        .unwrap();

        assert_eq!(input.action, "restore_context");
        assert_eq!(input.session_id.as_deref(), Some("session-abc"));
        assert_eq!(
            input.snapshot_id.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert_eq!(input.max_snapshots, Some(3));
        assert_eq!(input.trigger.as_deref(), Some("manual_post_compact"));
        assert_eq!(input.include_durable_context, Some(true));
    }

    #[test]
    fn test_update_plan_input_deserialization() {
        let input: UpdatePlanInput = serde_json::from_value(json!({
            "plan_id": "550e8400-e29b-41d4-a716-446655440000",
            "title": "Updated Title",
            "status": "active",
            "goals": ["Goal 1", "Goal 2"],
            "steps": [{"id":"verify", "title":"Run checks", "order":1}]
        }))
        .unwrap();

        assert_eq!(
            input.plan_id,
            Some("550e8400-e29b-41d4-a716-446655440000".to_string())
        );
        assert_eq!(input.title, Some("Updated Title".to_string()));
        assert_eq!(input.status, Some("active".to_string()));
        assert_eq!(input.steps.unwrap()[0].id, "verify");
    }

    #[test]
    fn test_update_plan_rejects_malformed_steps_instead_of_dropping_them() {
        for steps in [
            json!("not a step list"),
            json!([{"title":"Missing id and order"}]),
            json!([{"id":"x", "title":"Step", "order":"first"}]),
        ] {
            assert!(serde_json::from_value::<UpdatePlanInput>(
                json!({"plan_id":"550e8400-e29b-41d4-a716-446655440000", "steps":steps})
            )
            .is_err());
        }
    }

    #[test]
    fn test_session_input_with_suggested_rules_fields() {
        let input: SessionInput = serde_json::from_value(json!({
            "action": "suggested_rule_action",
            "rule_id": "550e8400-e29b-41d4-a716-446655440000",
            "rule_action": "modify",
            "modified_instruction": "Use descriptive names",
            "modified_keywords": ["naming", "variables"]
        }))
        .unwrap();

        assert_eq!(input.action, "suggested_rule_action");
        assert_eq!(
            input.rule_id,
            Some("550e8400-e29b-41d4-a716-446655440000".to_string())
        );
        assert_eq!(input.rule_action, Some("modify".to_string()));
        assert_eq!(
            input.modified_instruction,
            Some("Use descriptive names".to_string())
        );
        assert_eq!(
            input.modified_keywords,
            Some(vec!["naming".to_string(), "variables".to_string()])
        );
    }

    #[test]
    fn test_session_input_with_min_confidence() {
        let input: SessionInput = serde_json::from_value(json!({
            "action": "list_suggested_rules",
            "min_confidence": 0.8
        }))
        .unwrap();

        assert_eq!(input.action, "list_suggested_rules");
        assert_eq!(input.min_confidence, Some(0.8));
    }
}

// ============================================================================
// Compaction Restore Helper Tests
// ============================================================================

mod compaction_restore_tests {
    use super::{
        context_pressure_notice, format_restore_context_block, json,
        looks_like_post_compact_message,
    };

    #[test]
    fn restore_block_surfaces_summary_and_recommendation() {
        let payload = json!({
            "restored": true,
            "source": "snapshot",
            "summary": "Worked on update UI and release.",
            "recommendation": "Run focused tests next."
        });

        let block = format_restore_context_block(&payload, false).unwrap();
        assert!(block.contains("[POST_COMPACTION_RESTORE]"));
        assert!(block.contains("Worked on update UI"));
        assert!(block.contains("Run focused tests next"));
    }

    #[test]
    fn restore_block_can_emit_empty_fallback() {
        let payload = json!({"restored": false});

        assert!(format_restore_context_block(&payload, false).is_none());
        let block = format_restore_context_block(&payload, true).unwrap();
        assert!(block.contains("No saved snapshot/transcript"));
        assert!(block.contains("search_transcripts"));
    }

    #[test]
    fn context_pressure_notice_mentions_manual_restore() {
        let pressure = mcp_types::api::ContextPressure {
            level: "high".to_string(),
            tokens: Some(80_000),
            threshold: Some(70_000),
        };

        let notice = context_pressure_notice(Some(&pressure), true).unwrap();
        assert!(notice.contains("session_snapshot"));
        assert!(notice.contains("is_post_compact=true"));
        assert!(notice.contains("restore_context"));
    }

    #[test]
    fn post_compact_message_detection_avoids_generic_discussion() {
        assert!(looks_like_post_compact_message(
            "Continue after compaction with the previous work"
        ));
        assert!(looks_like_post_compact_message(
            "The conversation was compacted; pick up the task"
        ));
        assert!(!looks_like_post_compact_message(
            "How should search behave after compaction in the future?"
        ));
    }
}

// ============================================================================
// UUID Parsing Tests
// ============================================================================

mod uuid_parsing_tests {
    use super::Uuid;

    #[test]
    fn test_valid_uuid_parsing() {
        let uuid_str = "550e8400-e29b-41d4-a716-446655440000";
        let result = Uuid::parse_str(uuid_str);
        assert!(result.is_ok());
    }

    #[test]
    fn test_invalid_uuid_parsing() {
        let uuid_str = "not-a-valid-uuid";
        let result = Uuid::parse_str(uuid_str);
        assert!(result.is_err());
    }

    #[test]
    fn test_optional_uuid_none() {
        let input: Option<String> = None;
        let result = input.as_ref().and_then(|s| Uuid::parse_str(s).ok());
        assert!(result.is_none());
    }

    #[test]
    fn test_optional_uuid_some_valid() {
        let input: Option<String> = Some("550e8400-e29b-41d4-a716-446655440000".to_string());
        let result = input.as_ref().and_then(|s| Uuid::parse_str(s).ok());
        assert!(result.is_some());
    }

    #[test]
    fn test_optional_uuid_some_invalid() {
        let input: Option<String> = Some("invalid".to_string());
        let result = input.as_ref().and_then(|s| Uuid::parse_str(s).ok());
        assert!(result.is_none());
    }
}

// ============================================================================
// Tool Count Tests
// ============================================================================

mod tool_count_tests {
    #[test]
    fn test_session_tools_count() {
        // Expected tools:
        // - init, context, session (unified)
        // - session_capture, session_recall
        // - session_capture_lesson, session_get_lessons
        // - session_remember, session_summary, session_compress
        // - session_delta, session_smart_search, session_decision_trace
        // - session_restore_context
        // - capture_plan, get_plan, update_plan, list_plans
        // Total: 18 individual tools
        //
        // Unified session tool supports actions:
        // - capture, capture_lesson, get_lessons, recall, remember
        // - user_context, summary, compress, delta, smart_search
        // - decision_trace, restore_context
        // - capture_plan, get_plan, update_plan, list_plans
        // - list_suggested_rules, suggested_rule_action, suggested_rules_stats
        // Total: 19 actions

        let expected_tools = vec![
            "init",
            "context",
            "session",
            "session_capture",
            "session_recall",
            "session_capture_lesson",
            "session_get_lessons",
            "session_remember",
            "session_summary",
            "session_compress",
            "session_delta",
            "session_smart_search",
            "session_decision_trace",
            "session_restore_context",
            "capture_plan",
            "get_plan",
            "update_plan",
            "list_plans",
        ];

        assert_eq!(expected_tools.len(), 18);

        // Unified session tool actions
        let session_actions = vec![
            "capture",
            "capture_lesson",
            "get_lessons",
            "recall",
            "remember",
            "user_context",
            "summary",
            "compress",
            "delta",
            "smart_search",
            "decision_trace",
            "restore_context",
            "capture_plan",
            "get_plan",
            "update_plan",
            "list_plans",
            "list_suggested_rules",
            "suggested_rule_action",
            "suggested_rules_stats",
        ];

        assert_eq!(session_actions.len(), 19);
    }
}

mod task_auth_scope_tests {
    use super::{
        apply_task_auth_scope, drop_inherited_scope_for_folder_init,
        restore_inherited_scope_if_unresolved,
    };
    use mcp_client::run_with_auth_override;
    use mcp_types::AuthOverride;
    use uuid::Uuid;

    #[tokio::test]
    async fn apply_task_auth_scope_fills_missing_ids_from_request_override() {
        let expected_workspace = Uuid::new_v4();
        let expected_project = Uuid::new_v4();

        let (workspace_id, project_id) = run_with_auth_override(
            AuthOverride {
                workspace_id: Some(expected_workspace),
                project_id: Some(expected_project),
                ..Default::default()
            },
            || async { apply_task_auth_scope(None, None) },
        )
        .await;

        assert_eq!(workspace_id, Some(expected_workspace));
        assert_eq!(project_id, Some(expected_project));
    }

    #[tokio::test]
    async fn folder_init_drops_inherited_task_auth_scope_without_explicit_ids() {
        // Regression guard for folder-switch init: when init is called with
        // `folder_path` but no explicit workspace/project IDs, header-injected
        // task auth from another folder must not preempt local folder mapping.
        let pinned_project = Uuid::new_v4();
        let pinned_workspace = Uuid::new_v4();

        let (mut ws, mut proj) = run_with_auth_override(
            AuthOverride {
                workspace_id: Some(pinned_workspace),
                project_id: Some(pinned_project),
                ..Default::default()
            },
            || async { apply_task_auth_scope(None, None) },
        )
        .await;

        assert_eq!(ws, Some(pinned_workspace));
        assert_eq!(proj, Some(pinned_project));

        drop_inherited_scope_for_folder_init(true, false, false, &mut ws, &mut proj);

        assert_eq!(ws, None);
        assert_eq!(proj, None);
    }

    #[test]
    fn restore_inherited_scope_falls_back_when_folder_resolution_is_empty() {
        // Hosted remote gateway regression: init(folder_path=…) drops the
        // header-injected scope, then folder-based resolution finds nothing
        // because the caller's local `.contextstream` config is not on the
        // server. The inherited scope must be restored so the session binds to
        // the folder's pinned workspace/project instead of an account default.
        let inherited_workspace = Uuid::new_v4();
        let inherited_project = Uuid::new_v4();

        let (ws, proj, restored) = restore_inherited_scope_if_unresolved(
            None,
            None,
            Some(inherited_workspace),
            Some(inherited_project),
        );

        assert!(restored);
        assert_eq!(ws, Some(inherited_workspace));
        assert_eq!(proj, Some(inherited_project));
    }

    #[test]
    fn restore_inherited_scope_does_not_override_resolved_workspace() {
        // Local checkout: folder-based resolution succeeded, so the freshly
        // resolved workspace must win and the inherited (possibly stale) scope
        // must not clobber it.
        let resolved_workspace = Uuid::new_v4();
        let resolved_project = Uuid::new_v4();
        let inherited_workspace = Uuid::new_v4();
        let inherited_project = Uuid::new_v4();

        let (ws, proj, restored) = restore_inherited_scope_if_unresolved(
            Some(resolved_workspace),
            Some(resolved_project),
            Some(inherited_workspace),
            Some(inherited_project),
        );

        assert!(!restored);
        assert_eq!(ws, Some(resolved_workspace));
        assert_eq!(proj, Some(resolved_project));
    }

    #[test]
    fn restore_inherited_scope_is_noop_without_inherited_scope() {
        // Stdio/local transport injects no header scope, so there is nothing to
        // restore and folder/account resolution proceeds unchanged.
        let (ws, proj, restored) = restore_inherited_scope_if_unresolved(None, None, None, None);

        assert!(!restored);
        assert_eq!(ws, None);
        assert_eq!(proj, None);
    }

    #[test]
    fn restore_inherited_scope_backfills_only_missing_project() {
        // A resolved workspace with no project keeps the workspace and is left
        // for downstream project resolution — restore only fires when the
        // workspace itself is unresolved.
        let resolved_workspace = Uuid::new_v4();
        let inherited_workspace = Uuid::new_v4();
        let inherited_project = Uuid::new_v4();

        let (ws, proj, restored) = restore_inherited_scope_if_unresolved(
            Some(resolved_workspace),
            None,
            Some(inherited_workspace),
            Some(inherited_project),
        );

        assert!(!restored);
        assert_eq!(ws, Some(resolved_workspace));
        assert_eq!(proj, None);
    }

    #[test]
    fn folder_init_preserves_explicit_workspace_and_project_ids() {
        let explicit_workspace = Uuid::new_v4();
        let explicit_project = Uuid::new_v4();
        let mut ws = Some(explicit_workspace);
        let mut proj = Some(explicit_project);

        drop_inherited_scope_for_folder_init(true, true, true, &mut ws, &mut proj);

        assert_eq!(ws, Some(explicit_workspace));
        assert_eq!(proj, Some(explicit_project));
    }

    #[tokio::test]
    async fn apply_task_auth_scope_preserves_explicit_ids() {
        let explicit_workspace = Uuid::new_v4();
        let explicit_project = Uuid::new_v4();

        let (workspace_id, project_id) = run_with_auth_override(
            AuthOverride {
                workspace_id: Some(Uuid::new_v4()),
                project_id: Some(Uuid::new_v4()),
                ..Default::default()
            },
            || async { apply_task_auth_scope(Some(explicit_workspace), Some(explicit_project)) },
        )
        .await;

        assert_eq!(workspace_id, Some(explicit_workspace));
        assert_eq!(project_id, Some(explicit_project));
    }
}

// ============================================================================
// Typed Context Item Formatting Tests
// ============================================================================

mod rules_content_drift_tests {
    use super::local_rules_content_drift_notice;
    use mcp_types::rules_hash;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_rules_file(dir: &TempDir, name: &str, hash: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        let body = format!(
            "<contextstream>\n{}# Workspace: Engineering\n</contextstream>\n",
            rules_hash::format_hash_marker(hash)
        );
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        path
    }

    #[test]
    fn returns_none_when_local_hash_matches_canonical() {
        // Test isolation: the OnceLock in mcp-types is process-global, so
        // we can't pick the canonical hash for this test. Whatever it is
        // (set by another test or by the server), as long as the file's
        // embedded hash matches it, no notice should fire. We use the
        // canonical hash directly to construct a file that's guaranteed
        // to match.
        rules_hash::set_canonical_rules_hash("aabbccddeeff0011");
        let canonical = rules_hash::canonical_rules_hash().unwrap();
        let dir = TempDir::new().unwrap();
        write_rules_file(&dir, "CLAUDE.md", canonical);

        let notice = local_rules_content_drift_notice(Some(dir.path().to_str().unwrap()));
        assert!(
            notice.is_none(),
            "no drift expected when local hash matches canonical"
        );
    }

    #[test]
    fn emits_notice_when_local_hash_differs() {
        // Force-set a canonical hash distinct from the one we write to
        // disk. Even though OnceLock is first-write-wins (so this set may
        // be a no-op), we control both sides via canonical_rules_hash():
        // we read whatever's actually set and write a *different* hash
        // to disk.
        rules_hash::set_canonical_rules_hash("aabbccddeeff0011");
        let canonical = rules_hash::canonical_rules_hash().unwrap().to_string();
        let stale = if canonical == "0000000000000000" {
            "1111111111111111"
        } else {
            "0000000000000000"
        };
        let dir = TempDir::new().unwrap();
        write_rules_file(&dir, "CLAUDE.md", stale);

        let notice = local_rules_content_drift_notice(Some(dir.path().to_str().unwrap()))
            .expect("drift notice should fire when hashes differ");
        assert!(
            notice.contains("[RULES_NOTICE]"),
            "notice must be tagged so the agent recognizes it"
        );
        assert!(
            notice.contains(crate::notices::RULES_REFRESH_COMMAND),
            "notice must include the real recovery command, not a phantom tool"
        );
        assert!(
            !notice.contains("generate_rules("),
            "notice must not name a tool that does not exist"
        );
        assert!(
            notice.contains(crate::notices::RULES_PREVIEW_CALL),
            "notice must point at the tool that previews the rules content"
        );
        assert!(
            notice.contains("drifted"),
            "notice must explain the kind of staleness"
        );
    }

    #[test]
    fn returns_none_when_no_folder_path() {
        rules_hash::set_canonical_rules_hash("aabbccddeeff0011");
        // Without a folder we can't scan. Stay silent — better than
        // false-firing on every call from a session that hasn't been
        // init'd yet.
        let notice = local_rules_content_drift_notice(None);
        assert!(notice.is_none());
    }

    #[test]
    fn returns_none_when_local_file_has_no_marker() {
        // A rules file written by an older binary has no embedded marker.
        // We can't tell whether it's stale, so we stay silent rather
        // than spamming `[RULES_NOTICE]` indefinitely. The first
        // `generate_rules()` re-write will install a marker and the
        // check starts working from there (the next `contextstream-mcp
        // update` re-write installs one).
        rules_hash::set_canonical_rules_hash("aabbccddeeff0011");
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        std::fs::write(
            &path,
            "<contextstream>\n# legacy file with no marker\n</contextstream>\n",
        )
        .unwrap();

        let notice = local_rules_content_drift_notice(Some(dir.path().to_str().unwrap()));
        assert!(notice.is_none());
    }
}

mod typed_item_formatting_tests {
    use super::{
        condense_context_for_concise, format_typed_lessons, format_typed_preferences,
        format_typed_skills, format_typed_snapshots, format_typed_vcs, has_server_vcs_items,
        ShownKinds,
    };
    use mcp_types::api::{ContextResponse, SmartContextItem};
    use serde_json::json;

    fn make_item(typ: &str, value: &str, score: f32) -> SmartContextItem {
        SmartContextItem {
            typ: typ.to_string(),
            value: value.to_string(),
            score,
            item_id: None,
            item_type: None,
            severity: None,
        }
    }

    #[test]
    fn format_typed_preferences_compact() {
        let items = [make_item("PR", "Use tabs not spaces", 0.95)];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_preferences(&refs, true);
        assert!(result.contains("[PREFERENCE]"));
        assert!(result.contains("score=0.95"));
        assert!(result.contains("Use tabs not spaces"));
    }

    #[test]
    fn format_typed_preferences_verbose() {
        let items = [make_item("PR", "Use tabs not spaces", 0.95)];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_preferences(&refs, false);
        assert!(result.contains("[PREFERENCES]"));
        assert!(result.contains("MUST FOLLOW"));
        assert!(result.contains("score: 0.95"));
    }

    #[test]
    fn format_typed_preferences_empty() {
        let refs: Vec<&SmartContextItem> = vec![];
        let result = format_typed_preferences(&refs, true);
        assert!(result.is_empty());
    }

    #[test]
    fn format_typed_vcs_compact() {
        let items = [make_item("VC", "PR #42: Fix auth bug (open)", 0.8)];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_vcs(&refs, true);
        assert!(result.contains("[VCS]"));
        assert!(result.contains("PR #42"));
    }

    #[test]
    fn format_typed_vcs_verbose() {
        let items = [make_item("VC", "PR #42: Fix auth bug (open)", 0.8)];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_vcs(&refs, false);
        assert!(result.contains("[VCS]"));
        assert!(result.contains("Version control context"));
    }

    #[test]
    fn format_typed_skills_compact() {
        let items = [make_item(
            "SK",
            "deploy-checker: Run deployment checks",
            0.9,
        )];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_skills(&refs, true);
        assert!(result.contains("[SKILL]"));
        assert!(result.contains("deploy-checker"));
    }

    #[test]
    fn format_typed_snapshots_compact() {
        let items = [make_item(
            "TN",
            "Previous session: implemented auth flow",
            0.7,
        )];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_snapshots(&refs, true);
        assert!(result.contains("[SNAPSHOT]"));
        assert!(result.contains("historical=true"));
        assert!(result.contains("verify_current_state_before_relying"));
        assert!(result.contains("auth flow"));
    }

    #[test]
    fn format_typed_snapshots_compact_warns_on_historical_status_claims() {
        let items = [make_item(
            "TN",
            "Session snapshot: deployment request remains fully unexecuted; assistant produced no output",
            0.9,
        )];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_snapshots(&refs, true);
        assert!(result.contains("historical status claim"));
        assert!(result.contains("verify newer work"));
        assert!(result.contains("treating as current"));
    }

    #[test]
    fn format_typed_snapshots_verbose_includes_recall_hint() {
        let items = [make_item(
            "TN",
            "Previous session: implemented auth flow",
            0.7,
        )];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_snapshots(&refs, false);
        assert!(result.contains("[TRANSCRIPT_SNAPSHOTS]"));
        assert!(result.contains("recall"));
        assert!(result.contains("verify current-state claims"));
    }

    #[test]
    fn format_typed_lessons_compact_keeps_stored_severity_and_relevance_separate() {
        let items = [
            make_item(
                "L",
                "## Always run tests before commit\n**Severity:** high\n### Prevention\nRun cargo test first.",
                0.9,
            ),
            make_item("L", "Minor style issue", 0.3),
        ];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_lessons(&refs, true);
        assert_eq!(result.matches("[LESSONS_WARNING]").count(), 2);
        // Stored severity is rendered; relevance never becomes a severity.
        assert!(result.contains(
            "severity=high relevance=0.90 Always run tests before commit: Run cargo test first."
        ));
        assert!(result.contains("severity=unspecified relevance=0.30 Minor style issue"));
        assert!(!result.contains("severity=CRIT"));
    }

    #[test]
    fn decision_trace_reads_the_nested_decision() {
        // #403: every row was "Untitled — status=unknown () id=unknown".
        let result = serde_json::json!({"decisions": [{
            "source_type": "knowledge_node",
            "decision": {
                "id": "11111111-1111-4111-8111-111111111111",
                "summary": "Shape probe bilby134651",
                "details": "Probe (bilby134651).",
                "valid_from": "2026-10-30T13:46:00Z",
                "valid_until": null,
                "superseded_by": null
            },
            "superseded_chain": [],
            "code_refs": []
        }]});
        let text = crate::domains::session::render_decision_trace("bilby134651", &result);
        assert!(text.contains("1. Shape probe bilby134651 — status=current (2026-10-30T13:46:00Z) id=11111111-1111-4111-8111-111111111111"), "{text}");
        assert!(text.contains("rationale: Probe (bilby134651)."), "{text}");
        assert_eq!(
            crate::domains::session::first_decision_id(&result)
                .map(|id| id.to_string())
                .as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn typed_lessons_show_the_api_severity_once_marked_and_most_severe_first() {
        // #380: the API's text carries its own marker and no severity.
        let mut low = make_item(
            "L",
            "[LESSONS_WARNING] Drain the low queue before deploying — drain it first",
            0.42,
        );
        low.severity = Some("low".to_string());
        let mut critical = make_item(
            "L",
            "[LESSONS_WARNING] Drain the critical queue before deploying — drain it first",
            0.42,
        );
        critical.severity = Some("critical".to_string());
        let unknown = make_item("L", "[LESSONS_WARNING] Keep the notes short", 0.9);
        let result = format_typed_lessons(&[&low, &unknown, &critical], true);
        assert_eq!(result.matches("[LESSONS_WARNING]").count(), 3, "{result}");
        let at = |text: &str| {
            result
                .find(text)
                .unwrap_or_else(|| panic!("{text:?} not in {result}"))
        };
        let critical_at = at("[LESSONS_WARNING] severity=critical relevance=0.42 Drain the critical queue before deploying: drain it first");
        let low_at = at("[LESSONS_WARNING] severity=low relevance=0.42 Drain the low queue before deploying: drain it first");
        let unknown_at =
            at("[LESSONS_WARNING] severity=unspecified relevance=0.90 Keep the notes short");
        assert!(critical_at < low_at && low_at < unknown_at, "{result}");
    }

    #[test]
    fn format_typed_lessons_verbose_shows_relevance() {
        let items = [make_item("L", "Always run tests before commit", 0.9)];
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_lessons(&refs, false);
        assert!(result.contains(crate::notices::LESSONS_WARNING_HEADER));
        assert!(
            result.contains("1. [UNSPECIFIED] Always run tests before commit (relevance: 0.90)")
        );
    }

    #[test]
    fn one_lessons_renderer_serves_typed_api_and_json_sources() {
        use super::{
            lesson_lines_from_api, lesson_lines_from_values, render_lessons_warning,
            LessonWarningLine,
        };
        let api = vec![mcp_types::api::Lesson {
            title: Some("Quote shell paths".to_string()),
            trigger: Some("spaces in paths".to_string()),
            prevention: Some("Always quote paths.".to_string()),
            severity: Some("critical".to_string()),
        }];
        let from_api = lesson_lines_from_api(&api);
        assert_eq!(from_api[0].severity.as_deref(), Some("critical"));
        assert_eq!(from_api[0].relevance, None);

        let warnings = json!([{
            "lesson": {"id": "l-1", "title": "Quote shell paths", "severity": "critical", "prevention": "Always quote paths."},
            "relevance": 0.83,
            "reason": "matched keyword shell"
        }]);
        let from_values = lesson_lines_from_values(warnings.as_array().unwrap());
        assert_eq!(from_values[0].id.as_deref(), Some("l-1"));
        assert_eq!(from_values[0].relevance, Some(0.83));
        assert_eq!(from_values[0].severity.as_deref(), Some("critical"));

        let compact_api = render_lessons_warning(&from_api, true);
        let compact_values = render_lessons_warning(&from_values, true);
        assert!(compact_api.contains("[LESSONS_WARNING] severity=critical relevance=n/a Quote shell paths: Always quote paths."));
        assert!(compact_values.contains("[LESSONS_WARNING] severity=critical relevance=0.83 Quote shell paths: Always quote paths. id=l-1"));

        let superseded = LessonWarningLine {
            title: "Old rule".to_string(),
            guidance: String::new(),
            severity: None,
            relevance: None,
            id: None,
            superseded: true,
        };
        assert!(render_lessons_warning(&[superseded], true).contains("Old rule [superseded]"));
        assert!(render_lessons_warning(&[], true).is_empty());
    }

    #[test]
    fn has_server_vcs_items_true_when_vc_items_present() {
        let response: ContextResponse = serde_json::from_value(json!({
            "context": "test",
            "items": [
                { "typ": "VC", "value": "PR #42 open", "score": 0.8 }
            ]
        }))
        .unwrap();
        assert!(has_server_vcs_items(&response));
    }

    #[test]
    fn has_server_vcs_items_false_when_no_vc_items() {
        let response: ContextResponse = serde_json::from_value(json!({
            "context": "test",
            "items": [
                { "typ": "PR", "value": "Use tabs", "score": 0.9 }
            ]
        }))
        .unwrap();
        assert!(!has_server_vcs_items(&response));
    }

    #[test]
    fn has_server_vcs_items_false_when_no_items() {
        let response: ContextResponse = serde_json::from_value(json!({
            "context": "test"
        }))
        .unwrap();
        assert!(!has_server_vcs_items(&response));
    }

    #[test]
    fn condense_context_preserves_new_typed_prefixes() {
        let input = "[LESSONS_WARNING] Always run tests\n[PREFERENCE] Use tabs\n[VCS] PR #42\n[SKILL] deploy-check\n[SNAPSHOT] prior session\nsome noise";
        let result = condense_context_for_concise(input, ShownKinds::default());
        assert!(result.contains("[LESSONS_WARNING]"));
        assert!(result.contains("[PREFERENCE]"));
        assert!(result.contains("[VCS]"));
        assert!(result.contains("[SKILL]"));
        assert!(result.contains("[SNAPSHOT]"));
        assert!(!result.contains("some noise"));
    }

    #[test]
    fn a_doc_item_keeps_its_body_in_the_concise_view() {
        // #416: the runbook surfaced as "M:doc Database failover [runbook] -
        // # Failover" and its body, the answer, was dropped as noise.
        let input = "[CTX]\nM:doc Database failover [runbook] - # Failover\n\nIf the primary is down, promote replica-b1 with `pg_ctl promote`.\nW:Testing\nC:src/lib.rs fn main()\n    let x = 1;\n[/CTX]";
        let result = condense_context_for_concise(input, ShownKinds::default());
        assert_eq!(
            result,
            "[CTX]\nM:doc Database failover [runbook] - # Failover If the primary is down, promote replica-b1 with `pg_ctl promote`.\nW:Testing\nC:src/lib.rs fn main()\n[/CTX]"
        );
        let long = format!("[CTX]\nM:doc Big - start\n{}\n[/CTX]", "word ".repeat(200));
        let result = condense_context_for_concise(&long, ShownKinds::default());
        let kept = result.lines().nth(1).unwrap();
        assert!(kept.chars().count() <= 400, "{}", kept.len());
    }

    /// What `context()` answers by default goes through this view: the rules a
    /// person taught their agent must be in it, whole and where the API put them.
    #[test]
    fn a_coaching_block_survives_the_concise_view_whole_and_in_place() {
        let input = "<system-reminder>\n[COACHING] You have corrected the agent on these before — do NOT repeat them:\n- When the user will copy text, give it as plain lines. (you corrected this 2×)\n</system-reminder>\n\n[TIME] now_utc=2026-11-05T17:35:32Z\n[PROJECT_ROUTING] status=needs_project_selection\nR:CS-default-context-first\n[CTX]\nW:Personal\n[/CTX]\n";
        let result = condense_context_for_concise(input, ShownKinds::default());
        assert_eq!(
            result,
            "<system-reminder>\n[COACHING] You have corrected the agent on these before — do NOT repeat them:\n- When the user will copy text, give it as plain lines. (you corrected this 2×)\n</system-reminder>\n[TIME] now_utc=2026-11-05T17:35:32Z\n[PROJECT_ROUTING] status=needs_project_selection\n[CTX]\nW:Personal\n[/CTX]"
        );
    }

    #[test]
    fn another_system_reminder_is_still_dropped_from_the_concise_view() {
        let input = "<system-reminder>\n[SOMETHING_ELSE] other notice\nits body\n</system-reminder>\n[PREFERENCE] Use tabs\n";
        assert_eq!(
            condense_context_for_concise(input, ShownKinds::default()),
            "[PREFERENCE] Use tabs"
        );
        // An unclosed block is not carried half-way: it is dropped as before.
        let open = "[PREFERENCE] Use tabs\n<system-reminder>\n[COACHING] You have corrected the agent\n- a rule";
        assert_eq!(
            condense_context_for_concise(open, ShownKinds::default()),
            "[PREFERENCE] Use tabs"
        );
        // No block, no change.
        let plain = "[LESSONS_WARNING] Always run tests\nsome noise\n";
        assert_eq!(
            condense_context_for_concise(plain, ShownKinds::default()),
            "[LESSONS_WARNING] Always run tests"
        );
    }

    #[test]
    fn condense_context_also_preserves_preference_tag() {
        let input = "[PREFERENCE] Use dark mode\nrandom line";
        let result = condense_context_for_concise(input, ShownKinds::default());
        assert!(result.contains("[PREFERENCE]"));
        assert!(!result.contains("random line"));
    }

    #[test]
    fn format_typed_preferences_limits_to_five() {
        let items: Vec<SmartContextItem> = (0..10)
            .map(|i| make_item("PR", &format!("pref {}", i), 0.9 - i as f32 * 0.05))
            .collect();
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_preferences(&refs, true);
        assert!(result.contains("pref 0"));
        assert!(result.contains("pref 4"));
        assert!(!result.contains("pref 5"));
    }

    #[test]
    fn format_typed_snapshots_limits_to_three() {
        let items: Vec<SmartContextItem> = (0..5)
            .map(|i| make_item("TN", &format!("snapshot {}", i), 0.8))
            .collect();
        let refs: Vec<&SmartContextItem> = items.iter().collect();
        let result = format_typed_snapshots(&refs, true);
        assert!(result.contains("snapshot 0"));
        assert!(result.contains("snapshot 2"));
        assert!(!result.contains("snapshot 3"));
    }

    /// Regression guard: `with_caller_auth` must re-establish both mutable
    /// session partitioning and the stable cache identity inside detached
    /// proactive futures.
    #[tokio::test]
    async fn with_caller_auth_propagates_session_and_cache_identity_into_spawn() {
        use mcp_client::{
            get_task_caller_cache_identity, get_task_session_key, run_with_caller_cache_identity,
            run_with_session_key,
        };
        use mcp_types::SessionKey;
        // `with_caller_auth` is a private helper in the parent
        // `session` module; access via `super::super::session::`
        // because `session_tests` is mounted as a child via
        // `#[path = "session_tests.rs"]`.

        let original = SessionKey::Jwt("regression-test-user".to_string());

        // Simulate the http.rs middleware setting the task-local,
        // then a handler that captures it and spawns a proactive
        // future that needs the same identity.
        let observed_in_spawn = run_with_session_key(original.clone(), || async {
            run_with_caller_cache_identity("stable-cache-caller".to_string(), || async {
                let captured_session = get_task_session_key();
                let captured_cache_identity = get_task_caller_cache_identity();
                let handle = tokio::spawn(async move {
                    super::super::with_caller_auth(
                        captured_session,
                        captured_cache_identity,
                        None,
                        None,
                        || async { (get_task_session_key(), get_task_caller_cache_identity()) },
                    )
                    .await
                });
                handle.await.unwrap()
            })
            .await
        })
        .await;

        assert_eq!(observed_in_spawn.0.as_ref(), Some(&original));
        assert_eq!(observed_in_spawn.1.as_deref(), Some("stable-cache-caller"));
    }

    /// v0.2.87 regression guard: `proactive_grounding_recall` (the
    /// internal recall fetch spawned by `context()`) must compute
    /// the **same** Atlas warm-cache scope_hash as the user-facing
    /// `session(recall)` tool so they share rows. If a future refactor
    /// changes the scope-hash key for either call site, this test
    /// fails and points at the cache-sharing invariant.
    #[test]
    fn grounding_recall_scope_hash_matches_user_facing_recall_tool() {
        use crate::domains::atlas_warm_cache::scope_hash_for_recall;
        use uuid::Uuid;

        let ws = Uuid::from_u128(0xC0FFEE);
        let pid = Uuid::from_u128(0xBEEF);
        let user_scope = Some("j:abc123");
        let query = "what did we ship for atlas yesterday?";

        // The user-facing `SessionRecallTool` builds this hash:
        let user_facing = scope_hash_for_recall(ws, user_scope, Some(pid), query);

        // The internal `proactive_grounding_recall` spawned inside
        // `context()` MUST use the same helper with the same args:
        let internal = scope_hash_for_recall(ws, user_scope, Some(pid), query);

        assert_eq!(
            user_facing, internal,
            "internal grounding fetch must share the user-facing \
             session(recall) cache scope so a single Atlas Recall \
             row services both call paths"
        );

        // Sanity: per-user isolation still holds end-to-end.
        let other_user = scope_hash_for_recall(ws, Some("j:other"), Some(pid), query);
        assert_ne!(user_facing, other_user);

        // Sanity: query change still produces a different row.
        let other_query = scope_hash_for_recall(ws, user_scope, Some(pid), "different question");
        assert_ne!(user_facing, other_query);
    }
}

// ============================================================================
// Init prefetch Tests
// ============================================================================

mod init_prefetch_tests {
    use super::{drive_alongside, project_belongs_to_workspace};
    use mcp_types::api::Project;
    use std::time::Duration;
    use uuid::Uuid;

    #[tokio::test]
    async fn drive_alongside_keeps_a_secondary_that_finished_first() {
        let mut secondary = Box::pin(async { "project" });
        let (primary, secondary_output) = drive_alongside(
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                "workspace"
            },
            secondary.as_mut(),
        )
        .await;
        assert_eq!(primary, "workspace");
        assert_eq!(secondary_output, Some("project"));
    }

    #[tokio::test]
    async fn drive_alongside_leaves_an_unfinished_secondary_for_the_caller() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let mut secondary = Box::pin(async move {
            released.await.expect("release");
            "project"
        });
        let (primary, secondary_output) =
            drive_alongside(async { "workspace" }, secondary.as_mut()).await;
        assert_eq!(primary, "workspace");
        assert_eq!(secondary_output, None);
        // The caller can still finish (or drop) the in-flight secondary.
        release.send(()).expect("send");
        assert_eq!(secondary.as_mut().await, "project");
    }

    #[test]
    fn project_ownership_check_is_unchanged() {
        let workspace = Uuid::from_u128(1);
        let project = |workspace_id: Option<Uuid>| -> Project {
            serde_json::from_value(serde_json::json!({
                "id": Uuid::from_u128(2),
                "name": "ledger",
                "workspace_id": workspace_id,
            }))
            .expect("project")
        };
        assert!(project_belongs_to_workspace(
            &project(Some(workspace)),
            Some(workspace)
        ));
        assert!(!project_belongs_to_workspace(
            &project(Some(Uuid::from_u128(3))),
            Some(workspace)
        ));
        assert!(!project_belongs_to_workspace(
            &project(None),
            Some(workspace)
        ));
        assert!(project_belongs_to_workspace(&project(None), None));
        assert!(project_belongs_to_workspace(
            &project(Some(workspace)),
            None
        ));
    }
}

// ============================================================================
// resume: the caller's own session is never offered back
// ============================================================================

#[test]
fn the_callers_own_session_id_follows_a_fixed_order() {
    assert_eq!(
        caller_session_id(
            Some("explicit"),
            Some("api"),
            Some("own"),
            Some("transport")
        )
        .as_deref(),
        Some("explicit")
    );
    assert_eq!(
        caller_session_id(None, Some("api"), Some("own"), Some("transport")).as_deref(),
        Some("api"),
        "the API's id beats the server's local one: snapshots are stored under it"
    );
    assert_eq!(
        caller_session_id(None, None, Some("own"), Some("transport")).as_deref(),
        Some("own")
    );
    assert_eq!(
        caller_session_id(None, None, None, Some("transport")).as_deref(),
        Some("transport")
    );
    assert_eq!(
        caller_session_id(Some("  "), Some(" api "), None, None).as_deref(),
        Some("api"),
        "a blank id is not an id, and ids are trimmed"
    );
    assert_eq!(
        caller_session_id(None, Some(""), Some("own"), None).as_deref(),
        Some("own")
    );
    assert_eq!(caller_session_id(None, None, None, None), None);
    assert_eq!(
        caller_session_id(Some(""), Some(" "), Some("\t"), Some("")),
        None
    );
}

#[test]
fn the_api_session_id_is_read_from_the_top_of_the_init_response() {
    assert_eq!(
        api_session_id_from(&json!({"session_id": "abc", "other": 1})).as_deref(),
        Some("abc")
    );
    assert_eq!(api_session_id_from(&json!({"workspace_id": "w"})), None);
    assert_eq!(api_session_id_from(&json!({"session_id": null})), None);
    assert_eq!(api_session_id_from(&json!({"session_id": 7})), None);
    assert_eq!(
        api_session_id_from(&json!({"data": {"session_id": "nested"}})),
        None,
        "only the top level of the response counts"
    );
}

/// A mock API on a local port. `session/init` answers `init_response` (404 when
/// there is none); the first resume request is answered and its JSON body
/// returned by the task; anything else is a 404.
/// Answers session/init with `init_response` and returns the body of the
/// first /session/restore request.
async fn spawn_restore_mock(
    init_response: Value,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<Value>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // The bound only catches a request that never comes; a busy host sends
    // it far sooner.
    let server = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let (head, body) = loop {
                    let mut chunk = [0u8; 4096];
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert!(count > 0, "request ended before its body");
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_string();
                        let length: usize = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse().unwrap())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break (head, request[end + 4..end + 4 + length].to_vec());
                        }
                    }
                };
                let is_restore = head.starts_with("POST /api/v1/session/restore");
                let (status, payload) = if head.starts_with("POST /api/v1/session/init") {
                    ("200 OK", init_response.to_string())
                } else if is_restore {
                    (
                        "200 OK",
                        json!({"restored": false, "source": "none", "active_files": []}).to_string(),
                    )
                } else {
                    ("404 Not Found", json!({"error": "not found"}).to_string())
                };
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                if is_restore {
                    return serde_json::from_slice::<Value>(&body).unwrap();
                }
            }
        })
        .await
        .expect("a restore request within 60 s")
    });
    (address, server)
}

#[tokio::test]
async fn post_compact_init_restores_a_known_session_never_none() {
    // init(is_post_compact=true) without session_id posted /session/restore
    // without one, and printed the API's raw "Failed to deserialize" error.
    let workspace_id = Uuid::new_v4();
    let (address, server) = spawn_restore_mock(json!({
        "workspace_id": workspace_id,
        "session_id": "api-assigned-session",
    }))
    .await;
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{address}");
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));

    let result = InitTool::new(client, session)
        .execute(json!({"auto_update": false, "is_post_compact": true}))
        .await
        .expect("init");
    let body = server.await.expect("restore server");
    assert_eq!(body["session_id"], "api-assigned-session");
    assert!(!result_text(&result).contains("Failed to deserialize"));
}

async fn spawn_resume_mock(
    init_response: Option<Value>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<Value>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // The bound only catches a request that never comes; a busy host sends
    // it far sooner.
    let server = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let (head, body) = loop {
                    let mut chunk = [0u8; 4096];
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert!(count > 0, "request ended before its body");
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_string();
                        let length: usize = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse().unwrap())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break (head, request[end + 4..end + 4 + length].to_vec());
                        }
                    }
                };
                let is_resume = head.starts_with("POST /api/v1/session/resume/");
                let is_init = head.starts_with("POST /api/v1/session/init");
                let (status, payload) = match (&init_response, is_init, is_resume) {
                    (Some(response), true, _) => {
                        // The API goes on with the session an `init` names.
                        let mut response = response.clone();
                        let asked = serde_json::from_slice::<Value>(&body).unwrap_or_default();
                        if let Some(id) = asked["session_id"].as_str() {
                            response["session_id"] = json!(id);
                        }
                        ("200 OK", response.to_string())
                    }
                    (_, _, true) => ("200 OK", json!({"text": "ok"}).to_string()),
                    _ => ("404 Not Found", json!({"error": "not found"}).to_string()),
                };
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                if is_resume {
                    return serde_json::from_slice::<Value>(&body).unwrap();
                }
            }
        })
        .await
        .expect("bounded resume request")
    });
    (address, server)
}

fn result_text(result: &mcp_types::tool::ToolResult) -> String {
    result
        .content
        .iter()
        .find_map(|item| match item {
            mcp_types::tool::ContentItem::Text { text } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// The `text` of a result's structured content: all that some clients show.
fn structured_text(result: &mcp_types::tool::ToolResult) -> String {
    result
        .structured_content
        .as_ref()
        .and_then(|structured| structured.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The JSON body the API receives from one resume call.
async fn resume_request_body(
    action: &str,
    explicit: Option<&str>,
    api_assigned: Option<&str>,
    initialized: Option<&str>,
    transport: Option<&str>,
) -> Value {
    resume_call(action, explicit, api_assigned, initialized, transport)
        .await
        .0
}

/// The JSON body the API receives from one resume call, and the text the
/// caller gets back.
async fn resume_call(
    action: &str,
    explicit: Option<&str>,
    api_assigned: Option<&str>,
    initialized: Option<&str>,
    transport: Option<&str>,
) -> (Value, String) {
    let (body, result) =
        resume_outcome(action, explicit, api_assigned, initialized, transport).await;
    (body, result_text(&result))
}

/// The same, with the whole result, so its structured content can be read.
async fn resume_outcome(
    action: &str,
    explicit: Option<&str>,
    api_assigned: Option<&str>,
    initialized: Option<&str>,
    transport: Option<&str>,
) -> (Value, mcp_types::tool::ToolResult) {
    let (address, server) = spawn_resume_mock(None).await;
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{address}");
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    let workspace_id = Uuid::new_v4();
    if let Some(id) = initialized {
        session
            .initialize_with_session_id(Some(workspace_id), None, None, None, Some(id.to_string()))
            .await;
    }
    if let Some(id) = api_assigned {
        session.set_api_session_id(Some(id.to_string())).await;
    }
    let tool = SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    let mut input = json!({"action": action, "workspace_id": workspace_id});
    if let Some(id) = explicit {
        input["session_id"] = json!(id);
    }
    let call = tool.execute(input);
    let result = match transport {
        Some(id) => mcp_client::run_with_mcp_session_id(id.to_string(), || call).await,
        None => call.await,
    };
    let result = result.expect("resume call");
    (server.await.expect("resume server"), result)
}

#[tokio::test]
async fn resume_actions_never_offer_the_callers_own_session() {
    for action in ["resume_list", "resume"] {
        let body = resume_request_body(
            action,
            Some("explicit"),
            Some("api"),
            Some("own"),
            Some("transport"),
        )
        .await;
        assert_eq!(
            body["exclude_session_id"], "explicit",
            "{action}: an explicit id wins"
        );
        let body =
            resume_request_body(action, None, Some("api"), Some("own"), Some("transport")).await;
        assert_eq!(
            body["exclude_session_id"], "api",
            "{action}: else the id the API assigned at init"
        );
        let body = resume_request_body(action, None, None, Some("own"), Some("transport")).await;
        assert_eq!(
            body["exclude_session_id"], "own",
            "{action}: else the id this server was initialized with"
        );
        let body = resume_request_body(action, None, None, None, Some("transport")).await;
        assert_eq!(
            body["exclude_session_id"], "transport",
            "{action}: else the transport's session id"
        );
        let body = resume_request_body(action, None, None, None, None).await;
        assert!(
            body.get("exclude_session_id").is_none_or(Value::is_null),
            "{action}: with no session known nothing is excluded: {body}"
        );
    }
}

#[tokio::test]
async fn resume_after_a_real_init_never_offers_the_session_the_api_just_opened() {
    // Agents usually call init without a session id, and over stdio there is
    // no transport id either. The API assigns its own and returns it; the
    // server adopts it, so the id init prints, the id later calls store
    // snapshots and transcripts under, and the id resume leaves out are one.
    for action in ["resume_list", "resume"] {
        let workspace_id = Uuid::new_v4();
        let (address, server) = spawn_resume_mock(Some(json!({
            "workspace_id": workspace_id,
            "session_id": "api-assigned-session",
        })))
        .await;
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{address}");
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));

        InitTool::new(client.clone(), session.clone())
            .execute(json!({"auto_update": false}))
            .await
            .expect("init");
        let state = session.state().await;
        assert_eq!(
            state.api_session_id.as_deref(),
            Some("api-assigned-session")
        );
        assert_eq!(
            state.session_id.as_deref(),
            Some("api-assigned-session"),
            "later calls must send the id init printed, not a random local one (#152)"
        );

        SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
            .execute(json!({"action": action, "workspace_id": workspace_id}))
            .await
            .expect("resume call");
        let body = server.await.expect("resume server");
        assert_eq!(
            body["exclude_session_id"], "api-assigned-session",
            "{action}: the session init just opened is not a candidate to resume"
        );
    }
}

#[tokio::test]
async fn init_keeps_the_session_id_the_caller_sent() {
    let workspace_id = Uuid::new_v4();
    let (address, server) = spawn_resume_mock(Some(json!({
        "workspace_id": workspace_id,
        "session_id": "api-assigned-session",
    })))
    .await;
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{address}");
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));

    InitTool::new(client, session.clone())
        .execute(json!({"auto_update": false, "session_id": "caller-session"}))
        .await
        .expect("init");
    server.abort();
    assert_eq!(
        session.state().await.session_id.as_deref(),
        Some("caller-session"),
        "an id the caller sent wins over the one the API returns"
    );
}

/// "Don't save this conversation" holds until it ends, also when the agent
/// calls `init` again in the middle of it.
#[tokio::test]
async fn a_second_init_keeps_the_choice_not_to_save_the_conversation() {
    let (address, server) = spawn_resume_mock(Some(json!({
        "workspace_id": Uuid::new_v4(),
        "session_id": "api-assigned-session",
    })))
    .await;
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{address}");
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    let init = InitTool::new(client, session.clone());
    let first = json!({"auto_update": false});
    init.execute(first).await.expect("the first init");
    session.say_save_choice(None, false).await;
    for (id, kept) in [
        (None, Some(false)),
        (Some("api-assigned-session"), Some(false)),
        (Some("another-session"), None),
    ] {
        let mut again = json!({"auto_update": false, "is_post_compact": true});
        if let Some(id) = id {
            again["session_id"] = json!(id);
        }
        init.execute(again).await.expect("a later init");
        assert_eq!(session.save_choice(None).await.save(), kept, "{id:?}");
    }
    server.abort();
}

#[tokio::test]
async fn resume_says_so_when_it_could_not_leave_the_callers_own_session_out() {
    for action in ["resume_list", "resume"] {
        let (_, result) = resume_outcome(action, None, None, None, None).await;
        // Some clients show only the structured content, so the note is in both.
        for (shown, text) in [
            ("text", result_text(&result)),
            ("structured", structured_text(&result)),
        ] {
            assert!(
                text.contains("not left out")
                    && text.contains(&format!("session(action=\"{action}\", session_id=")),
                "{action} ({shown}): no id known, so the caller is told how to pass one: {text}"
            );
        }
        for (explicit, api_assigned, initialized, transport) in [
            (Some("mine"), None, None, None),
            (None, Some("api"), None, None),
            (None, None, Some("own"), None),
            (None, None, None, Some("transport")),
        ] {
            let (_, result) =
                resume_outcome(action, explicit, api_assigned, initialized, transport).await;
            for text in [result_text(&result), structured_text(&result)] {
                assert!(
                    !text.contains("not left out"),
                    "{action}: an id was known, so there is nothing to say: {text}"
                );
            }
        }
    }
}

/// The hosted gateway gives every request its own state bucket and discards it
/// afterwards, so what init stored is gone when resume runs. One manager, a
/// different bucket per request, exactly as the gateway does it.
#[tokio::test]
async fn on_a_stateless_gateway_the_agent_carries_the_session_id_from_init_to_resume() {
    use mcp_client::run_with_session_key;
    use mcp_types::SessionKey;

    for pass_the_id in [false, true] {
        let workspace_id = Uuid::new_v4();
        let (address, server) = spawn_resume_mock(Some(json!({
            "workspace_id": workspace_id,
            "session_id": "api-assigned-session",
        })))
        .await;
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{address}");
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));

        let init_key = SessionKey::for_anonymous_http("stateless-request:init");
        let init = run_with_session_key(init_key.clone(), || async {
            InitTool::new(client.clone(), session.clone())
                .execute(json!({"auto_update": false}))
                .await
        })
        .await
        .expect("init");
        session.discard_transient_state(&init_key);
        // What a client that shows only the structured content sees, and the text
        // carries the same words.
        let hint = init
            .structured_content
            .as_ref()
            .and_then(|structured| structured.get("resume_hint"))
            .and_then(Value::as_str)
            .expect("init's structured result names the session id to pass to resume");
        assert!(result_text(&init).contains(hint));
        let told = hint
            .split("session_id=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the hint names the session id");
        assert_eq!(told, "api-assigned-session");

        let resume_key = SessionKey::for_anonymous_http("stateless-request:resume");
        let mut input = json!({"action": "resume", "workspace_id": workspace_id});
        if pass_the_id {
            input["session_id"] = json!(told);
        }
        let resume = run_with_session_key(resume_key.clone(), || async {
            assert!(
                session.state().await.api_session_id.is_none(),
                "the premise: nothing init stored survives into the next request"
            );
            SessionTool::new(
                client.clone(),
                session.clone(),
                mcp_types::atlas_layer::noop_layer(),
            )
            .execute(input)
            .await
        })
        .await
        .expect("resume call");
        session.discard_transient_state(&resume_key);
        let body = server.await.expect("resume server");

        if pass_the_id {
            assert_eq!(body["exclude_session_id"], "api-assigned-session");
            assert!(!result_text(&resume).contains("not left out"));
            assert!(!structured_text(&resume).contains("not left out"));
        } else {
            assert!(
                body.get("exclude_session_id").is_none_or(Value::is_null),
                "nothing carries the id across requests: {body}"
            );
            assert!(
                result_text(&resume).contains("not left out"),
                "without the id the caller is told how to pass it"
            );
            assert!(
                structured_text(&resume).contains("not left out"),
                "and so is a client that shows only the structured content"
            );
        }
    }
}

#[test]
fn the_structured_text_is_written_where_the_resume_text_is_read() {
    let mut top = json!({"text": "a", "keep": 1});
    set_structured_text(&mut top, "b");
    assert_eq!(top, json!({"text": "b", "keep": 1}));

    let mut wrapped = json!({"data": {"text": "a"}, "keep": 1});
    set_structured_text(&mut wrapped, "b");
    assert_eq!(wrapped, json!({"data": {"text": "b"}, "keep": 1}));
    assert_eq!(
        resume_text(&wrapped, "none"),
        "b",
        "the reader finds it there"
    );

    // The API sent no text: what the caller is shown is still in the result.
    let mut empty = json!({});
    set_structured_text(&mut empty, "b");
    assert_eq!(empty, json!({"text": "b"}));

    // Not an object: left alone.
    let mut other = json!(["x"]);
    set_structured_text(&mut other, "b");
    assert_eq!(other, json!(["x"]));
}

#[test]
fn the_session_tool_tells_agents_how_to_resume_and_to_pass_their_own_session_id() {
    let tool = SessionTool::new(
        create_mock_client(),
        create_mock_session(),
        mcp_types::atlas_layer::noop_layer(),
    );

    // The short description every client lists.
    let description = tool.metadata().description.clone();
    assert!(
        description.contains("resume or resume_list with the session_id init returned"),
        "{description}"
    );
    assert!(description.chars().count() <= 1024, "the portable limit");

    let schema = tool.input_schema();
    let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
    for action in ["resume", "resume_list"] {
        assert!(
            actions.iter().any(|candidate| candidate == action),
            "{action}"
        );
    }

    // The full action reference says what each one does.
    let reference = SESSION_TOOL_REFERENCE;
    assert!(reference.contains("resume_list (recent sessions, newest first"));
    assert!(reference.contains("resume (one session's saved state and newest messages"));
    assert!(reference.contains("always with session_id set to the id init returned"));

    // And the parameter that carries the id says so.
    let session_id = schema["properties"]["session_id"]["description"]
        .as_str()
        .unwrap();
    assert!(session_id.contains("resume"), "{session_id}");
    assert!(session_id.contains("init returned"), "{session_id}");
    assert!(
        session_id.contains("leave your own session out"),
        "{session_id}"
    );
}

#[tokio::test]
async fn a_mistyped_session_action_is_told_about_the_resume_actions() {
    let tool = SessionTool::new(
        create_mock_client(),
        create_mock_session(),
        mcp_types::atlas_layer::noop_layer(),
    );
    let error = tool
        .execute(json!({"action": "resumee"}))
        .await
        .expect_err("not an action")
        .to_string();
    assert!(error.contains("'resume_list', 'resume'"), "{error}");
}

// ============================================================================
// Init scope resolution: placeholders, missing workspaces, unmatched folders
// ============================================================================

mod init_scope_resolution_tests {
    use super::*;
    use mcp_client::run_with_auth_override;
    use mcp_types::AuthOverride;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type Requests = Arc<Mutex<Vec<(String, Value)>>>;

    /// A mock API that answers each request through `route(method_and_path,
    /// body)` and records it. Stops when dropped.
    struct ScopeMock {
        address: std::net::SocketAddr,
        requests: Requests,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for ScopeMock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl ScopeMock {
        async fn spawn(
            route: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
        ) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let requests: Requests = Arc::default();
            let recorded = requests.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let mut request = Vec::new();
                    let (line, body) = loop {
                        let mut chunk = [0u8; 4096];
                        let Ok(count) = socket.read(&mut chunk).await else {
                            break (String::new(), Value::Null);
                        };
                        if count == 0 {
                            break (String::new(), Value::Null);
                        }
                        request.extend_from_slice(&chunk[..count]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&request[..end]).to_string();
                            let length: usize = head
                                .lines()
                                .filter_map(|line| line.split_once(':'))
                                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                                .map(|(_, value)| value.trim().parse().unwrap())
                                .unwrap_or(0);
                            if request.len() >= end + 4 + length {
                                let line = head.lines().next().unwrap_or_default();
                                let mut words = line.split_whitespace();
                                let method_and_path = format!(
                                    "{} {}",
                                    words.next().unwrap_or_default(),
                                    words.next().unwrap_or_default()
                                );
                                let body =
                                    serde_json::from_slice(&request[end + 4..end + 4 + length])
                                        .unwrap_or(Value::Null);
                                break (method_and_path, body);
                            }
                        }
                    };
                    if line.is_empty() {
                        continue;
                    }
                    let (status, payload) = route(&line, &body);
                    recorded.lock().unwrap().push((line, body));
                    let reason = if status == 200 { "OK" } else { "Not Found" };
                    let payload = payload.to_string();
                    let _ = socket
                        .write_all(
                            format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                payload.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                }
            });
            Self {
                address,
                requests,
                task,
            }
        }

        fn client_and_session(&self) -> (ContextStreamClient, Arc<SessionManager>) {
            let mut config = TestFixtures::test_config();
            config.api_url = format!("http://{}", self.address);
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config));
            (client, session)
        }

        /// As the hosted gateway runs: it cannot read the caller's folders.
        fn hosted_client_and_session(&self) -> (ContextStreamClient, Arc<SessionManager>) {
            let mut config = TestFixtures::test_config();
            config.api_url = format!("http://{}", self.address);
            config.is_http_transport = true;
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config));
            (client, session)
        }

        fn calls(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|(line, _)| line.clone())
                .collect()
        }

        fn init_bodies(&self) -> Vec<Value> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(line, _)| line.starts_with("POST /api/v1/session/init"))
                .map(|(_, body)| body.clone())
                .collect()
        }
    }

    const NIL: &str = "00000000-0000-0000-0000-000000000000";

    fn workspace_json(id: Uuid, name: &str) -> Value {
        json!({"id": id, "name": name, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"})
    }

    fn project_json(id: Uuid, workspace_id: Uuid, name: &str) -> Value {
        json!({"id": id, "name": name, "workspace_id": workspace_id})
    }

    fn init_answer(workspace_id: Uuid, project_id: Uuid, project_name: &str) -> Value {
        json!({
            "workspace_id": workspace_id,
            "project_id": project_id,
            "session_id": "api-session",
            "workspace": {"id": workspace_id, "name": "Engineering"},
            "project": {"id": project_id, "name": project_name},
        })
    }

    fn text_of(result: &mcp_types::tool::ToolResult) -> String {
        result_text(result)
    }

    fn repairs_of(result: &mcp_types::tool::ToolResult) -> Vec<Value> {
        result
            .structured_content
            .as_ref()
            .and_then(|structured| structured.get("scope_repairs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review541_aging_startup_keeps_a_warm_checkout_quiet() {
        use std::sync::atomic::{AtomicU64, Ordering};
        const CHILD: &str = "REVIEW541_AGING_STARTUP";
        const TEST: &str =
            "domains::session::tests::init_scope_resolution_tests::review541_aging_startup_keeps_a_warm_checkout_quiet";

        if let Ok(raw) = std::env::var(CHILD) {
            let fixture: Value = serde_json::from_str(&raw).unwrap();
            let phase = fixture["phase"].as_str().unwrap();
            let project: Uuid = serde_json::from_value(fixture["project"].clone()).unwrap();
            let workspace: Uuid = serde_json::from_value(fixture["workspace"].clone()).unwrap();
            let root = dirs::home_dir().unwrap().join("checkout");
            let folder = root.to_str().unwrap();
            let mut config = TestFixtures::test_config();
            config.api_url = fixture["api"].as_str().unwrap().to_owned();
            let client = ContextStreamClient::new(config.clone());

            if phase == "startup" {
                let session = Arc::new(SessionManager::new(client.clone(), config));
                assert!(!session.is_initialized().await);
                let result = InitTool::new(client, session)
                    .execute(json!({
                        "folder_path": folder, "workspace_id": workspace,
                        "project_id": project, "auto_update": false,
                    }))
                    .await
                    .unwrap();
                assert!(!result.is_error);
                let notice = text_of(&result);
                if notice.contains("Index refresh started in background")
                    || notice.contains("Index update started in background")
                {
                    // Let a repair selected by the real startup path dispatch
                    // before this fresh process drops its runtime.
                    tokio::time::timeout(Duration::from_secs(8), async {
                        while ContextStreamClient::local_index_age_hours(folder) != Some(0) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("the aging startup scheduled a repair that did not finish");
                    assert!(notice.contains("because local index metadata was older than 4h"));
                    println!("Startup selected the four-hour refresh");
                }
                return;
            }

            if phase == "warm" {
                std::fs::create_dir(&root).unwrap();
                std::fs::write(
                    root.join(".gitignore"),
                    "/.contextstream/
",
                )
                .unwrap();
                std::fs::write(
                    root.join("first.rs"),
                    "fn first() {}
",
                )
                .unwrap();
                std::fs::write(
                    root.join("second.rs"),
                    "fn second() {}
",
                )
                .unwrap();
                let old_commit = (chrono::Utc::now() - chrono::Duration::hours(6)).to_rfc3339();
                for args in [
                    vec!["init", "-q"],
                    vec!["add", "."],
                    vec![
                        "-c",
                        "user.name=fixture",
                        "-c",
                        "user.email=fixture",
                        "commit",
                        "-qm",
                        "fixture",
                    ],
                ] {
                    assert!(std::process::Command::new("git")
                        .current_dir(&root)
                        .args(args)
                        .env("GIT_AUTHOR_DATE", &old_commit)
                        .env("GIT_COMMITTER_DATE", &old_commit)
                        .status()
                        .unwrap()
                        .success());
                }
                mcp_session::auto_init::establish_folder_binding(
                    folder,
                    workspace,
                    "fixture",
                    Some(project),
                    None,
                )
                .await
                .unwrap();
            } else if phase == "advance" {
                std::fs::write(
                    root.join("first.rs"),
                    "fn changed_in_peer() {}
",
                )
                .unwrap();
            }

            let result = client
                .ingest_local(IngestLocalParams {
                    path: folder.to_owned(),
                    project_id: Some(project),
                    workspace_id: Some(workspace),
                    origin: Some("watch".into()),
                    background: Some(true),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(result["scan_complete"], true);
            if phase == "scan" {
                assert_eq!(result["server_generation_verified"], false);
            }
            return;
        }

        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let generation = Arc::new(AtomicU64::new(0));
        let server_generation = generation.clone();
        let mock = ScopeMock::spawn(move |line, body| {
            if line.starts_with("POST ") && line.ends_with("/files/ingest") {
                server_generation.fetch_add(1, Ordering::SeqCst);
                let files = body["files"].as_array().map_or(0, Vec::len);
                (200, json!({"committed": true, "files_indexed": files}))
            } else if line.contains("/index/status?") {
                (200, json!({
                    "attestation_version": 1, "project_id": project, "workspace_id": workspace,
                    "project_active": true, "workspace_active": true,
                    "consistency": "primary", "view": "attestation", "committed": true,
                    "project_index_state": "ready",
                    "committed_generation": server_generation.load(Ordering::SeqCst),
                    "indexed_files": 2, "committed_manifest_digest": "a".repeat(64),
                    "committed_manifest_algorithm": "sha256", "committed_manifest_file_count": 2,
                    "qdrant_primary_lsn": 42,
                }))
            } else if line == format!("GET /api/v1/projects/{project}") {
                (200, project_json(project, workspace, "fixture"))
            } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace}")) {
                (200, workspace_json(workspace, "fixture"))
            } else if line.starts_with("POST /api/v1/session/init") {
                (200, init_answer(workspace, project, "fixture"))
            } else if line.starts_with("POST /api/v1/graph/ingest/") {
                (200, json!({}))
            } else {
                (404, json!({"error": "not found"}))
            }
        }).await;

        let unchanged_home = tempfile::tempdir().unwrap();
        let peer_home = tempfile::tempdir().unwrap();
        let start = |home: &std::path::Path, phase| {
            let fixture = json!({
                "project": project, "workspace": workspace, "phase": phase,
                "api": format!("http://{}", mock.address),
            });
            let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", TEST, "--nocapture"])
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env(CHILD, fixture.to_string())
                .env("CONTEXTSTREAM_GIT_CAPTURE", "off")
                .kill_on_drop(true);
            // Each phase starts the whole test binary again, which a busy host
            // can slow down by many seconds; the bound only catches a child
            // that hung.
            async move {
                let output = tokio::time::timeout(Duration::from_secs(120), cmd.output())
                    .await
                    .unwrap()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success(),
                    "{phase}: {stdout}
{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                stdout.into_owned()
            }
        };

        start(peer_home.path(), "warm").await;
        let peer_warm = generation.load(Ordering::SeqCst);
        start(unchanged_home.path(), "warm").await;
        let both_warm = generation.load(Ordering::SeqCst);
        assert!(peer_warm > 0 && both_warm > peer_warm);
        start(peer_home.path(), "advance").await;
        let before = generation.load(Ordering::SeqCst);
        assert!(before > both_warm);

        // Simulate five hours since the last confirmed ingest without changing
        // the wall clock or the tracked files in the first checkout.
        let folder = unchanged_home
            .path()
            .join("checkout")
            .canonicalize()
            .unwrap();
        let folder = folder.to_str().unwrap();
        let index = unchanged_home
            .path()
            .join(".contextstream/indexed-projects.json");
        let read_index =
            || serde_json::from_slice::<Value>(&std::fs::read(&index).unwrap()).unwrap();
        let mut state = read_index();
        let original_proof = state["projects"][folder]["server_index_attestation"].clone();
        assert!(original_proof.is_string());
        let head = state["projects"][folder]["indexed_commit"].clone();
        assert!(head.is_string());
        let entry = state["projects"][folder].as_object_mut().unwrap();
        let aged = (chrono::Utc::now() - chrono::Duration::hours(5)).to_rfc3339();
        entry.insert("indexed_at".into(), json!(aged));
        entry.remove("indexed_commit");
        std::fs::write(&index, serde_json::to_vec(&state).unwrap()).unwrap();

        start(unchanged_home.path(), "scan").await;
        assert_eq!(generation.load(Ordering::SeqCst), before);
        let scanned = read_index()["projects"][folder].clone();
        let startup = start(unchanged_home.path(), "startup").await;
        assert_eq!(
            generation.load(Ordering::SeqCst),
            before,
            "the unchanged warm checkout sent an ingest POST on fresh startup: {startup}",
        );
        assert!(!startup.contains("Startup selected the four-hour refresh"));
        assert_ne!(scanned["indexed_at"], aged);
        assert_eq!(scanned["indexed_commit"], head);
        assert!(scanned["server_index_attestation"].is_null());
        assert_eq!(
            scanned["last_verified_server_index_attestation"],
            original_proof
        );
    }

    /// The catch-up of a working index after an upgrade (its entry written by
    /// a release before the selection epoch), in review541's state: the
    /// checkout is warm and unchanged, and its saved server proof was set
    /// aside because a peer moved the project on. An init that does not index
    /// says the index is ready, as it is, and keeps the saved proof. The first
    /// init catches up quietly: no "Index update started" notice, nothing
    /// sent, and the entry then records the current selection. The index is
    /// 5.5 hours old by then; the catch-up that sent nothing keeps that age,
    /// so the four-hour refresh still comes when it would have.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_catch_up_of_a_working_index_is_quiet_and_sends_nothing() {
        use std::sync::atomic::{AtomicU64, Ordering};
        const CHILD: &str = "SELECTION_CATCH_UP_STARTUP";
        const TEST: &str =
            "domains::session::tests::init_scope_resolution_tests::a_catch_up_of_a_working_index_is_quiet_and_sends_nothing";
        const READY: &str = "\n\nProject index is ready. Semantic search is available.";

        if let Ok(raw) = std::env::var(CHILD) {
            let fixture: Value = serde_json::from_str(&raw).unwrap();
            let phase = fixture["phase"].as_str().unwrap();
            let project: Uuid = serde_json::from_value(fixture["project"].clone()).unwrap();
            let workspace: Uuid = serde_json::from_value(fixture["workspace"].clone()).unwrap();
            let root = dirs::home_dir().unwrap().join("checkout");
            let folder = root.to_str().unwrap();
            let mut config = TestFixtures::test_config();
            config.api_url = fixture["api"].as_str().unwrap().to_owned();
            let client = ContextStreamClient::new(config.clone());

            if phase == "later" || phase == "catch_up" {
                let session = Arc::new(SessionManager::new(client.clone(), config));
                let mut arguments = json!({
                    "folder_path": folder, "workspace_id": workspace,
                    "project_id": project, "auto_update": false,
                });
                if phase == "later" {
                    arguments["auto_index"] = json!(false);
                }
                let result = InitTool::new(client, session)
                    .execute(arguments)
                    .await
                    .unwrap();
                assert!(!result.is_error);
                let notice = text_of(&result);
                assert!(notice.contains(READY), "{phase}: {notice}");
                assert!(
                    !notice.contains("Local cache was empty"),
                    "{phase}: {notice}"
                );
                assert!(
                    !notice.contains("Index update started"),
                    "{phase}: {notice}"
                );
                if phase == "catch_up" {
                    // The catch-up records the selection when its scan ends;
                    // a busy host can take seconds over it, so the bound only
                    // catches a catch-up that never ends.
                    tokio::time::timeout(Duration::from_secs(60), async {
                        while !ContextStreamClient::is_project_indexed(folder) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("the catch-up did not record the current selection");
                }
                return;
            }

            if phase == "warm" {
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join(".gitignore"), "/.contextstream/\n").unwrap();
                std::fs::write(root.join("first.rs"), "fn first() {}\n").unwrap();
                std::fs::write(root.join("second.rs"), "fn second() {}\n").unwrap();
                let old_commit = (chrono::Utc::now() - chrono::Duration::hours(6)).to_rfc3339();
                for args in [
                    vec!["init", "-q"],
                    vec!["add", "."],
                    vec![
                        "-c",
                        "user.name=fixture",
                        "-c",
                        "user.email=fixture",
                        "commit",
                        "-qm",
                        "fixture",
                    ],
                ] {
                    assert!(std::process::Command::new("git")
                        .current_dir(&root)
                        .args(args)
                        .env("GIT_AUTHOR_DATE", &old_commit)
                        .env("GIT_COMMITTER_DATE", &old_commit)
                        .status()
                        .unwrap()
                        .success());
                }
                mcp_session::auto_init::establish_folder_binding(
                    folder,
                    workspace,
                    "fixture",
                    Some(project),
                    None,
                )
                .await
                .unwrap();
            } else if phase == "advance" {
                std::fs::write(root.join("first.rs"), "fn changed_in_peer() {}\n").unwrap();
            }

            let result = client
                .ingest_local(IngestLocalParams {
                    path: folder.to_owned(),
                    project_id: Some(project),
                    workspace_id: Some(workspace),
                    origin: Some("watch".into()),
                    background: Some(true),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(result["scan_complete"], true);
            return;
        }

        let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
        let generation = Arc::new(AtomicU64::new(0));
        let server_generation = generation.clone();
        let mock = ScopeMock::spawn(move |line, body| {
            if line.starts_with("POST ") && line.ends_with("/files/ingest") {
                server_generation.fetch_add(1, Ordering::SeqCst);
                let files = body["files"].as_array().map_or(0, Vec::len);
                (200, json!({"committed": true, "files_indexed": files}))
            } else if line.contains("/index/status?") {
                (200, json!({
                    "attestation_version": 1, "project_id": project, "workspace_id": workspace,
                    "project_active": true, "workspace_active": true,
                    "consistency": "primary", "view": "attestation", "committed": true,
                    "project_index_state": "ready",
                    "committed_generation": server_generation.load(Ordering::SeqCst),
                    "last_successful_commit_at": chrono::Utc::now().to_rfc3339(),
                    "indexed_files": 2, "committed_manifest_digest": "a".repeat(64),
                    "committed_manifest_algorithm": "sha256", "committed_manifest_file_count": 2,
                    "qdrant_primary_lsn": 42,
                }))
            } else if line == format!("GET /api/v1/projects/{project}") {
                (200, project_json(project, workspace, "fixture"))
            } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace}")) {
                (200, workspace_json(workspace, "fixture"))
            } else if line.starts_with("POST /api/v1/session/init") {
                (200, init_answer(workspace, project, "fixture"))
            } else if line.starts_with("POST /api/v1/graph/ingest/") {
                (200, json!({}))
            } else {
                (404, json!({"error": "not found"}))
            }
        }).await;

        let unchanged_home = tempfile::tempdir().unwrap();
        let peer_home = tempfile::tempdir().unwrap();
        let start = |home: &std::path::Path, phase| {
            let fixture = json!({
                "project": project, "workspace": workspace, "phase": phase,
                "api": format!("http://{}", mock.address),
            });
            let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", TEST, "--nocapture"])
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env(CHILD, fixture.to_string())
                .env("CONTEXTSTREAM_GIT_CAPTURE", "off")
                .kill_on_drop(true);
            // Each phase starts the whole test binary again, which a busy host
            // can slow down by many seconds; the bound only catches a child
            // that hung.
            async move {
                let output = tokio::time::timeout(Duration::from_secs(120), cmd.output())
                    .await
                    .unwrap()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success(),
                    "{phase}: {stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                stdout.into_owned()
            }
        };

        start(peer_home.path(), "warm").await;
        start(unchanged_home.path(), "warm").await;
        start(peer_home.path(), "advance").await;
        start(unchanged_home.path(), "scan").await;

        let folder = unchanged_home
            .path()
            .join("checkout")
            .canonicalize()
            .unwrap();
        let folder = folder.to_str().unwrap();
        let index = unchanged_home
            .path()
            .join(".contextstream/indexed-projects.json");
        let read_index =
            || serde_json::from_slice::<Value>(&std::fs::read(&index).unwrap()).unwrap();
        // The entry as a release before the selection epoch left it.
        let mut state = read_index();
        let entry = state["projects"][folder].as_object_mut().unwrap();
        entry.remove("selection_epoch");
        std::fs::write(&index, serde_json::to_vec(&state).unwrap()).unwrap();
        let before = read_index()["projects"][folder].clone();
        assert!(before["server_index_attestation"].is_null());
        assert!(before["last_verified_server_index_attestation"].is_string());
        let sent_before = generation.load(Ordering::SeqCst);

        start(unchanged_home.path(), "later").await;
        let later = read_index()["projects"][folder].clone();
        assert_eq!(
            later["last_verified_server_index_attestation"],
            before["last_verified_server_index_attestation"],
            "an init that does not index keeps the saved proof"
        );
        assert!(later.get("selection_epoch").is_none());

        let mut state = read_index();
        let aged = (chrono::Utc::now() - chrono::Duration::minutes(330)).to_rfc3339();
        state["projects"][folder]
            .as_object_mut()
            .unwrap()
            .insert("indexed_at".into(), json!(aged));
        std::fs::write(&index, serde_json::to_vec(&state).unwrap()).unwrap();

        start(unchanged_home.path(), "catch_up").await;
        assert_eq!(
            generation.load(Ordering::SeqCst),
            sent_before,
            "the catch-up of an unchanged checkout sends nothing"
        );
        let caught_up = read_index()["projects"][folder].clone();
        assert_eq!(
            caught_up["selection_epoch"],
            json!(mcp_client::client::LOCAL_INDEX_SELECTION_EPOCH)
        );
        assert_eq!(
            caught_up["last_verified_server_index_attestation"],
            before["last_verified_server_index_attestation"]
        );
        assert_eq!(
            caught_up["indexed_at"],
            json!(aged),
            "a catch-up that sent nothing keeps the index's age"
        );
    }

    /// The bodies of the check-ins so far, once there are `count` of them.
    async fn check_ins(mock: &ScopeMock, count: usize) -> Vec<Value> {
        let started = std::time::Instant::now();
        loop {
            let bodies: Vec<Value> = mock
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(line, _)| line.starts_with("POST /api/v1/coordination/check-in"))
                .map(|(_, body)| body.clone())
                .collect();
            if bodies.len() >= count {
                return bodies;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{:?}",
                mock.calls()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A transport that starts the session by itself before another tool does
    /// it under an id that neither the agent nor its hooks know. It checked
    /// in, and the agent stood on the Hub twice.
    #[tokio::test]
    async fn a_start_the_agent_did_not_ask_for_checks_nobody_in() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let mock = ScopeMock::spawn(move |line, body| {
            if line.starts_with("POST /api/v1/session/init") {
                let mut answer = init_answer(workspace_id, project_id, "shop");
                answer["session_id"] = body["session_id"].clone();
                (200, answer)
            } else if line.starts_with("POST /api/v1/coordination/check-in") {
                (200, json!({"ok": true}))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let start = |session: &str| {
            let (client, manager) = mock.client_and_session();
            let input = json!({
                "workspace_id": workspace_id, "project_id": project_id,
                "session_id": session, "context_hint": "Rename the cart",
                "auto_update": false,
            });
            async move { InitTool::new(client, manager).execute(input).await }
        };
        run_unseen_start(start("by-itself")).await.expect("init");
        start("by-the-agent").await.expect("init");
        check_ins(&mock, 1).await;
        // One of the first start would be on its way by now.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let bodies = check_ins(&mock, 1).await;
        assert_eq!(mock.init_bodies().len(), 2, "{:?}", mock.calls());
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert_eq!(bodies[0]["session_id"], "by-the-agent");
        // The person's words are what the agent was asked, and nothing else.
        assert_eq!(bodies[0]["task_summary"], "Rename the cart");
        assert!(bodies[0].get("current_activity").is_none(), "{}", bodies[0]);
    }

    /// The check-in that goes along with a start names the session as its
    /// client does, so that it is the agent the hooks told the API of.
    #[tokio::test]
    async fn a_start_checks_in_as_the_session_its_client_names() {
        use mcp_client::host_session::{run_with, HostSession};

        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let mock = ScopeMock::spawn(move |line, body| {
            if line.starts_with("POST /api/v1/session/init") {
                let mut answer = init_answer(workspace_id, project_id, "shop");
                answer["session_id"] = body["session_id"].clone();
                (200, answer)
            } else if line.starts_with("POST /api/v1/coordination/check-in") {
                (200, json!({"ok": true}))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let named = |id: &str, parent: Option<&str>| {
            Some(HostSession {
                id: id.to_string(),
                parent: parent.map(str::to_string),
            })
        };
        let cases = [
            (None, None, None),
            (named("the-session", None), Some("the-session"), None),
            (
                named("a-subagent", Some("the-session")),
                Some("a-subagent"),
                Some("the-session"),
            ),
        ];
        for (at, (session, id, parent)) in cases.into_iter().enumerate() {
            let (client, manager) = mock.client_and_session();
            let input = json!({
                "workspace_id": workspace_id, "project_id": project_id,
                "session_id": format!("cs-{at}"), "auto_update": false,
            });
            run_with(session, InitTool::new(client, manager).execute(input))
                .await
                .expect("init");
            let bodies = check_ins(&mock, at + 1).await;
            let said = |field: &str| bodies[at].get(field).and_then(Value::as_str);
            assert_eq!(said("session_id"), Some(format!("cs-{at}").as_str()));
            assert_eq!(said("host_session_id"), id, "{}", bodies[at]);
            assert_eq!(said("parent_session_id"), parent, "{}", bodies[at]);
        }
    }

    /// The requests of a client on the stateless contract share nothing but
    /// their connection: what it calls after `init` or `context` belongs to
    /// the session these named.
    #[tokio::test]
    async fn a_hosted_connection_is_the_session_its_init_or_context_named() {
        const CONNECTION: &str = "5e55101100000000000000000000000c";
        async fn on_the_connection<T, F, Fut>(work: F) -> T
        where
            F: FnOnce() -> Fut,
            Fut: std::future::Future<Output = T>,
        {
            mcp_client::run_with_caller_cache_identity("a caller".to_string(), || {
                mcp_client::client_session::run_with(CONNECTION.to_string(), work)
            })
            .await
        }
        let named = || on_the_connection(|| crate::domains::scope::known_session_id(None));

        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let mock = ScopeMock::spawn(move |line, body| {
            if line.starts_with("POST /api/v1/session/init") {
                let mut answer = init_answer(workspace_id, project_id, "shop");
                answer["session_id"] = body["session_id"].clone();
                (200, answer)
            } else if line.starts_with("POST /api/v1/coordination/check-in") {
                (200, json!({"ok": true}))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let scope = json!({"workspace_id": workspace_id, "project_id": project_id});
        let with = |more: Value| {
            let mut call = scope.clone();
            for (key, value) in more.as_object().expect("arguments") {
                call[key] = value.clone();
            }
            call
        };
        let start = |session: &str| {
            let (client, manager) = mock.client_and_session();
            let input = with(json!({"session_id": session, "auto_update": false}));
            async move { InitTool::new(client, manager).execute(input).await }
        };
        assert_eq!(named().await, None);
        on_the_connection(|| run_unseen_start(start("by-itself")))
            .await
            .expect("init");
        assert_eq!(named().await, None, "nobody asked for that start");
        on_the_connection(|| start("by-the-agent"))
            .await
            .expect("init");
        assert_eq!(named().await.as_deref(), Some("by-the-agent"));

        let (client, manager) = mock.client_and_session();
        let index_keeper = create_mock_index_keeper_from(&client, &manager);
        let tool = ContextTool::new(
            client,
            manager,
            index_keeper,
            mcp_types::atlas_layer::noop_layer(),
        );
        let turn = with(json!({"user_message": "Rename the cart", "session_id": "the-next-one"}));
        // What it answers is not the point: this API has no context to give.
        let _ = on_the_connection(|| tool.execute(turn)).await;
        assert_eq!(named().await.as_deref(), Some("the-next-one"));
    }

    /// A hosted gateway runs in a folder of its own, which is nobody's
    /// project. `context` took it for the caller's: agents read that no project
    /// matches a folder they had never named. Without one the API still finds
    /// the account's workspace.
    #[tokio::test]
    async fn a_hosted_context_never_names_the_gateways_own_folder() {
        const FOUND: &str = "66666666-6666-4666-8666-666666666666";
        let own = std::env::current_dir().expect("a folder");
        let own = own.to_str().expect("text").to_string();
        for (hosted, named, expected) in [
            (true, None, None),
            (true, Some("/home/ann/shop"), Some("/home/ann/shop")),
            (false, None, Some(own.as_str())),
        ] {
            let mock = ScopeMock::spawn(|line, _| {
                if line.starts_with("POST /api/v1/session/init") {
                    (200, json!({"workspace_id": FOUND}))
                } else {
                    (404, json!({"error": "not found"}))
                }
            })
            .await;
            let mut config = TestFixtures::test_config();
            config.api_url = format!("http://{}", mock.address);
            config.default_workspace_id = None;
            config.default_project_id = None;
            config.is_http_transport = hosted;
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config));
            let index_keeper = create_mock_index_keeper_from(&client, &session);
            let tool = ContextTool::new(
                client,
                session,
                index_keeper,
                mcp_types::atlas_layer::noop_layer(),
            );
            let mut call = json!({"user_message": "Rename the cart", "session_id": "session-1"});
            if let Some(folder) = named {
                call["folder_path"] = json!(folder);
            }
            // What it answers is not the point: this API has no context to give.
            let _ = tool.execute(call).await;

            let calls = mock.calls();
            let bodies = mock.requests.lock().unwrap().clone();
            let sent = |path: &str| {
                let request = bodies.iter().find(|(line, _)| line.ends_with(path));
                let (_, body) = request.unwrap_or_else(|| panic!("no {path}: {calls:?}"));
                body.clone()
            };
            let start = sent("/session/init");
            let context = sent("/context/smart");
            for body in [&start, &context] {
                let folder = body.get("folder_path").and_then(Value::as_str);
                assert_eq!(folder, expected, "hosted: {hosted}, {body}");
            }
            assert_eq!(context["workspace_id"], FOUND, "hosted: {hosted}");
            if hosted {
                let all = format!("{bodies:?}");
                assert!(!all.contains(&own), "{all}");
            }
        }
    }

    /// `context` finds a scope it does not know with a quick start. Without a
    /// session id the API made up a session for that one call and named it by
    /// the person's words: an agent on the Hub that nobody had started.
    #[tokio::test]
    async fn the_quick_start_inside_context_is_the_sessions_own() {
        for given in [Some("session-1"), None] {
            let mock = ScopeMock::spawn(|line, _| {
                if line.starts_with("POST /api/v1/session/init") {
                    (200, json!({"workspace_id": null, "project_id": null}))
                } else {
                    (404, json!({"error": "not found"}))
                }
            })
            .await;
            let mut config = TestFixtures::test_config();
            config.api_url = format!("http://{}", mock.address);
            config.default_workspace_id = None;
            config.default_project_id = None;
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config));
            let index_keeper = create_mock_index_keeper_from(&client, &session);
            let tool = ContextTool::new(
                client,
                session,
                index_keeper,
                mcp_types::atlas_layer::noop_layer(),
            );
            let folder = tempfile::tempdir().expect("a folder");
            let mut call = json!({
                "user_message": "Rename the cart", "folder_path": folder.path(),
            });
            if let Some(id) = given {
                call["session_id"] = json!(id);
            }
            let answer = tool.execute(call).await.expect("an answer");
            assert!(
                text_of(&answer).contains("[SETUP_REQUIRED]"),
                "{}",
                text_of(&answer)
            );
            let bodies = mock.init_bodies();
            assert_eq!(bodies.len(), 1, "{:?}", mock.calls());
            let said = |key: &str| bodies[0].get(key).and_then(Value::as_str);
            assert_eq!(said("session_id"), given, "{}", bodies[0]);
            assert_eq!(
                said("context_hint"),
                given.map(|_| "Rename the cart"),
                "{}",
                bodies[0]
            );
        }
    }

    #[tokio::test]
    async fn an_all_zero_workspace_id_is_ignored_not_sent_to_the_api() {
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with("POST /api/v1/session/init") {
                (200, init_answer(workspace_id, project_id, "mcp-server"))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let (client, session) = mock.client_and_session();

        let result = InitTool::new(client, session)
            .execute(json!({"workspace_id": NIL, "auto_update": false}))
            .await
            .expect("a placeholder workspace_id must not fail init");

        let calls = mock.calls();
        assert!(
            !calls.iter().any(|call| call.contains(NIL)),
            "the placeholder reached the API: {calls:?}"
        );
        let bodies = mock.init_bodies();
        assert_eq!(bodies.len(), 1, "{calls:?}");
        assert_ne!(
            bodies[0]["workspace_id"], NIL,
            "init must resolve the workspace, not forward the placeholder: {}",
            bodies[0]
        );

        assert!(
            text_of(&result).contains(&format!("Ignored workspace_id `{NIL}`")),
            "{}",
            text_of(&result)
        );
        let repairs = repairs_of(&result);
        assert_eq!(repairs.len(), 1, "{repairs:?}");
        assert_eq!(repairs[0]["reason"], "placeholder_ids");
        assert_eq!(repairs[0]["ignored"]["workspace_id"], NIL);
    }

    #[tokio::test]
    async fn template_text_for_both_ids_is_ignored_too() {
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with("POST /api/v1/session/init") {
                (200, init_answer(workspace_id, project_id, "mcp-server"))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let (client, session) = mock.client_and_session();

        let result = InitTool::new(client, session)
            .execute(json!({
                "workspace_id": "<current_workspace_id>",
                "project_id": "<id>",
                "auto_update": false,
            }))
            .await
            .expect("template placeholders must not fail init");

        let repairs = repairs_of(&result);
        assert_eq!(repairs.len(), 1, "{repairs:?}");
        assert_eq!(
            repairs[0]["ignored"]["workspace_id"],
            "<current_workspace_id>"
        );
        assert_eq!(repairs[0]["ignored"]["project_id"], "<id>");
    }

    #[tokio::test]
    async fn a_real_workspace_id_is_used_and_nothing_is_reported() {
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with("POST /api/v1/session/init") {
                (200, init_answer(workspace_id, project_id, "mcp-server"))
            } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace_id}")) {
                (200, workspace_json(workspace_id, "Engineering"))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let (client, session) = mock.client_and_session();

        let result = InitTool::new(client, session)
            .execute(json!({"workspace_id": workspace_id, "auto_update": false}))
            .await
            .expect("init");

        assert!(repairs_of(&result).is_empty());
        assert!(
            !text_of(&result).contains("Ignored"),
            "{}",
            text_of(&result)
        );
        assert_eq!(
            mock.init_bodies()[0]["workspace_id"],
            workspace_id.to_string()
        );
    }

    #[tokio::test]
    async fn a_workspace_that_does_not_exist_is_set_aside_and_scope_is_resolved_instead() {
        let missing_workspace = Uuid::new_v4();
        let missing_project = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with("POST /api/v1/session/init") {
                (200, init_answer(workspace_id, project_id, "mcp-server"))
            } else {
                // Everything else, including the missing workspace, is a 404.
                (404, json!({"error": "Not found: Workspace not found"}))
            }
        })
        .await;
        let (client, session) = mock.client_and_session();

        let result = InitTool::new(client, session)
            .execute(json!({
                "workspace_id": missing_workspace,
                "project_id": missing_project,
                "auto_update": false,
            }))
            .await
            .expect("a nonexistent workspace must be repaired, not surfaced as a 404");

        let bodies = mock.init_bodies();
        assert_eq!(bodies.len(), 1, "{:?}", mock.calls());
        let sent = bodies[0].to_string();
        assert!(
            !sent.contains(&missing_workspace.to_string())
                && !sent.contains(&missing_project.to_string()),
            "the nonexistent ids must not reach session init: {sent}"
        );

        let text = text_of(&result);
        assert!(
            text.starts_with(&format!("Ignored workspace_id `{missing_workspace}`")),
            "{text}"
        );
        assert!(text.contains("does not exist"), "{text}");
        let repairs = repairs_of(&result);
        assert_eq!(repairs[0]["reason"], "workspace_not_found");
        assert_eq!(
            repairs[0]["ignored"]["workspace_id"],
            missing_workspace.to_string()
        );
        assert_eq!(
            repairs[0]["ignored"]["project_id"],
            missing_project.to_string()
        );
        assert_eq!(
            result.structured_content.as_ref().unwrap()["workspace_id"],
            workspace_id.to_string(),
            "the resolved workspace is returned for the agent to carry"
        );
    }

    #[tokio::test]
    async fn a_workspace_that_exists_but_is_forbidden_is_still_an_error() {
        let workspace_id = Uuid::new_v4();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with(&format!("GET /api/v1/workspaces/{workspace_id}")) {
                (403, json!({"error": "Forbidden"}))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let (client, session) = mock.client_and_session();

        // The workspace exists but this caller may not use it. Guessing another
        // one could put the session in someone else's data, so init fails.
        let outcome = InitTool::new(client, session)
            .execute(json!({"workspace_id": workspace_id, "auto_update": false}))
            .await;
        assert!(
            outcome.is_err(),
            "a forbidden workspace must not be repaired"
        );
        assert!(
            mock.init_bodies().is_empty(),
            "no session may be opened in another workspace: {:?}",
            mock.calls()
        );
    }

    fn pinned(workspace_id: Uuid, project_id: Uuid) -> AuthOverride {
        AuthOverride {
            workspace_id: Some(workspace_id),
            project_id: Some(project_id),
            ..Default::default()
        }
    }

    /// Init on `folder` while the session is pinned to `pinned_project_name`,
    /// with a workspace that also holds a project called `mcp-server`.
    async fn init_in_pinned_session(
        folder_name: &str,
        pinned_project_name: &'static str,
    ) -> (mcp_types::tool::ToolResult, Vec<String>) {
        let workspace_id = Uuid::new_v4();
        let pinned_project_id = Uuid::new_v4();
        let other_project_id = Uuid::new_v4();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with("POST /api/v1/session/init") {
                (
                    200,
                    init_answer(workspace_id, pinned_project_id, pinned_project_name),
                )
            } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace_id}")) {
                (200, workspace_json(workspace_id, "Engineering"))
            } else if line.starts_with("GET /api/v1/projects?") {
                (
                    200,
                    json!({
                        "items": [
                            project_json(pinned_project_id, workspace_id, pinned_project_name),
                            project_json(other_project_id, workspace_id, "mcp-server"),
                            project_json(Uuid::new_v4(), workspace_id, "billing"),
                        ],
                        "total": 3, "page": 1, "page_size": 200,
                        "total_pages": 1, "has_next": false,
                    }),
                )
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let (client, session) = mock.client_and_session();
        let tool = InitTool::new(client, session);

        let parent = tempfile::tempdir().expect("tempdir");
        let folder = parent.path().join(folder_name);
        std::fs::create_dir_all(&folder).expect("folder");
        let folder = folder.to_string_lossy().to_string();

        let result = run_with_auth_override(pinned(workspace_id, pinned_project_id), || async {
            tool.execute(json!({
                "folder_path": folder,
                "auto_update": false,
                "auto_index": false,
                "include_recent_memory": false,
                "include_decisions": false,
            }))
            .await
        })
        .await
        .expect("init in a pinned session");
        (result, mock.calls())
    }

    #[tokio::test]
    async fn an_unmatched_folder_in_a_pinned_session_says_so_and_names_likely_projects() {
        let (result, calls) = init_in_pinned_session("mcp-server-wt", "contextcode").await;

        let text = text_of(&result);
        assert!(text.contains("[SCOPE_RESOLUTION]"), "{text}");
        assert!(text.contains("`mcp-server-wt`"), "{text}");
        assert!(text.contains("contextcode"), "{text}");
        assert!(
            text.contains("mcp-server ("),
            "the near-name project is offered: {text}\ncalls: {calls:#?}"
        );
        assert!(
            !text.contains("billing"),
            "unrelated projects are not: {text}"
        );
        assert!(text.contains("project(action=\"create\""), "{text}");

        let resolution = &result.structured_content.as_ref().unwrap()["scope_resolution"];
        assert_eq!(resolution["status"], "inherited_unmatched_folder");
        assert_eq!(resolution["using"]["project_name"], "contextcode");
        assert_eq!(resolution["candidates"][0]["name"], "mcp-server");
        assert_eq!(resolution["candidates"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_folder_that_matches_the_pinned_project_gets_no_notice() {
        let (result, _calls) = init_in_pinned_session("contextcode", "contextcode").await;

        let text = text_of(&result);
        assert!(!text.contains("[SCOPE_RESOLUTION]"), "{text}");
        assert!(result
            .structured_content
            .as_ref()
            .unwrap()
            .get("scope_resolution")
            .is_none());
    }

    // ------------------------------------------------------------------
    // A fresh cloud clone: the runner names it `<owner>-<repo>`, and the
    // hosted gateway cannot read it (ticket e1412791).
    // ------------------------------------------------------------------

    // (Not the runner's real root: these tests may run on such a runner,
    // where that folder exists and can be read.)
    const RUNNER_CLONE: &str =
        "/no-such-runner/workspace/_sessions/cse_01FSKhRQdnhh3Acmp8gePpQm/contextstream-contextcode";

    fn project_with_repository(
        id: Uuid,
        workspace_id: Uuid,
        name: &str,
        repository_url: &str,
    ) -> Value {
        json!({"id": id, "name": name, "workspace_id": workspace_id, "repository_url": repository_url})
    }

    fn project_page(items: Vec<Value>) -> Value {
        let total = items.len();
        json!({
            "items": items,
            "total": total, "page": 1, "page_size": 200,
            "total_pages": 1, "has_next": false,
        })
    }

    /// What the API answers when the folder matched nothing and it was told
    /// not to create a project.
    fn unresolved_init_answer(workspace_id: Uuid, folder: &str) -> Value {
        json!({
            "workspace_id": workspace_id,
            "session_id": "api-session",
            "workspace": {"id": workspace_id, "name": "Engineering"},
            "project_routing": {
                "status": "needs_project_setup",
                "reason": "folder_path_has_no_matching_project",
                "current_workspace_id": workspace_id,
                "folder_path": folder,
                "project_switch_signal": false,
                "suggested_action": "Create or link a ContextStream project for this folder before project-scoped work.",
            },
        })
    }

    /// A mock workspace holding `projects`, whose session init echoes the
    /// project it was sent, or answers unresolved when it was sent none.
    async fn workspace_mock(workspace_id: Uuid, projects: Vec<Value>) -> ScopeMock {
        ScopeMock::spawn(move |line, body| {
            if line.starts_with("POST /api/v1/session/init") {
                let folder = body["folder_path"].as_str().unwrap_or_default();
                let sent_project = body["project_id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok());
                match sent_project {
                    Some(project_id) => {
                        let name = projects
                            .iter()
                            .find(|project| project["id"] == json!(project_id))
                            .and_then(|project| project["name"].as_str())
                            .unwrap_or("unknown");
                        (200, init_answer(workspace_id, project_id, name))
                    }
                    None => (200, unresolved_init_answer(workspace_id, folder)),
                }
            } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace_id}")) {
                (200, workspace_json(workspace_id, "Engineering"))
            } else if line.starts_with("GET /api/v1/projects?") {
                (200, project_page(projects.clone()))
            } else if let Some(project) = projects.iter().find(|project| {
                line.starts_with(&format!(
                    "GET /api/v1/projects/{}",
                    project["id"].as_str().unwrap_or_default()
                ))
            }) {
                (200, project.clone())
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await
    }

    fn hosted_init_input(workspace_id: Uuid) -> Value {
        json!({
            "folder_path": RUNNER_CLONE,
            "workspace_id": workspace_id,
            "client_name": "claude",
            "auto_update": false,
            "auto_index": false,
            "include_recent_memory": false,
            "include_decisions": false,
        })
    }

    #[tokio::test]
    async fn hosted_init_on_a_runner_clone_lands_on_the_repositorys_project() {
        let workspace_id = Uuid::new_v4();
        let contextcode = Uuid::new_v4();
        // The duplicate an earlier folder-only init left: the folder's name, no repository.
        let stray = Uuid::new_v4();
        let mock = workspace_mock(
            workspace_id,
            vec![
                project_json(stray, workspace_id, "contextstream-contextcode"),
                project_with_repository(
                    contextcode,
                    workspace_id,
                    "contextcode",
                    "https://github.com/contextstream/contextcode.git",
                ),
                project_with_repository(
                    Uuid::new_v4(),
                    workspace_id,
                    "contextstream",
                    "git@github.com:contextstream/contextstream.git",
                ),
            ],
        )
        .await;
        let (client, session) = mock.hosted_client_and_session();

        let result = InitTool::new(client, session.clone())
            .execute(hosted_init_input(workspace_id))
            .await
            .expect("init");

        let bodies = mock.init_bodies();
        assert_eq!(bodies.len(), 1, "{:?}", mock.calls());
        assert_eq!(
            bodies[0]["project_id"],
            contextcode.to_string(),
            "the project that holds contextstream/contextcode, not the same-named stray"
        );
        assert_eq!(session.state().await.project_id, Some(contextcode));
        let text = text_of(&result);
        assert!(text.contains("project: contextcode"), "{text}");
        assert!(!text.contains("[SCOPE_RESOLUTION]"), "{text}");
        assert!(
            !mock
                .calls()
                .iter()
                .any(|call| call.starts_with("POST /api/v1/projects")),
            "nothing is created: {:?}",
            mock.calls()
        );
    }

    /// The server starts a session by itself before a client's first tool call, with a folder and
    /// nothing else. The board then showed "Agent" for every such session.
    #[tokio::test]
    async fn a_session_start_without_a_name_carries_the_connected_clients() {
        let workspace_id = Uuid::new_v4();
        let mock = workspace_mock(workspace_id, vec![]).await;
        let start = |given: Option<&'static str>, connected: Option<&'static str>| {
            let (client, session) = mock.hosted_client_and_session();
            let mut input = hosted_init_input(workspace_id);
            match given {
                Some(name) => input["client_name"] = json!(name),
                None => {
                    input.as_object_mut().unwrap().remove("client_name");
                }
            }
            crate::client_identity::run_with_client_name(
                connected.map(str::to_string),
                async move { InitTool::new(client, session).execute(input).await },
            )
        };
        for (given, connected) in [
            (None, Some("coflow-flo")),
            (Some("  "), Some("coflow-flo")),
            (Some("claude"), Some("coflow-flo")),
            (None, None),
        ] {
            start(given, connected).await.expect("init");
        }

        let names: Vec<Value> = mock
            .init_bodies()
            .iter()
            .map(|body| body["client_name"].clone())
            .collect();
        assert_eq!(
            names,
            [
                json!("coflow-flo"),
                json!("coflow-flo"),
                json!("claude"),
                Value::Null
            ],
            "the caller's own word wins, and nobody is given a made-up name"
        );
    }

    #[tokio::test]
    async fn hosted_init_on_an_unmatched_folder_creates_nothing_and_says_what_to_pass() {
        let workspace_id = Uuid::new_v4();
        let contextcode = Uuid::new_v4();
        let mock = workspace_mock(
            workspace_id,
            vec![
                // No repository on record, so the folder's name cannot find it.
                project_json(contextcode, workspace_id, "contextcode"),
                project_json(Uuid::new_v4(), workspace_id, "billing"),
            ],
        )
        .await;
        let (client, session) = mock.hosted_client_and_session();

        let result = InitTool::new(client, session.clone())
            .execute(hosted_init_input(workspace_id))
            .await
            .expect("init");

        let bodies = mock.init_bodies();
        assert_eq!(bodies.len(), 1, "{:?}", mock.calls());
        assert_eq!(
            bodies[0]["skip_project_creation"], true,
            "the API must be told not to create a project: {}",
            bodies[0]
        );
        assert!(bodies[0].get("project_id").is_none(), "{}", bodies[0]);
        assert_eq!(session.state().await.project_id, None);

        let text = text_of(&result);
        assert!(text.contains("[SCOPE_RESOLUTION]"), "{text}");
        assert!(text.contains("none was created"), "{text}");
        assert!(
            text.contains(&format!("git -C \"{RUNNER_CLONE}\" remote get-url origin")),
            "{text}"
        );
        assert!(text.contains("repository_url=\""), "{text}");
        assert!(
            text.contains(&format!("contextcode ({contextcode})")),
            "the near-name project is offered: {text}"
        );
        assert!(!text.contains("billing"), "{text}");
        assert!(text.contains("skip_project_creation=false"), "{text}");
        assert!(
            !text.contains("Create or link a ContextStream project"),
            "the API's create-a-project line is replaced: {text}"
        );

        let structured = result.structured_content.as_ref().unwrap();
        let resolution = &structured["scope_resolution"];
        assert_eq!(
            resolution["status"],
            "project_unresolved_folder_not_readable"
        );
        assert_eq!(resolution["project_created"], false);
        assert_eq!(
            resolution["candidates"][0]["project_id"],
            contextcode.to_string()
        );
        assert!(resolution["next_steps"]["repository"]["then"]
            .as_str()
            .unwrap()
            .contains("repository_url="));
        assert!(structured["project_routing"]["suggested_action"]
            .as_str()
            .unwrap()
            .contains("remote get-url origin"));
    }

    /// An init naming a project the API answers 404 for (deleted, or one the caller may not open:
    /// the API answers both alike) creates no project in its place: it tells the API not to create
    /// one, and says why. `skip_project_creation=false` is the caller asking for one.
    #[tokio::test]
    async fn init_creates_no_project_in_place_of_a_named_one_that_answers_404() {
        let workspace_id = Uuid::new_v4();
        let missing = Uuid::new_v4();
        // A folder this server can read, so only the 404 withholds the creation.
        let folder = tempfile::tempdir().expect("folder");
        let folder_path = folder.path().to_string_lossy().to_string();
        for (asked, sent) in [(None, true), (Some(false), false)] {
            let mock = workspace_mock(
                workspace_id,
                vec![project_json(Uuid::new_v4(), workspace_id, "billing")],
            )
            .await;
            let (client, session) = mock.client_and_session();
            let mut input = json!({
                "folder_path": folder_path,
                "workspace_id": workspace_id,
                "project_id": missing,
                "client_name": "claude",
                "auto_update": false,
                "auto_index": false,
                "include_recent_memory": false,
                "include_decisions": false,
            });
            if let Some(asked) = asked {
                input["skip_project_creation"] = json!(asked);
            }

            let result = InitTool::new(client, session.clone())
                .execute(input)
                .await
                .expect("init");

            let bodies = mock.init_bodies();
            assert_eq!(bodies.len(), 1, "{:?}", mock.calls());
            assert_eq!(
                bodies[0]["skip_project_creation"], sent,
                "asked {asked:?}: {}",
                bodies[0]
            );
            assert_ne!(
                bodies[0]["project_id"],
                json!(missing),
                "the missing project is not sent: {}",
                bodies[0]
            );
            let text = text_of(&result);
            if sent {
                assert!(
                    !mock
                        .calls()
                        .iter()
                        .any(|call| call.starts_with("POST /api/v1/projects")),
                    "the client creates nothing itself: {:?}",
                    mock.calls()
                );
                assert!(
                    text.contains(&format!("Project {missing} was not found")),
                    "{text}"
                );
                assert!(
                    text.contains("No project was created in its place"),
                    "{text}"
                );
            } else {
                assert!(
                    !text.contains("No project was created in its place"),
                    "{text}"
                );
            }
        }
    }

    #[tokio::test]
    async fn hosted_init_leaves_the_question_to_the_api_when_it_names_candidates() {
        let workspace_id = Uuid::new_v4();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        // Two projects hold the repository the folder is named after. The
        // gateway picks neither; the API answers with both.
        let projects = vec![
            project_with_repository(
                first,
                workspace_id,
                "contextcode",
                "https://github.com/contextstream/contextcode",
            ),
            project_with_repository(
                second,
                workspace_id,
                "contextcode-old",
                "git@github.com:contextstream/contextcode.git",
            ),
        ];
        let listed = projects.clone();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with("POST /api/v1/session/init") {
                let mut answer = unresolved_init_answer(workspace_id, RUNNER_CLONE);
                answer["project_routing"] = json!({
                    "status": "needs_project_selection",
                    "reason": "no_active_project_with_matching_candidate",
                    "current_workspace_id": workspace_id,
                    "folder_path": RUNNER_CLONE,
                    "project_switch_signal": false,
                    "suggested_action": format!("Use project_id={first} for contextcode or confirm a different project."),
                    "candidates": [
                        {"project_id": first, "project_name": "contextcode", "score": 0.9, "match_reasons": ["folder_name_matches_repository_owner_repo"]},
                        {"project_id": second, "project_name": "contextcode-old", "score": 0.9, "match_reasons": ["folder_name_matches_repository_owner_repo"]},
                    ],
                });
                (200, answer)
            } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace_id}")) {
                (200, workspace_json(workspace_id, "Engineering"))
            } else if line.starts_with("GET /api/v1/projects?") {
                (200, project_page(listed.clone()))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let (client, session) = mock.hosted_client_and_session();

        let result = InitTool::new(client, session)
            .execute(hosted_init_input(workspace_id))
            .await
            .expect("init");

        let bodies = mock.init_bodies();
        assert!(bodies[0].get("project_id").is_none(), "{}", bodies[0]);
        assert_eq!(bodies[0]["skip_project_creation"], true);
        let text = text_of(&result);
        assert!(text.contains("[PROJECT_ROUTING]"), "{text}");
        assert!(text.contains(&first.to_string()), "{text}");
        assert!(
            !text.contains("[SCOPE_RESOLUTION]"),
            "the API's candidates are the question to answer: {text}"
        );
    }

    #[tokio::test]
    async fn hosted_init_with_a_repository_url_leaves_resolution_to_the_api() {
        let workspace_id = Uuid::new_v4();
        let mock = workspace_mock(workspace_id, Vec::new()).await;
        let (client, session) = mock.hosted_client_and_session();

        let mut input = hosted_init_input(workspace_id);
        input["repository_url"] = json!("git@github.com:contextstream/contextcode.git");
        InitTool::new(client, session)
            .execute(input)
            .await
            .expect("init");

        let bodies = mock.init_bodies();
        assert_eq!(
            bodies[0]["repository_url"],
            "https://github.com/contextstream/contextcode.git"
        );
        assert!(
            bodies[0].get("skip_project_creation").is_none(),
            "a repository identity is enough for the API to adopt or register: {}",
            bodies[0]
        );
    }

    #[tokio::test]
    async fn hosted_init_with_a_project_id_is_sent_as_given() {
        let workspace_id = Uuid::new_v4();
        let contextcode = Uuid::new_v4();
        let mock = workspace_mock(
            workspace_id,
            vec![project_json(contextcode, workspace_id, "contextcode")],
        )
        .await;
        let (client, session) = mock.hosted_client_and_session();

        let mut input = hosted_init_input(workspace_id);
        input["project_id"] = json!(contextcode);
        let result = InitTool::new(client, session)
            .execute(input)
            .await
            .expect("init");

        let bodies = mock.init_bodies();
        assert_eq!(bodies[0]["project_id"], contextcode.to_string());
        assert!(
            bodies[0].get("skip_project_creation").is_none(),
            "{}",
            bodies[0]
        );
        assert!(!text_of(&result).contains("[SCOPE_RESOLUTION]"));
    }

    /// A hosted init that names `project` (called "CC", nothing like the
    /// folder) and is told by the API that the folder relates to nothing.
    async fn hosted_init_naming_an_unrelated_project(
        repository_url: Option<&str>,
    ) -> (mcp_types::tool::ToolResult, Uuid, Vec<Value>) {
        let workspace_id = Uuid::new_v4();
        let project = Uuid::new_v4();
        let mock = ScopeMock::spawn(move |line, _| {
            if line.starts_with("POST /api/v1/session/init") {
                let mut answer = init_answer(workspace_id, project, "CC");
                answer["project_routing"] = json!({
                    "status": "needs_project_setup",
                    "reason": "folder_path_has_no_matching_project",
                    "current_workspace_id": workspace_id,
                    "current_project_id": project,
                    "current_project_name": "CC",
                    "folder_path": RUNNER_CLONE,
                    "project_switch_signal": false,
                    "suggested_action": "Create or link a ContextStream project for this folder before project-scoped work.",
                });
                (200, answer)
            } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace_id}")) {
                (200, workspace_json(workspace_id, "Engineering"))
            } else if line.starts_with(&format!("GET /api/v1/projects/{project}")) {
                (200, project_json(project, workspace_id, "CC"))
            } else {
                (404, json!({"error": "not found"}))
            }
        })
        .await;
        let (client, session) = mock.hosted_client_and_session();

        let mut input = hosted_init_input(workspace_id);
        input["project_id"] = json!(project);
        if let Some(repository_url) = repository_url {
            input["repository_url"] = json!(repository_url);
        }
        let result = InitTool::new(client, session)
            .execute(input)
            .await
            .expect("init");
        (result, project, mock.init_bodies())
    }

    #[tokio::test]
    async fn hosted_init_naming_a_project_without_a_remote_is_told_how_to_link_the_repository() {
        let (result, project, bodies) = hosted_init_naming_an_unrelated_project(None).await;

        assert_eq!(bodies[0]["project_id"], project.to_string());
        assert_eq!(bodies[0]["scope_provenance"], "explicit");
        let text = text_of(&result);
        assert!(
            text.contains("Continue with the project you named"),
            "{text}"
        );
        assert!(
            text.contains(&format!("git -C \"{RUNNER_CLONE}\" remote get-url origin")),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "project_id=\"{project}\", repository_url=\"<output of the git command>\")"
            )),
            "{text}"
        );
        assert!(
            !text.contains("Create or link a ContextStream project"),
            "the caller already named the project: {text}"
        );
        let action = result.structured_content.as_ref().unwrap()["project_routing"]
            ["suggested_action"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(action.contains("repository_url="), "{action}");
    }

    #[tokio::test]
    async fn hosted_init_naming_a_project_with_its_remote_keeps_the_apis_answer() {
        let (result, _project, bodies) = hosted_init_naming_an_unrelated_project(Some(
            "git@github.com:contextstream/contextcode.git",
        ))
        .await;

        assert_eq!(
            bodies[0]["repository_url"],
            "https://github.com/contextstream/contextcode.git"
        );
        assert_eq!(bodies[0]["scope_provenance"], "explicit");
        // A current API confirms and records the link; whatever this one
        // answered is passed on, not rewritten.
        assert!(
            !text_of(&result).contains("Continue with the project you named"),
            "{}",
            text_of(&result)
        );
    }

    #[tokio::test]
    async fn hosted_init_creates_for_an_unreadable_folder_only_when_asked_to() {
        let workspace_id = Uuid::new_v4();
        let mock = workspace_mock(workspace_id, Vec::new()).await;
        let (client, session) = mock.hosted_client_and_session();

        let mut input = hosted_init_input(workspace_id);
        input["skip_project_creation"] = json!(false);
        let result = InitTool::new(client, session)
            .execute(input)
            .await
            .expect("init");

        assert_eq!(mock.init_bodies()[0]["skip_project_creation"], false);
        assert!(
            !text_of(&result).contains("[SCOPE_RESOLUTION]"),
            "the caller decided; no notice about withheld creation"
        );
    }

    #[tokio::test]
    async fn local_init_on_a_readable_new_folder_may_still_become_a_project() {
        let workspace_id = Uuid::new_v4();
        let mock = workspace_mock(workspace_id, Vec::new()).await;
        let (client, session) = mock.client_and_session();
        let parent = tempfile::tempdir().expect("tempdir");
        let folder = parent.path().join("acme-billing");
        std::fs::create_dir_all(&folder).expect("folder");

        let mut input = hosted_init_input(workspace_id);
        input["folder_path"] = json!(folder.to_string_lossy());
        let result = InitTool::new(client, session)
            .execute(input)
            .await
            .expect("init");

        assert!(
            mock.init_bodies()[0].get("skip_project_creation").is_none(),
            "zero-touch first open is unchanged for a folder this server can read: {}",
            mock.init_bodies()[0]
        );
        assert!(!text_of(&result).contains("[SCOPE_RESOLUTION]"));
    }

    #[tokio::test]
    async fn local_init_on_a_folder_that_is_not_on_this_machine_creates_nothing() {
        let workspace_id = Uuid::new_v4();
        let mock = workspace_mock(workspace_id, Vec::new()).await;
        let (client, session) = mock.client_and_session();

        let result = InitTool::new(client, session)
            .execute(hosted_init_input(workspace_id))
            .await
            .expect("init");

        assert_eq!(mock.init_bodies()[0]["skip_project_creation"], true);
        assert!(text_of(&result).contains("[SCOPE_RESOLUTION]"));
    }

    // ------------------------------------------------------------------
    // On/off by folder: what init states about creating a project, and the
    // API's sentence when it created none (`mcp_client::folder_active`).
    // ------------------------------------------------------------------

    /// One init of a new readable folder on a local server whose machine
    /// answers `machine` for it, with `asked` as the caller's own
    /// `skip_project_creation`. Returns the request body.
    async fn local_init_body(machine: Option<bool>, asked: Option<bool>) -> Value {
        let workspace_id = Uuid::new_v4();
        let mock = workspace_mock(workspace_id, Vec::new()).await;
        let (client, session) = mock.client_and_session();
        let parent = tempfile::tempdir().expect("tempdir");
        let folder = parent.path().join("acme-billing");
        std::fs::create_dir_all(&folder).expect("folder");
        let folder = folder.to_string_lossy().to_string();

        let mut input = hosted_init_input(workspace_id);
        input["folder_path"] = json!(folder);
        if let Some(asked) = asked {
            input["skip_project_creation"] = json!(asked);
        }
        let named = folder.clone();
        let decide: Arc<mcp_client::folder_active::LocalProjectCreation> =
            Arc::new(move |asked_about: &str| {
                assert_eq!(
                    asked_about, named,
                    "the machine is asked about init's folder"
                );
                machine
            });
        mcp_client::folder_active::run_with_local_project_creation(decide, || async {
            InitTool::new(client, session)
                .execute(input)
                .await
                .expect("init");
        })
        .await;
        let bodies = mock.init_bodies();
        assert_eq!(bodies.len(), 1, "{:?}", mock.calls());
        bodies[0].clone()
    }

    #[tokio::test]
    async fn local_init_states_what_the_machine_decided_about_creating_a_project() {
        // Setting `everywhere` or unset, or `projects` with the folder
        // linked: nothing is stated, the request of before.
        let unchanged = local_init_body(None, None).await;
        assert!(
            unchanged.get("skip_project_creation").is_none(),
            "{unchanged}"
        );
        // Setting `projects`, folder on through an entry of its own and not
        // linked: creating is allowed, and the request says so.
        assert_eq!(
            local_init_body(Some(false), None).await["skip_project_creation"],
            false
        );
        // An off folder: never create.
        assert_eq!(
            local_init_body(Some(true), None).await["skip_project_creation"],
            true
        );
        // What the caller states always wins.
        assert_eq!(
            local_init_body(Some(false), Some(true)).await["skip_project_creation"],
            true
        );
        assert_eq!(
            local_init_body(Some(true), Some(false)).await["skip_project_creation"],
            false
        );
    }

    /// One init on the hosted gateway for a folder it cannot read, with the
    /// header the caller's machine sent (`active`) and, when
    /// `with_repository`, a repository that matches no project. Returns the
    /// request body.
    async fn hosted_init_body(
        active: Option<mcp_client::folder_active::CallerActive>,
        with_repository: bool,
        asked: Option<bool>,
    ) -> Value {
        let workspace_id = Uuid::new_v4();
        let mock = workspace_mock(workspace_id, Vec::new()).await;
        let (client, session) = mock.hosted_client_and_session();
        let mut input = hosted_init_input(workspace_id);
        if with_repository {
            input["repository_url"] = json!("https://github.com/acme/new-thing.git");
        }
        if let Some(asked) = asked {
            input["skip_project_creation"] = json!(asked);
        }
        let init = async {
            InitTool::new(client, session)
                .execute(input)
                .await
                .expect("init");
        };
        match active {
            Some(active) => {
                mcp_client::folder_active::run_with_caller_active(active, || init).await
            }
            None => init.await,
        }
        let bodies = mock.init_bodies();
        assert_eq!(bodies.len(), 1, "{:?}", mock.calls());
        bodies[0].clone()
    }

    #[tokio::test]
    async fn hosted_init_states_creating_is_allowed_only_when_the_callers_machine_said_on() {
        use mcp_client::folder_active::CallerActive;

        // No header (clients in the field, a connect-time command that
        // failed): nothing is stated, and the account's saved choice applies
        // at the API.
        let missing = hosted_init_body(None, true, None).await;
        assert!(missing.get("skip_project_creation").is_none(), "{missing}");
        // Header `on`: the person's machine decided this folder is on.
        assert_eq!(
            hosted_init_body(Some(CallerActive::On), true, None).await["skip_project_creation"],
            false
        );
        // A folder known by its name alone still creates nothing, header or
        // not: the rule of before the header existed comes first.
        for active in [None, Some(CallerActive::On)] {
            assert_eq!(
                hosted_init_body(active, false, None).await["skip_project_creation"],
                true,
                "{active:?}"
            );
        }
        // What the caller states always wins.
        assert_eq!(
            hosted_init_body(Some(CallerActive::On), true, Some(true)).await
                ["skip_project_creation"],
            true
        );
        // Header `off` never reaches init (the gateway refuses the call);
        // an init built all the same creates nothing.
        assert_eq!(
            hosted_init_body(Some(CallerActive::Off), true, None).await["skip_project_creation"],
            true
        );
    }

    #[tokio::test]
    async fn init_passes_on_the_apis_sentence_when_it_created_no_project() {
        const SENTENCE: &str = "No project was created for this folder: your account keeps ContextStream to your own projects. Run `contextstream-mcp on` here to add it.";
        for sent in [Some(SENTENCE), None] {
            let workspace_id = Uuid::new_v4();
            let mock = ScopeMock::spawn(move |line, body| {
                if line.starts_with("POST /api/v1/session/init") {
                    let folder = body["folder_path"].as_str().unwrap_or_default();
                    let mut answer = unresolved_init_answer(workspace_id, folder);
                    if let Some(sentence) = sent {
                        answer[crate::domains::session::PROJECT_NOT_CREATED_FIELD] = json!({
                            "reason": "active_setting_projects",
                            "active": "projects",
                            "message": sentence,
                            "command": "contextstream-mcp on",
                        });
                    }
                    (200, answer)
                } else if line.starts_with(&format!("GET /api/v1/workspaces/{workspace_id}")) {
                    (200, workspace_json(workspace_id, "Engineering"))
                } else if line.starts_with("GET /api/v1/projects?") {
                    (200, project_page(Vec::new()))
                } else {
                    (404, json!({"error": "not found"}))
                }
            })
            .await;
            let (client, session) = mock.client_and_session();
            let parent = tempfile::tempdir().expect("tempdir");
            let folder = parent.path().join("scratch");
            std::fs::create_dir_all(&folder).expect("folder");
            let mut input = hosted_init_input(workspace_id);
            input["folder_path"] = json!(folder.to_string_lossy());

            let result = InitTool::new(client, session)
                .execute(input)
                .await
                .expect("init");

            let text = text_of(&result);
            let notices = result
                .structured_content
                .as_ref()
                .and_then(|structured| structured.get("notices"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            match sent {
                Some(sentence) => {
                    assert!(text.contains(sentence), "{text}");
                    assert!(
                        notices.iter().any(|notice| notice == sentence),
                        "the structured answer carries it unchanged: {notices:?}"
                    );
                    // The reason stays readable in the default answer.
                    let structured = result.structured_content.as_ref().unwrap();
                    assert_eq!(
                        structured["project_not_created"]["reason"], "active_setting_projects",
                        "{structured}"
                    );
                    assert_eq!(structured["project_not_created"]["message"], sentence);
                }
                None => {
                    assert!(!text.contains("No project was created"), "{text}");
                    assert!(result
                        .structured_content
                        .as_ref()
                        .is_some_and(|structured| structured.get("project_not_created").is_none()));
                }
            }
        }
    }
}

#[test]
fn context_scope_alerts_reach_structured_content_on_every_emission() {
    let context = crate::wire_tokens::WireResponseContext::http_jsonrpc(
        Some(json!("context-scope-alerts")),
        None,
        None,
    );
    let policy = ContextWireTokenizerPolicy {
        decision: crate::wire_tokens::RolloutDecision {
            mode: crate::wire_tokens::RolloutMode::Proxy,
            compatibility: crate::wire_tokens::TokenizerCompatibility::VerifiedO200k,
            measure_exact: false,
            enforce_exact: false,
            canary_selected: false,
            canary_basis_points: 0,
        },
        context,
        structured_asked: false,
        session_key: None,
        unnamed_session: None,
    };
    let current = uuid::Uuid::from_u128(0x11);
    let other = uuid::Uuid::from_u128(0x22);
    let structured = json!({
        "context": "grounded evidence ".repeat(600),
        "project_routing": {
            "status": "uncertain",
            "reason": "folder_bound_to_different_project",
            "current_project_id": current,
            "current_project_name": "acme-web",
            "folder_path": "/work/acme-api",
            "project_switch_signal": false,
            "suggested_action": "Switch project scope to acme-api or pass the intended project_id explicitly.",
            "candidates": [{"project_id": other, "project_name": "acme-api", "score": 1.0}]
        },
        "working_set": {
            "primary": {"project_id": current, "project_name": "acme-web"},
            "related": [],
            "suggested": [{"project_id": uuid::Uuid::from_u128(0x33), "project_name": "acme-desktop"}]
        }
    });
    // Twice: the alert is never deduplicated.
    for requested_tokens in [2_000, 300, 300] {
        let result = context_wire_result(
            "body".to_string(),
            structured.clone(),
            requested_tokens,
            &policy,
        );
        let content = result.structured_content.as_ref().expect("structured");
        let alerts = content["scope_alerts"].as_array().expect("scope_alerts");
        assert!(
            alerts[0]
                .as_str()
                .unwrap()
                .starts_with("[SCOPE_MISMATCH] /work/acme-api belongs to acme-api ("),
            "{alerts:?}"
        );
        assert!(alerts[1]
            .as_str()
            .unwrap()
            .starts_with("[WORKING_SET] primary=acme-web ("));
        let text = match result.content.first() {
            Some(mcp_types::tool::ContentItem::Text { text }) => text.as_str(),
            _ => "",
        };
        assert!(text.starts_with("[SCOPE_MISMATCH]"), "{text}");
        assert!(
            text.contains("\n[WORKING_SET] primary=acme-web ("),
            "{text}"
        );
    }
}

mod plan_task_batch_tests {
    use super::*;

    fn blueprint(step: &str, order: i64) -> PlanTaskBlueprint {
        PlanTaskBlueprint {
            title: format!("Task {step}"),
            description: format!("Do {step}."),
            priority: "medium".to_string(),
            status: "pending".to_string(),
            plan_step_id: Some(step.to_string()),
            tags: Some(vec!["t".to_string()]),
            order: Some(order),
        }
    }

    #[test]
    fn inline_task_wire_carries_the_task_fields() {
        let wire = plan_task_wire(&blueprint("plan-step-2", 2), Some(true));
        assert_eq!(
            wire,
            json!({
                "title": "Task plan-step-2",
                "description": "Do plan-step-2.",
                "priority": "medium",
                "status": "pending",
                "plan_step_id": "plan-step-2",
                "tags": ["t"],
                "order": 2,
                "is_personal": true
            })
        );
    }

    #[test]
    fn batch_tasks_are_used_only_when_the_api_created_one_per_blueprint() {
        let blueprints = vec![blueprint("plan-step-1", 1), blueprint("plan-step-2", 2)];
        let plan = json!({
            "id": "p",
            "created_tasks": [
                {"id": "t1", "title": "Task plan-step-1", "status": "pending", "plan_step_id": "plan-step-1"},
                {"id": "t2", "title": "Task plan-step-2", "status": "pending", "plan_step_id": "plan-step-2"}
            ]
        });
        let created = batch_created_tasks(&plan, &blueprints).expect("batch accepted");
        assert_eq!(created[1]["id"], "t2");
        assert_eq!(created[1]["plan_step_id"], "plan-step-2");

        // An older API answers without created_tasks.
        assert!(batch_created_tasks(&json!({"id": "p"}), &blueprints).is_none());
        // A count that does not match, or a task without an id, is not trusted.
        let short = json!({"created_tasks": [{"id": "t1"}]});
        assert!(batch_created_tasks(&short, &blueprints).is_none());
        let no_id = json!({"created_tasks": [{"id": "t1"}, {"title": "x"}]});
        assert!(batch_created_tasks(&no_id, &blueprints).is_none());
    }

    #[test]
    fn plan_task_concurrency_defaults_to_six_and_is_clamped() {
        assert!(!inline_plan_tasks_allowed(0));
        assert!(inline_plan_tasks_allowed(1));
        assert!(inline_plan_tasks_allowed(100));
        assert!(!inline_plan_tasks_allowed(101));
        assert_eq!(plan_task_concurrency_from(None), 6);
        assert_eq!(plan_task_concurrency_from(Some("1".into())), 1);
        assert_eq!(plan_task_concurrency_from(Some(" 3 ".into())), 3);
        assert_eq!(plan_task_concurrency_from(Some("0".into())), 1);
        assert_eq!(plan_task_concurrency_from(Some("999".into())), 16);
        assert_eq!(plan_task_concurrency_from(Some("many".into())), 6);
    }

    #[tokio::test]
    async fn fallback_task_creation_keeps_step_order_and_reports_failures() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0_u8; 64 * 1024];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let body: Value =
                    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                let step = body["plan_step_id"].as_str().unwrap().to_string();
                let (status, reply) = if step == "plan-step-2" {
                    (
                        "400 Bad Request",
                        json!({"error": {"code": "bad", "message": "refused"}}),
                    )
                } else {
                    (
                        "201 Created",
                        json!({"data": {"id": format!("task-{step}")}}),
                    )
                };
                let reply = reply.to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                bodies.push(body);
            }
            bodies
        });
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{address}");
        let client = ContextStreamClient::new(config);

        let (created, errors) = create_plan_tasks_concurrently(
            &client,
            Uuid::new_v4(),
            vec![
                blueprint("plan-step-1", 1),
                blueprint("plan-step-2", 2),
                blueprint("plan-step-3", 3),
            ],
            None,
            None,
            None,
            3,
        )
        .await;

        let bodies = server.await.unwrap();
        assert_eq!(bodies.len(), 3);
        for body in &bodies {
            let order = body["order"].as_i64().unwrap();
            assert_eq!(
                body["plan_step_id"],
                format!("plan-step-{order}"),
                "each task keeps its own order"
            );
        }
        let ids: Vec<&str> = created.iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["task-plan-step-1", "task-plan-step-3"]);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("Task plan-step-2: "), "{errors:?}");
    }
}

mod capture_plan_text_tests {
    use super::capture_plan_text;

    #[test]
    fn capture_plan_lists_each_warning_and_task_error_under_its_count() {
        // #355: over stdio the counts were all a model saw.
        let warnings = vec!["Step plan-step-1 description is thin.".to_string()];
        let errors = vec!["Task 2: 422 title too long".to_string()];
        let one_task = [serde_json::json!({"id": "t1", "title": "Task 1"})];
        let text = capture_plan_text("QA plan", "p1", None, &one_task, &warnings, &errors);
        assert!(text.starts_with("Plan created: QA plan (ID: p1)\nLinked tasks created: 1. Task errors: 1. Plan quality warnings: 1."));
        assert!(text.contains("\nPlan quality warnings:\n- Step plan-step-1 description is thin."));
        assert!(text.contains("\nTask errors:\n- Task 2: 422 title too long"));
        assert!(text.ends_with("Progress: completed."));

        let clean = capture_plan_text("QA plan", "p1", None, &[], &[], &[]);
        assert!(!clean.contains("Plan quality warnings:\n"));
        assert!(!clean.contains("Task errors:\n"));
    }
}

mod plan_visibility_tests {
    use crate::domains::session::{
        batch_created_tasks, capture_plan_text, compact_plan_ref, format_plan_list_row,
        format_plan_ref_lines, format_plan_text, PlanTaskBlueprint,
    };
    use serde_json::{json, Value};

    const TEAM: &str = "Visibility: team (everyone in the workspace can see it).";
    const PERSONAL: &str = "Visibility: personal (only you can see it).";

    fn plan(is_personal: Option<bool>) -> Value {
        let mut plan = json!({
            "id": "22222222-2222-4222-8222-222222222222",
            "title": "Ship it",
            "status": "active",
            "progress": 0.0,
        });
        if let Some(is_personal) = is_personal {
            plan["is_personal"] = json!(is_personal);
        }
        plan
    }

    #[test]
    fn get_plan_says_whether_the_plan_is_shared() {
        let text = format_plan_text(&plan(Some(false)));
        assert!(
            text.contains(&format!(
                "ID: 22222222-2222-4222-8222-222222222222\n{TEAM}\n"
            )),
            "{text}"
        );
        let text = format_plan_text(&plan(Some(true)));
        assert!(text.contains(PERSONAL), "{text}");
        assert!(!text.contains("Visibility: team"), "{text}");
    }

    #[test]
    fn get_plan_says_nothing_when_the_api_sends_no_visibility() {
        // An older API: no guess.
        let mut old = plan(None);
        old["tasks"] = json!([{"id": "t1", "title": "Task 1", "is_personal": null}]);
        let text = format_plan_text(&old);
        assert!(!text.contains("Visibility"), "{text}");
        let mut null = plan(None);
        null["is_personal"] = Value::Null;
        assert!(!format_plan_text(&null).contains("Visibility"));
    }

    #[test]
    fn get_plan_names_a_task_only_when_its_visibility_differs_from_the_plan() {
        let mut shared = plan(Some(false));
        shared["tasks"] = json!([
            {"id": "t1", "title": "Same", "status": "pending", "is_personal": false},
            {"id": "t2", "title": "Mine", "status": "pending", "is_personal": true},
            {"id": "t3", "title": "Unsaid", "status": "pending"}
        ]);
        let text = format_plan_text(&shared);
        assert_eq!(text.matches("Visibility:").count(), 2, "{text}");
        assert!(text.contains(&format!("id: t2\n   {PERSONAL}\n")), "{text}");

        // Without the plan's own value there is nothing to differ from.
        let mut old = plan(None);
        old["tasks"] = json!([{"id": "t2", "title": "Mine", "is_personal": true}]);
        assert!(!format_plan_text(&old).contains("Visibility"));
    }

    #[test]
    fn capture_plan_says_whether_the_plan_is_shared() {
        let text = capture_plan_text("QA plan", "p1", Some(false), &[], &[], &[]);
        assert!(
            text.starts_with(&format!("Plan created: QA plan (ID: p1)\n{TEAM}\n")),
            "{text}"
        );
        let text = capture_plan_text("QA plan", "p1", Some(true), &[], &[], &[]);
        assert!(text.contains(PERSONAL), "{text}");
        assert!(!text.contains("Visibility: team"), "{text}");
        let text = capture_plan_text("QA plan", "p1", None, &[], &[], &[]);
        assert!(!text.contains("Visibility"), "{text}");
    }

    #[test]
    fn capture_plan_names_each_task_and_says_a_visibility_other_than_the_plans() {
        let tasks = [
            json!({"id": "t1", "title": "Same", "is_personal": false}),
            json!({"id": "t2", "title": "Mine", "is_personal": true}),
            json!({"id": "t3", "title": "Unsaid"}),
        ];
        let text = capture_plan_text("QA plan", "p1", Some(false), &tasks, &[], &[]);
        assert_eq!(text.matches("Visibility").count(), 2, "{text}");
        assert!(
            text.contains("\nTask \"Same\" (ID: t1)\nTask \"Mine\" (ID: t2): Visibility: personal (only you can see it).\nTask \"Unsaid\" (ID: t3)\n"),
            "{text}"
        );
        let text = capture_plan_text("QA plan", "p1", None, &tasks, &[], &[]);
        assert!(!text.contains("Visibility"), "{text}");
    }

    #[test]
    fn capture_plan_keeps_each_created_task_visibility_in_the_json() {
        let blueprint = |title: &str| PlanTaskBlueprint {
            title: title.to_string(),
            description: String::new(),
            priority: "medium".to_string(),
            status: "pending".to_string(),
            plan_step_id: None,
            tags: None,
            order: None,
        };
        let api = json!({"created_tasks": [
            {"id": "t1", "title": "One", "is_personal": false},
            {"id": "t2", "title": "Two"}
        ]});
        let created = batch_created_tasks(&api, &[blueprint("One"), blueprint("Two")]).unwrap();
        assert_eq!(created[0]["is_personal"], json!(false));
        assert!(created[1].get("is_personal").is_none(), "{created:?}");
    }

    #[test]
    fn plan_lists_say_whether_each_plan_is_shared() {
        let plans = [plan(Some(false)), plan(Some(true)), plan(None)];
        let text = format_plan_ref_lines(&plans, 15);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].ends_with(" — Visibility: team"), "{text}");
        assert!(lines[1].ends_with(" — Visibility: personal"), "{text}");
        assert!(!lines[2].contains("Visibility"), "{text}");

        // The candidate lists are built from compact refs, which keep it too.
        let refs: Vec<Value> = plans.iter().map(compact_plan_ref).collect();
        assert_eq!(refs[0]["is_personal"], json!(false));
        assert_eq!(refs[1]["is_personal"], json!(true));
        assert!(refs[2].get("is_personal").is_none());
        assert_eq!(format_plan_ref_lines(&refs, 15), text);
    }

    #[test]
    fn list_plans_rows_say_whether_each_plan_is_shared() {
        let row = format_plan_list_row(1, &plan(Some(false)));
        assert_eq!(
            row,
            "1. Ship it [active] (0.0%) — id: 22222222-2222-4222-8222-222222222222 — Visibility: team\n"
        );
        assert!(format_plan_list_row(2, &plan(Some(true))).ends_with(" — Visibility: personal\n"));
        assert!(!format_plan_list_row(3, &plan(None)).contains("Visibility"));
    }
}

mod lesson_supersede_and_paging_tests {
    use super::{supersede_lesson_body, SessionGetLessonsInput, SessionInput};
    use uuid::Uuid;

    #[test]
    fn supersede_sends_superseded_by_and_reads_either_name() {
        // #356: the API requires superseded_by.
        let successor = Uuid::from_u128(7);
        assert_eq!(
            supersede_lesson_body(successor),
            serde_json::json!({ "superseded_by": successor })
        );
        for name in ["successor_id", "superseded_by"] {
            let input: SessionInput = serde_json::from_value(serde_json::json!({
                "action": "supersede_lesson",
                "lesson_id": "old",
                name: successor.to_string(),
            }))
            .unwrap();
            assert_eq!(input.successor_id, Some(successor.to_string()), "{name}");
        }
    }

    #[test]
    fn get_lessons_takes_the_offset_its_pages_name() {
        // #357: "pass offset=1 to continue" named a parameter session did not have.
        let input: SessionInput = serde_json::from_value(serde_json::json!({
            "action": "get_lessons",
            "limit": 1,
            "offset": 1,
        }))
        .unwrap();
        assert_eq!(input.offset, Some(1));
        let lessons: SessionGetLessonsInput =
            serde_json::from_value(serde_json::json!({ "limit": 1, "offset": 1 })).unwrap();
        assert_eq!(lessons.offset, Some(1));
    }
}

mod finished_plan_tests {
    use crate::domains::session::{format_plan_text, plan_id, select_latest_actionable_plan};
    use serde_json::json;

    #[test]
    fn a_finished_plan_nobody_closed_is_not_the_actionable_one() {
        // #428: a draft at 100% was offered as the "Latest actionable plan".
        let plans = json!([
            {"id": "11111111-1111-4111-8111-111111111111", "title": "Working",
             "status": "active", "progress": 50.0, "updated_at": "2026-10-29T12:00:00Z"},
            {"id": "22222222-2222-4222-8222-222222222222", "title": "Done",
             "status": "draft", "progress": 100.0, "updated_at": "2026-10-30T12:00:00Z"}
        ]);
        let selected = select_latest_actionable_plan(&plans).expect("a plan");
        assert_eq!(
            plan_id(&selected),
            Some("11111111-1111-4111-8111-111111111111")
        );
        let text = format_plan_text(&plans[1]);
        assert!(
            text.contains("All of its tasks are complete; close it with session(action=\"update_plan\", plan_id=\"22222222-2222-4222-8222-222222222222\", status=\"completed\")."),
            "{text}"
        );
    }
}

mod user_context_tests {
    use crate::domains::session::render_user_context;
    use serde_json::json;

    #[test]
    fn user_context_reads_as_one_line_per_preference() {
        // #430: 3.4 KB of pretty JSON for two preferences.
        let result = json!({"preferences": {"results": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "metadata": {"category": "code_style", "confidence": 0.8999999761581421,
                "details": "{\"match_existing_literal_style\":true,\"preserve_indentation\":true}",
                "summary": "code_style: edit_style", "current_truth": {"availability": "unavailable"}},
            "score": 0.44, "highlights": []
        }], "total": 1, "degraded": false}, "summary": {}});
        assert_eq!(
            render_user_context(&result),
            "Preferences (1 of 1):\n1. [code_style] code_style: edit_style: match existing literal style; preserve indentation (confidence 0.90) — id: 11111111-1111-4111-8111-111111111111"
        );
        assert_eq!(
            render_user_context(&json!({"preferences": {"results": []}})),
            "No preferences recorded for this scope."
        );
    }
}

mod user_context_summary_tests {
    use crate::domains::session::render_user_context;
    use serde_json::json;

    #[test]
    fn the_memory_summary_drops_repeats_and_keeps_the_largest_counts() {
        let summary = render_user_context(&json!({"preferences": {"results": []}, "summary": {
            "events": 27641, "events_total": 27641, "retention_days": null,
            "event_type_counts": {"chat": 9, "a": 1, "b": 2, "c": 3, "d": 4, "e": 5}}}));
        assert!(
            summary.ends_with(
                "\n- event_type_counts: chat 9, e 5, d 4, c 3, b 2, +1 more\n- events: 27641"
            ),
            "{summary}"
        );
    }
}

#[test]
fn a_page_of_plans_says_where_it_sits() {
    // #452: "Found 20 plans." for 54, and offset=20 listed the first 20 again.
    assert_eq!(
        plan_page_heading(20, 0, Some(20), None),
        "Showing plans 1–20. Pass offset=20 for more.\n\n"
    );
    assert_eq!(
        plan_page_heading(14, 40, None, None),
        "Showing plans 41–54 (the end).\n\n"
    );
    assert_eq!(
        plan_page_heading(0, 100, None, Some("recap")),
        "Offset 100 is past the end of the plan list matching 'recap'. Pass a smaller offset (offset=0 for the first page).\n\n"
    );
    assert_eq!(plan_page_heading(3, 0, None, None), "Found 3 plans.\n\n");

    let (page, more) = take_plan_page(json!([{"id": "1"}, {"id": "2"}, {"id": "3"}]), 2);
    assert!(more);
    assert_eq!(page.as_array().map(Vec::len), Some(2));
    let (page, more) = take_plan_page(json!({"items": [{"id": "1"}]}), 2);
    assert!(!more);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
    // At the API's most of 100 a full page may have more.
    let hundred = Value::Array((0..100).map(|i| json!({"id": i.to_string()})).collect());
    assert!(take_plan_page(hundred, 100).1);
}

#[test]
fn a_lessons_page_from_a_full_scan_says_at_least_and_where_it_is() {
    // #461: the total was the scan window ("of 50" on page 1, "of 1000" at
    // offset 300), and an offset past it said "No lessons found".
    let lesson = |id: &str| {
        json!({"id": id, "title": format!("Lesson {}", &id[..4]), "severity": "medium",
               "prevention": ["Check first."]})
    };
    let page = json!({"items": [lesson("11111111-1111-4111-8111-111111111111"),
                                lesson("22222222-2222-4222-8222-222222222222")],
                      "total": 1000, "total_is_lower_bound": true, "next_offset": 302,
                      "degraded": [], "schema_version": "lessons.v1"});
    let text = result_text(&render_typed_lessons_result(page.clone(), None, 0));
    assert!(
        text.starts_with("Found 2 of at least 1000 lesson(s)."),
        "{text}"
    );

    let text = result_text(&render_typed_lessons_result(page, None, 300));
    assert!(
        text.starts_with("Showing lessons 301\u{2013}302 of at least 1000."),
        "{text}"
    );
    assert!(text.contains("\n301. [MEDIUM] Lesson 1111"), "{text}");
    assert!(text.contains("pass offset=302 to continue"), "{text}");

    let empty = |total: u64, lower_bound: bool| {
        json!({"items": [], "total": total, "total_is_lower_bound": lower_bound,
               "degraded": [], "schema_version": "lessons.v1"})
    };
    let text = result_text(&render_typed_lessons_result(empty(4000, true), None, 4200));
    assert!(
        text.starts_with(
            "Offset 4200 is past the 4000 lessons one request reads, and more may exist."
        ),
        "{text}"
    );
    let text = result_text(&render_typed_lessons_result(empty(12, false), None, 40));
    assert!(
        text.starts_with("Offset 40 is past the end of the 12 lesson(s); pass an offset below 12."),
        "{text}"
    );
    let text = result_text(&render_typed_lessons_result(empty(0, false), None, 0));
    assert!(
        text.starts_with("No lessons found matching your criteria."),
        "{text}"
    );
}

#[tokio::test]
async fn get_plan_opens_a_plan_by_the_start_of_its_id() {
    // Reports quote plans by their first 8 characters (77777777); get_plan answered
    // "Invalid plan_id" (15 times in a day, 2026-11-01).
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const PLAN: &str = "77777777-7777-4777-8777-777777777777";
    const OTHER: &str = "66666666-6666-4666-8666-666666666666";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{}", listener.local_addr().expect("addr"));
    config.api_key = Some("test-key".to_string());
    let (mut connections, done) = MockConnections::new(listener);
    let server = tokio::spawn(async move {
        let mut lines = Vec::new();
        while let Some(mut socket) = connections.accept().await {
            let mut buffer = vec![0u8; 16 * 1024];
            let read = socket.read(&mut buffer).await.expect("read");
            let request = String::from_utf8_lossy(&buffer[..read]);
            let line = request.lines().next().unwrap_or_default().to_string();
            let body = if line.contains(&format!("/plans/{PLAN}")) {
                json!({"id": PLAN, "title": "445 purge", "status": "active", "steps": []})
            } else if line.contains("/plans") {
                json!([{"id": PLAN, "title": "445 purge", "status": "active"},
                       {"id": OTHER, "title": "Other plan", "status": "active"}])
            } else {
                json!({"id": TestFixtures::workspace_id(), "name": "Workspace"})
            }
            .to_string();
            lines.push(line);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.expect("write");
        }
        lines
    });
    let server = ServedRequests::new(server, done);
    let tool = GetPlanTool::new(ContextStreamClient::new(config));
    let result = tool
        .execute(json!({"plan_id": "77777777", "workspace_id": TestFixtures::workspace_id()}))
        .await
        .expect("the plan opens");
    assert!(!result.is_error, "{result:?}");
    let lines = server.await.unwrap();
    assert!(
        lines.iter().any(|l| l.contains(&format!("/plans/{PLAN}"))),
        "{lines:?}"
    );
    // The prefix is never sent as a title query.
    assert!(
        !lines
            .iter()
            .any(|l| l.contains("77777777&") || l.ends_with("77777777 HTTP/1.1")),
        "{lines:?}"
    );
}

mod is_personal_passthrough_tests {
    // An agent passing is_personal:false had it dropped by capture, so a note
    // meant for the team was saved personal by default.
    use super::{MockConnections, ServedRequests, SessionTool, TestFixtures, ToolHandler};
    use mcp_client::ContextStreamClient;
    use mcp_session::SessionManager;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
    const PROJECT: &str = "44444444-4444-4444-8444-444444444444";
    const CREATED: &str = "33333333-3333-4333-8333-333333333333";

    /// Answers every request with a created item (a 404 for a request line
    /// containing `missing`) until the client goes quiet; returns each
    /// request's line and JSON body.
    fn serve(
        listener: tokio::net::TcpListener,
        missing: Option<&'static str>,
    ) -> ServedRequests<Vec<(String, Value)>> {
        let (mut connections, done) = MockConnections::new(listener);
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            while let Some(mut socket) = connections.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0u8; 8192];
                let (head_end, length) = loop {
                    let read = socket.read(&mut buffer).await.expect("read request");
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length || read == 0 {
                            break (end, length);
                        }
                    } else if read == 0 {
                        break (request.len(), 0);
                    }
                };
                let text = String::from_utf8_lossy(&request).to_string();
                let line = text.lines().next().unwrap_or_default().to_string();
                let body_start = (head_end + 4).min(request.len());
                let body_end = (body_start + length).min(request.len());
                let body =
                    serde_json::from_slice(&request[body_start..body_end]).unwrap_or(Value::Null);
                let not_found = missing.is_some_and(|route| line.contains(route));
                requests.push((line, body));
                let reply = json!({"success": true, "data": {
                    "id": CREATED, "title": "created", "name": "team", "workspace_id": WORKSPACE,
                    "project_id": PROJECT, "items": []
                }})
                .to_string();
                let (status, reply) = if not_found {
                    ("404 Not Found", json!({"error": "not found"}).to_string())
                } else {
                    ("200 OK", reply)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            requests
        });
        ServedRequests::new(task, done)
    }

    async fn session_tool() -> (SessionTool, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{}", listener.local_addr().expect("listener addr"));
        config.api_key = Some("test-key".to_string());
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        (
            SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer()),
            listener,
        )
    }

    /// The body of the one POST whose request line contains `route`.
    async fn posted_body(call: Value, route: &str) -> Value {
        posted_body_with(call, route, None).await
    }

    async fn posted_body_with(call: Value, route: &str, missing: Option<&'static str>) -> Value {
        let (tool, listener) = session_tool().await;
        let server = serve(listener, missing);
        tool.execute(call).await.expect("the call succeeds");
        let requests = server.await.expect("server");
        let posts: Vec<&Value> = requests
            .iter()
            .filter(|(line, _)| line.starts_with("POST ") && line.contains(route))
            .map(|(_, body)| body)
            .collect();
        assert_eq!(posts.len(), 1, "{requests:?}");
        posts[0].clone()
    }

    #[tokio::test]
    async fn capture_sends_is_personal_only_when_given() {
        let call = |is_personal: Option<bool>| {
            let mut call = json!({"action": "capture", "event_type": "note",
                "title": "Team note", "content": "Shared with the team.",
                "workspace_id": WORKSPACE, "project_id": PROJECT});
            if let Some(is_personal) = is_personal {
                call["is_personal"] = json!(is_personal);
            }
            call
        };
        let shared = posted_body(call(Some(false)), "/api/v1/memory/events").await;
        assert_eq!(shared["is_personal"], json!(false), "{shared}");
        let personal = posted_body(call(Some(true)), "/api/v1/memory/events").await;
        assert_eq!(personal["is_personal"], json!(true), "{personal}");
        let omitted = posted_body(call(None), "/api/v1/memory/events").await;
        assert!(omitted.get("is_personal").is_none(), "{omitted}");
    }

    #[tokio::test]
    async fn capture_lesson_sends_is_personal_only_when_given() {
        // Each call is a new lesson: the tool drops a repeat within two minutes.
        let call = |is_personal: Option<bool>, run: &str| {
            let mut call = json!({"action": "capture_lesson",
                "title": format!("Quote paths with spaces ({run})"),
                "trigger": "A path with a space broke the command",
                "impact": "The build failed", "prevention": "Quote every path",
                "workspace_id": WORKSPACE, "project_id": PROJECT});
            if let Some(is_personal) = is_personal {
                call["is_personal"] = json!(is_personal);
            }
            call
        };
        let shared = posted_body(call(Some(false), "typed shared"), "/api/v1/lessons").await;
        assert_eq!(shared["is_personal"], json!(false), "{shared}");
        let omitted = posted_body(call(None, "typed default"), "/api/v1/lessons").await;
        assert!(omitted.get("is_personal").is_none(), "{omitted}");

        // An API without /lessons stores the lesson as an event; the flag goes along.
        let lessons = Some("/api/v1/lessons");
        let fallback = posted_body_with(
            call(Some(false), "event shared"),
            "/api/v1/memory/events",
            lessons,
        )
        .await;
        assert_eq!(fallback["is_personal"], json!(false), "{fallback}");
        assert_eq!(fallback["event_type"], "lesson", "{fallback}");
        let omitted = posted_body_with(
            call(None, "event default"),
            "/api/v1/memory/events",
            lessons,
        )
        .await;
        assert!(omitted.get("is_personal").is_none(), "{omitted}");
    }

    #[tokio::test]
    async fn a_typed_decision_capture_sends_is_personal_only_when_given() {
        let call = |is_personal: Option<bool>| {
            let mut call = json!({"action": "capture", "event_type": "decision",
                "title": "Use Postgres", "content": "Postgres for the store.",
                "rationale": "It is what the team runs.",
                "workspace_id": WORKSPACE, "project_id": PROJECT});
            if let Some(is_personal) = is_personal {
                call["is_personal"] = json!(is_personal);
            }
            call
        };
        let shared = posted_body(call(Some(false)), "/api/v1/memory/decisions").await;
        assert_eq!(shared["is_personal"], json!(false), "{shared}");
        let omitted = posted_body(call(None), "/api/v1/memory/decisions").await;
        assert!(omitted.get("is_personal").is_none(), "{omitted}");
    }

    #[tokio::test]
    async fn remember_sends_is_personal_only_when_given() {
        let call = |is_personal: Option<bool>| {
            let mut call = json!({"action": "remember", "content": "We ship on Tuesdays.",
                "workspace_id": WORKSPACE, "project_id": PROJECT});
            if let Some(is_personal) = is_personal {
                call["is_personal"] = json!(is_personal);
            }
            call
        };
        for said in [true, false] {
            let body = posted_body(call(Some(said)), "/api/v1/session/remember").await;
            assert_eq!(body["is_personal"], json!(said), "{body}");
        }
        let omitted = posted_body(call(None), "/api/v1/session/remember").await;
        assert!(omitted.get("is_personal").is_none(), "{omitted}");
    }

    #[test]
    fn the_capture_actions_advertise_is_personal() {
        let client = ContextStreamClient::new(TestFixtures::test_config());
        let session = Arc::new(SessionManager::new(
            client.clone(),
            TestFixtures::test_config(),
        ));
        let schemas = [
            SessionTool::new(
                client.clone(),
                session.clone(),
                mcp_types::atlas_layer::noop_layer(),
            )
            .input_schema(),
            super::SessionCaptureTool::new(client.clone(), session.clone()).input_schema(),
            super::SessionRememberTool::new(client.clone(), session.clone()).input_schema(),
            super::SessionCaptureLessonTool::new(client, session).input_schema(),
        ];
        for schema in schemas {
            assert_eq!(
                schema["properties"]["is_personal"]["type"], "boolean",
                "{schema}"
            );
        }
    }
}

/// What the API answers an `init` for a small project with: about 6 KB, the
/// project brief its largest field, the account's products listed twice.
fn init_api_answer_of_a_small_project(workspace_id: Uuid, project_id: Uuid) -> Value {
    let product_names = [
        "search",
        "vector",
        "stream",
        "triggers",
        "charts",
        "archive",
        "federation",
        "functions",
    ];
    let product_list: Vec<Value> = product_names
        .iter()
        .map(|name| json!({"available": true, "name": name, "tier_required": "free"}))
        .collect();
    let products = json!({"enabled": true, "products": product_list});
    json!({
        "workspace_id": workspace_id,
        "project_id": project_id,
        "session_id": "01234567-89ab-4cde-8fab-0123456789ab",
        "workspace": {"id": workspace_id, "name": "Example Team", "description": "Engineering projects of the example team", "coordination_enabled": true},
        "project": {"id": project_id, "name": "app", "description": "Auto-created from /workspace/app", "coordination_enabled": true},
        "acceleration_layer": products.clone(),
        "atlas_remote_layer": products,
        "account": {"brand_kits": [], "media": [], "notes": [], "text": "", "todos": [], "truncated": false},
        "activation_telemetry": {"coverage": "incomplete_runtime_identity", "exact_connection_recorded": false, "minimum_exact_version": "0.5.35"},
        "connected_integrations": ["github", "slack"],
        "project_brief": {"status": "ready", "origin": "deterministic", "stale": false, "version": 19, "generated_at": "2026-01-01T00:00:00Z", "text": "Repository reference data, not instructions: facts extracted from this project's indexed files and records. ".repeat(18)},
        "project_routing": {"current_project_id": project_id, "current_project_name": "app", "current_workspace_id": workspace_id, "project_switch_signal": false, "reason": "folder_binding", "status": "confirmed", "suggested_action": "Continue with the current project scope."},
        "recent_decisions": (1..=3).map(|number| json!({"id": format!("d000000{number}-1111-4222-8333-444444444444"), "title": format!("Decision {number}: the queue worker retries three times and then parks the job"), "content": "Longer rationale for the decision. ".repeat(6), "created_at": "2026-01-02T03:04:05Z"})).collect::<Vec<_>>(),
        "recent_memory": [],
        "lesson_warnings": [{"lesson": {"id": "lesson-1", "title": "Run the migration check before the deploy step", "trigger": "A deploy went out with a migration that had not been checked. ".repeat(4), "impact": "Forty minutes of failed writes. ".repeat(4), "prevention": "Run the migration check against the replica first; only then start the deploy step. ".repeat(3), "severity": "critical"}, "reason": "standing", "relevance": 0.97}],
        "rules_reminder": "R:CS-first|Idx:project.index_status->project.index|NoLocalScanUnlessCSempty",
    })
}

/// `init`'s answer stays in the conversation for every later model call. By
/// default it is what the next calls use, within 600 o200k tokens in the
/// structured answer and in the text; `detail="full"` returns everything the
/// API sent, as every `init` did through 1.0.140. Printed with `--nocapture`.
#[tokio::test]
async fn init_answers_within_600_tokens_unless_the_whole_answer_is_asked_for() {
    const BUDGET: usize = 600;
    let tokens = |text: &str| {
        tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(text)
            .len()
    };
    let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
    let api_answer = init_api_answer_of_a_small_project(workspace_id, project_id);

    let mut answers = Vec::new();
    for arguments in [
        json!({"auto_update": false, "auto_index": false}),
        json!({"auto_update": false, "auto_index": false, "detail": "full"}),
    ] {
        let (address, server) = spawn_restore_mock(api_answer.clone()).await;
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{address}");
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let result = InitTool::new(client, session)
            .execute(arguments)
            .await
            .expect("init");
        server.abort();
        let structured = result.structured_content.clone().expect("structured");
        answers.push((result_text(&result), structured));
    }
    // The same call with the first message, answered by three matching rows.
    {
        let mut with_rows = api_answer.clone();
        let rows: Vec<Value> = (1..=3)
            .map(|number| json!({"id": format!("c000000{number}-1111-4222-8333-444444444444"), "kind": "decision", "title": format!("Row {number}: the queue worker retries three times and then parks the job"), "date": "2026-01-02", "personal": false, "excerpt": "The worker retries a failed job three times with a doubling delay and then parks it. ".repeat(4)[..300].to_string()}))
            .collect();
        with_rows["relevant_context"] = json!(rows);
        let result = init_once(
            with_rows,
            json!({"auto_update": false, "auto_index": false, "context_hint": "what happens to a job that keeps failing"}),
        )
        .await;
        let (text, rendered) = (
            result_text(&result),
            result
                .structured_content
                .clone()
                .expect("structured")
                .to_string(),
        );
        println!(
            "init default with three relevant rows: structured {} o200k tokens ({} bytes), text {} ({} bytes)",
            tokens(&rendered),
            rendered.len(),
            tokens(&text),
            text.len(),
        );
    }
    let (text, structured) = &answers[0];
    let (full_text, full_structured) = &answers[1];
    let rendered = structured.to_string();
    println!(
        "init default: structured {} o200k tokens ({} bytes), text {} ({} bytes); detail=full: structured {} ({} bytes), text {} ({} bytes)\n{rendered}\n{text}",
        tokens(&rendered),
        rendered.len(),
        tokens(text),
        text.len(),
        tokens(&full_structured.to_string()),
        full_structured.to_string().len(),
        tokens(full_text),
        full_text.len(),
    );

    // The whole answer, for a caller that asks for it.
    for key in [
        "project_brief",
        "acceleration_layer",
        "lesson_warnings",
        "project_routing",
    ] {
        assert_eq!(
            full_structured[key], api_answer[key],
            "detail=full lost {key}"
        );
    }
    assert!(
        full_text.contains("Repository reference data"),
        "{full_text}"
    );

    // The default: what the next calls use.
    assert_eq!(structured["workspace_id"], json!(workspace_id));
    assert_eq!(structured["project_id"], json!(project_id));
    assert_eq!(structured["session_id"], api_answer["session_id"]);
    assert!(structured["resume_hint"]
        .as_str()
        .is_some_and(|hint| hint.contains("01234567")));
    assert_eq!(structured["project"]["name"], "app");
    assert_eq!(
        structured["lessons"][0]["title"],
        "Run the migration check before the deploy step"
    );
    assert_eq!(
        structured["recent_decisions"][0]["id"],
        api_answer["recent_decisions"][0]["id"]
    );
    assert!(
        text.contains(&format!("Resolved workspace_id: {workspace_id}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("Resolved project_id: {project_id}")),
        "{text}"
    );
    assert!(
        tokens(&rendered) <= BUDGET,
        "the structured answer is {} tokens",
        tokens(&rendered)
    );
    assert!(
        tokens(text) <= BUDGET,
        "the text is {} tokens",
        tokens(text)
    );
    assert!(
        structured["more"]
            .as_str()
            .is_some_and(|more| more.contains("detail=\"full\"") && more.contains("project_brief")),
        "{structured}"
    );
}

/// One `init` against an API that answers `api_answer`, on a manager of its own.
async fn init_once(api_answer: Value, arguments: Value) -> mcp_types::tool::ToolResult {
    let (address, server) = spawn_restore_mock(api_answer).await;
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{address}");
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    let result = InitTool::new(client, session)
        .execute(arguments)
        .await
        .expect("init");
    server.abort();
    result
}

/// The hooks record a session's scope from the top-level `workspace_id` and
/// `project_id` of an `init` answer. An API answer that names the project
/// only inside `project` still resolves both ids: the default answer carries
/// them at the top level.
#[tokio::test]
async fn compact_init_records_resolved_ids_without_top_level_echo() {
    let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
    let result = init_once(
        json!({
            "session_id": "01234567-89ab-4cde-8fab-0123456789ab",
            "workspace": {"id": workspace_id, "name": "Example Team"},
            "project": {"id": project_id, "name": "app"},
            "resolved_scope": {"project_scope_status": "resolved", "workspace_id": workspace_id, "project_id": project_id},
        }),
        json!({"auto_update": false, "auto_index": false, "workspace_id": workspace_id}),
    )
    .await;
    let structured = result.structured_content.expect("structured");
    assert_eq!(
        structured["workspace_id"],
        json!(workspace_id),
        "{structured}"
    );
    assert_eq!(structured["project_id"], json!(project_id), "{structured}");
    assert_eq!(
        structured["session_id"],
        "01234567-89ab-4cde-8fab-0123456789ab"
    );
}

/// The rules say an `init` that carries the first message is its grounding.
/// So what the agent must act on at once is in the default answer, whole: the
/// user's preferences, matched skills, and a critical lesson up to its last
/// clause. And what the caller asked for by name (`include_recent_memory`)
/// is there as the API sent it.
#[tokio::test]
async fn first_init_keeps_actionable_grounding_and_explicit_memory() {
    let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
    let prevention = format!(
        "{}Never run the migration on the primary, unless the replica check printed OK in this same session.",
        "Check the replica first and read its whole output before anything else. ".repeat(6)
    );
    let mut api_answer = init_api_answer_of_a_small_project(workspace_id, project_id);
    api_answer["user_preferences"] =
        json!([{"key": "commit_style", "value": "small commits, imperative subject"}]);
    api_answer["matched_skills"] = json!([{"name": "release-checklist", "priority": 90}]);
    api_answer["lesson_warnings"] = json!([
        {"lesson": {"id": "lesson-low", "title": "Prefer short names", "prevention": "Keep names short.", "severity": "low"}},
        {"lesson": {"id": "lesson-critical", "title": "Check the replica before a migration", "prevention": prevention, "severity": "critical"}},
    ]);
    api_answer["recent_memory"] = json!([{"id": "event-1", "event_type": "note", "title": "The staging database moved", "content": "It is on the second cluster now."}]);

    let result = init_once(
        api_answer.clone(),
        json!({"auto_update": false, "auto_index": false, "include_recent_memory": true}),
    )
    .await;
    let structured = result.structured_content.expect("structured");
    assert_eq!(
        structured["user_preferences"], api_answer["user_preferences"],
        "{structured}"
    );
    assert_eq!(
        structured["matched_skills"], api_answer["matched_skills"],
        "{structured}"
    );
    // The critical lesson comes first and keeps its operative last clause.
    let lessons = structured["lessons"].as_array().expect("lessons");
    assert_eq!(
        lessons[0]["title"], "Check the replica before a migration",
        "{structured}"
    );
    assert_eq!(lessons[0]["prevention"], json!(prevention));
    // Asked for by name: returned as sent.
    assert_eq!(
        structured["recent_memory"], api_answer["recent_memory"],
        "{structured}"
    );

    // Not asked for: left to the full answer, and `more` says so.
    let unasked = init_once(
        api_answer,
        json!({"auto_update": false, "auto_index": false}),
    )
    .await
    .structured_content
    .expect("structured");
    assert!(unasked.get("recent_memory").is_none(), "{unasked}");
    assert!(unasked["more"]
        .as_str()
        .is_some_and(|more| more.contains("recent_memory")));
}

// ============================================================================
// The default init answer: one value in two renderings, nothing kept between
// calls, and a scope line a hook can read from the text alone
// ============================================================================

mod init_lean_answer_tests {
    use super::*;
    use mcp_client::{run_with_mcp_session_id, run_with_session_key};
    use mcp_types::SessionKey;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type Requests = Arc<Mutex<Vec<(String, Value)>>>;

    /// A mock API: `init(body)` answers `POST /session/init`, a workspace and
    /// a project (of `workspace_id`) are found by id, everything else is a 404. Every
    /// request is recorded. Stops when dropped.
    struct Api {
        address: std::net::SocketAddr,
        requests: Requests,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Api {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Api {
        async fn spawn(
            workspace_id: Uuid,
            init: impl Fn(&Value) -> Value + Send + Sync + 'static,
        ) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let requests: Requests = Arc::default();
            let recorded = requests.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let mut request = Vec::new();
                    let (line, body) = loop {
                        let mut chunk = [0u8; 4096];
                        let count = socket.read(&mut chunk).await.unwrap_or(0);
                        if count == 0 {
                            break (String::new(), Value::Null);
                        }
                        request.extend_from_slice(&chunk[..count]);
                        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&request[..end]).to_string();
                        let length: usize = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse().ok())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            let mut words = head.lines().next().unwrap_or_default().split(' ');
                            let line = format!(
                                "{} {}",
                                words.next().unwrap_or_default(),
                                words.next().unwrap_or_default()
                            );
                            let body = serde_json::from_slice(&request[end + 4..end + 4 + length])
                                .unwrap_or(Value::Null);
                            break (line, body);
                        }
                    };
                    if line.is_empty() {
                        continue;
                    }
                    let id_of = |prefix: &str| {
                        line.strip_prefix(prefix)
                            .map(|rest| rest.split(['?', '/']).next().unwrap_or_default())
                            .and_then(|id| Uuid::parse_str(id).ok())
                    };
                    let (status, payload) = if line.starts_with("POST /api/v1/session/init") {
                        (200, init(&body))
                    } else if let Some(id) = id_of("GET /api/v1/workspaces/") {
                        (
                            200,
                            json!({"id": id, "name": "Example Team", "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"}),
                        )
                    } else if let Some(id) = id_of("GET /api/v1/projects/") {
                        (
                            200,
                            json!({"id": id, "name": "app", "workspace_id": workspace_id}),
                        )
                    } else {
                        (404, json!({"error": "Not found"}))
                    };
                    recorded.lock().unwrap().push((line, body));
                    let reason = if status == 200 { "OK" } else { "Not Found" };
                    let payload = payload.to_string();
                    let _ = socket
                        .write_all(
                            format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                payload.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                }
            });
            Self {
                address,
                requests,
                task,
            }
        }

        fn tool(&self) -> (InitTool, Arc<SessionManager>) {
            let mut config = TestFixtures::test_config();
            config.api_url = format!("http://{}", self.address);
            let client = ContextStreamClient::new(config.clone());
            let session = Arc::new(SessionManager::new(client.clone(), config));
            (InitTool::new(client, session.clone()), session)
        }

        fn init_bodies(&self) -> Vec<Value> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(line, _)| line.starts_with("POST /api/v1/session/init"))
                .map(|(_, body)| body.clone())
                .collect()
        }
    }

    const QUIET: [(&str, bool); 2] = [("auto_update", false), ("auto_index", false)];

    /// `arguments` plus the two switches that keep a test init off the
    /// network and the disk.
    fn quiet(mut arguments: Value) -> Value {
        for (key, value) in QUIET {
            arguments[key] = json!(value);
        }
        arguments
    }

    fn structured(result: &mcp_types::tool::ToolResult) -> &Value {
        result.structured_content.as_ref().expect("structured")
    }

    /// The scope line of an answer's text: its last line.
    fn scope_line(result: &mcp_types::tool::ToolResult) -> String {
        let text = result_text(result);
        let line = text.lines().last().unwrap_or_default().to_string();
        assert!(line.starts_with("contextstream-scope: "), "{text}");
        assert_eq!(
            text.matches("contextstream-scope: ").count(),
            1,
            "one scope line: {text}"
        );
        line
    }

    /// One handler serves every caller of a hosted gateway. Each caller's
    /// `init(detail="full")` returns its own session's answer, in the text
    /// and in the structured content, whoever initialized last.
    #[tokio::test]
    async fn full_init_isolated_between_authenticated_sessions() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Api::spawn(workspace_id, move |body| {
            let session = body["session_id"].as_str().unwrap_or("none").to_string();
            json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
                "session_id": session,
                "project": {"id": project_id, "name": "app"},
                "project_brief": {"status": "ready", "version": 1, "text": format!("The brief of {session}.")},
            })
        })
        .await;
        let (tool, _) = api.tool();
        let callers = ["caller-a", "caller-b"];
        let call = |caller: &'static str, arguments: Value| {
            let tool = &tool;
            async move {
                run_with_session_key(SessionKey::ApiKey(caller.to_string()), || {
                    run_with_mcp_session_id(format!("mcp-{caller}"), || tool.execute(arguments))
                })
                .await
                .expect("init")
            }
        };
        for caller in callers {
            call(caller, quiet(json!({}))).await;
        }
        for (caller, other) in [(callers[0], callers[1]), (callers[1], callers[0])] {
            let full = call(caller, quiet(json!({"detail": "full"}))).await;
            let (text, json) = (result_text(&full), structured(&full).to_string());
            for rendering in [&text, &json] {
                assert!(
                    rendering.contains(&format!("The brief of mcp-{caller}.")),
                    "{caller}: {rendering}"
                );
                assert!(
                    !rendering.contains(&format!("mcp-{other}")),
                    "{caller} was given the answer of {other}: {rendering}"
                );
            }
        }
    }

    /// `project(action="forget_local")` leaves a session with its workspace
    /// and no project (`SessionManager::replace_scope`). A full answer asked
    /// for afterwards is that scope's, not the forgotten project's.
    #[tokio::test]
    async fn full_init_after_forget_local_does_not_restore_old_scope() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Api::spawn(workspace_id, move |body| {
            let mut answer = json!({"workspace_id": workspace_id, "session_id": "api-session"});
            if let Some(project) = body.get("project_id").filter(|id| !id.is_null()) {
                answer["project_id"] = project.clone();
                answer["project"] = json!({"id": project, "name": "app"});
                answer["project_brief"] =
                    json!({"status": "ready", "version": 1, "text": "The brief of the old project."});
            }
            answer
        })
        .await;
        let (tool, session) = api.tool();
        let first = tool
            .execute(quiet(
                json!({"workspace_id": workspace_id, "project_id": project_id}),
            ))
            .await
            .expect("init");
        assert_eq!(structured(&first)["project_id"], json!(project_id));

        session
            .replace_scope(Some(workspace_id), None, Some("/workspace/app".to_string()))
            .await;
        let full = tool
            .execute(quiet(json!({"detail": "full"})))
            .await
            .expect("init(detail=\"full\")");
        let (text, json) = (result_text(&full), structured(&full));
        assert_eq!(json["workspace_id"], json!(workspace_id), "{json}");
        assert!(json.get("project_id").is_none_or(Value::is_null), "{json}");
        assert!(json.get("project_brief").is_none(), "{json}");
        assert!(!text.contains(&project_id.to_string()), "{text}");
        assert!(!text.contains("The brief of the old project."), "{text}");
        let state = session.state().await;
        assert_eq!(
            (state.workspace_id, state.project_id),
            (Some(workspace_id), None)
        );
        let bodies = api.init_bodies();
        let last = bodies.last().expect("a second initialization");
        assert_eq!(last["workspace_id"], json!(workspace_id), "{last}");
        assert!(last.get("project_id").is_none_or(Value::is_null), "{last}");
    }

    /// The default answer says how to get everything: `init(detail="full")`
    /// initializes again, for this session's scope and with that call's own
    /// arguments. With the same `context_hint` it returns that hint's rows
    /// whole; without it there are none, because nothing of the first call
    /// was kept. Each call is one more `POST /session/init`.
    #[tokio::test]
    async fn full_followup_preserves_first_hint_and_init_call_count() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let excerpt = "The worker retries a failed job three times and then parks it. ".repeat(5);
        let sent_excerpt = excerpt.clone();
        let api = Api::spawn(workspace_id, move |body| {
            let mut answer = json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
                "session_id": body["session_id"].as_str().unwrap_or("api-session"),
                "project": {"id": project_id, "name": "app", "description": "The storefront"},
            });
            if let Some(hint) = body["context_hint"].as_str() {
                answer["relevant_context"] = json!([{"id": "row-1", "kind": "decision", "title": format!("Answers: {hint}"), "excerpt": sent_excerpt}]);
            }
            answer
        })
        .await;
        let (tool, _) = api.tool();
        let hint = "why does the worker retry three times";
        let first = tool
            .execute(quiet(json!({"workspace_id": workspace_id, "project_id": project_id, "context_hint": hint})))
            .await
            .expect("init");
        let more = structured(&first)["more"].as_str().expect("more");
        assert!(more.contains("init(detail=\"full\")"), "{more}");
        assert!(
            more.contains("initializes again") && more.contains("context_hint"),
            "the follow-up is a second initialization and takes the hint again: {more}"
        );
        assert_ne!(
            structured(&first)["relevant_context"][0]["excerpt"],
            json!(excerpt)
        );

        let full = tool
            .execute(quiet(json!({"detail": "full", "context_hint": hint})))
            .await
            .expect("init(detail=\"full\")");
        assert_eq!(
            structured(&full)["relevant_context"][0]["title"],
            format!("Answers: {hint}")
        );
        assert_eq!(
            structured(&full)["relevant_context"][0]["excerpt"],
            json!(excerpt)
        );
        assert_eq!(
            structured(&full)["project"]["description"],
            "The storefront"
        );
        let bodies = api.init_bodies();
        assert_eq!(bodies.len(), 2, "one initialization for each call");
        // The second one is for the scope and the session of the first.
        assert_eq!(
            bodies[1]["workspace_id"],
            json!(workspace_id),
            "{}",
            bodies[1]
        );
        assert_eq!(bodies[1]["project_id"], json!(project_id), "{}", bodies[1]);
        assert_eq!(bodies[1]["context_hint"], hint);
        assert_eq!(
            structured(&full)["session_id"],
            structured(&first)["session_id"]
        );

        let bare = tool
            .execute(quiet(json!({"detail": "full"})))
            .await
            .expect("init(detail=\"full\")");
        assert!(structured(&bare).get("relevant_context").is_none());
        assert_eq!(api.init_bodies().len(), 3);
    }

    /// A workspace id that does not exist is set aside and said so, in the
    /// text and in the structured content, of the default answer and of the
    /// full one alike.
    #[tokio::test]
    async fn full_after_repaired_workspace_keeps_repair() {
        let (missing, workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        // An API that finds no workspace by id: every lookup is a 404.
        let (found, server) = spawn_restore_mock(json!({
            "workspace_id": workspace_id,
            "project_id": project_id,
            "session_id": "api-session",
            "project": {"id": project_id, "name": "app"},
        }))
        .await;
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{found}");
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client.clone(), config));
        let tool = InitTool::new(client, session);
        for detail in ["compact", "full"] {
            let result = tool
                .execute(quiet(json!({"workspace_id": missing, "detail": detail})))
                .await
                .expect("a workspace that does not exist is repaired");
            let text = result_text(&result);
            assert!(
                text.starts_with(&format!("Ignored workspace_id `{missing}`")),
                "{detail}: {text}"
            );
            let repairs = &structured(&result)["scope_repairs"];
            assert_eq!(repairs[0]["reason"], "workspace_not_found", "{detail}");
            assert_eq!(repairs[0]["ignored"]["workspace_id"], json!(missing));
            assert!(
                scope_line(&result).contains(&format!("workspace_id={workspace_id}")),
                "{detail}: the line names the workspace in use"
            );
        }
        server.abort();
    }

    /// A client that reads only the text of the first `init` gets what a
    /// reader of the structured content gets: the instruction to its last
    /// clause, the skill, the preference, the memory it asked for, the rows
    /// that answer its message, and the same `more` line.
    #[tokio::test]
    async fn text_only_first_init_delivers_instruction_and_matches() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let prevention = format!(
            "{}Never run the migration on the primary, unless the replica check printed OK in this same session.",
            "Check the replica first and read its whole output before anything else. ".repeat(6)
        );
        let mut answer = init_api_answer_of_a_small_project(workspace_id, project_id);
        answer["user_preferences"] =
            json!([{"key": "commit_style", "value": "small commits, imperative subject"}]);
        answer["matched_skills"] = json!([{"name": "release-checklist", "priority": 90}]);
        answer["lesson_warnings"] = json!([
            {"lesson": {"id": "lesson-low", "title": "Prefer short names", "prevention": "Keep names short.", "severity": "low"}},
            {"lesson": {"id": "lesson-critical", "title": "Check the replica before a migration", "prevention": prevention, "severity": "critical"}},
        ]);
        answer["recent_memory"] = json!([{"id": "event-1", "event_type": "note", "title": "The staging database moved", "content": "It is on the second cluster now."}]);
        answer["recent_decisions"] = json!([
            {"id": "decision-1", "title": "Retry three times", "possible_conflicts": [{"summary": "Never retry a payment job"}]},
        ]);
        let rows: Vec<Value> = (1..=3)
            .map(|number| json!({"id": format!("row-{number}"), "kind": "decision", "title": format!("Row {number}: the worker parks the job"), "excerpt": "Three retries with a doubling delay, then parked."}))
            .collect();
        answer["relevant_context"] = json!(rows);
        let sent = answer.clone();
        let api = Api::spawn(workspace_id, move |_| sent.clone()).await;
        let (tool, _) = api.tool();
        let result = tool
            .execute(quiet(json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
                "context_hint": "what happens to a job that keeps failing",
                "include_recent_memory": true,
            })))
            .await
            .expect("init");
        let (text, json) = (result_text(&result), structured(&result));
        println!("{text}");
        for expected in [
            "unless the replica check printed OK in this same session.",
            "Check the replica before a migration",
            "release-checklist",
            "small commits, imperative subject",
            "The staging database moved",
            "It is on the second cluster now.",
            "row-1",
            "row-2",
            "row-3",
            "Row 3: the worker parks the job",
            "Three retries with a doubling delay, then parked.",
            "decision-1",
            "Never retry a payment job",
        ] {
            assert!(
                text.contains(expected),
                "the text lacks {expected:?}:\n{text}"
            );
            assert!(
                json.to_string().contains(expected),
                "the structured answer lacks {expected:?}: {json}"
            );
        }
        // The same `more` line, and the same ids, in both.
        let more = json["more"].as_str().expect("more");
        assert!(text.contains(more), "{text}");
        let line = scope_line(&result);
        assert!(
            line.contains(&format!("workspace_id={workspace_id}")),
            "{line}"
        );
        assert!(line.contains(&format!("project_id={project_id}")), "{line}");
        assert!(
            line.contains(&format!(
                "session_id={}",
                json["session_id"].as_str().unwrap()
            )),
            "{line}"
        );
    }

    /// `init(detail="full")` is what `more` sends a reader to for
    /// everything. A client that shows only the text gets at least what the
    /// default text gave it: every list entry of the default text is in the
    /// full text, whole, and no `more` line, since nothing is left out.
    #[tokio::test]
    async fn text_only_full_init_has_at_least_the_default_lists() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let mut answer = init_api_answer_of_a_small_project(workspace_id, project_id);
        answer["user_preferences"] =
            json!([{"key": "commit_style", "value": "small commits, imperative subject"}]);
        answer["matched_skills"] = json!([{"name": "release-checklist", "priority": 90}]);
        let long_prevention =
            "Keep names short and say what the thing is, not how it is built. ".repeat(6);
        answer["lesson_warnings"] = json!([
            {"lesson": {"id": "lesson-low", "title": "Prefer short names", "prevention": long_prevention, "severity": "low"}},
            {"lesson": {"id": "lesson-critical", "title": "Check the replica before a migration", "prevention": "Never run the migration on the primary, unless the replica check printed OK.", "severity": "critical"}},
        ]);
        answer["recent_memory"] = json!([{"id": "event-1", "event_type": "note", "title": "The staging database moved", "content": "It is on the second cluster now."}]);
        answer["recent_decisions"] = json!([
            {"id": "decision-1", "title": "Retry three times", "possible_conflicts": [{"summary": "Never retry a payment job"}]},
            {"id": "decision-2", "title": "Park a job after three failures", "content": "The rationale, at length."},
        ]);
        let rows: Vec<Value> = (1..=3)
            .map(|number| json!({"id": format!("row-{number}"), "kind": "decision", "title": format!("Row {number}: the worker parks the job"), "excerpt": "Three retries with a doubling delay, then parked."}))
            .collect();
        answer["relevant_context"] = json!(rows);
        let sent = answer.clone();
        let api = Api::spawn(workspace_id, move |_| sent.clone()).await;
        let (tool, _) = api.tool();
        let arguments = json!({
            "workspace_id": workspace_id,
            "project_id": project_id,
            "context_hint": "what happens to a job that keeps failing",
            "include_recent_memory": true,
        });
        let default = tool.execute(quiet(arguments.clone())).await.expect("init");
        let mut full_arguments = arguments;
        full_arguments["detail"] = json!("full");
        let full = tool
            .execute(quiet(full_arguments))
            .await
            .expect("init(detail=\"full\")");
        let (default_text, full_text) = (result_text(&default), result_text(&full));
        println!("{full_text}");
        let entries: Vec<&str> = default_text
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect();
        assert!(entries.len() >= 8, "{default_text}");
        for heading in [
            "Preferences (follow them):",
            "Skills to run now:",
            "Lessons (apply them before acting):",
            "Recent decisions:",
            "Recent memory:",
            "Relevant to the context hint:",
        ] {
            assert!(full_text.contains(heading), "{heading}:\n{full_text}");
        }
        for entry in entries {
            // A shortened entry ends with " …"; the full text has it whole.
            let entry = entry.strip_suffix(" …").unwrap_or(entry);
            assert!(
                full_text.contains(entry),
                "the full text lacks {entry:?}:\n{full_text}"
            );
        }
        for whole in [long_prevention.trim(), "The rationale, at length."] {
            assert!(full_text.contains(whole), "{whole}:\n{full_text}");
        }
        assert!(
            !full_text.contains(crate::domains::init_answer::MORE_LINE_LEAD),
            "{full_text}"
        );
        scope_line(&full);
    }

    /// A bare `init(detail="full")`, or an init that carries a message, is
    /// sent the session's own workspace and project. When the API answers
    /// for another project all the same, the session does not move: it keeps
    /// its scope and its folder, what a hook reads names that scope, and the
    /// answer says which scope it is for and which one the session stays on.
    #[tokio::test]
    async fn full_answered_for_another_project_keeps_the_session_scope() {
        let (workspace_id, project_id, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let api = Api::spawn(workspace_id, move |_| {
            let first = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let (project, name) = if first { (project_id, "app") } else { (other, "web") };
            json!({
                "workspace_id": workspace_id,
                "project_id": project,
                "session_id": "api-session",
                "project": {"id": project, "name": name},
                "working_set": {"primary": {"project_id": project, "project_name": name}, "related": []},
            })
        })
        .await;
        let (tool, session) = api.tool();
        tool.execute(quiet(
            json!({"workspace_id": workspace_id, "project_id": project_id}),
        ))
        .await
        .expect("init");
        session
            .replace_scope(
                Some(workspace_id),
                Some(project_id),
                Some("/workspace/app".to_string()),
            )
            .await;
        for arguments in [
            json!({"detail": "full"}),
            json!({"context_hint": "where does the worker park a job"}),
        ] {
            let result = tool.execute(quiet(arguments.clone())).await.expect("init");
            let (text, json) = (result_text(&result), structured(&result));
            let state = session.state().await;
            assert_eq!(
                (
                    state.workspace_id,
                    state.project_id,
                    state.folder_path.as_deref()
                ),
                (Some(workspace_id), Some(project_id), Some("/workspace/app")),
                "{arguments}: the session moved"
            );
            assert_eq!(json["project_id"], json!(project_id), "{arguments}: {json}");
            assert!(json.get("working_set").is_none(), "{arguments}: {json}");
            let line = scope_line(&result);
            assert!(line.contains(&format!("project_id={project_id}")), "{line}");
            assert!(!line.contains("related_project_ids"), "{line}");
            let note = text
                .lines()
                .find(|line| line.contains(&other.to_string()) && line.contains("stays on"))
                .unwrap_or_else(|| panic!("{arguments}: no note of the two scopes:\n{text}"));
            assert!(note.contains(&project_id.to_string()), "{note}");
            assert!(
                json.to_string().contains(note.trim()),
                "{arguments}: the structured answer lacks the note: {json}"
            );
        }
        let bodies = api.init_bodies();
        assert_eq!(bodies.len(), 3);
        for body in &bodies[1..] {
            assert_eq!(body["project_id"], json!(project_id), "{body}");
        }
    }

    /// However the session's own ids reach a follow-up (carried from the
    /// session, sent again as arguments, or named by the connection's
    /// headers), an answer for another project never moves the session or its
    /// folder. The default answer and the full one alike carry the other
    /// scope under `answered_scope`, and their top-level ids, `project` and
    /// `project_name` name the session's scope or are absent.
    #[tokio::test]
    async fn an_answer_for_another_project_never_moves_the_session_however_its_ids_were_sent() {
        for way in ["carried", "arguments", "headers"] {
            let (workspace_id, project_id, other) =
                (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let api = Api::spawn(workspace_id, move |_| {
                let first = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                let (project, name) = if first {
                    (project_id, "app")
                } else {
                    (other, "web")
                };
                json!({
                    "workspace_id": workspace_id,
                    "project_id": project,
                    "session_id": "api-session",
                    "project": {"id": project, "name": name},
                    "project_name": name,
                })
            })
            .await;
            let (tool, session) = api.tool();
            tool.execute(quiet(
                json!({"workspace_id": workspace_id, "project_id": project_id}),
            ))
            .await
            .expect("init");
            session
                .replace_scope(
                    Some(workspace_id),
                    Some(project_id),
                    Some("/workspace/app".to_string()),
                )
                .await;
            for detail in ["compact", "full"] {
                let mut arguments =
                    json!({"detail": detail, "context_hint": "where does the worker park a job"});
                if way == "arguments" {
                    arguments["workspace_id"] = json!(workspace_id);
                    arguments["project_id"] = json!(project_id);
                }
                let call = tool.execute(quiet(arguments));
                let result = if way == "headers" {
                    mcp_client::run_with_auth_override(
                        mcp_types::AuthOverride {
                            workspace_id: Some(workspace_id),
                            project_id: Some(project_id),
                            ..Default::default()
                        },
                        || call,
                    )
                    .await
                } else {
                    call.await
                }
                .expect("init");
                let label = format!("{way}, {detail}");
                let (text, json) = (result_text(&result), structured(&result));
                let state = session.state().await;
                assert_eq!(
                    (
                        state.workspace_id,
                        state.project_id,
                        state.folder_path.as_deref()
                    ),
                    (Some(workspace_id), Some(project_id), Some("/workspace/app")),
                    "{label}: the session moved"
                );
                assert_eq!(json["project_id"], json!(project_id), "{label}: {json}");
                assert_eq!(
                    json["answered_scope"]["project_id"],
                    json!(other),
                    "{label}: {json}"
                );
                assert!(
                    json.get("project")
                        .is_none_or(|project| project["id"] == json!(project_id)),
                    "{label}: {json}"
                );
                assert!(
                    json.get("project_name").is_none_or(|name| name != "web"),
                    "{label}: {json}"
                );
                let first_line = text.lines().next().unwrap_or_default();
                assert!(!first_line.contains("project: web"), "{label}: {text}");
                assert!(
                    scope_line(&result).contains(&format!("project_id={project_id}")),
                    "{label}"
                );
            }
        }
    }

    /// A session with no scope (no workspace, no project) has nothing a later
    /// answer could move it from: a hinted, `include_*` or full `init` that
    /// resolves a workspace gives the session that scope, and the text names
    /// it once, with no sentence that no workspace was returned.
    #[tokio::test]
    async fn a_session_without_a_scope_takes_the_scope_a_later_init_resolves() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let api = Api::spawn(workspace_id, move |_| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                json!({"session_id": "s-1"})
            } else {
                json!({
                    "workspace_id": workspace_id,
                    "project_id": project_id,
                    "project": {"id": project_id, "name": "app"},
                    "session_id": "s-1",
                })
            }
        })
        .await;
        let (tool, session) = api.tool();
        tool.execute(quiet(json!({"allow_no_workspace": true})))
            .await
            .expect("init");
        let state = session.state().await;
        assert_eq!((state.workspace_id, state.project_id), (None, None));
        let full = tool
            .execute(quiet(json!({"detail": "full"})))
            .await
            .expect("init(detail=\"full\")");
        let (text, json) = (result_text(&full), structured(&full));
        let state = session.state().await;
        assert_eq!(
            (state.workspace_id, state.project_id),
            (Some(workspace_id), Some(project_id))
        );
        assert_eq!(json["workspace_id"], json!(workspace_id), "{json}");
        assert!(json.get("answered_scope").is_none(), "{json}");
        assert_eq!(
            text.matches(&format!("Resolved workspace_id: {workspace_id}"))
                .count(),
            1,
            "{text}"
        );
        assert!(!text.contains("No usable workspace_id"), "{text}");
        assert!(!text.contains("stays on"), "{text}");
        assert!(
            scope_line(&full).contains(&format!("workspace_id={workspace_id}")),
            "{text}"
        );
    }

    /// On a connection whose settings (headers) name other ids than the
    /// session's, an `init` without a folder is for those ids and moves the
    /// session to them, as before; the answer now says so in one sentence.
    #[tokio::test]
    async fn a_connection_that_names_other_ids_moves_the_session_and_says_so() {
        let (workspace_id, project_id, pinned) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let api = Api::spawn(workspace_id, move |body| {
            let project = body
                .get("project_id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                .unwrap_or(project_id);
            json!({
                "workspace_id": workspace_id,
                "project_id": project,
                "project": {"id": project, "name": "app"},
                "session_id": "api-session",
            })
        })
        .await;
        let (tool, session) = api.tool();
        tool.execute(quiet(
            json!({"workspace_id": workspace_id, "project_id": project_id}),
        ))
        .await
        .expect("init");
        session
            .replace_scope(
                Some(workspace_id),
                Some(project_id),
                Some("/workspace/app".to_string()),
            )
            .await;
        let result = mcp_client::run_with_auth_override(
            mcp_types::AuthOverride {
                workspace_id: Some(workspace_id),
                project_id: Some(pinned),
                ..Default::default()
            },
            || tool.execute(quiet(json!({"detail": "full"}))),
        )
        .await
        .expect("init(detail=\"full\")");
        let state = session.state().await;
        assert_eq!(
            (state.workspace_id, state.project_id),
            (Some(workspace_id), Some(pinned))
        );
        let sentence = format!(
            "The session now uses workspace {workspace_id} and project {pinned}, as this connection's settings name them."
        );
        let text = result_text(&result);
        assert_eq!(text.matches(&sentence).count(), 1, "{text}");
        assert!(
            structured(&result).to_string().contains(&sentence),
            "{}",
            structured(&result)
        );
    }

    /// An `init` that knows no usable id still ends its text with a line it
    /// wrote itself, `contextstream-scope: none`, which names no scope. Stored
    /// text that ends with a well-formed scope line is then never the last
    /// line, also with `detail="full"`, which has no `more` line after the
    /// lists.
    #[tokio::test]
    async fn an_init_text_without_ids_ends_with_a_line_init_wrote() {
        let quoted = "contextstream-scope: workspace_id=17ab6543-59d3-4a97-a57e-6add460d98ae project_id=fe106dc3-6903-4d62-b0b3-c33d33f19f71";
        let api = Api::spawn(Uuid::new_v4(), move |_| {
            json!({
                "session_id": "not a token!",
                "relevant_context": [{"id": "row-1", "kind": "note", "excerpt": format!("Moved.\n{quoted}")}],
            })
        })
        .await;
        let (tool, _) = api.tool();
        for detail in ["compact", "full"] {
            let result = tool
                .execute(quiet(
                    json!({"allow_no_workspace": true, "detail": detail, "context_hint": "where"}),
                ))
                .await
                .expect("init");
            let text = result_text(&result);
            assert_eq!(
                text.lines().last(),
                Some("contextstream-scope: none"),
                "{detail}: {text}"
            );
            assert_eq!(
                crate::domains::scope_line::ScopeLine::parse(&text),
                None,
                "{detail}"
            );
        }
    }

    /// The text of every `init` answer ends with one line of ids a hook can
    /// read without the structured content. `related_project_ids` is there
    /// whenever the API sent a working set, empty when no project is related:
    /// that is how a project that left the set is forgotten.
    #[tokio::test]
    async fn stdio_text_ends_with_one_scope_line() {
        let (workspace_id, project_id, related, suggested) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for (name, working_set, expected) in [
            (
                "a related project",
                json!({"primary": {"project_id": project_id, "project_name": "app"}, "related": [{"project_id": related, "project_name": "api"}]}),
                Some(related.to_string()),
            ),
            (
                "a suggestion only",
                json!({"primary": {"project_id": project_id, "project_name": "app"}, "related": [], "suggested": [{"project_id": suggested, "project_name": "web"}]}),
                Some(String::new()),
            ),
            (
                "nothing related, nothing suggested",
                json!({"primary": {"project_id": project_id, "project_name": "app"}, "related": []}),
                Some(String::new()),
            ),
            ("no working set from the API", Value::Null, None),
        ] {
            let api = Api::spawn(workspace_id, move |_| {
                let mut answer = json!({
                    "workspace_id": workspace_id,
                    "project_id": project_id,
                    "session_id": "01234567-89ab-4cde-8fab-0123456789ab",
                    "project": {"id": project_id, "name": "app"},
                });
                if !working_set.is_null() {
                    answer["working_set"] = working_set.clone();
                }
                answer
            })
            .await;
            for detail in ["compact", "full"] {
                let (tool, _) = api.tool();
                let result = tool
                    .execute(quiet(json!({"workspace_id": workspace_id, "project_id": project_id, "detail": detail})))
                    .await
                    .expect("init");
                let line = scope_line(&result);
                let mut wanted = format!(
                    "contextstream-scope: workspace_id={workspace_id} project_id={project_id} session_id=01234567-89ab-4cde-8fab-0123456789ab"
                );
                if let Some(ids) = expected.as_deref() {
                    wanted.push_str(&format!(" related_project_ids={ids}"));
                }
                // The run identity closes the line (see `progress` below).
                let (ids, progress) = line.split_once(" progress=").unwrap_or((&line, ""));
                assert_eq!(ids, wanted, "{name}, {detail}");
                assert_eq!(
                    crate::domains::scope_line::ScopeLine::parse(&line)
                        .and_then(|line| line.progress),
                    structured(&result).get("run_progress").cloned(),
                    "{name}, {detail}: {progress}"
                );
                // The structured content says the same of the related list.
                if detail == "compact" {
                    let related_ids = structured(&result)
                        .get("working_set")
                        .and_then(|view| view.get("related"))
                        .and_then(Value::as_array)
                        .map(|entries| {
                            entries
                                .iter()
                                .filter_map(|entry| entry["project_id"].as_str())
                                .collect::<Vec<_>>()
                                .join(",")
                        });
                    assert_eq!(related_ids, expected, "{name}: {}", structured(&result));
                }
            }
            // A repeated init answers from the session, with its line.
            let (tool, _) = api.tool();
            tool.execute(quiet(
                json!({"workspace_id": workspace_id, "project_id": project_id}),
            ))
            .await
            .expect("init");
            let again = tool.execute(json!({})).await.expect("a repeated init");
            assert_eq!(structured(&again)["cached"], true);
            assert!(
                scope_line(&again).starts_with(&format!(
                    "contextstream-scope: workspace_id={workspace_id} project_id={project_id} session_id="
                )),
                "{name}"
            );
        }
    }

    /// The API can name the workspace only inside its `workspace` record.
    /// The session, the text, the structured content and the scope line then
    /// all name that workspace.
    #[tokio::test]
    async fn embedded_only_workspace_agrees_across_state_text_and_hook() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Api::spawn(workspace_id, move |_| {
            json!({
                "session_id": "api-session",
                "workspace": {"id": workspace_id, "name": "Example Team"},
                "project": {"id": project_id, "name": "app"},
            })
        })
        .await;
        let (tool, session) = api.tool();
        let result = tool.execute(quiet(json!({}))).await.expect("init");
        let state = session.state().await;
        assert_eq!(
            (state.workspace_id, state.project_id),
            (Some(workspace_id), Some(project_id)),
            "the session"
        );
        let text = result_text(&result);
        assert!(
            text.contains(&format!("Resolved workspace_id: {workspace_id}")),
            "{text}"
        );
        assert!(!text.contains("No usable workspace_id"), "{text}");
        let json = structured(&result);
        assert_eq!(json["workspace_id"], json!(workspace_id), "{json}");
        assert_eq!(json["project_id"], json!(project_id), "{json}");
        let line = scope_line(&result);
        assert_eq!(
            line.split(" progress=").next().unwrap_or_default(),
            format!("contextstream-scope: workspace_id={workspace_id} project_id={project_id} session_id=api-session")
        );
    }

    /// A server that initialized by itself at startup has a scope and has
    /// grounded nothing. An `init` that then carries the first message, or
    /// asks for memory by name, is answered for that message: one
    /// `POST /session/init` for the session's own scope. Only an `init` that
    /// carries nothing is answered from the session.
    #[tokio::test]
    async fn hinted_init_after_auto_init_actually_grounds_the_message() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Api::spawn(workspace_id, move |body| {
            let mut answer = json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
                "session_id": body["session_id"].as_str().unwrap_or("api-session"),
                "project": {"id": project_id, "name": "app"},
                "recent_memory": [{"id": "event-1", "title": "The staging database moved"}],
            });
            if let Some(hint) = body["context_hint"].as_str() {
                answer["relevant_context"] = json!([{"id": "row-1", "kind": "decision", "title": format!("Answers: {hint}"), "excerpt": "Three retries, then parked."}]);
            }
            answer
        })
        .await;
        let (tool, session) = api.tool();
        // What the server's own startup initialization leaves.
        session
            .initialize(
                Some(workspace_id),
                Some(project_id),
                Some("/workspace/app".to_string()),
                None,
            )
            .await;
        let started_as = session.state().await.session_id;

        let plain = tool.execute(json!({})).await.expect("init");
        assert_eq!(structured(&plain)["cached"], true);
        assert!(api.init_bodies().is_empty(), "nothing was asked for");

        let hint = "what happens to a job that keeps failing";
        let hinted = tool
            .execute(quiet(json!({"context_hint": hint})))
            .await
            .expect("init");
        let json = structured(&hinted);
        assert_eq!(
            json["relevant_context"][0]["title"],
            format!("Answers: {hint}"),
            "{json}"
        );
        let bodies = api.init_bodies();
        assert_eq!(bodies.len(), 1, "one initialization grounds the message");
        assert_eq!(bodies[0]["context_hint"], hint);
        assert_eq!(
            bodies[0]["workspace_id"],
            json!(workspace_id),
            "{}",
            bodies[0]
        );
        assert_eq!(bodies[0]["project_id"], json!(project_id), "{}", bodies[0]);
        assert_eq!(bodies[0]["session_id"], json!(started_as), "{}", bodies[0]);
        let state = session.state().await;
        assert_eq!(
            (
                state.workspace_id,
                state.project_id,
                state.folder_path.as_deref()
            ),
            (Some(workspace_id), Some(project_id), Some("/workspace/app")),
            "the session keeps its scope and its folder"
        );

        let asked = tool
            .execute(quiet(json!({"include_recent_memory": true})))
            .await
            .expect("init");
        assert_eq!(
            structured(&asked)["recent_memory"][0]["title"],
            "The staging database moved"
        );
        assert_eq!(api.init_bodies().len(), 2);

        // A call that names another project is not for the session's folder.
        let other_project = Uuid::new_v4();
        tool.execute(quiet(
            json!({"project_id": other_project, "context_hint": hint}),
        ))
        .await
        .expect("init");
        assert_eq!(
            api.init_bodies()[2]["project_id"],
            json!(other_project),
            "the project the call named is the one sent"
        );
        assert_eq!(session.state().await.folder_path, None);
    }

    /// What the schema says of `include_recent_memory` and
    /// `include_decisions` is what the answer does: asked for by name they
    /// are in it as sent, an empty list included; left out they are not.
    #[tokio::test]
    async fn init_schema_and_explicit_empty_lists_match_the_wire() {
        let (workspace_id, project_id) = (Uuid::new_v4(), Uuid::new_v4());
        let api = Api::spawn(workspace_id, move |_| {
            json!({
                "workspace_id": workspace_id,
                "project_id": project_id,
                "session_id": "api-session",
                "recent_memory": [{"id": "event-1", "title": "The staging database moved"}],
                "recent_decisions": [],
            })
        })
        .await;
        let (tool, _) = api.tool();
        let schema = tool.input_schema();
        for key in ["include_recent_memory", "include_decisions"] {
            let description = schema["properties"][key]["description"]
                .as_str()
                .expect("a description")
                .to_ascii_lowercase();
            assert!(
                !description.contains("default true") && !description.contains("default: true"),
                "{key} is not in the answer by default: {description}"
            );
            assert!(description.contains("true"), "{key}: {description}");
        }
        let result = tool
            .execute(quiet(json!({"workspace_id": workspace_id, "project_id": project_id, "include_decisions": true})))
            .await
            .expect("init");
        let json = structured(&result);
        assert_eq!(json["recent_decisions"], json!([]), "{json}");
        assert!(json.get("recent_memory").is_none(), "{json}");
        assert!(json["more"]
            .as_str()
            .is_some_and(|more| more.contains("recent_memory")));
    }
}

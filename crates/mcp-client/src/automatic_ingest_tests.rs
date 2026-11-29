use super::*;
use crate::client::automatic_ingest::{advance_test_clock, with_test_clock};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Default)]
struct FakeIndex {
    files: BTreeMap<String, String>,
    uploads: Vec<Value>,
    generation: u64,
    status_checks: usize,
    graph_posts: usize,
    next_job: Option<Uuid>,
    job_completed: bool,
    reject_deletion: bool,
    lose_ack: bool,
    // Reconciliation restores this path and drops the branch-only path.
    reconcile: bool,
}

struct FakeServer {
    client: ContextStreamClient,
    index: Arc<Mutex<FakeIndex>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    async fn start(project_id: Uuid, workspace_id: Uuid, index: FakeIndex) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_url = format!("http://{}", listener.local_addr().unwrap());
        let index = Arc::new(Mutex::new(index));
        let state = index.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let mut reader = BufReader::new(socket);
                let mut request = String::new();
                if reader.read_line(&mut request).await.unwrap_or(0) == 0 {
                    continue;
                }
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line);
                }
                let mut body = vec![
                    0;
                    request_header(&headers, "content-length")
                        .and_then(|header| header.parse().ok())
                        .unwrap_or(0)
                ];
                reader.read_exact(&mut body).await.unwrap();
                let mut http_status = "200 OK";
                let mut lose_ack = false;
                let reply = {
                    let mut state = state.lock().unwrap();
                    if request.contains("/files/ingest ") {
                        let payload: Value = serde_json::from_slice(&body).unwrap();
                        lose_ack = state.lose_ack;
                        if state.reject_deletion && payload["deleted_paths"].is_array() {
                            state.uploads.push(payload);
                            http_status = "400 Bad Request";
                            json!({"error": "fixture refusal"})
                        } else {
                        let mut indexed = 0;
                        for file in payload["files"].as_array().unwrap() {
                            let path = file["path"].as_str().unwrap().to_owned();
                            let content = file["content"].as_str().unwrap().to_owned();
                            if state.files.insert(path, content.clone()).as_ref() != Some(&content)
                            {
                                indexed += 1;
                            }
                        }
                        for path in payload["deleted_paths"].as_array().into_iter().flatten() {
                            state.files.remove(path.as_str().unwrap());
                        }
                        state.uploads.push(payload);
                        state.generation += 1;
                        if state.reconcile {
                            state.files.insert("lib.rs".into(), "fn main() {}\n".into());
                            state.files.remove("branch_only.rs");
                            state.generation += 1;
                        }
                        if let Some(job) = state.next_job.take() {
                            http_status = "202 Accepted";
                            json!({"committed": false, "job_id": job})
                        } else {
                            json!({"committed": true, "files_indexed": indexed})
                        }
                        }
                    } else if request.starts_with("POST ") && request.contains("/graph/ingest/") {
                        state.graph_posts += 1;
                        json!({"status": "queued"})
                    } else if request.contains("/ingest/jobs/") {
                        json!({"status": if state.job_completed { "completed" } else { "running" }, "files_failed": 0})
                    } else if request.contains("/index/status?") {
                        state.status_checks += 1;
                        let mut status =
                            primary_attestation_fixture(project_id, workspace_id, state.generation, 'c');
                        status["indexed_files"] = json!(state.files.len());
                        status
                    } else {
                        json!({"id": project_id, "workspace_id": workspace_id, "name": "fixture"})
                    }
                };
                if lose_ack { continue; }
                let reply = raw_response(http_status, "", &reply.to_string());
                let _ = reader.get_mut().write_all(reply.as_bytes()).await;
            }
        });
        Self {
            client: ContextStreamClient::new(Config {
                api_url,
                ..Config::default()
            }),
            index,
            task,
        }
    }

    fn uploads(&self) -> Vec<Value> {
        self.index.lock().unwrap().uploads.clone()
    }

    async fn scan(&self, root: &Path, project_id: Uuid, workspace_id: Uuid, origin: &str) {
        self.client
            .ingest_local(IngestLocalParams {
                path: root.to_string_lossy().into_owned(),
                project_id: Some(project_id),
                workspace_id: Some(workspace_id),
                background: Some(true),
                origin: Some(origin.into()),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    async fn hook(
        &self,
        root: &Path,
        project_id: Uuid,
        workspace_id: Uuid,
        files: Vec<Value>,
        deleted_paths: Vec<String>,
    ) {
        self.client
            .ingest_files_from_hook(
                project_id,
                workspace_id,
                files,
                deleted_paths,
                true,
                Some("dirty_drain"),
                root.to_str(),
                false,
                true,
            )
            .await
            .unwrap();
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn automatic_ingest_touch_is_quiet_and_an_edit_sends_immediately() {
    with_test_clock(async {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let path = root.join("lib.rs");
    let original = std::fs::read_to_string(&path).unwrap();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            files: BTreeMap::from([("lib.rs".into(), original)]),
            ..FakeIndex::default()
        },
    )
    .await;

    let file = std::fs::File::open(&path).unwrap();
    let touched_at = file.metadata().unwrap().modified().unwrap() + Duration::from_secs(2);
    file.set_times(std::fs::FileTimes::new().set_modified(touched_at)).unwrap();
    let payload = || {
        ContextStreamClient::targeted_text_file_payload(root.to_str().unwrap(), path.to_str().unwrap())
            .unwrap()
    };
    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    assert!(server.uploads().is_empty(), "a scan already compares bytes");
    server.hook(&root, project_id, workspace_id, vec![payload()], vec![]).await;
    assert!(server.uploads().is_empty(), "an exact drain also compares bytes");

    std::fs::write(&path, "pub fn edited() {}\n").unwrap();
    server.hook(&root, project_id, workspace_id, vec![payload()], vec![]).await;
    let uploads = server.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0]["files"][0]["content"], "pub fn edited() {}\n");

    let before = crate::client::automatic_ingest::clock_instant();
    std::fs::write(&path, "pub fn edited_again() {}\n").unwrap();
    server.hook(&root, project_id, workspace_id, vec![payload()], vec![]).await;
    assert_eq!(server.uploads()[1]["files"][0]["content"], "pub fn edited_again() {}\n");
    assert_eq!(crate::client::automatic_ingest::clock_instant(), before, "a real edit has no project-wide cooldown");
    }).await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn automatic_ingest_deletes_once_and_ignores_vanished_unindexed_paths() {
    with_test_clock(async {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let original = std::fs::read_to_string(root.join("lib.rs")).unwrap();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            files: BTreeMap::from([("lib.rs".into(), original)]),
            ..FakeIndex::default()
        },
    )
    .await;

    std::fs::write(root.join("temporary.rs"), "fn temporary() {}\n").unwrap();
    std::fs::remove_file(root.join("temporary.rs")).unwrap();
    std::fs::remove_file(root.join("lib.rs")).unwrap();
    for _ in 0..2 {
        server
            .hook(&root, project_id, workspace_id, vec![], vec!["lib.rs".into(), "temporary.rs".into()])
            .await;
        server.index.lock().unwrap().files.insert("lib.rs".into(), "fn restored() {}\n".into());
        advance_test_clock(Duration::from_secs(1));
    }
    assert_eq!(server.uploads().len(), 1);
    assert_eq!(server.uploads()[0]["deleted_paths"], json!(["lib.rs"]));

    // A recreated path is a new upload even if its bytes match the old one.
    std::fs::write(root.join("lib.rs"), "pub fn ready() -> bool { true }\n").unwrap();
    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    std::fs::remove_file(root.join("lib.rs")).unwrap();
    server.scan(&root, project_id, workspace_id, "watch").await;
    assert_eq!(server.uploads()[1]["files"][0]["path"], "lib.rs");
    let deletions = server.uploads().into_iter()
        .filter_map(|upload| upload.get("deleted_paths").cloned())
        .collect::<Vec<_>>();
    assert_eq!(deletions, [json!(["lib.rs"]), json!(["lib.rs"])]);
    }).await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn automatic_ingest_sends_policy_tombstones_once_across_scan_origins() {
    with_test_clock(async {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let server = FakeServer::start(project_id, workspace_id, FakeIndex::default()).await;

    std::fs::write(root.join("lib.rs"), [0, 255]).unwrap();
    for origin in ["keep_warm_daemon", "watch", "keep_warm_daemon"] {
        server.scan(&root, project_id, workspace_id, origin).await;
        advance_test_clock(Duration::from_secs(1));
    }

    assert_eq!(server.uploads().len(), 1);
    assert_eq!(server.uploads()[0]["deleted_paths"], json!(["lib.rs"]));
    }).await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn automatic_ingest_paces_reconciliation_and_keeps_other_edits_moving() {
    with_test_clock(async {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let second_home = home.path().join("other-machine");
    let second = initialize_bound_ingest_fixture(&second_home, project_id, workspace_id).unwrap();
    assert!(Command::new("git").args(["-C", root.to_str().unwrap(), "symbolic-ref", "HEAD", "refs/heads/feature"]).status().unwrap().success());
    assert!(Command::new("git").args(["-C", second.to_str().unwrap(), "symbolic-ref", "HEAD", "refs/heads/main"]).status().unwrap().success());
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex { reconcile: true, ..FakeIndex::default() },
    )
    .await;

    std::fs::write(root.join("lib.rs"), "fn feature() {}\n").unwrap();
    std::fs::write(root.join("branch_only.rs"), "fn added_on_branch() {}\n").unwrap();
    std::fs::write(second.join("lib.rs"), "fn main() {}\n").unwrap();
    for repo in [&root, &second] {
        assert!(Command::new("git").current_dir(repo).args([
            "-c", "user.name=Fixture", "-c", "user.email=fixture",
            "commit", "--allow-empty", "--quiet", "-m", "Fixture branch",
        ]).status().unwrap().success());
    }
    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    server.scan(&second, project_id, workspace_id, "watch").await;
    let initial_uploads = server.uploads().len();
    assert_eq!(initial_uploads, 2);
    let initial = server.uploads();
    for (upload, repo, branch) in [(&initial[0], &root, "feature"), (&initial[1], &second, "main")] {
        assert_eq!(upload["checkout"]["git_branch"], branch);
        assert_eq!(upload["checkout"]["git_commit_sha"], ContextStreamClient::git_head_sha(repo.to_str().unwrap()).unwrap());
    }


    advance_test_clock(Duration::from_secs(1));
    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    for _ in 0..3 {
        let checks_before = server.index.lock().unwrap().status_checks;
        server.scan(&root, project_id, workspace_id, "watch").await;
        assert_eq!(server.index.lock().unwrap().status_checks, checks_before);
        server
            .scan(&second, project_id, workspace_id, "keep_warm_daemon")
            .await;
        advance_test_clock(Duration::from_secs(1));
    }
    assert_eq!(server.uploads().len(), initial_uploads);

    std::fs::write(root.join("another_edit.rs"), "fn new_edit() {}\n").unwrap();
    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    let uploads = server.uploads();
    assert_eq!(uploads.len(), initial_uploads + 1);
    assert_eq!(uploads.last().unwrap()["files"].as_array().unwrap().len(), 1);
    assert_eq!(uploads.last().unwrap()["files"][0]["path"], "another_edit.rs");
    }).await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn automatic_ingest_waits_for_a_pending_exact_upload_instead_of_resending_it() {
    with_test_clock(async {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let path = root.join("lib.rs");
    std::fs::write(&path, "fn first_edit() {}\n").unwrap();
    let job = Uuid::new_v4();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            next_job: Some(job),
            ..FakeIndex::default()
        },
    )
    .await;
    let payload = ContextStreamClient::targeted_text_file_payload(
        root.to_str().unwrap(),
        path.to_str().unwrap(),
    )
    .unwrap();
    let queued = server.client.ingest_files_from_hook(
        project_id, workspace_id, vec![payload], vec![], true,
        Some("watch"), root.to_str(), false, false,
    ).await.unwrap();
    assert_eq!(queued.job_ids, [job]);
    assert!(!queued.committed);

    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    assert_eq!(server.uploads().len(), 1);
    server.index.lock().unwrap().job_completed = true;
    advance_test_clock(Duration::from_secs(1));
    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    assert_eq!(server.uploads().len(), 1);

    std::fs::write(&path, "fn second_edit() {}\n").unwrap();
    server.scan(&root, project_id, workspace_id, "keep_warm_daemon").await;
    assert_eq!(server.uploads()[1]["files"][0]["content"], "fn second_edit() {}\n");
    }).await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn automatic_ingest_backs_off_a_failed_deletion_without_holding_an_edit() {
    with_test_clock(async {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    std::fs::remove_file(root.join("lib.rs")).unwrap();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex { reject_deletion: true, ..FakeIndex::default() },
    ).await;
    let attempt = |files| server.client.ingest_files_from_hook(
        project_id, workspace_id, files, vec!["lib.rs".into()], true,
        Some("watch"), root.to_str(), false, true,
    );
    assert_eq!(attempt(vec![]).await.unwrap().deferred_paths, ["lib.rs"]);
    let edit = root.join("edit.rs");
    std::fs::write(&edit, "fn changed() {}\n").unwrap();
    let payload = ContextStreamClient::targeted_text_file_payload(
        root.to_str().unwrap(), edit.to_str().unwrap(),
    ).unwrap();
    attempt(vec![payload]).await.expect("a held deletion must not block the edit");
    assert_eq!(server.uploads()[1]["files"][0]["path"], "edit.rs");
    assert!(server.uploads()[1].get("deleted_paths").is_none());

    server.index.lock().unwrap().reject_deletion = false;
    advance_test_clock(Duration::from_secs(15));
    attempt(vec![]).await.expect("the deletion is retried when the hold expires");
    assert_eq!(server.uploads()[2]["deleted_paths"], json!(["lib.rs"]));
    }).await;
}

struct ReviewFixture {
    _home: tempfile::TempDir,
    _previous_home: HomeEnvGuard,
    root: std::path::PathBuf,
    project: Uuid,
    workspace: Uuid,
}

impl ReviewFixture {
    fn new() -> Self {
        let previous_home = HomeEnvGuard(std::env::var_os("HOME"));
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", home.path());
        let project = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let root = initialize_bound_ingest_fixture(home.path(), project, workspace).unwrap();
        Self { _home: home, _previous_home: previous_home, root, project, workspace }
    }

    fn params(&self, origin: Option<&str>) -> IngestLocalParams {
        IngestLocalParams {
            path: self.root.to_string_lossy().into_owned(),
            project_id: Some(self.project),
            workspace_id: Some(self.workspace),
            background: Some(true),
            origin: origin.map(str::to_owned),
            ..Default::default()
        }
    }

    fn file(&self, name: &str) -> Value {
        ContextStreamClient::targeted_text_file_payload(
            self.root.to_str().unwrap(), self.root.join(name).to_str().unwrap(),
        ).unwrap()
    }

    async fn server(&self, index: FakeIndex) -> FakeServer {
        FakeServer::start(self.project, self.workspace, index).await
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_background_checkout_repair_restores_a_missing_overlay() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    for origin in [None, Some("scope_repair")] {
        ContextStreamClient::write_verified_index_status(f.root.to_str().unwrap(), f.project, "old-proof");
        let server = f.server(FakeIndex::default()).await;
        server.client.ingest_local(f.params(origin)).await.unwrap();
        assert_eq!(server.index.lock().unwrap().files.len(), 1, "{origin:?} should repair");
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_watch_scans_after_settling_an_older_daemon_receipt() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    let guard = ContextStreamClient::local_checkout_guard(f.root.to_str().unwrap(), f.project, f.workspace).unwrap();
    let old = ContextStreamClient::read_hash_manifest_data(&scope);
    let (path, mut receipt) = pending_scan_receipt_fixture(&f.root, f.project, f.workspace, &old, &old, vec![]);
    receipt.checkout_guard = guard;
    receipt.manifest_scope = scope;
    receipt.cursor_update = ScanCursorUpdate::Keep;
    receipt.scan_complete = true;
    ContextStreamClient::persist_pending_scan_receipt(&path, &receipt).unwrap();
    std::fs::write(f.root.join("lib.rs"), "fn newer() {}\n").unwrap();
    let server = f.server(FakeIndex { job_completed: true, ..FakeIndex::default() }).await;
    server.client.ingest_local(f.params(Some("watch"))).await.unwrap();
    assert_eq!(server.index.lock().unwrap().files.get("lib.rs").map(String::as_str), Some("fn newer() {}\n"));
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_missing_ack_cannot_hide_a_revert_or_recreation() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    for delete in [false, true] {
        let f = ReviewFixture::new();
        let path = f.root.join("lib.rs");
        let original = std::fs::read_to_string(&path).unwrap();
        let server = f.server(FakeIndex { lose_ack: true, ..FakeIndex::default() }).await;
        let (files, deleted) = if delete {
            std::fs::remove_file(&path).unwrap();
            (vec![], vec!["lib.rs".into()])
        } else {
            std::fs::write(&path, "fn replaced() {}\n").unwrap();
            (vec![f.file("lib.rs")], vec![])
        };
        assert!(server.client.ingest_files_from_hook(
            f.project, f.workspace, files, deleted, false, None, f.root.to_str(), false, false,
        ).await.is_err());
        assert_eq!(server.uploads().len(), 1, "an ambiguous POST cannot be replayed immediately");
        server.index.lock().unwrap().lose_ack = false;
        std::fs::write(&path, &original).unwrap();
        if delete {
            server.scan(&f.root, f.project, f.workspace, "keep_warm_daemon").await;
        } else {
            server.hook(&f.root, f.project, f.workspace, vec![f.file("lib.rs")], vec![]).await;
        }
        assert_eq!(server.index.lock().unwrap().files.get("lib.rs"), Some(&original));
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_due_deletion_isolated_from_content() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    std::fs::remove_file(f.root.join("lib.rs")).unwrap();
    std::fs::write(f.root.join("new.rs"), "fn new() {}\n").unwrap();
    let server = f.server(FakeIndex { reject_deletion: true, ..FakeIndex::default() }).await;
    server.hook(&f.root, f.project, f.workspace, vec![f.file("new.rs")], vec!["lib.rs".into()]).await;
    let uploads = server.uploads();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0]["files"][0]["path"], "new.rs");
    assert_eq!(uploads[1]["deleted_paths"], json!(["lib.rs"]));
    let fresh = ReviewFixture::new();
    std::fs::remove_file(fresh.root.join("lib.rs")).unwrap();
    let bulk = fresh.server(FakeIndex { reject_deletion: true, ..FakeIndex::default() }).await;
    bulk.scan(&fresh.root, fresh.project, fresh.workspace, "keep_warm_daemon").await;
    assert_eq!(bulk.index.lock().unwrap().graph_posts, 0, "rejected deletions do not request a graph build");

}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_migration_deletions_survive_readiness_clear() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    ContextStreamClient::clear_index_status(f.root.to_str().unwrap());
    let server = f.server(FakeIndex::default()).await;
    server.scan(&f.root, f.project, f.workspace, "keep_warm_daemon").await;
    assert!(server.uploads().is_empty(), "legacy migration acknowledgement survived readiness clear");
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_exact_observations_older_than_bulk_are_deferred() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    std::fs::write(f.root.join("lib.rs"), "fn earlier() {}\n").unwrap();
    let old_file = f.file("lib.rs");
    std::fs::remove_file(f.root.join("lib.rs")).unwrap();
    std::fs::write(f.root.join("lib.rs"), "fn latest() {}\n").unwrap();
    let server = f.server(FakeIndex::default()).await;
    server.scan(&f.root, f.project, f.workspace, "keep_warm_daemon").await;
    server.hook(&f.root, f.project, f.workspace, vec![old_file], vec![]).await;
    server.hook(&f.root, f.project, f.workspace, vec![], vec!["lib.rs".into()]).await;
    assert_eq!(server.uploads().len(), 1);
}

#[cfg(unix)]
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_deletion_hold_survives_processes() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let other_home = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(f._home.path().join(".contextstream"), other_home.path().join(".contextstream")).unwrap();
    std::fs::remove_file(f.root.join("lib.rs")).unwrap();
    let server = f.server(FakeIndex { reject_deletion: true, ..FakeIndex::default() }).await;
    let url = server.client.config.read().await.api_url.clone();
    for (home, origin) in [(f._home.path(), "watch"), (other_home.path(), "dirty_drain")] {
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "client::tests::automatic_ingest::deletion_hold_child"])
            .env("HOME", home)
            .env("FIXTURE_ROOT", &f.root)
            .env("FIXTURE_PROJECT", f.project.to_string())
            .env("FIXTURE_WORKSPACE", f.workspace.to_string())
            .env("FIXTURE_ORIGIN", origin)
            .env("FIXTURE_API_URL", &url)
            .output().await.unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    }
    assert_eq!(server.uploads().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn deletion_hold_child() {
    let Ok(url) = std::env::var("FIXTURE_API_URL") else { return; };
    let root = std::env::var("FIXTURE_ROOT").unwrap();
    let project = std::env::var("FIXTURE_PROJECT").unwrap().parse().unwrap();
    let workspace = std::env::var("FIXTURE_WORKSPACE").unwrap().parse().unwrap();
    let origin = std::env::var("FIXTURE_ORIGIN").unwrap();
    let client = ContextStreamClient::new(Config { api_url: url, ..Config::default() });
    let _ = client.ingest_files_from_hook(
        project, workspace, vec![], vec!["lib.rs".into()], true, Some(&origin), Some(&root), false, true,
    ).await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_migration_acks_survive_a_partial_scan() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let f = ReviewFixture::new();
        std::fs::remove_file(ContextStreamClient::sensitive_cleanup_marker_path(f.project).unwrap()).unwrap();
        std::fs::remove_file(f.root.join("lib.rs")).unwrap();
        let server = f.server(FakeIndex { reject_deletion: true, ..FakeIndex::default() }).await;
        let _ = server.client.ingest_files_from_hook(
            f.project, f.workspace, vec![], vec!["lib.rs".into()], true, Some("watch"), f.root.to_str(), false, true,
        ).await;
        server.index.lock().unwrap().reject_deletion = false;
        server.scan(&f.root, f.project, f.workspace, "keep_warm_daemon").await;
        advance_test_clock(Duration::from_secs(15));
        server.scan(&f.root, f.project, f.workspace, "keep_warm_daemon").await;
        let uploads = server.uploads();
        for path in ContextStreamClient::SENSITIVE_INDEX_TOMBSTONES {
            assert_eq!(uploads.iter().filter(|body| body["deleted_paths"].as_array()
                .is_some_and(|paths| paths.iter().any(|candidate| candidate == path))).count(), 1);
        }
    }).await;
}

    #[tokio::test]
    async fn deletion_attempts_double_up_to_the_cap_and_a_reappearance_resets_them() {
        use crate::client::automatic_ingest::claim_deletions;
        with_test_clock(async {
            let _env = env_test_mutex()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let home = tempfile::tempdir().unwrap();
            let _home = HomeEnvGuard(std::env::var_os("HOME"));
            std::env::set_var("HOME", home.path());
            let scope = ContextStreamClient::hash_manifest_scope(
                home.path().to_str().unwrap(),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                None,
            )
            .unwrap();
            for delay in [15, 30, 60, 120, 240, 300, 300] {
                let mut first = vec!["gone.rs".to_owned()];
                assert!(claim_deletions(&scope, &mut first, [] as [&str; 0])
                    .unwrap()
                    .is_empty());
                assert_eq!(first, ["gone.rs"]);

                advance_test_clock(Duration::from_secs(delay - 1));
                let mut again = vec!["gone.rs".to_owned()];
                assert_eq!(
                    claim_deletions(&scope, &mut again, [] as [&str; 0]).unwrap(),
                    ["gone.rs"]
                );
                assert!(again.is_empty());
                advance_test_clock(Duration::from_secs(1));
            }
            let mut deletes = vec!["gone.rs".to_owned()];
            assert!(claim_deletions(&scope, &mut deletes, [] as [&str; 0])
                .unwrap()
                .is_empty());
            claim_deletions(&scope, &mut Vec::new(), ["gone.rs"]).unwrap();
            assert!(claim_deletions(&scope, &mut deletes, [] as [&str; 0])
                .unwrap()
                .is_empty());
        })
        .await;
    }

use super::*;
use crate::client::automatic_ingest::{advance_test_clock, with_test_clock};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Default)]
struct UploadPause {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Default)]
struct FakeIndex {
    files: BTreeMap<String, String>,
    uploads: Vec<Value>,
    generation: u64,
    status_checks: usize,
    graph_posts: usize,
    next_job: Option<Uuid>,
    pause_upload: Option<(usize, Arc<UploadPause>)>,
    reject_upload_number: Option<usize>,
    job_completed: bool,
    snapshot_job: Option<Uuid>,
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
                let mut pause = None;
                let reply = {
                    let mut state = state.lock().unwrap();
                    if request.contains("/files/ingest ") {
                        let payload: Value = serde_json::from_slice(&body).unwrap();
                        lose_ack = state.lose_ack;
                        let attempt = state.uploads.len() + 1;
                        if let Some((_, gate)) = state.pause_upload.as_ref().filter(|(number, _)| *number == attempt) {
                            pause = Some(gate.clone());
                        }
                        if state.reject_upload_number == Some(attempt)
                            || (state.reject_deletion && payload["deleted_paths"].is_array()) {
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
                        let snapshot_job = if let Some(paths) = payload["authoritative_snapshot"]["paths"].as_array() {
                            state.files.retain(|path, _| paths.iter().any(|retained| retained.as_str() == Some(path)));
                            state.snapshot_job.take()
                        } else {
                            None
                        };
                        state.uploads.push(payload);
                        state.generation += 1;
                        if state.reconcile {
                            state.files.insert("lib.rs".into(), "fn main() {}\n".into());
                            state.files.remove("branch_only.rs");
                            state.generation += 1;
                        }
                        if let Some(job) = snapshot_job.or_else(|| state.next_job.take()) {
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
                if let Some(gate) = pause {
                    gate.reached.notify_one();
                    gate.release.notified().await;
                }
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

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review2_empty_exact_cannot_clear_a_version_while_bulk_holds_the_lease() {
    use std::sync::mpsc;
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    for unknown in [false, true] {
        let f = ReviewFixture::new();
        let name = if unknown { "new.rs" } else { "lib.rs" };
        let path = f.root.join(name);
        let original = std::fs::read_to_string(&path).ok();
        std::fs::write(&path, "fn bulk_version() {}\n").unwrap();
        let server = f.server(FakeIndex::default()).await;
        let client = server.client.clone();
        let params = f.params(Some("keep_warm_daemon"));
        let (scanned, reached) = tokio::sync::oneshot::channel();
        let mut scanned = Some(scanned);
        let (release, resume) = mpsc::channel();
        let bulk = tokio::spawn(async move {
            client
                .ingest_local_with_progress(params, move |event| {
                    if matches!(event, IngestProgressEvent::ScanComplete { .. }) {
                        if let Some(scanned) = scanned.take() {
                            scanned.send(()).unwrap();
                            resume.recv_timeout(Duration::from_secs(10)).unwrap();
                        }
                    }
                })
                .await
        });
        reached.await.unwrap();
        let root = f.root.to_str().unwrap();
        let filter =
            ContextStreamClient::checkout_ingest_filter(root, f.project, f.workspace).unwrap();
        if let Some(original) = original {
            std::fs::write(&path, original).unwrap();
            assert!(filter.file_is_acknowledged(&f.file(name)));
        } else {
            std::fs::remove_file(&path).unwrap();
            assert!(filter.deletion_is_acknowledged(name));
        }
        let (files, deletions) = if unknown {
            (Vec::new(), vec![name.to_owned()])
        } else {
            (vec![ContextStreamClient::exact_file_observation(&f.file(name))], Vec::new())
        };
        let attempted = server
            .client
            .ingest_files_from_hook(
                f.project,
                f.workspace,
                vec![],
                vec![],
                true,
                Some("dirty_drain"),
                Some(root),
                false,
                false,
            )
            .await;
        release.send(()).unwrap();
        bulk.await.unwrap().unwrap();
        assert!(attempted.is_err_and(|error| is_ingest_in_progress_error(&error)));
        let corrected = server.client.ingest_files_from_hook_with_budget(
            f.project, f.workspace, files, deletions, true, Some("dirty_drain"), Some(root),
            false, true, 1,
        ).await.unwrap();
        assert_eq!(corrected.submitted_paths, 1);
        let uploads = server.uploads();
        let correction = uploads.last().unwrap();
        if unknown {
            assert_eq!(correction["deleted_paths"], json!([name]));
        } else {
            assert_eq!(correction["files"][0]["content"], f.file(name)["content"]);
        }

    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review2_accepted_job_is_durable_while_a_later_post_waits() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    for bulk in [false, true] {
        let f = ReviewFixture::new();
        let job = Uuid::new_v4();
        let gate = Arc::new(UploadPause::default());
        let server = f
            .server(FakeIndex {
                next_job: Some(job),
                pause_upload: Some((2, gate.clone())),
                reject_upload_number: Some(2),
                ..FakeIndex::default()
            })
            .await;
        let client = server.client.clone();
        let params = f.params(None);
        let root = f.root.to_str().unwrap().to_owned();
        let (project, workspace) = (f.project, f.workspace);
        std::fs::write(f.root.join("edited.rs"), "fn edit() {}\n").unwrap();
        let prepared = f.file("edited.rs");
        std::fs::remove_file(f.root.join("lib.rs")).unwrap();
        if bulk {
            for n in 0..22 {
                std::fs::write(f.root.join(format!("module_{n:02}.rs")), "fn other() {}\n")
                    .unwrap();
            }
        }
        let sending = tokio::spawn(async move {
            if bulk {
                let _ = client.ingest_local(params).await;
            } else {
                let _ = client
                    .ingest_files_from_hook(
                        project,
                        workspace,
                        vec![prepared],
                        vec!["lib.rs".into()],
                        true,
                        Some("watch"),
                        Some(&root),
                        false,
                        false,
                    )
                    .await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), gate.reached.notified())
            .await
            .unwrap();
        let path = ContextStreamClient::pending_scan_receipt_path(
            f.root.to_str().unwrap(),
            project,
            workspace,
        )
        .unwrap();
        let saved = ContextStreamClient::read_pending_scan_receipt(&path).unwrap();
        sending.abort();
        let _ = sending.await;
        gate.release.notify_one();
        let receipt = saved.expect("the first accepted response must have been saved");
        assert!(receipt.job_ids.contains(&job));
        assert!(receipt.job_paths.as_ref().unwrap()[&job].contains(&"edited.rs".into()));
        assert!(receipt
            .manifest_patch
            .iter()
            .any(|entry| entry.path == "edited.rs" && entry.after.hash.is_some()));
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review2_status_alone_cannot_confirm_a_submission() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let server = f.server(FakeIndex::default()).await;
    assert!(!server
        .client
        .confirm_ingest_completion(f.root.to_str().unwrap(), f.project, f.workspace)
        .await
        .unwrap());
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review2_recreation_during_file_post_cancels_the_tombstone() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    for bulk in [false, true] {
        let f = ReviewFixture::new();
        let gate = Arc::new(UploadPause::default());
        let server = f
            .server(FakeIndex {
                pause_upload: Some((1, gate.clone())),
                ..FakeIndex::default()
            })
            .await;
        std::fs::remove_file(f.root.join("lib.rs")).unwrap();
        std::fs::write(f.root.join("new.rs"), "fn new() {}\n").unwrap();
        let client = server.client.clone();
        let params = f.params(Some("watch"));
        let root = f.root.to_str().unwrap().to_owned();
        let prepared = f.file("new.rs");
        let (project, workspace) = (f.project, f.workspace);
        let sending = tokio::spawn(async move {
            if bulk {
                client.ingest_local(params).await.unwrap();
            } else {
                let actual = client
                    .ingest_files_from_hook(
                        project,
                        workspace,
                        vec![prepared],
                        vec!["lib.rs".into()],
                        true,
                        Some("watch"),
                        Some(&root),
                        false,
                        true,
                    )
                    .await
                    .unwrap();
                assert_eq!(actual.deferred_paths, ["lib.rs"]);
            }
        });
        tokio::time::timeout(Duration::from_secs(10), gate.reached.notified())
            .await
            .unwrap();
        std::fs::write(f.root.join("lib.rs"), "fn recreated() {}\n").unwrap();
        gate.release.notify_one();
        sending.await.unwrap();
        assert_eq!(server.uploads().len(), 1);
        let scope = bound_manifest_scope(&f.root, project, workspace);
        assert!(!crate::client::automatic_ingest::read(&scope)
            .unwrap()
            .deletion_held("lib.rs"));
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review2_a_stalled_job_blocks_only_its_paths() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let server = f
        .server(FakeIndex {
            next_job: Some(Uuid::new_v4()),
            ..FakeIndex::default()
        })
        .await;
    std::fs::write(f.root.join("lib.rs"), "fn pending() {}\n").unwrap();
    server
        .hook(
            &f.root,
            f.project,
            f.workspace,
            vec![f.file("lib.rs")],
            vec![],
        )
        .await;
    std::fs::write(f.root.join("lib.rs"), "fn after_pending() {}\n").unwrap();
    std::fs::write(f.root.join("free.rs"), "fn unrelated() {}\n").unwrap();
    let outcome = server
        .client
        .ingest_files_from_hook(
            f.project,
            f.workspace,
            vec![f.file("lib.rs"), f.file("free.rs")],
            vec![],
            true,
            Some("watch"),
            f.root.to_str(),
            false,
            true,
        )
        .await
        .unwrap();
    assert_eq!(outcome.deferred_paths, ["lib.rs"]);
    assert_eq!(outcome.stalled_job_paths, ["lib.rs"]);
    assert_eq!(server.uploads()[1]["files"][0]["path"], "free.rs");
    std::fs::write(f.root.join("bulk.rs"), "fn bulk_unrelated() {}\n").unwrap();
    server
        .scan(&f.root, f.project, f.workspace, "keep_warm_daemon")
        .await;
    assert_eq!(server.uploads()[2]["files"][0]["path"], "bulk.rs");
}

#[test]
fn review2_lease_fails_closed_without_shared_lock_storage() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let lease = ProjectIngestLease::lock_path(f.project).unwrap();
    std::fs::create_dir_all(lease.parent().unwrap().parent().unwrap()).unwrap();
    std::fs::write(
        lease.parent().unwrap(),
        "fixture obstructs the lock directory",
    )
    .unwrap();
    assert!(ProjectIngestLease::acquire(f.project).is_err());
}

#[test]
fn review2_corrupt_journal_recovers_uncertain_only_paths() {
    use crate::client::automatic_ingest::{begin_post, read};
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    begin_post(&scope, ["untracked.rs".to_owned()].iter()).unwrap();
    let journal = ContextStreamClient::hash_manifest_path(&scope)
        .unwrap()
        .with_extension("ingest-state.json");
    std::fs::write(journal, b"{").unwrap();
    assert!(read(&scope).unwrap().uncertain.contains("untracked.rs"));
}

#[tokio::test]
async fn review2_backward_clock_step_keeps_a_bounded_deletion_streak() {
    use crate::client::automatic_ingest::{claim_deletions, read};
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let f = ReviewFixture::new();
        let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
        let journal = ContextStreamClient::hash_manifest_path(&scope)
            .unwrap()
            .with_extension("ingest-state.json");
        let path = "lib.rs";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            journal,
            serde_json::to_vec(&json!({
                "uncertain": [], "divergence": {},
                "deletions": { path: {"delay_secs":300,"deadline_ms":now+301_000} }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut deletes = vec![path.to_owned()];
        assert_eq!(
            claim_deletions(&scope, &mut deletes, [] as [&str; 0]).unwrap(),
            [path]
        );
        advance_test_clock(Duration::from_secs(300));
        assert!(!read(&scope).unwrap().deletion_held(path));
        let mut deletes = vec![path.to_owned()];
        assert!(claim_deletions(&scope, &mut deletes, [] as [&str; 0])
            .unwrap()
            .is_empty());
        advance_test_clock(Duration::from_secs(16));
        assert!(
            read(&scope).unwrap().deletion_held(path),
            "retry must remain at its cap"
        );
    })
    .await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review3_capped_force_cannot_publish_an_authoritative_snapshot() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    std::fs::write(f.root.join("extra.rs"), "fn extra() {}").unwrap();
    let server = f.server(FakeIndex::default()).await;
    for _ in 0..3 {
        let mut params = f.params(None);
        params.force = Some(true);
        params.max_files = Some(1);
        server.client.ingest_local(params).await.unwrap();
    }
    assert!(server
        .uploads()
        .iter()
        .all(|upload| upload["authoritative_snapshot"].is_null()));
}

fn review4_state_paths(
    f: &ReviewFixture,
) -> (HashManifestScope, std::path::PathBuf, std::path::PathBuf) {
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    let journal = ContextStreamClient::hash_manifest_path(&scope)
        .unwrap()
        .with_extension("ingest-state.json");
    let receipt = ContextStreamClient::pending_scan_receipt_path(
        f.root.to_str().unwrap(),
        f.project,
        f.workspace,
    )
    .unwrap();
    (scope, journal, receipt)
}

fn damage_review4_copies(path: &Path, contents: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for copy in [path.to_owned(), path.with_extension("backup.json")] {
        std::fs::write(copy, contents).unwrap();
    }
}

fn assert_review4_content_only(server: &FakeServer) {
    assert!(server.uploads().iter().all(|upload| {
        upload["authoritative_snapshot"].is_null()
            && upload["deleted_paths"].is_null()
            && upload["reroot"].is_null()
    }));
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review4_damaged_journal_reuploads_same_bytes_without_old_tombstones() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (scope, journal, _) = review4_state_paths(&f);
    let contents = std::fs::read_to_string(f.root.join("lib.rs")).unwrap();
    let mut old = ContextStreamClient::read_hash_manifest(&scope);
    old.insert(
        "previously_removed.rs".into(),
        "hash from before deletion".into(),
    );
    ContextStreamClient::write_hash_manifest(&scope, &old);
    damage_review4_copies(&journal, b"{");
    let server = f.server(FakeIndex::default()).await;
    for _ in 0..2 {
        let outcome = server
            .client
            .ingest_files_from_hook(
                f.project,
                f.workspace,
                vec![f.file("lib.rs")],
                vec!["previously_removed.rs".into()],
                true,
                Some("watch"),
                f.root.to_str(),
                false,
                true,
            )
            .await
            .unwrap();
        assert_eq!(outcome.submitted_paths, 1);
        assert_eq!(outcome.deferred_paths, ["previously_removed.rs"]);
    }
    assert_eq!(
        server.index.lock().unwrap().files.get("lib.rs"),
        Some(&contents)
    );
    assert_review4_content_only(&server);

    std::fs::write(f.root.join("other.rs"), "fn other() {}").unwrap();
    let mut params = f.params(None);
    params.force = Some(true);
    params.reroot = Some(true);
    params.max_files = Some(1);
    assert_eq!(
        server.client.ingest_local(params.clone()).await.unwrap()["scan_complete"],
        false,
    );
    assert_eq!(
        ContextStreamClient::partition_unchanged_exact_files(
            f.root.to_str().unwrap(),
            f.project,
            f.workspace,
            vec![f.file("lib.rs")],
        )
        .files
        .len(),
        1,
    );
    assert_eq!(
        server.client.ingest_local(params).await.unwrap()["scan_complete"],
        true,
    );
    let count = server.uploads().len();
    assert_eq!(count, 4);
    assert_review4_content_only(&server);
    server
        .hook(
            &f.root,
            f.project,
            f.workspace,
            vec![f.file("lib.rs"), f.file("other.rs")],
            vec!["previously_removed.rs".into()],
        )
        .await;
    assert_eq!(server.uploads().len(), count);
    assert!(!ContextStreamClient::read_hash_manifest(&scope).contains_key("previously_removed.rs"));

    let archived: Vec<_> = std::fs::read_dir(journal.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().contains(".damaged-"))
        .collect();
    assert_eq!(archived.len(), 2);
    assert!(archived
        .iter()
        .all(|entry| std::fs::read(entry.path()).unwrap() == b"{"));
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review4_damaged_receipt_rebuild_waits_for_the_full_upload_ack() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (_, _, receipt) = review4_state_paths(&f);
    damage_review4_copies(&receipt, b"{");
    let job_id = Uuid::new_v4();
    let server = f
        .server(FakeIndex {
            next_job: Some(job_id),
            ..FakeIndex::default()
        })
        .await;
    let client = server.client.clone();
    let params = f.params(Some("keep_warm_daemon"));
    let (at_wait, reached) = tokio::sync::oneshot::channel();
    let mut at_wait = Some(at_wait);
    let scan = tokio::spawn(async move {
        client
            .ingest_local_with_progress(params, |event| {
                if matches!(event, IngestProgressEvent::WaitingForServer { .. }) {
                    if let Some(sender) = at_wait.take() {
                        let _ = sender.send(());
                    }
                }
            })
            .await
    });
    if tokio::time::timeout(Duration::from_secs(10), reached)
        .await
        .unwrap()
        .is_err()
    {
        panic!(
            "full upload never reached the acknowledgement stage: {:?}",
            scan.await.unwrap()
        );
    }
    scan.abort();
    let _ = scan.await;
    let filter = || {
        ContextStreamClient::checkout_ingest_filter(
            f.root.to_str().unwrap(),
            f.project,
            f.workspace,
        )
        .unwrap()
    };
    let payload = f.file("lib.rs");
    assert!(!filter().file_is_acknowledged(&payload));
    assert!(ContextStreamClient::read_pending_scan_receipt(&receipt)
        .unwrap()
        .unwrap()
        .job_ids
        .contains(&job_id));

    server.index.lock().unwrap().job_completed = true;
    let result = server
        .client
        .ingest_local(f.params(Some("keep_warm_daemon")))
        .await
        .unwrap();
    assert_eq!(result["scan_complete"], true);
    assert!(filter().file_is_acknowledged(&payload));
    assert_eq!(server.uploads().len(), 1);
    assert_review4_content_only(&server);
    assert_eq!(
        std::fs::read_dir(receipt.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".damaged-"))
            .count(),
        2
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review4_empty_checkout_recovers_without_sending_a_mutation() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (scope, journal, _) = review4_state_paths(&f);
    std::fs::remove_file(f.root.join("lib.rs")).unwrap();
    damage_review4_copies(&journal, b"{");
    let server = f.server(FakeIndex::default()).await;
    let result = server.client.ingest_local(f.params(None)).await.unwrap();
    assert_eq!(result["scan_complete"], true);
    assert!(server.uploads().is_empty());
    assert!(ContextStreamClient::read_hash_manifest(&scope).is_empty());
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review4_unused_limit_allows_a_single_pass_snapshot() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let server = f
        .server(FakeIndex {
            files: BTreeMap::from([("remote_only.rs".into(), "fn stale() {}".into())]),
            ..FakeIndex::default()
        })
        .await;
    let mut params = f.params(None);
    params.force = Some(true);
    params.max_files = Some(20_000);
    let result = server.client.ingest_local(params).await.unwrap();
    assert_eq!(result["authoritative_snapshot"]["sent"], true, "{result}");
    assert!(!server
        .index
        .lock()
        .unwrap()
        .files
        .contains_key("remote_only.rs"));
}

#[test]
fn review4_journal_parse_diagnostic_omits_its_value() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (_, journal, _) = review4_state_paths(&f);
    let private = "/home/fixture-owner/private-checkout";
    damage_review4_copies(
        &journal,
        &serde_json::to_vec(&json!({"divergence":private,"deletions":{},"uncertain":[]})).unwrap(),
    );
    let diagnostic = ContextStreamClient::checkout_ingest_filter(
        f.root.to_str().unwrap(),
        f.project,
        f.workspace,
    )
    .err()
    .unwrap()
    .to_string();
    assert!(!diagnostic.contains(private));
    assert!(diagnostic.contains("invalid JSON"));
}

#[test]
fn review4_receipt_parse_diagnostic_omits_its_value() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (_, _, receipt) = review4_state_paths(&f);
    let private = "/home/fixture-owner/private-checkout";
    damage_review4_copies(
        &receipt,
        &serde_json::to_vec(&json!({"version":private})).unwrap(),
    );
    let diagnostic = ContextStreamClient::read_pending_scan_receipt(&receipt).unwrap_err();
    assert!(!diagnostic.contains(private));
    assert!(diagnostic.contains("invalid JSON"));
}

fn pause_review3_journal(
    scope: &HashManifestScope,
    checkpoint: crate::client::automatic_ingest::JournalCheckpoint,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (arrived, reached) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    crate::client::automatic_ingest::pause_journal_at(scope, checkpoint, move || {
        arrived.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    (reached, release)
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review3_cancelled_refusal_keeps_its_lease_until_cleanup_finishes() {
    use crate::client::automatic_ingest::JournalCheckpoint;
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    let (reached, release) = pause_review3_journal(&scope, JournalCheckpoint::Refusal);
    let server = f
        .server(FakeIndex {
            reject_deletion: true,
            ..FakeIndex::default()
        })
        .await;
    std::fs::remove_file(f.root.join("lib.rs")).unwrap();
    let (project, workspace) = (f.project, f.workspace);
    let root = f.root.to_str().unwrap().to_owned();
    let client = server.client.clone();
    let sending = tokio::spawn(async move {
        client
            .ingest_files_from_hook(
                project,
                workspace,
                vec![],
                vec!["lib.rs".into()],
                false,
                None,
                Some(&root),
                false,
                true,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), reached)
        .await
        .unwrap()
        .unwrap();
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    let rival = ProjectIngestLease::acquire(project);
    release.send(()).unwrap();
    assert!(rival.is_err_and(|error| is_ingest_in_progress_error(&error)));
    tokio::time::timeout(Duration::from_secs(10), async {
        while ProjectIngestLease::acquire(project).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review3_recreation_after_journaling_withdraws_the_unsent_tombstone() {
    use crate::client::automatic_ingest::{read, JournalCheckpoint};
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    std::fs::remove_file(f.root.join("lib.rs")).unwrap();
    let (reached, release) = pause_review3_journal(&scope, JournalCheckpoint::Written);
    let server = f.server(FakeIndex::default()).await;
    let (project, workspace) = (f.project, f.workspace);
    let root = f.root.to_str().unwrap().to_owned();
    let client = server.client.clone();
    let sending = tokio::spawn(async move {
        client
            .ingest_files_from_hook(
                project,
                workspace,
                vec![],
                vec!["lib.rs".into()],
                true,
                Some("watch"),
                Some(&root),
                false,
                true,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), reached)
        .await
        .unwrap()
        .unwrap();
    assert!(read(&scope).unwrap().deletion_held("lib.rs"));
    std::fs::write(f.root.join("lib.rs"), "fn recreated() {}").unwrap();
    release.send(()).unwrap();
    let outcome = sending.await.unwrap().unwrap();
    assert!(server.uploads().is_empty());
    assert_eq!(outcome.deferred_paths, ["lib.rs"]);
    let state = read(&scope).unwrap();
    assert!(!state.deletion_held("lib.rs"));
    assert!(!state.uncertain.contains("lib.rs"));
}

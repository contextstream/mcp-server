use super::*;
use crate::client::automatic_ingest::{advance_test_clock, test_clock_now_ms, with_test_clock};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// How long a test waits for a step it knows will come: an upload reaching
/// the fake server, a paused checkpoint, the test releasing it, a lease let
/// go. A busy host can take seconds over a step that starts git or scans a
/// checkout, so the bound only catches a hang.
const STEP_WAIT: Duration = Duration::from_secs(60);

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
    status_reply: Option<&'static str>,
    graph_posts: usize,
    next_job: Option<Uuid>,
    pause_upload: Option<(usize, Arc<UploadPause>)>,
    /// Held answer to the next status request: the server answers it once
    /// the gate is notified (a notification made before is kept).
    status_gate: Option<Arc<tokio::sync::Notify>>,
    reject_upload_number: Option<usize>,
    job_completed: bool,
    /// The server reports every job as failed.
    job_failed: bool,
    /// Jobs the next uploads are accepted with, one per upload, in order
    /// (after `next_job`).
    queued_jobs: Vec<Uuid>,
    /// What the server reports for a given job: "failed", "completed",
    /// "running" or "missing", a 404 (otherwise the answer every job gets).
    job_replies: BTreeMap<Uuid, &'static str>,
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
                let mut status_gate = None;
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
                        if let Some(paths) = payload["authoritative_snapshot"]["paths"].as_array() {
                            state.files.retain(|path, _| paths.iter().any(|retained| retained.as_str() == Some(path)));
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
                        } else if !state.queued_jobs.is_empty() {
                            let job = state.queued_jobs.remove(0);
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
                        let job = request
                            .split("/ingest/jobs/")
                            .nth(1)
                            .and_then(|rest| rest.split([' ', '?']).next())
                            .and_then(|id| Uuid::parse_str(id).ok());
                        match job.and_then(|job| state.job_replies.get(&job).copied()) {
                            Some("failed") => json!({"status": "failed", "files_failed": 1}),
                            Some("missing") => {
                                http_status = "404 Not Found";
                                json!({"error": "Ingest job not found"})
                            }
                            Some(status) => json!({"status": status, "files_failed": 0}),
                            None if state.job_failed => json!({"status": "failed", "files_failed": 1}),
                            None => json!({"status": if state.job_completed { "completed" } else { "running" }, "files_failed": 0}),
                        }
                    } else if request.contains("/index/status?") {
                        state.status_checks += 1;
                        status_gate = state.status_gate.take();
                        let mut status =
                            primary_attestation_fixture(project_id, workspace_id, state.generation, 'c');
                        status["indexed_files"] = json!(state.files.len());
                        match state.status_reply {
                            Some("absent") => status.as_object_mut().unwrap().retain(|key, _| {
                                matches!(key.as_str(), "project_id" | "workspace_id" | "consistency" | "view" | "attestation_version" | "project_active" | "workspace_active")
                            }),
                            Some(error) => http_status = error,
                            None => {}
                        }
                        status
                    } else {
                        json!({"id": project_id, "workspace_id": workspace_id, "name": "fixture"})
                    }
                };
                if let Some(gate) = pause {
                    gate.reached.notify_one();
                    gate.release.notified().await;
                }
                if let Some(gate) = status_gate {
                    gate.notified().await;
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

/// While a scan's upload is on its way, another process (here the test)
/// takes the checkout's manifest lock, as the hook, the CLI and the sync
/// bridge can on a busy host, and lets go only once the scan has tried 200
/// times to record what it sent. The scan waits its turn: what it sent is
/// recorded, and the next scan sends nothing again.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_scan_that_finds_the_manifest_held_waits_and_records_what_it_sent() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let original = std::fs::read_to_string(root.join("lib.rs")).unwrap();
    std::fs::write(root.join("added.rs"), "pub fn added() {}\n").unwrap();
    let gate = Arc::new(UploadPause::default());
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            files: BTreeMap::from([("lib.rs".into(), original)]),
            pause_upload: Some((1, gate.clone())),
            ..FakeIndex::default()
        },
    )
    .await;
    let scope = bound_manifest_scope(&root, project_id, workspace_id);
    let manifest = ContextStreamClient::hash_manifest_path(&scope).unwrap();
    let lock_path = manifest.with_file_name(format!(
        ".{}.lock",
        manifest.file_name().unwrap().to_string_lossy()
    ));

    let held: Arc<Mutex<Option<std::fs::File>>> = Arc::default();
    let holder = tokio::spawn({
        let (gate, lock_path, held) = (gate.clone(), lock_path.clone(), held.clone());
        async move {
            gate.reached.notified().await;
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .unwrap();
            fs2::FileExt::try_lock_exclusive(&lock)
                .expect("nothing holds the manifest while the upload is on its way");
            *held.lock().unwrap() = Some(lock);
            let mut tries = 0;
            state_lock_wait_hooks()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    lock_path,
                    Box::new(move || {
                        tries += 1;
                        if tries == 200 {
                            drop(held.lock().unwrap().take());
                        }
                    }),
                );
            gate.release.notify_one();
        }
    });
    let result = server
        .client
        .ingest_local(IngestLocalParams {
            path: root.to_string_lossy().into_owned(),
            project_id: Some(project_id),
            workspace_id: Some(workspace_id),
            background: Some(true),
            origin: Some("watch".into()),
            ..Default::default()
        })
        .await;
    tokio::time::timeout(STEP_WAIT, holder).await.unwrap().unwrap();
    state_lock_wait_hooks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&lock_path);
    drop(held.lock().unwrap().take());

    assert!(
        result.is_ok(),
        "the scan gave up on recording what it sent: {result:?}"
    );
    let recorded = ContextStreamClient::read_hash_manifest(&scope);
    assert!(
        recorded.contains_key("added.rs"),
        "what the scan sent was not recorded: {recorded:?}"
    );
    server.scan(&root, project_id, workspace_id, "watch").await;
    assert_eq!(
        server.uploads().len(),
        1,
        "the next scan sent again what the first one sent: {:?}",
        server.uploads()
    );
}

/// Another process holds the checkout's manifest past the whole wait. A
/// reader then says it could not read the manifest, rather than reading it
/// as empty (every file would look new), and a scan's update is kept for the
/// next process that holds the manifest, rather than dropped (the next scan
/// would send those files again). Here the wait is cut to 50 ms.
#[test]
fn a_manifest_update_made_while_the_manifest_is_held_is_kept_for_the_next_writer() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let scope = bound_manifest_scope(&root, project_id, workspace_id);
    let manifest = ContextStreamClient::hash_manifest_path(&scope).unwrap();
    let base = ContextStreamClient::read_hash_manifest_data(&scope).expect("the manifest is readable");
    let added = ContextStreamClient::sha256_hex("pub fn added() {}\n");
    let mut desired = base.clone();
    desired.hashes.insert("added.rs".into(), added.clone());

    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(manifest.with_file_name(format!(
            ".{}.lock",
            manifest.file_name().unwrap().to_string_lossy()
        )))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&held).expect("the other process takes the manifest");
    STATE_LOCK_WAIT_STAND_IN.with(|wait| wait.set(Some(Duration::from_millis(50))));
    let read = ContextStreamClient::read_hash_manifest_data(&scope);
    let merged = ContextStreamClient::merge_hash_manifest_data_three_way(&scope, &base, &desired);
    STATE_LOCK_WAIT_STAND_IN.with(|wait| wait.set(None));
    drop(held);
    assert!(read.is_none(), "a held manifest was read as {read:?}");
    assert!(merged.is_none(), "the update said it wrote a held manifest");
    assert_eq!(ContextStreamClient::pending_manifest_patches(&manifest).len(), 1);

    // The next reader sees the kept update and writes it in.
    let next = ContextStreamClient::read_hash_manifest_data(&scope).expect("the manifest is readable");
    assert_eq!(next.hashes.get("added.rs"), Some(&added));
    assert!(next.hashes.contains_key("lib.rs"));
    assert!(ContextStreamClient::pending_manifest_patches(&manifest).is_empty());
    assert_eq!(
        ContextStreamClient::read_hash_manifest_file(&manifest, &scope).hashes.get("added.rs"),
        Some(&added)
    );
}

/// Another process holds the manifest of the checkout `scope` names: the
/// returned file keeps its lock until it is dropped.
fn hold_manifest(scope: &HashManifestScope) -> std::fs::File {
    let manifest = ContextStreamClient::hash_manifest_path(scope).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(manifest.with_file_name(format!(
            ".{}.lock",
            manifest.file_name().unwrap().to_string_lossy()
        )))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&held).expect("the other process takes the manifest");
    held
}

/// A scan's update of the manifest is waiting for the next writer. A read of
/// the manifest that fails (an IO error, a lock held past the wait, a version
/// this release does not know) never replaces the manifest on disk with that
/// update alone, which would make every other file look new: the manifest is
/// left byte for byte, and the update stays. Once the manifest can be read,
/// the next scan applies the update and sends only the file that changed.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_manifest_that_could_not_be_read_is_never_replaced_by_an_update_left_for_it() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let original = std::fs::read_to_string(root.join("lib.rs")).unwrap();
    let scope = bound_manifest_scope(&root, project_id, workspace_id);
    let manifest = ContextStreamClient::hash_manifest_path(&scope).unwrap();

    // A scan sent `added.rs`, and its update of the manifest was left for the
    // next writer: another process held the manifest.
    let added = "pub fn added() {}\n";
    std::fs::write(root.join("added.rs"), added).unwrap();
    let base = ContextStreamClient::read_hash_manifest_data(&scope).expect("the manifest is readable");
    let mut desired = base.clone();
    desired
        .hashes
        .insert("added.rs".into(), ContextStreamClient::sha256_hex(added));
    let held = hold_manifest(&scope);
    STATE_LOCK_WAIT_STAND_IN.with(|wait| wait.set(Some(Duration::from_millis(50))));
    let _ = ContextStreamClient::merge_hash_manifest_data_three_way(&scope, &base, &desired);
    drop(held);
    assert_eq!(ContextStreamClient::pending_manifest_patches(&manifest).len(), 1);
    let intact = std::fs::read(&manifest).unwrap();

    // The read fails with an IO error.
    failing_manifest_reads().lock().unwrap().insert(manifest.clone());
    let read = ContextStreamClient::read_hash_manifest_data(&scope);
    failing_manifest_reads().lock().unwrap().remove(&manifest);
    assert_eq!(
        std::fs::read(&manifest).unwrap(),
        intact,
        "a manifest that could not be read was replaced"
    );
    assert!(read.is_none(), "a manifest that could not be read was read as {read:?}");
    assert_eq!(ContextStreamClient::pending_manifest_patches(&manifest).len(), 1);

    // Another process holds the manifest past the wait.
    let held = hold_manifest(&scope);
    let read = ContextStreamClient::read_hash_manifest_data(&scope);
    drop(held);
    assert!(read.is_none(), "a held manifest was read as {read:?}");
    assert_eq!(std::fs::read(&manifest).unwrap(), intact);
    assert_eq!(ContextStreamClient::pending_manifest_patches(&manifest).len(), 1);

    // The manifest has a version this release does not know.
    let mut newer: serde_json::Value = serde_json::from_slice(&intact).unwrap();
    newer["version"] = json!(9);
    let newer = serde_json::to_vec(&newer).unwrap();
    std::fs::write(&manifest, &newer).unwrap();
    let _ = ContextStreamClient::read_hash_manifest_data(&scope);
    assert_eq!(
        std::fs::read(&manifest).unwrap(),
        newer,
        "a manifest of a version this release does not know was replaced"
    );
    assert_eq!(ContextStreamClient::pending_manifest_patches(&manifest).len(), 1);
    std::fs::write(&manifest, &intact).unwrap();
    STATE_LOCK_WAIT_STAND_IN.with(|wait| wait.set(None));

    // Readable again: the next scan applies the update, and of `lib.rs`,
    // `added.rs` and a file changed since, sends only the changed file.
    std::fs::write(root.join("changed.rs"), "pub fn changed() {}\n").unwrap();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            files: BTreeMap::from([
                ("lib.rs".into(), original),
                ("added.rs".into(), added.into()),
            ]),
            ..FakeIndex::default()
        },
    )
    .await;
    server.scan(&root, project_id, workspace_id, "watch").await;
    let sent: Vec<Value> = server
        .uploads()
        .iter()
        .flat_map(|upload| upload["files"].as_array().cloned().unwrap_or_default())
        .map(|file| file["path"].clone())
        .collect();
    assert_eq!(sent, [json!("changed.rs")], "{:?}", server.uploads());
    assert!(ContextStreamClient::pending_manifest_patches(&manifest).is_empty());
}

/// A checkout's manifest is damaged on disk: its bytes are not even text.
/// It reads as empty, as it did before this release, and does not put scans
/// off: the next scan sends the checkout and writes a sound manifest, and
/// the scan after it sends nothing. Only a read that fails puts a scan
/// off.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_damaged_manifest_is_rewritten_by_one_scan_and_later_scans_are_normal() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let original = std::fs::read_to_string(root.join("lib.rs")).unwrap();
    let scope = bound_manifest_scope(&root, project_id, workspace_id);
    let manifest = ContextStreamClient::hash_manifest_path(&scope).unwrap();
    std::fs::write(&manifest, b"\xff\xfe{").unwrap();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            files: BTreeMap::from([("lib.rs".into(), original)]),
            ..FakeIndex::default()
        },
    )
    .await;

    let first = server
        .client
        .ingest_local(IngestLocalParams {
            path: root.to_string_lossy().into_owned(),
            project_id: Some(project_id),
            workspace_id: Some(workspace_id),
            background: Some(true),
            origin: Some("watch".into()),
            ..Default::default()
        })
        .await;
    assert!(
        first.is_ok(),
        "a scan of a checkout whose manifest is damaged was put off: {first:?}"
    );
    let sent = server.uploads();
    assert!(
        sent.iter()
            .flat_map(|upload| upload["files"].as_array().cloned().unwrap_or_default())
            .any(|file| file["path"] == "lib.rs"),
        "the scan did not send the checkout: {sent:?}"
    );
    assert!(
        ContextStreamClient::read_hash_manifest(&scope).contains_key("lib.rs"),
        "the scan did not write a sound manifest"
    );

    server.scan(&root, project_id, workspace_id, "watch").await;
    assert_eq!(
        server.uploads().len(),
        sent.len(),
        "the scan after the rewrite sent the checkout again: {:?}",
        server.uploads()
    );
}

/// The files of the updates left for the manifest at `manifest`.
fn left_updates(manifest: &Path) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(manifest.with_extension("pending-patches"))
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// A scan's update of the manifest waits for the next writer, and the next
/// reader cannot read it for now (too many open files, say). The update is
/// kept, not deleted unapplied, and the manifest is left as it was. Once it
/// can be read, the next reader writes it in, and the next scan sends only
/// the file that changed.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn an_update_left_for_the_manifest_that_cannot_be_read_now_is_kept_and_applied_later() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let original = std::fs::read_to_string(root.join("lib.rs")).unwrap();
    let scope = bound_manifest_scope(&root, project_id, workspace_id);
    let manifest = ContextStreamClient::hash_manifest_path(&scope).unwrap();

    let added = "pub fn added() {}\n";
    std::fs::write(root.join("added.rs"), added).unwrap();
    let base = ContextStreamClient::read_hash_manifest_data(&scope).expect("the manifest is readable");
    let mut desired = base.clone();
    desired
        .hashes
        .insert("added.rs".into(), ContextStreamClient::sha256_hex(added));
    let held = hold_manifest(&scope);
    STATE_LOCK_WAIT_STAND_IN.with(|wait| wait.set(Some(Duration::from_millis(50))));
    let _ = ContextStreamClient::merge_hash_manifest_data_three_way(&scope, &base, &desired);
    STATE_LOCK_WAIT_STAND_IN.with(|wait| wait.set(None));
    drop(held);
    let left = left_updates(&manifest);
    assert_eq!(left.len(), 1, "{left:?}");
    let update = left[0].clone();
    let intact = std::fs::read(&manifest).unwrap();

    failing_manifest_reads().lock().unwrap().insert(update.clone());
    let _ = ContextStreamClient::read_hash_manifest_data(&scope);
    failing_manifest_reads().lock().unwrap().remove(&update);
    assert!(
        update.exists(),
        "an update that could not be read was deleted unapplied"
    );
    assert_eq!(std::fs::read(&manifest).unwrap(), intact);

    // Readable again: the next reader writes it in.
    let next = ContextStreamClient::read_hash_manifest_data(&scope).expect("the manifest is readable");
    assert_eq!(
        next.hashes.get("added.rs"),
        Some(&ContextStreamClient::sha256_hex(added))
    );
    assert!(left_updates(&manifest).is_empty());

    std::fs::write(root.join("changed.rs"), "pub fn changed() {}\n").unwrap();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            files: BTreeMap::from([
                ("lib.rs".into(), original),
                ("added.rs".into(), added.into()),
            ]),
            ..FakeIndex::default()
        },
    )
    .await;
    server.scan(&root, project_id, workspace_id, "watch").await;
    let sent: Vec<Value> = server
        .uploads()
        .iter()
        .flat_map(|upload| upload["files"].as_array().cloned().unwrap_or_default())
        .map(|file| file["path"].clone())
        .collect();
    assert_eq!(sent, [json!("changed.rs")], "{:?}", server.uploads());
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
async fn automatic_ingest_sends_a_file_again_when_its_job_is_gone() {
    with_test_clock(async {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    let project_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
    let path = root.join("lib.rs");
    std::fs::write(&path, "fn edited() {}\n").unwrap();
    let job = Uuid::new_v4();
    let server = FakeServer::start(
        project_id,
        workspace_id,
        FakeIndex {
            next_job: Some(job),
            job_replies: BTreeMap::from([(job, "missing")]),
            ..FakeIndex::default()
        },
    )
    .await;
    let send = || {
        let payload = ContextStreamClient::targeted_text_file_payload(
            root.to_str().unwrap(),
            path.to_str().unwrap(),
        )
        .unwrap();
        server.client.ingest_files_from_hook(
            project_id, workspace_id, vec![payload], vec![], true,
            Some("watch"), root.to_str(), false, false,
        )
    };
    assert_eq!(send().await.unwrap().job_ids, [job]);

    // Accepted a moment ago: the job may not be visible yet, so the file waits.
    let held = send().await.unwrap();
    assert!(!held.submitted);
    assert_eq!(held.stalled_job_paths, ["lib.rs"]);
    assert_eq!(server.uploads().len(), 1);

    // Still unknown after the grace: the job is gone and the file goes again.
    let receipt = ContextStreamClient::pending_scan_receipt_path(
        root.to_str().unwrap(), project_id, workspace_id,
    )
    .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&receipt)
        .and_then(|file| file.set_modified(std::time::SystemTime::now() - MISSING_JOB_GRACE))
        .unwrap();
    let sent = send().await.unwrap();
    assert!(sent.submitted);
    assert!(sent.stalled_job_paths.is_empty());
    assert_eq!(server.uploads().len(), 2);
    assert_eq!(server.uploads()[1]["files"][0]["content"], "fn edited() {}\n");
    assert!(!receipt.exists());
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
    let old = ContextStreamClient::read_hash_manifest_data(&scope).expect("the manifest is readable");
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
                            resume.recv_timeout(STEP_WAIT).unwrap();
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
        tokio::time::timeout(STEP_WAIT, gate.reached.notified())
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
        tokio::time::timeout(STEP_WAIT, gate.reached.notified())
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
        let now = test_clock_now_ms();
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

fn obstruct_review5_copies(path: &Path) {
    for copy in [path.to_owned(), path.with_extension("backup.json")] {
        std::fs::create_dir_all(copy.join("nested")).unwrap();
        std::fs::write(copy.join("nested/preserved"), b"fixture data").unwrap();
    }
}

fn assert_review5_archived_directories(path: &Path) {
    let archived: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().contains(".damaged-"))
        .collect();
    assert_eq!(archived.len(), 2);
    for entry in archived {
        assert_eq!(
            std::fs::read(entry.path().join("nested/preserved")).unwrap(),
            b"fixture data"
        );
    }
}

async fn review5_check_quiet_scans_and_edit(f: &ReviewFixture, incomplete_walk: bool) {
    let stable = std::fs::read_to_string(f.root.join("lib.rs")).unwrap();
    let server = f
        .server(FakeIndex {
            files: BTreeMap::from([("lib.rs".into(), stable)]),
            ..FakeIndex::default()
        })
        .await;
    let mut attempts = Vec::new();
    for _ in 0..3 {
        attempts.push(
            server
                .client
                .ingest_local(f.params(Some("keep_warm_daemon")))
                .await,
        );
    }

    let unchanged_uploads = server.uploads().len();
    std::fs::write(f.root.join("lib.rs"), "fn fresh_edit() {}\n").unwrap();
    let edit = server
        .client
        .ingest_files_from_hook(
            f.project,
            f.workspace,
            vec![f.file("lib.rs")],
            vec![],
            true,
            Some("watch"),
            f.root.to_str(),
            false,
            true,
        )
        .await;

    for attempt in attempts {
        let result = attempt.expect("state damage must not block an ordinary scan");
        if incomplete_walk {
            assert_eq!(result["scan_complete"], false);
        }
    }
    assert_eq!(
        unchanged_uploads, 0,
        "three unchanged scans must not replay acknowledged content"
    );
    assert_eq!(
        edit.expect("state damage must not block a fresh edit")
            .submitted_paths,
        1
    );
    assert_eq!(server.uploads().len(), 1);
    assert_eq!(
        server.uploads()[0]["files"][0]["content"],
        "fn fresh_edit() {}\n"
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review5_journal_directories_are_archived_without_replaying_content() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (_, journal, _) = review4_state_paths(&f);
    obstruct_review5_copies(&journal);
    review5_check_quiet_scans_and_edit(&f, false).await;
    assert_review5_archived_directories(&journal);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review5_receipt_directories_are_archived_without_replaying_content() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (_, _, receipt) = review4_state_paths(&f);
    obstruct_review5_copies(&receipt);
    review5_check_quiet_scans_and_edit(&f, false).await;
    assert_review5_archived_directories(&receipt);
}

#[cfg(unix)]
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review5_corrupt_journal_does_not_replay_during_an_incomplete_walk() {
    use std::os::unix::fs::PermissionsExt as _;
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let (_, journal, _) = review4_state_paths(&f);
    let unreadable = f.root.join("unreadable.rs");
    std::fs::write(&unreadable, "fn unreadable() {}\n").unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A process with permission to bypass mode bits cannot exercise this fixture.
    if std::fs::File::open(&unreadable).is_ok() {
        return;
    }
    damage_review4_copies(&journal, b"{");
    review5_check_quiet_scans_and_edit(&f, true).await;
    assert_eq!(
        std::fs::read_dir(journal.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".damaged-"))
            .count(),
        2
    );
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
    use crate::client::automatic_ingest::{read_state_copy, CheckoutIngestState};
    let Err(diagnostic) = read_state_copy::<CheckoutIngestState>(&journal) else {
        panic!("malformed journal parsed successfully");
    };
    let diagnostic = diagnostic.to_string();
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
    let diagnostic =
        crate::client::automatic_ingest::read_state_copy::<PendingScanPageReceipt>(&receipt)
            .unwrap_err()
            .to_string();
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
        resume.recv_timeout(STEP_WAIT).unwrap();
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
    tokio::time::timeout(STEP_WAIT, reached)
        .await
        .unwrap()
        .unwrap();
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    let rival = ProjectIngestLease::acquire(project);
    release.send(()).unwrap();
    assert!(rival.is_err_and(|error| is_ingest_in_progress_error(&error)));
    tokio::time::timeout(STEP_WAIT, async {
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
    tokio::time::timeout(STEP_WAIT, reached)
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

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn followup_unverified_status_preserves_the_baseline() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    with_test_clock(async {
        let f = ReviewFixture::new();
        std::fs::write(f.root.join("lib.rs"), "fn current() {}").unwrap();
        let server = f.server(FakeIndex::default()).await;
        server.scan(&f.root, f.project, f.workspace, "watch").await;
        let scan = || server.client.ingest_local(f.params(Some("watch")));
        assert_eq!(scan().await.unwrap()["server_generation_verified"], true);
        {
            let mut index = server.index.lock().unwrap();
            index.status_reply = Some("absent");
        }
        assert_eq!(scan().await.unwrap()["server_generation_verified"], false);
        let (_, readiness) =
            ContextStreamClient::best_local_index_entry(f.root.to_str().unwrap()).unwrap();
        assert!(readiness.get("server_index_attestation").is_none());
        assert!(readiness["last_verified_server_index_attestation"].is_string());
        server.index.lock().unwrap().status_reply = None;
        let checks = server.index.lock().unwrap().status_checks;
        assert_eq!(scan().await.unwrap()["server_generation_verified"], false);
        assert_eq!(server.index.lock().unwrap().status_checks, checks);
        advance_test_clock(Duration::from_secs(15));
        assert_eq!(scan().await.unwrap()["server_generation_verified"], true);
        assert_eq!(server.uploads().len(), 1);
    })
    .await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn followup_failed_empty_status_is_paced_without_holding_content() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    with_test_clock(async {
        let f = ReviewFixture::new();
        std::fs::remove_file(f.root.join("lib.rs")).unwrap();
        let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
        assert!(ContextStreamClient::reset_hash_manifest_scope(&scope));
        let server = f
            .server(FakeIndex {
                status_reply: Some("400 Bad Request"),
                ..FakeIndex::default()
            })
            .await;
        let scan = || server.client.ingest_local(f.params(Some("watch")));
        scan().await.unwrap();
        let checks = server.index.lock().unwrap().status_checks;
        assert_eq!(checks, 1);
        scan().await.unwrap();
        assert_eq!(server.index.lock().unwrap().status_checks, checks);
        server.index.lock().unwrap().status_reply = None;
        std::fs::write(f.root.join("lib.rs"), "fn new_edit() {}").unwrap();
        scan().await.unwrap();
        let uploads = server.uploads();
        let writes: Vec<_> = uploads
            .iter()
            .filter(|upload| upload["files"][0]["path"] == "lib.rs")
            .collect();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0]["files"][0]["content"], "fn new_edit() {}");
    })
    .await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn followup_retry_state_is_bounded_and_expires_on_read() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    with_test_clock(async {
        let f = ReviewFixture::new();
        let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
        let path = ContextStreamClient::hash_manifest_path(&scope)
            .unwrap()
            .with_extension("ingest-state.json");
        let start = test_clock_now_ms();
        let deletes: BTreeMap<_, _> = (0..24_000)
            .map(|i| {
                (
                    format!("gone-{i}.rs"),
                    json!({"delay_secs":15,"deadline_ms":start+15_000}),
                )
            })
            .collect();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "uncertain": ["ambiguous.rs"], "divergence": {}, "deletions": deletes
            }))
            .unwrap(),
        )
        .unwrap();
        let read_disk = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
        crate::client::automatic_ingest::read(&scope).unwrap();
        assert!(read_disk()["deletions"].as_object().unwrap().len() <= 4096);
        advance_test_clock(Duration::from_secs(31 * 60));
        crate::client::automatic_ingest::read(&scope).unwrap();
        assert!(read_disk()["deletions"].as_object().unwrap().is_empty());
        assert_eq!(read_disk()["uncertain"], json!(["ambiguous.rs"]));
    })
    .await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn followup_recreation_during_request_preparation_withdraws_the_tombstone() {
    use crate::client::automatic_ingest::{read, JournalCheckpoint};
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    let server = f
        .server(FakeIndex {
            files: BTreeMap::from([(
                "lib.rs".into(),
                std::fs::read_to_string(f.root.join("lib.rs")).unwrap(),
            )]),
            ..FakeIndex::default()
        })
        .await;
    let (reached, release) = pause_review3_journal(&scope, JournalCheckpoint::RequestPrepared);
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
                true,
                Some("watch"),
                Some(&root),
                false,
                true,
            )
            .await
    });
    tokio::time::timeout(STEP_WAIT, reached)
        .await
        .unwrap()
        .unwrap();
    std::fs::write(f.root.join("lib.rs"), "fn recreated() {}").unwrap();
    release.send(()).unwrap();
    assert_eq!(sending.await.unwrap().unwrap().deferred_paths, ["lib.rs"]);
    assert!(server.uploads().is_empty());
    assert!(server.index.lock().unwrap().files.contains_key("lib.rs"));
    let state = read(&scope).unwrap();
    assert!(!state.deletion_held("lib.rs"));
    assert!(!state.uncertain.contains("lib.rs"));
}

#[test]
fn followup_prunes_only_retired_checkout_state_without_pending_work() {
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let root = f.root.to_str().unwrap();
    let guard = ContextStreamClient::local_checkout_guard(root, f.project, f.workspace).unwrap();
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    let manifest = ContextStreamClient::hash_manifest_path(&scope).unwrap();
    let cursor_scope =
        ContextStreamClient::scan_cursor_scope(f.project, f.workspace, guard.as_deref());
    let cursor = ContextStreamClient::scan_cursor_path(root, &cursor_scope).unwrap();
    std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
    std::fs::write(&cursor, "fixture-cursor").unwrap();
    ContextStreamClient::sweep_checkout_ingest_retries(root, f.project, f.workspace);
    assert!(
        manifest.is_file(),
        "starting the watcher preserves acknowledgements"
    );
    let lease = ProjectIngestLease::acquire(f.project).unwrap();
    assert!(ContextStreamClient::prepare_checkout_retirement(root).is_err());
    drop(lease);

    let path =
        ContextStreamClient::pending_scan_receipt_path(root, f.project, f.workspace).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{}").unwrap();
    let skipped = ContextStreamClient::prepare_checkout_retirement(root)
        .unwrap()
        .unwrap();
    assert!(!skipped.state_pruned);
    drop(skipped);
    assert!(manifest.is_file() && cursor.is_file() && path.is_file());

    let (path, mut receipt) = pending_scan_receipt_fixture(
        &f.root,
        f.project,
        f.workspace,
        &HashManifestData::default(),
        &HashManifestData::default(),
        vec![],
    );
    receipt.checkout_guard = guard;
    receipt.manifest_scope = scope.clone();
    receipt.cursor_update = ScanCursorUpdate::Keep;
    ContextStreamClient::write_pending_receipt(&path, &receipt).unwrap();
    assert!(ContextStreamClient::prepare_checkout_retirement(root).is_err());
    std::fs::remove_file(&path).unwrap();
    assert!(ContextStreamClient::prepare_checkout_retirement(root).is_err());
    std::fs::remove_file(path.with_extension("backup.json")).unwrap();

    let pending = "unsettled.rs".to_string();
    crate::client::automatic_ingest::begin_post(&scope, std::iter::once(&pending)).unwrap();
    let skipped = ContextStreamClient::prepare_checkout_retirement(root)
        .unwrap()
        .unwrap();
    assert!(!skipped.state_pruned);
    drop(skipped);
    crate::client::automatic_ingest::acknowledge(&scope, std::iter::once(&pending)).unwrap();
    let retirement = ContextStreamClient::prepare_checkout_retirement(root)
        .unwrap()
        .unwrap();
    assert!(retirement.state_pruned);
    assert!(ProjectIngestLease::acquire(f.project).is_err());
    drop(retirement);
    assert!(!manifest.exists() && !cursor.exists());
    assert!(!manifest.with_extension("ingest-state.json").exists());
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review541_sender_withholds_tombstones_when_a_path_or_binding_changes() {
    use crate::client::automatic_ingest::{read, JournalCheckpoint};
    let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    for change_binding in [false, true] {
        let f = ReviewFixture::new();
        let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
        let mut manifest = ContextStreamClient::read_hash_manifest_data(&scope).expect("the manifest is readable");
        manifest.hashes.insert(
            "gone.rs".into(),
            ContextStreamClient::sha256_hex("fn gone() {}"),
        );
        ContextStreamClient::write_hash_manifest(&scope, &manifest.hashes);
        let server = f
            .server(FakeIndex {
                files: BTreeMap::from([
                    (
                        "lib.rs".into(),
                        std::fs::read_to_string(f.root.join("lib.rs")).unwrap(),
                    ),
                    ("gone.rs".into(), "fn gone() {}".into()),
                ]),
                ..FakeIndex::default()
            })
            .await;
        let (reached, release) = pause_review3_journal(&scope, JournalCheckpoint::SenderReady);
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
                    vec!["gone.rs".into(), "lib.rs".into()],
                    true,
                    Some("watch"),
                    Some(&root),
                    false,
                    true,
                )
                .await
        });
        tokio::time::timeout(STEP_WAIT, reached)
            .await
            .unwrap()
            .unwrap();
        if change_binding {
            std::fs::remove_file(f.root.join(".contextstream/config.json")).unwrap();
        } else {
            std::fs::write(f.root.join("lib.rs"), "fn recreated() {}").unwrap();
        }
        release.send(()).unwrap();
        let result = sending.await.unwrap();
        if change_binding {
            assert!(
                result.is_err_and(|error| error.to_string().contains("checkout identity changed"))
            );
        } else {
            assert_eq!(result.unwrap().deferred_paths, ["gone.rs", "lib.rs"]);
        }
        assert!(server.uploads().is_empty());
        assert_eq!(server.index.lock().unwrap().files.len(), 2);
        let state = read(&scope).unwrap();
        for path in ["gone.rs", "lib.rs"] {
            assert!(!state.deletion_held(path));
            assert!(!state.uncertain.contains(path));
        }
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review541_deletion_capacity_does_not_hold_an_untracked_path() {
    use crate::client::automatic_ingest::{begin_mutation, filter_deletions, read};
    let _env = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    with_test_clock(async {
        let f = ReviewFixture::new();
        let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
        let journal = ContextStreamClient::hash_manifest_path(&scope)
            .unwrap()
            .with_extension("ingest-state.json");
        let start = test_clock_now_ms();
        let deletions: BTreeMap<_, _> = (0..4096)
            .map(|i| {
                (
                    format!("path-{i}.rs"),
                    json!({"delay_secs":15,"deadline_ms":start+if i==0 { 1000 } else { 15000 }}),
                )
            })
            .collect();
        std::fs::write(
            &journal,
            json!({"deletions":deletions,"uncertain":[]}).to_string(),
        )
        .unwrap();

        begin_mutation(&scope, std::iter::empty(), &["overflow.rs".to_string()]).unwrap();
        let mut unrelated = vec!["unrelated.rs".to_string()];
        assert!(filter_deletions(&scope, &mut unrelated, [] as [&str; 0])
            .unwrap()
            .is_empty());
        assert_eq!(unrelated, ["unrelated.rs"]);

        advance_test_clock(Duration::from_secs(2));
        begin_mutation(&scope, std::iter::empty(), &unrelated).unwrap();
        let payload: Value = serde_json::from_slice(&std::fs::read(journal).unwrap()).unwrap();
        let timers = payload["deletions"].as_object().unwrap();
        assert_eq!(timers.len(), 4096);
        assert!(!timers.contains_key("path-0.rs") && timers.contains_key("unrelated.rs"));
        assert!(read(&scope).unwrap().deletion_held("unrelated.rs"));
    })
    .await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review541_retirement_preserves_a_receiptless_lost_post() {
    let _env = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let f = ReviewFixture::new();
    let root = f.root.to_str().unwrap();
    let scope = bound_manifest_scope(&f.root, f.project, f.workspace);
    std::fs::write(f.root.join("lib.rs"), "fn changed() {}").unwrap();
    let server = f
        .server(FakeIndex {
            lose_ack: true,
            ..FakeIndex::default()
        })
        .await;
    assert!(server
        .client
        .ingest_files_from_hook(
            f.project,
            f.workspace,
            vec![f.file("lib.rs")],
            vec![],
            true,
            Some("watch"),
            Some(root),
            false,
            true,
        )
        .await
        .is_err());
    assert_eq!(server.uploads().len(), 1);
    assert!(
        !ContextStreamClient::pending_scan_receipt_path(root, f.project, f.workspace)
            .unwrap()
            .exists()
    );
    let manifest = ContextStreamClient::hash_manifest_path(&scope).unwrap();
    let journal = manifest.with_extension("ingest-state.json");
    let before = std::fs::read(&journal).unwrap();
    let retirement = ContextStreamClient::prepare_checkout_retirement(root)
        .unwrap()
        .unwrap();
    assert!(!retirement.state_pruned);
    assert_eq!(std::fs::read(journal).unwrap(), before);
    assert!(manifest.is_file());
}

/// Commits a checkout's files as go-gitea/gitea has them: `/custom/*` ignores
/// the folder `custom/conf`, whose `app.example.ini` is tracked and is
/// re-included by a negation that Git ignore rules alone never reach. A
/// release before the selection epoch never sent that file; it did send
/// `docs/readme.md`, which sorts after it.
fn commit_gitea_custom_shape(root: &Path) {
    std::fs::write(
        root.join(".gitignore"),
        "/custom/*\n!/custom/conf/app.example.ini\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("custom/conf")).unwrap();
    std::fs::write(
        root.join("custom/conf/app.example.ini"),
        "[server]\nHTTP_PORT = 3000\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/readme.md"), DOCS_README).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.email=indexer@example.invalid", "-c", "user.name=Indexer"])
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["add", "lib.rs", ".gitignore", "docs/readme.md"]);
    git(&["add", "-f", "custom/conf/app.example.ini"]);
    git(&["commit", "-qm", "the gitea shape"]);
}

/// The contents of `docs/readme.md` in the gitea shape.
const DOCS_README: &str = "# Docs\n";

/// The file caps the automatic scans run with: a session's first init and
/// the index keeper's seed (20,000), the keeper's incremental refresh (500),
/// and the background worker the hook for hosted MCP starts (none).
const SESSION_INIT_CAP: Option<usize> = Some(20_000);
const KEEPER_INCREMENTAL_CAP: Option<usize> = Some(500);
const HOOK_WORKER_CAP: Option<usize> = None;

/// What the scans that wait for a ready index do (a session's first init,
/// the hook that indexes for hosted MCP, `setup --yes`): scan the checkout
/// unless its local index is ready, as the selection catch-up, with that
/// scan's file cap. Whether it scanned.
async fn scan_unless_ready(
    server: &FakeServer,
    root: &Path,
    project_id: Uuid,
    workspace_id: Uuid,
    max_files: Option<usize>,
) -> bool {
    if ContextStreamClient::is_project_indexed(root.to_str().unwrap()) {
        return false;
    }
    server
        .client
        .ingest_local(IngestLocalParams {
            path: root.to_string_lossy().into_owned(),
            project_id: Some(project_id),
            workspace_id: Some(workspace_id),
            background: Some(true),
            max_files,
            origin: Some(SELECTION_CATCH_UP_ORIGIN.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    true
}

/// The parameters of a scan of the fixture checkout with `origin` and cap.
fn scan_params(
    root: &Path,
    project_id: Uuid,
    workspace_id: Uuid,
    origin: Option<&str>,
    max_files: Option<usize>,
) -> IngestLocalParams {
    IngestLocalParams {
        path: root.to_string_lossy().into_owned(),
        project_id: Some(project_id),
        workspace_id: Some(workspace_id),
        background: Some(true),
        max_files,
        origin: origin.map(str::to_owned),
        ..Default::default()
    }
}

/// The paths of the files every upload so far sent.
fn uploaded_paths(server: &FakeServer) -> Vec<String> {
    server
        .uploads()
        .iter()
        .flat_map(|upload| upload["files"].as_array().cloned().unwrap_or_default())
        .filter_map(|file| file["path"].as_str().map(str::to_owned))
        .collect()
}

/// A local index entry written a minute ago by a complete scan under an
/// older file selection is not ready: the next automatic scan runs once, and
/// it sends the tracked file under an ignored folder that the older selection
/// left out (gitea's `/custom/*` with its negation). A file the hash manifest
/// already holds unchanged is not sent again. Afterwards the entry records
/// the current selection, and no second scan runs.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn an_index_from_an_older_selection_is_scanned_once_for_the_files_it_left_out() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", home.path());
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
        commit_gitea_custom_shape(&root);
        let folder = root.to_string_lossy().into_owned();
        ContextStreamClient::mutate_index_status_entry(&folder, project_id, |entry| {
            entry.insert(
                "selection_epoch".to_string(),
                json!(LOCAL_INDEX_SELECTION_EPOCH - 1),
            );
        });
        assert!(
            !ContextStreamClient::is_project_indexed(&folder),
            "an index from an older selection is not ready"
        );
        assert!(!ContextStreamClient::local_project_index_is_current(
            &folder, project_id
        ));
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

        assert!(scan_unless_ready(&server, &root, project_id, workspace_id, SESSION_INIT_CAP).await);
        let sent = uploaded_paths(&server);
        assert!(
            sent.iter().any(|path| path == "custom/conf/app.example.ini"),
            "{sent:?}"
        );
        assert!(
            !sent.iter().any(|path| path == "lib.rs"),
            "an unchanged file is not sent again: {sent:?}"
        );
        assert!(ContextStreamClient::is_project_indexed(&folder));

        let uploads = server.uploads().len();
        assert!(!scan_unless_ready(&server, &root, project_id, workspace_id, SESSION_INIT_CAP).await);
        assert_eq!(server.uploads().len(), uploads, "one scan, not one per start");
    })
    .await;
}

/// A local index entry written by a complete scan under the current file
/// selection is ready: no automatic scan runs and nothing is sent.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn an_index_from_the_current_selection_sends_nothing_extra() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", home.path());
        let project_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let root = initialize_bound_ingest_fixture(home.path(), project_id, workspace_id).unwrap();
        commit_gitea_custom_shape(&root);
        let folder = root.to_string_lossy().into_owned();
        assert!(ContextStreamClient::is_project_indexed(&folder));
        let server = FakeServer::start(project_id, workspace_id, FakeIndex::default()).await;

        assert!(!scan_unless_ready(&server, &root, project_id, workspace_id, SESSION_INIT_CAP).await);
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
    })
    .await;
}

/// A checkout bound for indexing whose local index entry an older release
/// wrote (its selection epoch is older than the current one), and the paths
/// of `files` that the fake server already holds with the same bytes.
struct CatchUpFixture {
    _home: tempfile::TempDir,
    root: std::path::PathBuf,
    project: Uuid,
    workspace: Uuid,
}

impl CatchUpFixture {
    /// The fixture checkout, with the gitea shape when `gitea`, whose hash
    /// manifest holds `indexed` (the files an older release sent) and whose
    /// entry records an older selection epoch.
    fn new(gitea: bool, indexed: &[(&str, &str)]) -> Self {
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", home.path());
        let project = Uuid::new_v4();
        let workspace = Uuid::new_v4();
        let root = initialize_bound_ingest_fixture(home.path(), project, workspace).unwrap();
        if gitea {
            commit_gitea_custom_shape(&root);
        }
        let scope = bound_manifest_scope(&root, project, workspace);
        ContextStreamClient::write_hash_manifest(
            &scope,
            &indexed
                .iter()
                .map(|(path, content)| (path.to_string(), ContextStreamClient::sha256_hex(content)))
                .collect::<std::collections::HashMap<String, String>>(),
        );
        let fixture = Self { _home: home, root, project, workspace };
        fixture.set_entry(|entry| {
            entry.insert(
                "selection_epoch".to_string(),
                json!(LOCAL_INDEX_SELECTION_EPOCH - 1),
            );
        });
        fixture
    }

    fn folder(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    fn set_entry(&self, change: impl FnOnce(&mut serde_json::Map<String, Value>)) {
        ContextStreamClient::mutate_index_status_entry(&self.folder(), self.project, change);
    }

    /// The folder's local index entry as it stands.
    fn entry(&self) -> Value {
        ContextStreamClient::best_local_index_entry(&self.folder())
            .map(|(_, entry)| entry)
            .unwrap_or(Value::Null)
    }

    /// The hashes the checkout's hash manifest holds.
    fn manifest_hashes(&self) -> std::collections::HashMap<String, String> {
        ContextStreamClient::read_hash_manifest_data(&bound_manifest_scope(
            &self.root,
            self.project,
            self.workspace,
        ))
        .expect("the manifest is readable")
        .hashes
    }

    /// The server proof the fake server gives while it holds `files` files
    /// at generation 0.
    fn server_proof(&self, files: usize) -> String {
        let mut status = primary_attestation_fixture(self.project, self.workspace, 0, 'c');
        status["indexed_files"] = json!(files);
        ContextStreamClient::committed_index_attestation(&status).unwrap()
    }
}

/// The gitea shape's files that the older release sent, with their bytes.
fn files_an_older_release_sent() -> Vec<(&'static str, &'static str)> {
    vec![
        ("lib.rs", "pub fn ready() -> bool { true }\n"),
        (".gitignore", "/custom/*\n!/custom/conf/app.example.ini\n"),
        ("docs/readme.md", DOCS_README),
    ]
}

/// An older release's capped scan can stop mid-pass, with its saved position
/// past `custom/conf/app.example.ini`, a file that release never selected.
/// The catch-up after the upgrade, with the production caps, does not resume
/// that pass: it starts a fresh one, sends the file, and only then records
/// the current selection.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn an_older_release_pass_in_progress_does_not_hide_the_left_out_file() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        for cap in [SESSION_INIT_CAP, KEEPER_INCREMENTAL_CAP] {
            let sent_before = files_an_older_release_sent();
            let f = CatchUpFixture::new(true, &sent_before);
            // The server holds what the older release sent, and the entry its
            // proof, so nothing but the left-out file differs.
            let proof = f.server_proof(sent_before.len());
            f.set_entry(|entry| {
                entry.insert("server_index_attestation".to_string(), json!(proof));
            });
            // The older release's pass, in the shape v1.0.134 saved it: its
            // position and the paths of its earlier pages.
            let guard =
                ContextStreamClient::local_checkout_guard(&f.folder(), f.project, f.workspace)
                    .unwrap();
            let cursor_scope =
                ContextStreamClient::scan_cursor_scope(f.project, f.workspace, guard.as_deref());
            let cursor = ContextStreamClient::scan_cursor_path(&f.folder(), &cursor_scope).unwrap();
            std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
            std::fs::write(
                &cursor,
                json!({"version": 3, "cursor": "docs/readme.md", "valid": true,
                       "applied_receipt_id": null})
                .to_string(),
            )
            .unwrap();
            std::fs::write(
                ContextStreamClient::scan_epoch_seen_path(&cursor),
                "\".gitignore\"\n\"docs/readme.md\"\n",
            )
            .unwrap();
            let server = FakeServer::start(
                f.project,
                f.workspace,
                FakeIndex {
                    files: sent_before
                        .iter()
                        .map(|(path, content)| (path.to_string(), content.to_string()))
                        .collect(),
                    ..FakeIndex::default()
                },
            )
            .await;
            assert!(!ContextStreamClient::is_project_indexed(&f.folder()));

            assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, cap).await);
            let sent = uploaded_paths(&server);
            assert!(
                sent.iter().any(|path| path == "custom/conf/app.example.ini"),
                "cap {cap:?}: the left-out file is sent before the selection is recorded: {sent:?}"
            );
            assert!(ContextStreamClient::is_project_indexed(&f.folder()), "cap {cap:?}");
        }
    })
    .await;
}

/// The catch-up of an index whose saved server proof is stale finds nothing
/// to send: it records the current selection and sends nothing, with the
/// session's cap and with the hook worker's (none). It does not repair the
/// index by sending every file again.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_with_nothing_to_send_records_the_selection_without_resending() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        for cap in [SESSION_INIT_CAP, HOOK_WORKER_CAP] {
            let lib = ("lib.rs", "pub fn ready() -> bool { true }\n");
            // The fixture's entry holds a proof the server no longer gives.
            let f = CatchUpFixture::new(false, &[lib]);
            let server = FakeServer::start(
                f.project,
                f.workspace,
                FakeIndex {
                    files: BTreeMap::from([(lib.0.to_string(), lib.1.to_string())]),
                    ..FakeIndex::default()
                },
            )
            .await;
            assert!(!ContextStreamClient::is_project_indexed(&f.folder()));

            assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, cap).await);
            assert!(
                server.uploads().is_empty(),
                "cap {cap:?}: an unchanged file is not sent again: {:?}",
                server.uploads()
            );
            assert!(ContextStreamClient::is_project_indexed(&f.folder()), "cap {cap:?}");
            assert!(!scan_unless_ready(&server, &f.root, f.project, f.workspace, cap).await);
        }
    })
    .await;
}

/// A catch-up whose server job outlasts the wait returns with the job still
/// running. The next run finds it settled and complete, and records the
/// current selection without walking the checkout again; no third run scans.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_server_job_outlasts_the_wait_is_recorded_when_it_settles() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        struct SoftWait(Option<std::ffi::OsString>);
        impl Drop for SoftWait {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS", value),
                    None => std::env::remove_var("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS"),
                }
            }
        }
        let _soft_wait = SoftWait(std::env::var_os("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS"));
        // The shortest wait the client allows.
        std::env::set_var("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS", "10");
        let sent_before = files_an_older_release_sent();
        let f = CatchUpFixture::new(true, &sent_before);
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: sent_before
                    .iter()
                    .map(|(path, content)| (path.to_string(), content.to_string()))
                    .collect(),
                next_job: Some(Uuid::new_v4()),
                ..FakeIndex::default()
            },
        )
        .await;

        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        let sent = uploaded_paths(&server);
        assert!(sent.iter().any(|path| path == "custom/conf/app.example.ini"), "{sent:?}");
        assert!(
            !ContextStreamClient::is_project_indexed(&f.folder()),
            "the job is still running"
        );

        server.index.lock().unwrap().job_completed = true;
        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        assert_eq!(uploaded_paths(&server), sent, "the settled run sends nothing");
        assert!(
            ContextStreamClient::is_project_indexed(&f.folder()),
            "the run that settled the complete catch-up records the selection"
        );
        assert!(
            !scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await,
            "no third walk"
        );
    })
    .await;
}

/// The file the catch-up tests below keep unchanged.
const LIB_RS: (&str, &str) = ("lib.rs", "pub fn ready() -> bool { true }\n");

/// A catch-up of a checkout larger than the session's cap, with nothing to
/// send and a saved server proof the server no longer gives: no run sends a
/// file, the index entry and the hash manifest stay as they were, and the
/// current selection is recorded only by the run that completes the pass.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_larger_than_its_cap_with_nothing_to_send_never_resends() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let cap = SESSION_INIT_CAP.unwrap();
        let f = CatchUpFixture::new(false, &[LIB_RS]);
        std::fs::create_dir_all(f.root.join("src")).unwrap();
        let mut indexed = std::collections::HashMap::from([(
            LIB_RS.0.to_string(),
            ContextStreamClient::sha256_hex(LIB_RS.1),
        )]);
        for n in 0..=cap {
            let (path, content) = (format!("src/f{n:05}.rs"), format!("// {n}\n"));
            std::fs::write(f.root.join(&path), &content).unwrap();
            indexed.insert(path, ContextStreamClient::sha256_hex(&content));
        }
        ContextStreamClient::write_hash_manifest(
            &bound_manifest_scope(&f.root, f.project, f.workspace),
            &indexed,
        );
        let (entry, manifest) = (f.entry(), f.manifest_hashes());
        let server = FakeServer::start(f.project, f.workspace, FakeIndex::default()).await;

        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
        assert_eq!(f.entry(), entry, "the first page leaves the entry as it was");
        assert_eq!(f.manifest_hashes(), manifest);
        assert!(!ContextStreamClient::is_project_indexed(&f.folder()), "the pass is not complete");

        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
        assert_eq!(f.manifest_hashes(), manifest);
        assert!(
            ContextStreamClient::is_project_indexed(&f.folder()),
            "the run that completes the pass records the selection"
        );
    })
    .await;
}

/// A catch-up whose status request fails sends nothing, leaves the index
/// entry and the hash manifest as they were, and does not record the
/// selection; the next catch-up, with the status answered, sends nothing
/// and records it.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_status_request_fails_keeps_the_index() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let f = CatchUpFixture::new(false, &[LIB_RS]);
        let (entry, manifest) = (f.entry(), f.manifest_hashes());
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: BTreeMap::from([(LIB_RS.0.to_string(), LIB_RS.1.to_string())]),
                status_reply: Some("503 Service Unavailable"),
                ..FakeIndex::default()
            },
        )
        .await;

        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some(SELECTION_CATCH_UP_ORIGIN),
                SESSION_INIT_CAP,
            ))
            .await;
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
        assert_eq!(f.entry(), entry, "a failed status request leaves the entry as it was");
        assert_eq!(f.manifest_hashes(), manifest);
        assert!(!ContextStreamClient::is_project_indexed(&f.folder()));

        server.index.lock().unwrap().status_reply = None;
        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
        assert!(ContextStreamClient::is_project_indexed(&f.folder()));
    })
    .await;
}

/// A file the catch-up reused unread, changed while the run waits for the
/// server's status answer: that run sends nothing and records nothing, and
/// the next one sends that file alone. The checkout is never sent again.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_file_changed_during_a_catch_up_status_wait_is_sent_alone() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let _settled = SettledTimestamps::hold();
        let f = CatchUpFixture::new(false, &[LIB_RS]);
        std::fs::write(f.root.join("other.rs"), "fn other() {}\n").unwrap();
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: BTreeMap::from([(LIB_RS.0.to_string(), LIB_RS.1.to_string())]),
                ..FakeIndex::default()
            },
        )
        .await;
        // A refresh records both files' stats, so the catch-up reuses them.
        server
            .client
            .ingest_local(scan_params(&f.root, f.project, f.workspace, None, None))
            .await
            .unwrap();
        f.set_entry(|entry| {
            entry.insert(
                "selection_epoch".to_string(),
                json!(LOCAL_INDEX_SELECTION_EPOCH - 1),
            );
            entry.insert(
                "server_index_attestation".to_string(),
                json!("a-proof-the-server-no-longer-gives"),
            );
        });
        let sent_before = uploaded_paths(&server).len();

        let gate = Arc::new(tokio::sync::Notify::new());
        server.index.lock().unwrap().status_gate = Some(gate.clone());
        let lib = f.root.join(LIB_RS.0);
        let mut changed = false;
        let _ = server
            .client
            .ingest_local_with_progress(
                scan_params(
                    &f.root,
                    f.project,
                    f.workspace,
                    Some(SELECTION_CATCH_UP_ORIGIN),
                    SESSION_INIT_CAP,
                ),
                |event| {
                    if matches!(event, IngestProgressEvent::ScanComplete { .. }) && !changed {
                        changed = true;
                        std::fs::write(&lib, "pub fn changed() {}\n").unwrap();
                        gate.notify_one();
                    }
                },
            )
            .await;
        assert!(changed, "the run completed its scan");
        assert_eq!(
            uploaded_paths(&server).len(),
            sent_before,
            "the run that saw the file change sends nothing"
        );
        assert!(!ContextStreamClient::is_project_indexed(&f.folder()));

        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        assert_eq!(uploaded_paths(&server)[sent_before..], ["lib.rs".to_string()]);
    })
    .await;
}

/// A catch-up that cannot read a path of the checkout never completes its
/// pass: it sends nothing, leaves the index entry and the hash manifest as
/// they were, and does not record the selection.
#[cfg(unix)]
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_with_an_unreadable_path_never_resends() {
    use std::os::unix::fs::PermissionsExt;
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let f = CatchUpFixture::new(false, &[LIB_RS]);
        let locked = f.root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("hidden.rs"), "fn hidden() {}\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        struct Unlock(std::path::PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _unlock = Unlock(locked.clone());
        if std::fs::read_dir(&locked).is_ok() {
            // This user reads any folder (root): there is no unreadable path.
            return;
        }
        let (entry, manifest) = (f.entry(), f.manifest_hashes());
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: BTreeMap::from([(LIB_RS.0.to_string(), LIB_RS.1.to_string())]),
                ..FakeIndex::default()
            },
        )
        .await;

        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
        assert_eq!(f.entry(), entry);
        assert_eq!(f.manifest_hashes(), manifest);
        assert!(!ContextStreamClient::is_project_indexed(&f.folder()));
    })
    .await;
}

/// An explicit refresh (`project(action="index")`) of an index awaiting its
/// catch-up, whose saved server proof is stale, repairs the index as it did
/// before: the catch-up's quiet path is only for the scans that wait for a
/// ready index.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn an_explicit_refresh_of_an_index_awaiting_its_catch_up_repairs_as_before() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let f = CatchUpFixture::new(false, &[LIB_RS]);
        let server = FakeServer::start(f.project, f.workspace, FakeIndex::default()).await;
        server
            .client
            .ingest_local(scan_params(&f.root, f.project, f.workspace, None, None))
            .await
            .unwrap();
        assert!(
            uploaded_paths(&server).iter().any(|path| path == "lib.rs"),
            "the repair sends the file the server lost: {:?}",
            server.uploads()
        );
    })
    .await;
}

/// A catch-up that sends nothing does not move the index's age: an index
/// between 4 and 48 hours old is refreshed when it would have been.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_that_sends_nothing_keeps_the_index_age() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let f = CatchUpFixture::new(false, &[LIB_RS]);
        // The saved proof is the one the server gives, and the index is 5.5
        // hours old.
        let proof = f.server_proof(1);
        let aged = (chrono::Utc::now() - chrono::Duration::minutes(330)).to_rfc3339();
        f.set_entry(|entry| {
            entry.insert("server_index_attestation".to_string(), json!(proof));
            entry.insert("indexed_at".to_string(), json!(aged));
        });
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: BTreeMap::from([(LIB_RS.0.to_string(), LIB_RS.1.to_string())]),
                ..FakeIndex::default()
            },
        )
        .await;

        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
        assert!(ContextStreamClient::is_project_indexed(&f.folder()));
        assert_eq!(f.entry()["indexed_at"], json!(aged));
        assert_eq!(ContextStreamClient::local_index_age_hours(&f.folder()), Some(5));
    })
    .await;
}

/// Holds `CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS` at the client's shortest
/// wait while it lives, so a run returns with its server job still running.
struct ShortestSoftWait(Option<std::ffi::OsString>);

impl ShortestSoftWait {
    fn hold() -> Self {
        let previous = std::env::var_os("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS");
        std::env::set_var("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS", "10");
        Self(previous)
    }
}

impl Drop for ShortestSoftWait {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS", value),
            None => std::env::remove_var("CONTEXTSTREAM_INGEST_SOFT_WAIT_SECONDS"),
        }
    }
}

/// A catch-up run that starts just after another one recorded the current
/// selection (a second `init` a moment later) finds the index caught up once
/// it holds the project: it scans nothing and sends nothing, although its
/// saved server proof is stale. It never goes on as an ordinary refresh.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_index_was_caught_up_meanwhile_does_nothing() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let f = CatchUpFixture::new(false, &[LIB_RS]);
        // The other run's catch-up recorded the selection.
        f.set_entry(|entry| {
            entry.insert("selection_epoch".to_string(), json!(LOCAL_INDEX_SELECTION_EPOCH));
        });
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: BTreeMap::from([(LIB_RS.0.to_string(), LIB_RS.1.to_string())]),
                ..FakeIndex::default()
            },
        )
        .await;

        server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some(SELECTION_CATCH_UP_ORIGIN),
                SESSION_INIT_CAP,
            ))
            .await
            .unwrap();
        assert!(server.uploads().is_empty(), "{:?}", server.uploads());
        assert_eq!(
            server.index.lock().unwrap().status_checks,
            0,
            "the run scans nothing, so it asks the server nothing"
        );
    })
    .await;
}

/// A catch-up whose earlier upload's server job failed settles that receipt
/// (Reset) as an automatic scan does: it keeps the index entry and the hash
/// manifest, and sends only the new or changed files, never the whole
/// checkout.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_that_settles_a_failed_receipt_sends_only_changed_files() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let _soft_wait = ShortestSoftWait::hold();
        let sent_before = files_an_older_release_sent();
        let f = CatchUpFixture::new(true, &sent_before);
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: sent_before
                    .iter()
                    .map(|(path, content)| (path.to_string(), content.to_string()))
                    .collect(),
                next_job: Some(Uuid::new_v4()),
                ..FakeIndex::default()
            },
        )
        .await;
        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        let first = uploaded_paths(&server);
        assert!(first.iter().any(|path| path == "custom/conf/app.example.ini"), "{first:?}");

        // The server job of that upload fails.
        server.index.lock().unwrap().job_failed = true;
        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some(SELECTION_CATCH_UP_ORIGIN),
                SESSION_INIT_CAP,
            ))
            .await;
        let resent = uploaded_paths(&server)[first.len()..].to_vec();
        for (path, _) in &sent_before {
            assert!(
                !resent.iter().any(|sent| sent == path),
                "the unchanged {path} is not sent again: {resent:?}"
            );
        }
        assert_ne!(f.entry(), Value::Null, "the entry is kept");
        let manifest = f.manifest_hashes();
        for (path, content) in &sent_before {
            assert_eq!(
                manifest.get(*path),
                Some(&ContextStreamClient::sha256_hex(content)),
                "the manifest keeps {path}"
            );
        }
    })
    .await;
}

/// A catch-up whose upload the server refuses keeps the index entry, which
/// still awaits its catch-up; the next run sends only new or changed files.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_upload_fails_keeps_its_entry() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let sent_before = files_an_older_release_sent();
        let f = CatchUpFixture::new(true, &sent_before);
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: sent_before
                    .iter()
                    .map(|(path, content)| (path.to_string(), content.to_string()))
                    .collect(),
                reject_upload_number: Some(1),
                ..FakeIndex::default()
            },
        )
        .await;

        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some(SELECTION_CATCH_UP_ORIGIN),
                SESSION_INIT_CAP,
            ))
            .await;
        assert_eq!(server.uploads().len(), 1, "the refused upload was sent");
        assert_ne!(f.entry(), Value::Null, "a refused upload keeps the entry");
        assert!(ContextStreamClient::local_index_awaits_selection_catch_up(&f.folder()));

        let first = uploaded_paths(&server).len();
        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        let next = uploaded_paths(&server)[first..].to_vec();
        for (path, _) in &sent_before {
            assert!(
                !next.iter().any(|sent| sent == path),
                "the unchanged {path} is not sent: {next:?}"
            );
        }
    })
    .await;
}

/// A catch-up whose server job fails after its receipt was saved keeps that
/// receipt, marked as its own: the keeper's refresh that follows (an
/// ordinary run) settles it as the catch-up's, not into a Reset that removes
/// the entry and sends every file again. That refresh sends only the file
/// the failed job did not index, and the entry and the manifest survive.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_server_job_fails_leaves_the_next_refresh_only_changed_files() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let sent_before = files_an_older_release_sent();
        let f = CatchUpFixture::new(true, &sent_before);
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: sent_before
                    .iter()
                    .map(|(path, content)| (path.to_string(), content.to_string()))
                    .collect(),
                next_job: Some(Uuid::new_v4()),
                job_failed: true,
                ..FakeIndex::default()
            },
        )
        .await;

        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some(SELECTION_CATCH_UP_ORIGIN),
                SESSION_INIT_CAP,
            ))
            .await;
        let first = uploaded_paths(&server);
        assert!(first.iter().any(|path| path == "custom/conf/app.example.ini"), "{first:?}");
        assert_ne!(f.entry(), Value::Null, "the failed catch-up keeps the entry");

        // The keeper's active refresh, an ordinary run with its cap.
        server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some("active_hot_tick"),
                SESSION_INIT_CAP,
            ))
            .await
            .unwrap();
        assert_eq!(
            uploaded_paths(&server)[first.len()..],
            ["custom/conf/app.example.ini".to_string()],
            "the refresh sends only the file the failed job did not index"
        );
        assert_ne!(f.entry(), Value::Null, "the entry survives");
        let manifest = f.manifest_hashes();
        for (path, content) in &sent_before {
            assert_eq!(
                manifest.get(*path),
                Some(&ContextStreamClient::sha256_hex(content)),
                "the manifest keeps {path}"
            );
        }
    })
    .await;
}

/// A catch-up whose server job outlasts the wait, and fails afterwards: the
/// receipt it sealed carries the catch-up, so the keeper's active refresh
/// that settles it (an ordinary run) treats it as the catch-up's. It keeps
/// the entry and the manifest, clears only the saved proof, forces no
/// rescan, and sends only the file the failed job did not index.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_job_fails_after_the_wait_leaves_the_keeper_only_changed_files() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let _soft_wait = ShortestSoftWait::hold();
        let sent_before = files_an_older_release_sent();
        let f = CatchUpFixture::new(true, &sent_before);
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: sent_before
                    .iter()
                    .map(|(path, content)| (path.to_string(), content.to_string()))
                    .collect(),
                next_job: Some(Uuid::new_v4()),
                ..FakeIndex::default()
            },
        )
        .await;
        assert!(scan_unless_ready(&server, &f.root, f.project, f.workspace, SESSION_INIT_CAP).await);
        let first = uploaded_paths(&server);
        assert!(first.iter().any(|path| path == "custom/conf/app.example.ini"), "{first:?}");

        // The job, still running when the catch-up returned, fails.
        server.index.lock().unwrap().job_failed = true;
        // The keeper's active refresh, an ordinary run with its cap, settles it.
        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some("active_hot_tick"),
                SESSION_INIT_CAP,
            ))
            .await;
        assert_eq!(
            uploaded_paths(&server)[first.len()..],
            ["custom/conf/app.example.ini".to_string()],
            "the refresh sends only the file the failed job did not index"
        );
        assert_ne!(f.entry(), Value::Null, "the entry survives");
        let manifest = f.manifest_hashes();
        for (path, content) in &sent_before {
            assert_eq!(
                manifest.get(*path),
                Some(&ContextStreamClient::sha256_hex(content)),
                "the manifest keeps {path}"
            );
        }
    })
    .await;
}

/// Writes `count` new source files the older release never sent, more than
/// one upload batch holds, and returns their paths.
fn write_new_files(root: &Path, count: usize) -> Vec<String> {
    std::fs::create_dir_all(root.join("new")).unwrap();
    (0..count)
        .map(|n| {
            let path = format!("new/n{n:02}.rs");
            std::fs::write(root.join(&path), format!("fn new_{n}() {{}}\n")).unwrap();
            path
        })
        .collect()
}

/// The paths a run uploaded after the first `before` paths, as a set.
fn uploaded_since(server: &FakeServer, before: usize) -> std::collections::BTreeSet<String> {
    uploaded_paths(server)[before..].iter().cloned().collect()
}

/// A catch-up that uploads two batches: the first batch's job fails while
/// the second is still running at the wait. Its receipt is kept: the next
/// run (the keeper's) keeps tracking the live job and sends only the failed
/// batch's files; once that job completes, a run records its files and
/// sends nothing.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_one_job_fails_while_another_runs_keeps_tracking_it() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let _soft_wait = ShortestSoftWait::hold();
        let sent_before = files_an_older_release_sent();
        let f = CatchUpFixture::new(true, &sent_before);
        let mut new_files = write_new_files(&f.root, 25);
        new_files.push("custom/conf/app.example.ini".to_string());
        let (failed_job, live_job) = (Uuid::new_v4(), Uuid::new_v4());
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: sent_before
                    .iter()
                    .map(|(path, content)| (path.to_string(), content.to_string()))
                    .collect(),
                queued_jobs: vec![failed_job, live_job],
                job_replies: BTreeMap::from([(failed_job, "failed"), (live_job, "running")]),
                ..FakeIndex::default()
            },
        )
        .await;
        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some(SELECTION_CATCH_UP_ORIGIN),
                SESSION_INIT_CAP,
            ))
            .await;
        let uploads = server.uploads();
        assert_eq!(uploads.len(), 2, "two batches: {uploads:?}");
        let batch = |n: usize| -> std::collections::BTreeSet<String> {
            uploads[n]["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|file| file["path"].as_str().unwrap().to_string())
                .collect()
        };
        let (failed_batch, live_batch) = (batch(0), batch(1));
        let before = uploaded_paths(&server).len();

        // The keeper's active refresh while the live job still runs.
        let keeper = || {
            server.client.ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some("active_hot_tick"),
                SESSION_INIT_CAP,
            ))
        };
        let _ = keeper().await;
        assert_eq!(
            uploaded_since(&server, before),
            failed_batch,
            "the refresh sends only the failed job's files, and not the live job's"
        );
        assert_ne!(f.entry(), Value::Null, "the entry survives");

        // The live job completes: a run records its files and sends nothing.
        server.index.lock().unwrap().job_replies.insert(live_job, "completed");
        let before = uploaded_paths(&server).len();
        let _ = keeper().await;
        assert!(uploaded_since(&server, before).is_empty(), "{:?}", server.uploads());
        let manifest = f.manifest_hashes();
        for path in live_batch.iter().chain(&failed_batch) {
            assert!(manifest.contains_key(path), "the manifest records {path}");
        }
        for (path, content) in &sent_before {
            assert_eq!(manifest.get(*path), Some(&ContextStreamClient::sha256_hex(content)));
        }
    })
    .await;
}

/// A catch-up whose first batch is accepted with a job and whose next
/// upload is refused leaves an unsealed receipt, which carries the catch-up
/// too. When that job fails, the next ordinary run (the keeper's) settles it
/// as the catch-up's: it keeps the entry and sends no unchanged file.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_catch_up_whose_later_upload_is_refused_leaves_a_receipt_marked_as_its_own() {
    with_test_clock(async {
        let _guard = env_test_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let _home_guard = HomeEnvGuard(std::env::var_os("HOME"));
        let sent_before = files_an_older_release_sent();
        let f = CatchUpFixture::new(true, &sent_before);
        write_new_files(&f.root, 25);
        let job = Uuid::new_v4();
        let server = FakeServer::start(
            f.project,
            f.workspace,
            FakeIndex {
                files: sent_before
                    .iter()
                    .map(|(path, content)| (path.to_string(), content.to_string()))
                    .collect(),
                queued_jobs: vec![job],
                job_replies: BTreeMap::from([(job, "failed")]),
                reject_upload_number: Some(2),
                ..FakeIndex::default()
            },
        )
        .await;
        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some(SELECTION_CATCH_UP_ORIGIN),
                SESSION_INIT_CAP,
            ))
            .await;
        assert!(server.uploads().len() >= 2, "{:?}", server.uploads());
        let before = uploaded_paths(&server).len();

        let _ = server
            .client
            .ingest_local(scan_params(
                &f.root,
                f.project,
                f.workspace,
                Some("active_hot_tick"),
                SESSION_INIT_CAP,
            ))
            .await;
        let sent = uploaded_since(&server, before);
        for (path, _) in &sent_before {
            assert!(!sent.contains(*path), "the unchanged {path} is not sent: {sent:?}");
        }
        assert_ne!(f.entry(), Value::Null, "the entry survives");
    })
    .await;
}

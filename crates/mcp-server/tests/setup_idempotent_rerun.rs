//! Regression test for issue #241:
//! Re-running plain `contextstream-mcp setup --yes` on an already configured,
//! linked, indexed, and healthy checkout is quiet and mutates zero state on
//! disk, while still running full setup when drift is present.
#![cfg(unix)]

use axum::{
    extract::{Path as AxumPath, Query},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::SystemTime,
};

const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";

async fn spawn_mock_rerun_server(
    expected_api_key: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());

    let projects: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let check_auth = move |headers: &HeaderMap| -> bool {
        headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            == Some(expected_api_key)
    };

    let list_state = Arc::clone(&projects);
    let create_state = Arc::clone(&projects);
    let get_state = Arc::clone(&projects);

    let app = Router::new()
        .route(
            "/api/v1/auth/me",
            get(move |headers: HeaderMap| async move {
                if !check_auth(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "invalid api key"})),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "data": {
                            "id": "22222222-2222-4222-8222-222222222222",
                            "email": "qa-rerun@example.test",
                            "created_at": "2026-01-01T00:00:00Z"
                        }
                    })),
                )
            }),
        )
        .route(
            "/api/v1/users/me/learning-consent",
            get(move |headers: HeaderMap| async move {
                if !check_auth(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "invalid api key"})),
                    );
                }
                (StatusCode::OK, Json(json!({"data": {"enabled": false}})))
            }),
        )
        .route(
            "/api/v1/workspaces",
            get(move |headers: HeaderMap| async move {
                if !check_auth(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "invalid api key"})),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "data": {
                            "items": [
                                {
                                    "id": WORKSPACE_ID,
                                    "name": "Testing",
                                    "created_at": "2026-01-01T00:00:00Z",
                                    "updated_at": "2026-01-01T00:00:00Z"
                                }
                            ]
                        }
                    })),
                )
            }),
        )
        .route(
            "/api/v1/workspaces/{id}",
            get(move |headers: HeaderMap, AxumPath(id): AxumPath<String>| async move {
                if !check_auth(&headers) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "invalid api key"})),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "data": {
                            "id": id,
                            "name": "Testing",
                            "created_at": "2026-01-01T00:00:00Z",
                            "updated_at": "2026-01-01T00:00:00Z"
                        }
                    })),
                )
            }),
        )
        .route(
            "/api/v1/projects",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let list_state = Arc::clone(&list_state);
                    async move {
                        if !check_auth(&headers) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"error": "invalid api key"})),
                            );
                        }
                        let page = params
                            .get("page")
                            .and_then(|raw| raw.parse::<u32>().ok())
                            .unwrap_or(1);
                        let stored = list_state.lock().unwrap().clone();
                        let total = stored.len();
                        let items = if page == 1 { stored } else { Vec::new() };
                        (
                            StatusCode::OK,
                            Json(json!({
                                "data": {
                                    "items": items,
                                    "total": total,
                                    "page": page,
                                    "page_size": 50,
                                    "total_pages": 1
                                }
                            })),
                        )
                    }
                },
            )
            .post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let create_state = Arc::clone(&create_state);
                async move {
                    if !check_auth(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "invalid api key"})),
                        );
                    }
                    let name = body
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("demo")
                        .to_string();
                    let created = json!({
                        "id": PROJECT_ID,
                        "name": name,
                        "workspace_id": WORKSPACE_ID
                    });
                    create_state.lock().unwrap().push(created.clone());
                    (StatusCode::OK, Json(json!({ "data": created })))
                }
            }),
        )
        .route(
            "/api/v1/projects/{id}",
            get(move |headers: HeaderMap, AxumPath(id): AxumPath<String>| {
                let get_state = Arc::clone(&get_state);
                async move {
                    if !check_auth(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "invalid api key"})),
                        );
                    }
                    let stored = get_state.lock().unwrap().clone();
                    if let Some(found) = stored
                        .into_iter()
                        .find(|proj| proj.get("id").and_then(Value::as_str) == Some(id.as_str()))
                    {
                        (StatusCode::OK, Json(json!({ "data": found })))
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            Json(json!({ "error": "project not found" })),
                        )
                    }
                }
            }),
        )
        .route(
            "/api/v1/harness-readiness/status",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    if !check_auth(&headers) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "invalid api key"})),
                        );
                    }
                    let installation_id = params.get("installation_id").cloned().unwrap_or_default();
                    let harness_id = params.get("harness_id").cloned().unwrap_or_default();
                    (
                        StatusCode::OK,
                        Json(json!({
                            "success": true,
                            "data": {
                                "event_schema_version": 1,
                                "installation_id": installation_id,
                                "harness_id": harness_id,
                                "evidence": []
                            }
                        })),
                    )
                },
            ),
        )
        .route(
            "/api/v1/harness-readiness/events",
            post(|| async {
                (
                    StatusCode::OK,
                    Json(json!({"success": true, "data": {"accepted": true}})),
                )
            }),
        );

    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (api_url, join)
}

fn init_git_repo(path: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "qa@example.test"][..],
        &["config", "user.name", "QA"][..],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(path)
            .status()
            .unwrap()
            .success());
    }
    std::fs::write(path.join(".gitkeep"), "").unwrap();
    for args in [&["add", ".gitkeep"][..], &["commit", "-qm", "init"][..]] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(path)
            .status()
            .unwrap()
            .success());
    }
}

fn stop_spawned_watch_helper_if_any(home: &Path) {
    for rel in [
        ".contextstream/watch.heartbeat.json",
        ".contextstream/watch/heartbeat.json",
    ] {
        let heartbeat = home.join(rel);
        if let Ok(raw) = std::fs::read_to_string(heartbeat) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(pid) = parsed.get("pid").and_then(Value::as_u64) {
                    let _ = Command::new("kill")
                        .args(["-TERM", &pid.to_string()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }
}

/// Aider files in the home directory and the project, backups included.
fn aider_files(home: &Path, project: &Path) -> Vec<String> {
    let mut found: Vec<String> = [home, project]
        .iter()
        .flat_map(|root| std::fs::read_dir(root).unwrap().flatten())
        .filter(|entry| entry.file_name().to_string_lossy().contains("aider"))
        .map(|entry| entry.path().display().to_string())
        .collect();
    found.sort();
    found
}

fn run_setup_yes(home: &Path, cwd: &Path, extra_args: Vec<String>) -> std::process::Output {
    let mut args = vec!["setup".to_string(), "--yes".to_string()];
    args.extend(extra_args);
    run_cli(home, cwd, args)
}

fn run_cli(home: &Path, cwd: &Path, args: Vec<String>) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CONTEXTSTREAM_NO_BROWSER", "1")
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("NO_COLOR", "1")
        .env_remove("CONTEXTSTREAM_API_KEY")
        .env_remove("CONTEXTSTREAM_API_URL")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn snapshot_files(paths: &[PathBuf]) -> Vec<(PathBuf, SystemTime, Vec<u8>)> {
    paths
        .iter()
        .map(|path| {
            let meta = std::fs::metadata(path)
                .unwrap_or_else(|e| panic!("expected {} to exist: {e}", path.display()));
            let mtime = meta.modified().unwrap();
            let bytes = std::fs::read(path).unwrap();
            (path.clone(), mtime, bytes)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_yes_rerun_on_healthy_indexed_project_is_quiet_and_mutates_nothing() {
    const SECRET: &str = "cs_test_setup_idempotent_rerun_241";
    let (api_url, server) = spawn_mock_rerun_server(SECRET).await;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("qa-proj-c1");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    init_git_repo(&project);

    // Save credentials via `configure --api-key-stdin`, matching #241 reproduction.
    let cfg_home = home.clone();
    let cfg_url = api_url.clone();
    tokio::task::spawn_blocking(move || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["configure", "--api-key-stdin"])
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("HOME", &cfg_home)
            .env("USERPROFILE", &cfg_home)
            .env("CONTEXTSTREAM_API_URL", &cfg_url)
            .env("NO_COLOR", "1")
            .current_dir(&cfg_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{SECRET}\n").as_bytes())
            .unwrap();
        assert!(child.wait_with_output().unwrap().status.success());
    })
    .await
    .unwrap();

    // Play a healthy running sync bridge: it holds the singleton lock and
    // publishes a fresh heartbeat. That keeps setup from launching a real
    // watcher, and lets us see that setup asks the bridge to reload once the
    // checkout is mapped (#306): otherwise the bridge only finds a new checkout
    // on its next two-minute pass.
    std::fs::create_dir_all(home.join(".contextstream")).unwrap();
    let bridge_lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.join(".contextstream/watch.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&bridge_lock).unwrap();
    // The cleanup at the end signals the pid in the heartbeat, so it names a
    // harmless stand-in process, never this one.
    let mut stand_in_bridge = Command::new("sleep").arg("300").spawn().unwrap();
    std::fs::write(
        home.join(".contextstream/watch.heartbeat.json"),
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "role": "hosted_sync_bridge",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": stand_in_bridge.id(),
            "owner_id": "44444444-4444-4444-8444-444444444444",
            "target_count": 1,
            "refreshed_at": chrono::Utc::now().to_rfc3339(),
        }))
        .unwrap(),
    )
    .unwrap();
    let reload_request = home.join(".contextstream/watch.reload");
    assert!(!reload_request.exists());

    // 1. Initial `setup --yes --editors=claude --workspace-id=...`.
    let first_home = home.clone();
    let first_proj = project.clone();
    let first_out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args([
                "setup",
                "--yes",
                "--editors=claude",
                &format!("--workspace-id={WORKSPACE_ID}"),
            ])
            .env("HOME", &first_home)
            .env("USERPROFILE", &first_home)
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1")
            .env_remove("CONTEXTSTREAM_API_KEY")
            .env_remove("CONTEXTSTREAM_API_URL")
            .current_dir(&first_proj)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        first_out.status.success(),
        "initial setup failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&first_out.stdout),
        String::from_utf8_lossy(&first_out.stderr)
    );

    assert!(
        reload_request.is_file(),
        "setup must ask a running sync bridge to reload once the checkout is mapped"
    );

    // Add a tracked content file (`README.md`) and record a completed local index
    // at current HEAD in `~/.contextstream/indexed-projects.json`.
    std::fs::write(project.join("README.md"), "# demo\n").unwrap();
    assert!(Command::new("git")
        .args(["add", "README.md"])
        .current_dir(&project)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["commit", "-qm", "add readme"])
        .current_dir(&project)
        .status()
        .unwrap()
        .success());
    let head_sha = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&project)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let canonical_project = std::fs::canonicalize(&project).unwrap();
    let indexed_projects_path = home.join(".contextstream/indexed-projects.json");
    std::fs::write(
        &indexed_projects_path,
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "projects": {
                canonical_project.to_string_lossy().to_string(): {
                    "project_id": PROJECT_ID,
                    "indexed_at": chrono::Utc::now().to_rfc3339(),
                    "indexed_commit": head_sha,
                    "selection_epoch": mcp_client::client::LOCAL_INDEX_SELECTION_EPOCH
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let watched_paths = vec![
        home.join(".contextstream/credentials.json"),
        home.join(".contextstream/installation.json"),
        home.join(".contextstream/setup-transport-mode"),
        home.join(".claude.json"),
        home.join(".claude/CLAUDE.md"),
        home.join(".claude/settings.json"),
        indexed_projects_path.clone(),
        project.join(".contextstream/config.json"),
        project.join(".mcp.json"),
        project.join(".claude/rules/contextstream.md"),
    ];
    let before = snapshot_files(&watched_paths);
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    // 2. Re-run plain `contextstream-mcp setup --yes`: must be quiet and mutate nothing.
    let rerun_home = home.clone();
    let rerun_proj = project.clone();
    let rerun_out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["setup", "--yes"])
            .env("HOME", &rerun_home)
            .env("USERPROFILE", &rerun_home)
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1")
            .env_remove("CONTEXTSTREAM_API_KEY")
            .env_remove("CONTEXTSTREAM_API_URL")
            .current_dir(&rerun_proj)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let rerun_stdout = String::from_utf8_lossy(&rerun_out.stdout);
    let rerun_stderr = String::from_utf8_lossy(&rerun_out.stderr);
    assert!(
        rerun_out.status.success(),
        "rerun setup --yes failed:\nstdout:\n{rerun_stdout}\nstderr:\n{rerun_stderr}"
    );
    assert!(
        rerun_stdout.contains("already set up and healthy"),
        "expected concise healthy confirmation, got:\n{rerun_stdout}"
    );
    for noisy in [
        "CONTEXTSTREAM SETUP",
        "DATA AND PRIVACY",
        "Indexing in the background",
        "Restart Claude Code",
    ] {
        assert!(
            !rerun_stdout.contains(noisy),
            "healthy re-run should omit onboarding noise {noisy:?}, got:\n{rerun_stdout}"
        );
    }

    let after = snapshot_files(&watched_paths);
    for ((path, before_mtime, before_bytes), (_, after_mtime, after_bytes)) in
        before.iter().zip(after.iter())
    {
        assert_eq!(
            before_bytes,
            after_bytes,
            "healthy re-run mutated contents of {}",
            path.display()
        );
        assert_eq!(
            before_mtime,
            after_mtime,
            "healthy re-run touched mtime of {}",
            path.display()
        );
    }

    // 2b. A bootstrap script passes the same flags every time. When each one names
    // what is already saved, the re-run is just as quiet and changes nothing (#298).
    let flags_home = home.clone();
    let flags_proj = project.clone();
    let same_flags = vec![
        "--editors=claude".to_string(),
        format!("--workspace-id={WORKSPACE_ID}"),
        format!("--project-path={}", project.display()),
        format!("--project-id={PROJECT_ID}"),
    ];
    let flags_out =
        tokio::task::spawn_blocking(move || run_setup_yes(&flags_home, &flags_proj, same_flags))
            .await
            .unwrap();
    let flags_stdout = String::from_utf8_lossy(&flags_out.stdout);
    assert!(
        flags_out.status.success(),
        "same-flags re-run failed:\nstdout:\n{flags_stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&flags_out.stderr)
    );
    assert!(
        flags_stdout.contains("already set up and healthy"),
        "expected the concise confirmation for matching flags, got:\n{flags_stdout}"
    );
    for noisy in [
        "CONTEXTSTREAM SETUP",
        "DATA AND PRIVACY",
        "Indexing in the background",
        "Restart Claude Code",
    ] {
        assert!(
            !flags_stdout.contains(noisy),
            "a re-run with matching flags should omit {noisy:?}, got:\n{flags_stdout}"
        );
    }
    let after_flags = snapshot_files(&watched_paths);
    for ((path, before_mtime, before_bytes), (_, after_mtime, after_bytes)) in
        before.iter().zip(after_flags.iter())
    {
        assert_eq!(
            before_bytes,
            after_bytes,
            "a re-run with matching flags mutated {}",
            path.display()
        );
        assert_eq!(
            before_mtime,
            after_mtime,
            "a re-run with matching flags touched mtime of {}",
            path.display()
        );
    }

    // 2c. A flag that differs from what is saved is a request for a change, so the
    // quick confirmation must not swallow it.
    let other_workspace = "99999999-9999-4999-8999-999999999999";
    for different in [
        format!("--workspace-id={other_workspace}"),
        // Last: the full setup it triggers adds a second editor. (A different
        // `--project-name` is not tried here: it asks setup to create a
        // separate project, which this mock API answers with the same id.)
        "--editors=claude,codex".to_string(),
    ] {
        let diff_home = home.clone();
        let diff_proj = project.clone();
        let flag = different.clone();
        let diff_out =
            tokio::task::spawn_blocking(move || run_setup_yes(&diff_home, &diff_proj, vec![flag]))
                .await
                .unwrap();
        let diff_stdout = String::from_utf8_lossy(&diff_out.stdout);
        assert!(
            !diff_stdout.contains("already set up and healthy"),
            "{different} differs from the saved state and must not be reported as healthy:\n{diff_stdout}"
        );
        assert!(
            diff_stdout.contains("CONTEXTSTREAM SETUP"),
            "{different} should run the full setup, got:\n{diff_stdout}"
        );
    }

    // 2d. If the helper binary that every managed hook calls vanishes, the hook
    // entries still look installed and every hook fails silently. doctor must
    // say so, and `doctor --repair` must put the binary back (#296).
    let managed_binary = home.join(".contextstream/bin/contextstream-mcp");
    assert!(
        managed_binary.is_file(),
        "setup installs the helper binary that hooks run"
    );
    std::fs::remove_file(&managed_binary).unwrap();
    let doctor_home = home.clone();
    let doctor_proj = project.clone();
    let doctor_out = tokio::task::spawn_blocking(move || {
        run_cli(&doctor_home, &doctor_proj, vec!["doctor".to_string()])
    })
    .await
    .unwrap();
    let doctor_stdout = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(
        doctor_stdout.contains("every hook fails silently")
            && doctor_stdout.contains("contextstream-mcp is missing"),
        "doctor must flag the missing helper binary, got:\n{doctor_stdout}"
    );
    assert!(
        !doctor_out.status.success(),
        "a missing helper binary is a failing check"
    );
    let repair_home = home.clone();
    let repair_proj = project.clone();
    let repair_out = tokio::task::spawn_blocking(move || {
        run_cli(
            &repair_home,
            &repair_proj,
            vec!["doctor".to_string(), "--repair".to_string()],
        )
    })
    .await
    .unwrap();
    assert!(
        managed_binary.is_file(),
        "doctor --repair reinstalls the helper binary:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&repair_out.stdout),
        String::from_utf8_lossy(&repair_out.stderr)
    );
    let after_repair_home = home.clone();
    let after_repair_proj = project.clone();
    let after_repair = tokio::task::spawn_blocking(move || {
        run_cli(
            &after_repair_home,
            &after_repair_proj,
            vec!["doctor".to_string()],
        )
    })
    .await
    .unwrap();
    assert!(
        !String::from_utf8_lossy(&after_repair.stdout).contains("every hook fails silently"),
        "doctor is clean about the helper once it is back:\n{}",
        String::from_utf8_lossy(&after_repair.stdout)
    );

    // 3. Introducing drift (deleting the project rules file) disables the short-circuit and self-heals.
    std::fs::remove_file(project.join("README.md")).unwrap();
    std::fs::remove_file(project.join(".claude/rules/contextstream.md")).unwrap();
    let heal_home = home.clone();
    let heal_proj = project.clone();
    let heal_out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_contextstream-mcp"))
            .args(["setup", "--yes"])
            .env("HOME", &heal_home)
            .env("USERPROFILE", &heal_home)
            .env("CONTEXTSTREAM_NO_BROWSER", "1")
            .env("CONTEXTSTREAM_WATCH", "0")
            .env("NO_COLOR", "1")
            .env_remove("CONTEXTSTREAM_API_KEY")
            .env_remove("CONTEXTSTREAM_API_URL")
            .current_dir(&heal_proj)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    // A real `setup --yes` for Aider, then `uninstall`: nothing of the Aider
    // setup may remain, backups included (#322).
    let aider_before: Vec<String> = aider_files(&home, &project);
    let aider_home = home.clone();
    let aider_proj = project.clone();
    let aider_setup = tokio::task::spawn_blocking(move || {
        run_setup_yes(
            &aider_home,
            &aider_proj,
            vec![
                "--editors=aider".to_string(),
                format!("--workspace-id={WORKSPACE_ID}"),
            ],
        )
    })
    .await
    .unwrap();
    assert!(
        aider_setup.status.success(),
        "aider setup failed:\n{}{}",
        String::from_utf8_lossy(&aider_setup.stdout),
        String::from_utf8_lossy(&aider_setup.stderr)
    );
    let with_aider = aider_files(&home, &project);
    assert!(
        with_aider
            .iter()
            .any(|path| path.ends_with(".aider.conf.yml")),
        "setup should write the aider configs: {with_aider:?}"
    );
    let aider_home = home.clone();
    let aider_proj = project.clone();
    let aider_uninstall = tokio::task::spawn_blocking(move || {
        run_cli(
            &aider_home,
            &aider_proj,
            vec!["uninstall".to_string(), "--editors=aider".to_string()],
        )
    })
    .await
    .unwrap();
    assert_eq!(
        aider_files(&home, &project),
        aider_before,
        "uninstall left aider files behind:\n{}{}",
        String::from_utf8_lossy(&aider_uninstall.stdout),
        String::from_utf8_lossy(&aider_uninstall.stderr)
    );
    stop_spawned_watch_helper_if_any(&home);
    server.abort();
    drop(bridge_lock);
    let _ = stand_in_bridge.kill();
    let _ = stand_in_bridge.wait();

    assert!(
        heal_out.status.success(),
        "self-healing setup --yes failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&heal_out.stdout),
        String::from_utf8_lossy(&heal_out.stderr)
    );
    assert!(
        project.join(".claude/rules/contextstream.md").is_file(),
        "drifted project must run full setup and recreate the project rules file"
    );
}

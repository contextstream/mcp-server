//! The search tool's preflight keeps to its budget (750 ms) while another
//! process holds the machine's index registry, which the preflight marks
//! before it repairs the checkout's index; and the repairs a search starts
//! leave the server's async workers free while they wait for it.
use super::*;

/// The home of a test run by [`in_a_home_of_its_own`].
const TEST_DIR: &str = "CONTEXTSTREAM_PREFLIGHT_WAIT_TEST_DIR";

/// Run test `name` of this module again in a process whose home is a folder
/// of its own: the machine's index registry the test holds is then its own.
/// True in that process, where the test then runs; false here, once it
/// passed there.
fn in_a_home_of_its_own(name: &str) -> bool {
    if std::env::var_os(TEST_DIR).is_some() {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    // First on the process's `PATH`: where a test may put a stand-in for git
    // (see `watch_git`). The machine's git is `REAL_GIT`.
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    let real_git = path
        .iter()
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git is installed");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("domains::search::preflight_wait_tests::{name}"),
            "--nocapture",
        ])
        .env(TEST_DIR, dir.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env(crate::TEST_HOME_MARK, &home)
        .env(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(path)).unwrap(),
        )
        .env("REAL_GIT", real_git)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{name}:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Put a stand-in for git first on the `PATH` of this test's process (run by
/// [`in_a_home_of_its_own`]): the machine's git answers every call, and each
/// `git rev-parse HEAD` leaves a file in `marks` named after the checkout it
/// was run in. Called before the test starts a process, so no descriptor
/// writing the stand-in is open when git is run.
fn watch_git(marks: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(marks).unwrap();
    let dir = PathBuf::from(std::env::var_os(TEST_DIR).unwrap());
    let stand_in = dir.join("bin").join("git");
    std::fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\nif [ \"$1\" = rev-parse ] && [ \"$2\" = HEAD ]; then\n  here=$(pwd -P)\n  : > '{}/'\"${{here##*/}}\"\nfi\nexec \"$REAL_GIT\" \"$@\"\n",
            marks.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A committed checkout at `repo` bound to a project, as `connect` leaves
/// one. Its canonical root, its project and its workspace.
fn bound_checkout(repo: &Path) -> (String, Uuid, Uuid) {
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    std::fs::create_dir_all(repo.join(".contextstream")).unwrap();
    git(&["init", "-q"]);
    std::fs::write(repo.join("lib.rs"), "pub fn ready() {}\n").unwrap();
    git(&["add", "lib.rs"]);
    git(&["commit", "-qm", "init"]);
    let marker = repo.join(".git").join("contextstream");
    std::fs::create_dir_all(&marker).unwrap();
    let fingerprint = format!("git-common-dir-v1:{}", Uuid::new_v4());
    std::fs::write(marker.join("repository-id"), &fingerprint).unwrap();
    let root = std::fs::canonicalize(repo).unwrap();
    let (project, workspace) = (Uuid::new_v4(), Uuid::new_v4());
    std::fs::write(
        repo.join(".contextstream").join("config.json"),
        serde_json::to_vec(&serde_json::json!({
            "workspace_id": workspace,
            "project_id": project,
            "checkout_root": root,
            "repository_fingerprint": fingerprint,
        }))
        .unwrap(),
    )
    .unwrap();
    (root.to_string_lossy().into_owned(), project, workspace)
}

/// A bound checkout this machine has no index of. The search tool's
/// preflight marks it as being indexed in the machine's index registry and
/// leaves the repair to a background run. Another process holds the
/// registry's lock for the whole preflight: the preflight returns within its
/// budget all the same, and the search goes on.
#[tokio::test]
async fn the_search_preflight_keeps_its_budget_while_the_index_registry_is_held() {
    if !in_a_home_of_its_own(
        "the_search_preflight_keeps_its_budget_while_the_index_registry_is_held",
    ) {
        return;
    }
    let dir = PathBuf::from(std::env::var_os(TEST_DIR).unwrap());
    let (root, project_id, _) = bound_checkout(&dir.join("repo"));
    let state = dir.join("home").join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(state.join(".indexed-projects.json.lock"))
        .unwrap();
    held.try_lock()
        .expect("the other process takes the registry");
    let client = ContextStreamClient::new(mcp_types::Config {
        // Nothing answers there: a request fails at once.
        api_url: "http://127.0.0.1:9".to_string(),
        api_key: Some("test-key".to_string()),
        ..Default::default()
    });

    let started = Instant::now();
    let status = maybe_repair_active_index_before_search(
        &client,
        None,
        None,
        Some(project_id),
        None,
        None,
        Some(&root),
        &[],
    )
    .await;
    let took = started.elapsed();
    drop(held);

    assert!(status.attempted, "{status:?}");
    assert_eq!(status.reason.as_deref(), Some("missing"), "{status:?}");
    // A wait for the registry that ignored the preflight's budget lasts 10 s;
    // the bound sits far below that, and above what a busy host adds to the
    // preflight's 750 ms.
    assert!(
        took < Duration::from_millis(2500),
        "the preflight took {took:?} with the registry held"
    );
}

/// A search that finds a checkout's index behind starts a repair of the file
/// in the background, on the MCP server's runtime. Another process holds the
/// machine's index registry, which a repair waits for (up to 10 s) once it
/// has read the checkout's HEAD. Two such repairs, of two checkouts, run on
/// a server with two async workers: a third tool call on the same server
/// still answers at once, because the repairs wait off those workers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repairs_waiting_for_the_index_registry_leave_the_servers_workers_free() {
    if !in_a_home_of_its_own(
        "repairs_waiting_for_the_index_registry_leave_the_servers_workers_free",
    ) {
        return;
    }
    let dir = PathBuf::from(std::env::var_os(TEST_DIR).unwrap());
    let marks = dir.join("marks");
    watch_git(&marks);
    let checkouts = [
        bound_checkout(&dir.join("repo-a")),
        bound_checkout(&dir.join("repo-b")),
    ];
    let state = dir.join("home").join(".contextstream");
    std::fs::create_dir_all(&state).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(state.join(".indexed-projects.json.lock"))
        .unwrap();
    held.try_lock()
        .expect("the other process takes the registry");
    let client = ContextStreamClient::new(mcp_types::Config {
        // Nothing answers there: a request fails at once.
        api_url: "http://127.0.0.1:9".to_string(),
        api_key: Some("test-key".to_string()),
        ..Default::default()
    });

    for (root, project_id, workspace_id) in &checkouts {
        spawn_targeted_reingest(
            client.clone(),
            *project_id,
            *workspace_id,
            root.clone(),
            format!("{root}/lib.rs"),
        );
    }
    // Both repairs have read their checkout's HEAD, after which each goes to
    // the registry with nothing to wait for in between. The test's own
    // thread waits here, not a worker, and with no timer, which a runtime
    // whose workers are all held would not fire.
    let waiting = Instant::now();
    while !(marks.join("repo-a").exists() && marks.join("repo-b").exists()) {
        assert!(
            waiting.elapsed() < Duration::from_secs(60),
            "the repairs did not read their checkouts' HEAD"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let started = Instant::now();
    tokio::spawn(async {}).await.unwrap();
    let took = started.elapsed();
    drop(held);

    // Repairs that waited on the workers would hold both for the registry's
    // 10 s wait; the bound sits far below that.
    assert!(
        took < Duration::from_secs(1),
        "a third tool call waited {took:?} for the server's workers"
    );
}

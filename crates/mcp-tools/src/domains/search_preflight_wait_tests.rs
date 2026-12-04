//! The search tool's preflight keeps to its budget (750 ms) while another
//! process holds the machine's index registry, which the preflight marks
//! before it repairs the checkout's index.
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

/// A committed checkout at `repo` bound to a project, as `connect` leaves
/// one. Its canonical root and its project.
fn bound_checkout(repo: &Path) -> (String, Uuid) {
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
    let project = Uuid::new_v4();
    std::fs::write(
        repo.join(".contextstream").join("config.json"),
        serde_json::to_vec(&serde_json::json!({
            "workspace_id": Uuid::new_v4(),
            "project_id": project,
            "checkout_root": root,
            "repository_fingerprint": fingerprint,
        }))
        .unwrap(),
    )
    .unwrap();
    (root.to_string_lossy().into_owned(), project)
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
    let (root, project_id) = bound_checkout(&dir.join("repo"));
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

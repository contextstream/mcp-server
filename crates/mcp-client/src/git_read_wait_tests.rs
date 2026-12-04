// The indexer reads a checkout's Git state (its remote, HEAD, branch, whether it is dirty) with
// a bound, so a git that hangs cannot hold it. On a busy host git can take seconds to start: a
// read cut off sooner made a bound checkout lose its remote identity, or look like a repository
// with no commit yet, whose branch and dirty state were then not read at all. Here a stand-in
// runs before git and waits where the test says, as such a host does.
use super::*;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

fn git(repo: &Path, args: &[&str]) {
    let status = StdCommand::new("git")
        .args(["-c", "init.defaultBranch=main", "-c", "user.name=Test"])
        .args([
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

struct BoundCheckout {
    dir: tempfile::TempDir,
    root: String,
    project_id: Uuid,
    workspace_id: Uuid,
}

/// A Git checkout on `main` with one commit and an untracked file, bound to a project. With
/// `remote`, the binding records the repository's remote identity, which every read of the
/// checkout checks again.
fn bound_checkout(remote: Option<&str>) -> BoundCheckout {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(root.join(".contextstream")).unwrap();
    git(&root, &["init", "--quiet"]);
    std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
    git(&root, &["add", "main.rs"]);
    git(&root, &["commit", "--quiet", "-m", "init"]);
    std::fs::write(root.join("extra.rs"), "pub fn extra() {}\n").unwrap();
    let marker_dir = root.join(".git").join("contextstream");
    std::fs::create_dir_all(&marker_dir).unwrap();
    let fingerprint = format!("git-common-dir-v1:{}", Uuid::new_v4());
    std::fs::write(marker_dir.join("repository-id"), &fingerprint).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let (project_id, workspace_id) = (Uuid::new_v4(), Uuid::new_v4());
    let mut config = serde_json::json!({
        "workspace_id": workspace_id,
        "project_id": project_id,
        "checkout_root": root,
        "repository_fingerprint": fingerprint,
    });
    if let Some(remote) = remote {
        git(&root, &["remote", "add", "origin", remote]);
        config["repository_remote_identity"] =
            serde_json::json!(ContextStreamClient::normalize_git_remote_identity(remote).unwrap());
    }
    std::fs::write(
        root.join(".contextstream").join("config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    BoundCheckout {
        dir,
        root: root.to_string_lossy().into_owned(),
        project_id,
        workspace_id,
    }
}

impl BoundCheckout {
    /// Read the checkout with its Git state read through a stand-in: `sh` runs `script` (where
    /// `$1` is git's first argument), and then git answers as it does. `wait` is how long a read
    /// waits for it, when not the indexer's own wait.
    fn read_through(
        &self,
        script: &str,
        wait: Option<Duration>,
    ) -> Result<Option<LocalCheckoutSnapshot>> {
        let stand_in = self.dir.path().join("stand-in-git.sh");
        std::fs::write(&stand_in, format!("{script}\nexec git \"$@\"\n")).unwrap();
        GIT_READ_STAND_IN.with(|git| {
            *git.borrow_mut() = Some((OsString::from("sh"), vec![stand_in.into_os_string()]));
        });
        GIT_READ_WAIT_STAND_IN.with(|git| git.set(wait));
        let read = ContextStreamClient::local_checkout_snapshot(
            &self.root,
            self.project_id,
            self.workspace_id,
        );
        GIT_READ_STAND_IN.with(|git| *git.borrow_mut() = None);
        GIT_READ_WAIT_STAND_IN.with(|git| git.set(None));
        read
    }
}

/// A gate a stand-in for git waits at until the test opens it. The stand-in says when it has
/// come to the gate, so the test holds it shut for as long as it chooses after that.
struct Gate {
    reached: PathBuf,
    open: PathBuf,
}

impl Gate {
    fn new(dir: &Path) -> Self {
        Self {
            reached: dir.join("gate-reached"),
            open: dir.join("gate-open"),
        }
    }

    /// The shell lines of a stand-in that waits at the gate.
    fn wait(&self) -> String {
        format!(
            ": > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done",
            self.reached.display(),
            self.open.display()
        )
    }

    /// Wait until the stand-in has come to the gate, hold the gate shut for longer than the
    /// 300 ms a read used to wait for git, then open it.
    fn hold_then_open(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !self.reached.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(400));
        std::fs::write(&self.open, "").unwrap();
    }
}

/// The remote identity a binding records is read again on every read of the checkout, and git
/// answers that read late (the test holds it at a gate for longer than a read used to wait):
/// the checkout keeps its identity.
#[test]
fn a_bound_checkout_keeps_its_remote_identity_when_git_answers_late() {
    let remote = "https://example.com/acme/widgets.git";
    let checkout = bound_checkout(Some(remote));
    let gate = Gate::new(checkout.dir.path());
    let script = format!(r#"case "$1" in config) {} ;; esac"#, gate.wait());
    let read = std::thread::scope(|scope| {
        let reading = scope.spawn(|| checkout.read_through(&script, None));
        gate.hold_then_open();
        reading.join().unwrap()
    });
    let snapshot = read
        .unwrap_or_else(|error| panic!("the checkout was not read: {error}"))
        .expect("a bound checkout");
    assert_eq!(
        snapshot.provenance.repository_identity,
        ContextStreamClient::normalize_git_remote_identity(remote)
    );
}

/// Git answers what HEAD is late (the test holds it at a gate for longer than a read used to
/// wait): the checkout is still one with a commit, on its branch, with an untracked file, not a
/// repository with no commit yet.
#[test]
fn a_checkout_keeps_its_head_branch_and_dirty_state_when_git_answers_late() {
    let checkout = bound_checkout(None);
    let gate = Gate::new(checkout.dir.path());
    let script = format!(r#"case "$1" in rev-parse) {} ;; esac"#, gate.wait());
    let read = std::thread::scope(|scope| {
        let reading = scope.spawn(|| checkout.read_through(&script, None));
        gate.hold_then_open();
        reading.join().unwrap()
    });
    let provenance = read
        .unwrap_or_else(|error| panic!("the checkout was not read: {error}"))
        .expect("a bound checkout")
        .provenance;
    assert!(
        provenance.git_commit_sha.is_some(),
        "a late HEAD was read as no commit: {provenance:?}"
    );
    assert_eq!(provenance.git_branch.as_deref(), Some("main"));
    assert_eq!(provenance.git_ref_kind, "branch");
    assert_eq!(provenance.dirty, Some(true));
}

/// Git does not answer what HEAD is within the wait. What HEAD is was not read: the checkout is
/// not read at all (it is read again on the next run), rather than read as a repository with
/// no commit, whose uploads would carry no branch and no dirty state.
#[test]
fn a_checkout_whose_git_does_not_answer_is_not_read_as_one_with_no_commit() {
    let checkout = bound_checkout(None);
    let read = checkout.read_through(
        r#"case "$1" in rev-parse) exec sleep 30 ;; esac"#,
        Some(Duration::from_secs(1)),
    );
    match read {
        Err(error) => assert!(error.to_string().contains("could not be read"), "{error}"),
        Ok(snapshot) => panic!(
            "an unanswered HEAD was read as {:?}",
            snapshot.map(|snapshot| snapshot.provenance)
        ),
    }
}

/// Whether the checkout is dirty, its commit's time and its default branch may stay unknown,
/// and git that does not answer them leaves them unknown. Their reads keep the short wait they
/// always had, so a checkout whose `git status` never answers is read as quickly as before,
/// with its commit and branch.
#[test]
fn unanswered_status_commit_time_and_default_branch_do_not_hold_up_a_checkout_read() {
    let checkout = bound_checkout(None);
    let started = std::time::Instant::now();
    let provenance = checkout
        .read_through(
            r#"case "$1" in
  status|show) exec sleep 600 ;;
  symbolic-ref) [ "$4" = refs/remotes/origin/HEAD ] && exec sleep 600 ;;
esac"#,
            None,
        )
        .unwrap_or_else(|error| panic!("the checkout was not read: {error}"))
        .expect("a bound checkout")
        .provenance;
    let took = started.elapsed();
    assert!(provenance.git_commit_sha.is_some(), "{provenance:?}");
    assert_eq!(provenance.git_branch.as_deref(), Some("main"));
    assert_eq!(provenance.dirty, None);
    assert_eq!(provenance.git_commit_timestamp, None);
    assert_eq!(provenance.is_default_branch, None);
    // A read that waited as long as a read of HEAD may (5 s) for each of the three would take
    // 15 s; the bound sits far below that, and far above three short waits on a busy host.
    assert!(
        took < Duration::from_secs(6),
        "the read waited {took:?} for answers that stay unknown"
    );
}

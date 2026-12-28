use super::*;
use std::io::Read;
use std::process::Command as Std;

/// Runs git in `dir`; panics on failure; returns trimmed stdout.
fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Std::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn commit_all(dir: &Path, message: &str) {
    git_ok(dir, &["add", "-A"]);
    git_ok(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            message,
        ],
    );
}

/// A repository whose last commit holds a few files, and whose index is fresh.
fn repo_with_history() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q"]);
    write(dir, "a.txt", "alpha\n");
    write(dir, "c.txt", "gone soon\n");
    write(dir, "src/lib.rs", "pub fn one() {}\n");
    write(dir, "Cargo.lock", "# lock\n");
    write(dir, ".gitignore", "ignored.log\n");
    commit_all(dir, "first");
    git_ok(dir, &["status", "--porcelain"]);
    temp
}

/// The tree git itself makes of HEAD plus `add` (paths, relative to the repo
/// root) and minus `remove`, in a scratch index: an independent answer.
fn reference_tree(dir: &Path, add: &[&str], remove: &[&str]) -> String {
    let scratch = tempfile::tempdir().unwrap();
    let index = scratch.path().join("index");
    let run = |args: &[&str]| {
        let out = Std::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    if Std::new("git")
        .args(["rev-parse", "-q", "--verify", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success()
    {
        run(&["read-tree", "HEAD"]);
    }
    for path in remove {
        run(&["rm", "-q", "--cached", "--", path]);
    }
    for path in add {
        run(&["add", "-f", "--", path]);
    }
    run(&["write-tree"])
}

fn unpack(pack: &[u8]) -> tempfile::TempDir {
    let target = tempfile::tempdir().unwrap();
    git_ok(target.path(), &["init", "-q"]);
    let mut child = Std::new("git")
        .args(["unpack-objects", "-q"])
        .current_dir(target.path())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), pack).unwrap();
    assert!(child.wait().unwrap().success(), "unpack-objects");
    target
}

fn paths(entries: &[Entry]) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = entries
        .iter()
        .map(|e| (e.path.clone(), e.mode.clone()))
        .collect();
    rows.sort();
    rows
}

#[tokio::test]
async fn a_clean_checkout_has_nothing_on_top_of_its_commit() {
    let repo = repo_with_history();
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    assert!(snapshot.overlay.is_empty());
    assert!(snapshot.deletes.is_empty());
    assert!(snapshot.withheld.is_empty());
    assert_eq!(
        snapshot.base_tree,
        git_ok(repo.path(), &["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(snapshot.target_tree, snapshot.base_tree);
    assert_eq!(snapshot.folder, "");
}

#[cfg(unix)]
#[tokio::test]
async fn the_target_tree_is_the_tree_git_makes_of_the_same_files() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, "a.txt", "alpha, changed\n");
    std::fs::remove_file(dir.join("c.txt")).unwrap();
    write(dir, "b/new.txt", "brand new\n");
    write(dir, "script.sh", "#!/bin/sh\necho hi\n");
    std::fs::set_permissions(
        dir.join("script.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink("a.txt", dir.join("link")).unwrap();
    write(dir, "Cargo.lock", "# lock, changed\n");
    // Never sent: ignored by .gitignore, an install, and Cargo's own target.
    write(dir, "ignored.log", "noise\n");
    write(dir, "web/node_modules/pkg/index.js", "module.exports = 1\n");
    write(
        dir,
        "target/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    write(dir, "target/debug/app", "binary\n");

    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();

    assert_eq!(
        paths(&snapshot.overlay),
        vec![
            ("Cargo.lock".to_string(), "100644".to_string()),
            ("a.txt".to_string(), "100644".to_string()),
            ("b/new.txt".to_string(), "100644".to_string()),
            ("link".to_string(), "120000".to_string()),
            ("script.sh".to_string(), "100755".to_string()),
        ]
    );
    assert_eq!(snapshot.deletes, vec!["c.txt".to_string()]);
    assert!(snapshot.withheld.is_empty());
    let expected = reference_tree(
        dir,
        &["Cargo.lock", "a.txt", "b/new.txt", "link", "script.sh"],
        &["c.txt"],
    );
    assert_eq!(snapshot.target_tree, expected);
    // The blob ids are git's.
    let blob = snapshot.overlay.iter().find(|e| e.path == "a.txt").unwrap();
    assert_eq!(blob.oid, git_ok(dir, &["hash-object", "a.txt"]));
}

/// The snapshot of `dir`, whose tree has to be the one git makes of HEAD with `add` and
/// without `remove`.
async fn snapshot_of(dir: &Path, add: &[&str], remove: &[&str]) -> CheckoutSnapshot {
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(snapshot.deletes, remove);
    assert_eq!(snapshot.target_tree, reference_tree(dir, add, remove));
    snapshot
}

#[tokio::test]
async fn a_tracked_file_that_is_an_empty_or_ignored_folder_now_is_gone() {
    let repo = repo_with_history();
    let dir = repo.path();
    std::fs::remove_file(dir.join("c.txt")).unwrap();
    std::fs::create_dir(dir.join("c.txt")).unwrap();
    let empty = snapshot_of(dir, &[], &["c.txt"]).await;
    assert!(empty.overlay.is_empty());
    assert_ne!(empty.target_tree, empty.base_tree, "the file is not there");
    // What git ignores in it changes nothing.
    write(dir, "c.txt/ignored.log", "noise\n");
    let ignored = snapshot_of(dir, &[], &["c.txt"]).await;
    assert_eq!(ignored.target_tree, empty.target_tree);
    // Nor does a repository of its own, which is no part of this one.
    git_ok(&dir.join("c.txt"), &["init", "-q"]);
    write(dir, "c.txt/x.txt", "x\n");
    let nested = snapshot_of(dir, &[], &["c.txt"]).await;
    assert_eq!(nested.target_tree, empty.target_tree);
}

#[tokio::test]
async fn a_tracked_file_that_is_a_folder_with_files_now_is_those_files() {
    let repo = repo_with_history();
    let dir = repo.path();
    std::fs::remove_file(dir.join("c.txt")).unwrap();
    write(dir, "c.txt/in/new.txt", "deeper\n");
    let snapshot = snapshot_of(dir, &["c.txt/in/new.txt"], &["c.txt"]).await;
    assert_eq!(
        paths(&snapshot.overlay),
        [("c.txt/in/new.txt".to_string(), "100644".to_string())]
    );
    // Staged, it is the same checkout.
    git_ok(dir, &["add", "-A"]);
    let staged = snapshot_of(dir, &["c.txt/in/new.txt"], &["c.txt"]).await;
    assert_eq!(staged.target_tree, snapshot.target_tree);
}

#[tokio::test]
async fn a_tracked_folder_that_is_a_file_now_is_that_file() {
    let repo = repo_with_history();
    let dir = repo.path();
    std::fs::remove_dir_all(dir.join("src")).unwrap();
    write(dir, "src", "one file\n");
    let snapshot = snapshot_of(dir, &["src"], &["src/lib.rs"]).await;
    assert_eq!(
        paths(&snapshot.overlay),
        [("src".to_string(), "100644".to_string())]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_tracked_folder_that_is_a_link_now_is_that_link() {
    let repo = repo_with_history();
    let dir = repo.path();
    let elsewhere = tempfile::tempdir().unwrap();
    write(elsewhere.path(), "lib.rs", "pub fn other() {}\n");
    std::fs::remove_dir_all(dir.join("src")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.join("src")).unwrap();
    let snapshot = snapshot_of(dir, &["src"], &["src/lib.rs"]).await;
    assert_eq!(
        paths(&snapshot.overlay),
        [("src".to_string(), "120000".to_string())]
    );
}

/// Where nothing was built locally, `target` holds no `CACHEDIR.TAG`, and nothing may ignore
/// it: the test executables `run --tests-here` keeps there are still not the person's work.
#[tokio::test]
async fn the_take_back_folder_is_never_part_of_a_snapshot() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(
        dir,
        "target/take-back/api-0123456789abcdef",
        "a test executable\n",
    );
    write(dir, "target/take-back/.sums.json", "{}\n");
    write(dir, "target/notes.txt", "the person's own\n");
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(
        paths(&snapshot.overlay),
        vec![("target/notes.txt".to_string(), "100644".to_string())]
    );
    assert!(snapshot.withheld.is_empty());
}

#[tokio::test]
async fn a_tracked_file_in_an_install_folder_still_counts() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q"]);
    write(dir, "vendor/node_modules/dep/index.js", "v1\n");
    write(dir, "keep.txt", "k\n");
    commit_all(dir, "vendored");
    write(dir, "vendor/node_modules/dep/index.js", "v2\n");
    write(
        dir,
        "vendor/node_modules/other/new.js",
        "untracked install\n",
    );
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(
        paths(&snapshot.overlay),
        vec![(
            "vendor/node_modules/dep/index.js".to_string(),
            "100644".to_string()
        )]
    );
}

#[tokio::test]
async fn taking_a_snapshot_leaves_the_repository_as_it_was() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, "a.txt", "changed\n");
    write(dir, "new.txt", "new\n");
    let listing = || {
        let mut rows: Vec<(String, u64)> = walkdir_files(&dir.join(".git"));
        rows.sort();
        rows
    };
    let before = (listing(), std::fs::read(dir.join(".git/index")).unwrap());
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(snapshot.overlay.len(), 2);
    let after = (listing(), std::fs::read(dir.join(".git/index")).unwrap());
    assert_eq!(before, after, "the repository changed");
}

fn walkdir_files(root: &Path) -> Vec<(String, u64)> {
    let mut rows = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else {
                rows.push((
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .to_string(),
                    meta.len(),
                ));
            }
        }
    }
    rows
}

#[tokio::test]
async fn credentials_and_listed_paths_stay_on_the_machine() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, ".env", "TOKEN=abc\n");
    write(dir, ".env.example", "TOKEN=\n");
    write(dir, "deploy.key", "key material\n");
    let key_body = "A".repeat(64);
    write(
        dir,
        "notes.txt",
        &format!(
            "-----BEGIN PRIVATE KEY-----\n{key_body}\n{key_body}\n-----END PRIVATE KEY-----\n"
        ),
    );
    write(dir, ".contextignore", "private/\n");
    write(dir, "private/plan.md", "internal\n");
    write(dir, ".contextstream/ignore", "vault/\n");
    write(dir, "vault/x.txt", "x\n");
    write(dir, "Cargo.lock", "# lock, changed\n");
    write(dir, "fine.txt", "fine\n");

    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();

    let sent: Vec<&str> = {
        let mut v: Vec<&str> = snapshot.overlay.iter().map(|e| e.path.as_str()).collect();
        v.sort();
        v
    };
    assert_eq!(
        sent,
        [
            ".contextignore",
            ".contextstream/ignore",
            ".env.example",
            "Cargo.lock",
            "fine.txt"
        ]
    );
    let mut withheld: Vec<(&str, &str)> = snapshot
        .withheld
        .iter()
        .map(|w| (w.path.as_str(), w.reason.as_str()))
        .collect();
    withheld.sort();
    let names: Vec<&str> = withheld.iter().map(|(p, _)| *p).collect();
    assert_eq!(
        names,
        [
            ".env",
            "deploy.key",
            "notes.txt",
            "private/plan.md",
            "vault/x.txt"
        ]
    );
    assert!(withheld[0].1.contains("credentials"), "{withheld:?}");
    assert!(withheld[2].1.contains("private key"), "{withheld:?}");
    assert!(withheld[3].1.contains(".contextignore"), "{withheld:?}");
    assert!(
        withheld[4].1.contains(".contextstream/ignore"),
        "{withheld:?}"
    );
    // The tree the service builds is the one without them.
    let expected = reference_tree(
        dir,
        &[
            ".contextignore",
            ".contextstream/ignore",
            ".env.example",
            "Cargo.lock",
            "fine.txt",
        ],
        &[],
    );
    assert_eq!(snapshot.target_tree, expected);
    // The attachment names them but carries no content.
    let attachment = snapshot.attachment();
    assert_eq!(attachment["withheld"].as_array().unwrap().len(), 5);
    assert!(!attachment.to_string().contains("TOKEN=abc"));
    assert_eq!(attachment["changed"], 5);
}

#[tokio::test]
async fn a_checkout_over_a_limit_is_not_snapshotted() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, "one.txt", "1\n");
    write(dir, "two.txt", "2\n");
    write(dir, "three.txt", "3\n");
    let few = Limits {
        files: 2,
        ..Limits::default()
    };
    assert!(matches!(
        CheckoutSnapshot::capture_with(dir, few).await,
        Err(SnapshotError::TooLarge(_))
    ));
    let small_files = Limits {
        file_bytes: 1,
        ..Limits::default()
    };
    assert!(matches!(
        CheckoutSnapshot::capture_with(dir, small_files).await,
        Err(SnapshotError::TooLarge(_))
    ));
    let small_total = Limits {
        total_bytes: 3,
        ..Limits::default()
    };
    assert!(matches!(
        CheckoutSnapshot::capture_with(dir, small_total).await,
        Err(SnapshotError::TooLarge(_))
    ));
}

#[tokio::test]
async fn a_service_can_ask_for_the_listing_and_for_blobs() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, "added.txt", "added, not committed\n");
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();

    // The base tree's listing, zlib-compressed.
    let listing = snapshot
        .answer_need(&serde_json::json!({"listing": true}))
        .await
        .unwrap();
    let mut plain = Vec::new();
    flate2::read::ZlibDecoder::new(&listing[..])
        .read_to_end(&mut plain)
        .unwrap();
    let expected = Std::new("git")
        .args(["ls-tree", "-r", "-z", "--full-tree", &snapshot.base_tree])
        .current_dir(dir)
        .output()
        .unwrap()
        .stdout;
    assert_eq!(plain, expected);

    // A blob of the base, and a blob of the changes, in one pack.
    let base_blob = git_ok(dir, &["rev-parse", "HEAD:a.txt"]);
    let new_blob = snapshot.overlay[0].oid.clone();
    let pack = snapshot
        .answer_need(&serde_json::json!({"blobs": [base_blob, new_blob]}))
        .await
        .unwrap();
    let target = unpack(&pack);
    assert_eq!(
        git_ok(target.path(), &["cat-file", "-p", &base_blob]),
        "alpha"
    );
    assert_eq!(
        git_ok(target.path(), &["cat-file", "-p", &new_blob]),
        "added, not committed"
    );

    // The first message after the request holds every change.
    let first = unpack(&snapshot.initial_pack().await.unwrap());
    assert_eq!(
        git_ok(first.path(), &["cat-file", "-p", &new_blob]),
        "added, not committed"
    );

    // An object the snapshot does not hold is never given out, though it is in the repository.
    write(dir, "later.txt", "committed later\n");
    commit_all(dir, "second");
    let history_only = git_ok(dir, &["rev-parse", "HEAD:later.txt"]);
    let refused = snapshot
        .answer_need(&serde_json::json!({"blobs": [history_only]}))
        .await;
    assert!(
        matches!(refused, Err(SnapshotError::NotHeld)),
        "{refused:?}"
    );
    // Malformed ids are ignored, and nothing asked is an empty answer.
    let none = snapshot
        .answer_need(&serde_json::json!({"blobs": ["--all", "xyz"]}))
        .await
        .unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn a_repository_without_a_commit_has_the_empty_tree_as_its_base() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q"]);
    write(dir, "first.txt", "hello\n");
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(snapshot.base_tree, EMPTY_TREE);
    assert_eq!(snapshot.overlay.len(), 1);
    assert_eq!(
        snapshot.target_tree,
        reference_tree(dir, &["first.txt"], &[])
    );
}

#[tokio::test]
async fn a_subfolder_is_snapshotted_as_its_whole_repository() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, "src/extra.rs", "pub fn two() {}\n");
    let snapshot = CheckoutSnapshot::capture(&dir.join("src")).await.unwrap();
    assert_eq!(snapshot.folder, "src");
    assert_eq!(snapshot.root, std::fs::canonicalize(dir).unwrap());
    assert_eq!(snapshot.overlay[0].path, "src/extra.rs");
    let fields = snapshot.request_fields();
    assert_eq!(
        fields.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        [
            "base_tree",
            "deletes",
            "nested_whole",
            "overlay",
            "root",
            "target_tree"
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        fields["overlay"][0],
        serde_json::json!(["100644", snapshot.overlay[0].oid, "src/extra.rs"])
    );
}

#[tokio::test]
async fn names_git_cannot_list_on_a_line_are_still_snapshotted() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, "with space.txt", "s\n");
    write(dir, "naïve.txt", "u\n");
    write(dir, "line\nbreak.txt", "n\n");
    write(dir, "\"quoted\".txt", "q\n");
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(snapshot.overlay.len(), 4, "{:?}", snapshot.overlay);
    assert_eq!(
        snapshot.target_tree,
        reference_tree(
            dir,
            &[
                "with space.txt",
                "naïve.txt",
                "line\nbreak.txt",
                "\"quoted\".txt"
            ],
            &[]
        )
    );
}

/// Linux takes any bytes for a name. One that is no text stands in no request, so a change to such
/// a file keeps the checkout here. One that nobody changed is in the commit as it is.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_change_to_a_file_whose_name_is_no_text_is_not_passed_over() {
    use std::os::unix::ffi::OsStrExt;
    let odd = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
    type Put = fn(&Path, &std::ffi::OsStr);
    let cases: [(&str, Put, bool); 5] = [
        (
            "new",
            |dir, odd| std::fs::write(dir.join(odd), "new\n").unwrap(),
            true,
        ),
        (
            "changed",
            |dir, odd| {
                std::fs::write(dir.join(odd), "old\n").unwrap();
                commit_all(dir, "odd");
                std::fs::write(dir.join(odd), "changed\n").unwrap();
            },
            true,
        ),
        (
            "deleted",
            |dir, odd| {
                std::fs::write(dir.join(odd), "old\n").unwrap();
                commit_all(dir, "odd");
                std::fs::remove_file(dir.join(odd)).unwrap();
            },
            true,
        ),
        (
            "a submodule",
            |dir, odd| {
                std::fs::create_dir(dir.join(odd)).unwrap();
                git_ok(&dir.join(odd), &["init", "-q"]);
                write(&dir.join(odd), "x.txt", "x\n");
                commit_all(&dir.join(odd), "first");
                commit_all(dir, "odd");
            },
            true,
        ),
        (
            "as it was committed",
            |dir, odd| {
                std::fs::write(dir.join(odd), "old\n").unwrap();
                commit_all(dir, "odd");
                write(dir, "a.txt", "changed\n");
            },
            false,
        ),
    ];
    for (name, put, stays) in cases {
        let repo = repo_with_history();
        put(repo.path(), odd);
        let error = CheckoutSnapshot::capture(repo.path()).await.err();
        let said = "the name of caf\u{fffd}.txt is not UTF-8, so the file cannot be sent";
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            stays.then_some(said),
            "{name}"
        );
        // No tree tells of the change either.
        let computed = compute_target_tree(repo.path()).await;
        let told = !stays || name == "a submodule";
        assert_eq!(computed.is_some(), told, "{name}");
    }
}

/// What a case of [`checkouts_with_a_repository_in_them`] does to a checkout. The other folder is
/// a repository with one commit.
type Put = fn(&Path, &Path);

fn add_submodule(dir: &Path, library: &Path) {
    let from = library.to_str().unwrap();
    // Git takes no submodule from a folder of the disk by itself.
    let allowed = ["-c", "protocol.file.allow=always"];
    git_ok(
        dir,
        &[&allowed[..], &["submodule", "add", "-q", from, "lib"]].concat(),
    );
}

fn commit_submodule(dir: &Path, library: &Path) {
    add_submodule(dir, library);
    commit_all(dir, "lib");
}

fn clone_to(dir: &Path, library: &Path, at: &str) {
    git_ok(dir, &["clone", "-q", library.to_str().unwrap(), at]);
}

/// Checkouts with another repository somewhere in them: what puts it there, the folder that keeps
/// the checkout from a snapshot, and whether that is known before the changes are listed.
fn checkouts_with_a_repository_in_them() -> Vec<(&'static str, Put, Option<&'static str>, bool)> {
    vec![
        ("none", |_, _| {}, None, false),
        ("a submodule", commit_submodule, Some("lib"), true),
        ("one that is staged alone", add_submodule, Some("lib"), true),
        (
            "one that was never checked out",
            |dir, library| {
                commit_submodule(dir, library);
                git_ok(dir, &["submodule", "deinit", "-q", "-f", "lib"]);
            },
            None,
            false,
        ),
        (
            "one whose folder is gone",
            |dir, library| {
                commit_submodule(dir, library);
                git_ok(dir, &["submodule", "deinit", "-q", "-f", "lib"]);
                std::fs::remove_dir(dir.join("lib")).unwrap();
            },
            None,
            false,
        ),
        (
            "the second of two",
            |dir, library| {
                commit_submodule(dir, library);
                git_ok(dir, &["submodule", "deinit", "-q", "-f", "lib"]);
                clone_to(dir, library, "other");
                commit_all(dir, "other");
            },
            Some("other"),
            true,
        ),
        (
            "one that .gitmodules does not name",
            |dir, library| {
                clone_to(dir, library, "lib");
                commit_all(dir, "lib");
            },
            Some("lib"),
            false,
        ),
        (
            "one that was taken out of the tree and is still there",
            |dir, library| {
                commit_submodule(dir, library);
                git_ok(dir, &["rm", "-q", "--cached", "lib"]);
            },
            Some("lib"),
            false,
        ),
        (
            "a clone",
            |dir, library| clone_to(dir, library, "lib"),
            Some("lib"),
            false,
        ),
        (
            "a clone beside new files",
            |dir, library| {
                write(dir, "tools/build.sh", "true\n");
                clone_to(dir, library, "tools/lib");
            },
            Some("tools/lib"),
            false,
        ),
        (
            "a repository with files and no commit",
            |dir, _| {
                git_ok(dir, &["init", "-q", "lib"]);
                write(dir, "lib/x.txt", "x\n");
            },
            Some("lib"),
            false,
        ),
        (
            "a repository with nothing in it",
            |dir, _| {
                git_ok(dir, &["init", "-q", "lib"]);
            },
            None,
            false,
        ),
        (
            "a clone that git ignores",
            |dir, library| {
                write(dir, ".gitignore", "ignored.log\nlib/\n");
                clone_to(dir, library, "lib");
            },
            None,
            false,
        ),
        (
            "a clone in an install that a service makes itself",
            |dir, library| clone_to(dir, library, "node_modules/lib"),
            None,
            false,
        ),
        (
            "a worktree of its own",
            |dir, _| {
                git_ok(dir, &["worktree", "add", "-q", ".claude/worktrees/agent-1"]);
            },
            None,
            false,
        ),
        (
            "a worktree of its own that names its folder from there",
            |dir, _| {
                git_ok(dir, &["worktree", "add", "-q", "agent-1"]);
                write(dir, "agent-1/.git", "gitdir: ../.git/worktrees/agent-1\n");
            },
            None,
            false,
        ),
        (
            "a worktree of its own that was added like a folder",
            |dir, _| {
                git_ok(dir, &["worktree", "add", "-q", "agent-1"]);
                commit_all(dir, "everything");
            },
            None,
            false,
        ),
        (
            "a worktree of its own, and a clone",
            |dir, library| {
                git_ok(dir, &["worktree", "add", "-q", "agent-1"]);
                clone_to(dir, library, "lib");
            },
            Some("lib"),
            false,
        ),
        (
            "a worktree of another repository",
            |dir, library| {
                let at = dir.join("lib");
                let add = ["worktree", "add", "-q", "--detach", at.to_str().unwrap()];
                git_ok(library, &add);
            },
            Some("lib"),
            false,
        ),
        (
            "a worktree of a submodule",
            |dir, library| {
                commit_submodule(dir, library);
                git_ok(&dir.join("lib"), &["worktree", "add", "-q", "../lib2"]);
                git_ok(dir, &["submodule", "deinit", "-q", "-f", "lib"]);
            },
            Some("lib2"),
            false,
        ),
        (
            "a repository whose git folder lies elsewhere",
            |dir, library| {
                let at = library.join(".git/worktrees");
                std::fs::create_dir_all(&at).unwrap();
                let apart = format!("--separate-git-dir={}", at.join("lib").display());
                let from = library.to_str().unwrap();
                git_ok(dir, &["clone", "-q", &apart, from, "lib"]);
            },
            Some("lib"),
            false,
        ),
    ]
}

/// No tree of a repository has the files of another one in its checkout. A folder of it that has
/// none, and what the ignore rules or an install leave out anyway, takes nothing away.
#[tokio::test]
async fn a_checkout_with_another_repositorys_files_has_no_snapshot() {
    for (name, put, kept_by, at_once) in checkouts_with_a_repository_in_them() {
        let library = tempfile::tempdir().unwrap();
        git_ok(library.path(), &["init", "-q"]);
        write(library.path(), "x.txt", "x\n");
        commit_all(library.path(), "first");
        let repo = repo_with_history();
        let dir = repo.path();
        put(dir, library.path());

        // Whichever folder of the checkout is asked about, it is about the whole.
        for folder in [dir.to_path_buf(), dir.join("src")] {
            let begun = CheckoutSnapshot::begin(&folder).await.err();
            let taken = CheckoutSnapshot::capture(&folder).await;
            let computed = compute_target_tree(&folder).await;
            let Some(kept_by) = kept_by else {
                assert!(begun.is_none(), "{name}: {begun:?}");
                let snapshot = taken.unwrap_or_else(|error| panic!("{name}: {error}"));
                assert_eq!(snapshot.request_fields()["nested_whole"], true, "{name}");
                let of_another = |e: &&Entry| e.path.starts_with("lib") || e.path.contains("agent");
                assert_eq!(snapshot.overlay.iter().find(of_another), None, "{name}");
                assert_eq!(computed, Some(snapshot.target_tree.clone()), "{name}");
                continue;
            };
            let words =
                format!("{kept_by} is a git repository of its own, and its files are not sent");
            let error = taken.err().map(|error| error.to_string());
            assert_eq!(error, Some(words.clone()), "{name}");
            let begun = begun.map(|error| error.to_string());
            assert_eq!(begun, at_once.then_some(words), "{name}");
            // What ran here is still told by the tree that this repository has.
            assert!(computed.is_some(), "{name}");
        }
    }
}

/// A linked worktree keeps its submodules' own folders beside its `worktrees` entry, and another
/// worktree of the project may lie in it as in the first checkout.
#[tokio::test]
async fn a_worktree_is_looked_through_like_the_first_checkout() {
    let library = tempfile::tempdir().unwrap();
    git_ok(library.path(), &["init", "-q"]);
    write(library.path(), "x.txt", "x\n");
    commit_all(library.path(), "first");
    let repo = repo_with_history();
    commit_submodule(repo.path(), library.path());
    let beside = tempfile::tempdir().unwrap();
    let worktree = beside.path().join("feature");
    git_ok(
        repo.path(),
        &["worktree", "add", "-q", worktree.to_str().unwrap()],
    );
    git_ok(&worktree, &["worktree", "add", "-q", "agent-2"]);
    let snapshot = CheckoutSnapshot::capture(&worktree).await.unwrap();
    assert_eq!(snapshot.target_tree, snapshot.base_tree);

    let allowed = ["-c", "protocol.file.allow=always"];
    let update = ["submodule", "update", "-q", "--init"];
    git_ok(&worktree, &[&allowed[..], &update].concat());
    let error = CheckoutSnapshot::capture(&worktree).await.err();
    assert!(
        matches!(&error, Some(SnapshotError::OtherRepository(folder)) if folder == "lib"),
        "{error:?}"
    );
}

/// The files of a former submodule that the project has made its own are sent like any others.
#[tokio::test]
async fn a_submodule_that_became_the_projects_own_files_is_sent() {
    let library = tempfile::tempdir().unwrap();
    git_ok(library.path(), &["init", "-q"]);
    write(library.path(), "x.txt", "x\n");
    commit_all(library.path(), "first");
    let repo = repo_with_history();
    let dir = repo.path();
    commit_submodule(dir, library.path());
    git_ok(dir, &["rm", "-q", "--cached", "lib"]);
    std::fs::remove_file(dir.join("lib/.git")).unwrap();
    git_ok(dir, &["add", "lib"]);
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(
        paths(&snapshot.overlay),
        [("lib/x.txt".to_string(), "100644".to_string())]
    );
    assert_eq!(snapshot.target_tree, git_ok(dir, &["write-tree"]));
}

#[tokio::test]
async fn a_folder_outside_a_repository_is_not_snapshotted() {
    let temp = tempfile::tempdir().unwrap();
    let result = CheckoutSnapshot::capture(temp.path()).await;
    assert!(
        matches!(result, Err(SnapshotError::NotARepository(_))),
        "{:?}",
        result.err()
    );
}

#[test]
fn the_settings_decide_whether_a_snapshot_may_be_taken() {
    let base = Settings {
        origin: "https://github.com/acme/app.git",
        folder_name: "app",
        ..Settings::default()
    };
    assert_eq!(refusal(&base), None);
    assert!(refusal(&Settings {
        local_files_denied: true,
        ..base.clone()
    })
    .unwrap()
    .contains("no local files"));
    for off in ["off", "0", "false", "No", " disabled "] {
        assert!(
            refusal(&Settings {
                env_switch: Some(off),
                ..base.clone()
            })
            .is_some(),
            "{off}"
        );
    }
    assert_eq!(
        refusal(&Settings {
            env_switch: Some("on"),
            ..base.clone()
        }),
        None
    );
    assert!(refusal(&Settings {
        project_switch: Some(false),
        ..base.clone()
    })
    .unwrap()
    .contains(".contextstream/config.json"));
    assert_eq!(
        refusal(&Settings {
            project_switch: Some(true),
            ..base.clone()
        }),
        None
    );
    let only_acme = Settings {
        env_repos: Some("https://github.com/acme/"),
        ..base.clone()
    };
    assert_eq!(refusal(&only_acme), None);
    let by_name = Settings {
        env_repos: Some("other, app"),
        origin: "",
        ..base.clone()
    };
    assert_eq!(refusal(&by_name), None);
    let elsewhere = Settings {
        env_repos: Some("https://github.com/other/"),
        ..base.clone()
    };
    assert!(refusal(&elsewhere).unwrap().contains(ENV_REPOS));
    // An empty list means every repository.
    assert_eq!(
        refusal(&Settings {
            env_repos: Some("  "),
            ..base
        }),
        None
    );
}

#[test]
fn a_repository_is_named_by_its_folder_and_a_digest_of_its_origin() {
    // The digest of the empty string, and of an origin with a newline after it.
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    assert_eq!(origin_digest(""), empty);
    assert_eq!(origin_digest("\n"), empty);
    assert_eq!(
        origin_digest("git@github.com:acme/app.git\n"),
        origin_digest("git@github.com:acme/app.git")
    );
    assert_ne!(origin_digest("git@github.com:acme/app.git"), empty);
    assert_eq!(origin_digest("x").len(), 64);
}

#[test]
fn big_data_goes_in_pieces_of_at_most_one_mebibyte() {
    let data = vec![7u8; PIECE_BYTES_MAX * 2 + 5];
    let sizes: Vec<usize> = in_pieces(&data).map(<[u8]>::len).collect();
    assert_eq!(sizes, [PIECE_BYTES_MAX, PIECE_BYTES_MAX, 5]);
    assert_eq!(in_pieces(&[]).count(), 0);
}

#[test]
fn secret_names_are_told_from_lock_files_and_archives() {
    for secret in [
        ".env",
        ".env.local",
        "id_rsa",
        "server.pem",
        "tls.KEY",
        "creds.p12",
        "credentials.json",
        "prod.tfvars",
    ] {
        assert!(ContextStreamClient::is_secret_file_name(secret), "{secret}");
        assert!(
            ContextStreamClient::should_skip_file(secret, true),
            "{secret}"
        );
    }
    // Ingest skips these; a snapshot must send them: a changed Cargo.lock changes a build.
    for not_secret in [
        "Cargo.lock",
        "yarn.lock",
        "bun.lockb",
        "bundle.zip",
        ".env.example",
        "main.rs",
    ] {
        assert!(
            !ContextStreamClient::is_secret_file_name(not_secret),
            "{not_secret}"
        );
    }
    assert!(ContextStreamClient::should_skip_file("Cargo.lock", true));
    assert!(ContextStreamClient::should_skip_file("bundle.zip", true));
    assert!(!ContextStreamClient::should_skip_file("main.rs", true));
}

#[derive(serde::Deserialize)]
struct CredentialFileNameVector {
    withheld: Vec<String>,
    sent: Vec<String>,
}

/// Shared credential file-name vector (`testdata/credential-file-names.json`,
/// sha256 `127fa51c62c935cf15fc5529819585f2feb179ef3c0a1e9e08a9a0f927651dce`).
#[test]
fn credential_file_names_follow_the_shared_vector() {
    let expected_sha256 = "127fa51c62c935cf15fc5529819585f2feb179ef3c0a1e9e08a9a0f927651dce";
    let raw = include_str!("testdata/credential-file-names.json");
    let normalized = raw.replace("\r\n", "\n");
    let actual_sha256 = hex::encode(Sha256::digest(normalized.as_bytes()));
    assert_eq!(actual_sha256, expected_sha256);

    let vector: CredentialFileNameVector = serde_json::from_str(raw).unwrap();
    assert_eq!(vector.withheld.len(), 47);
    assert_eq!(vector.sent.len(), 34);

    let mut disagreements = Vec::new();
    let cases = [(&vector.withheld[..], true), (&vector.sent[..], false)];
    for (names, expected) in cases {
        for name in names {
            let actual = ContextStreamClient::is_secret_file_name(name);
            if actual != expected {
                let detail = format!("{name}: expected {expected}, actual {actual}");
                disagreements.push(detail);
            }
        }
    }
    assert!(
        disagreements.is_empty(),
        "credential file-name disagreements:\n{}",
        disagreements.join("\n")
    );
}

#[tokio::test]
async fn the_identity_is_known_before_the_rest_of_the_snapshot_is_taken() {
    let temp = repo_with_history();
    write(temp.path(), "a.txt", "alpha, changed\n");
    let start = CheckoutSnapshot::begin(temp.path()).await.unwrap();
    let identity = start.identity();
    let name = temp.path().file_name().unwrap().to_str().unwrap();
    assert_eq!(identity["repo"]["name"], name);
    assert_eq!(
        identity["repo"]["origin_sha256"].as_str().unwrap().len(),
        64
    );
    assert_eq!(identity.as_object().unwrap().len(), 1, "{identity}");
    assert_eq!(start.folder(), "");
    let snapshot = start.complete().await.unwrap();
    assert_eq!(snapshot.identity(), identity);
    // The rest is what a whole capture gives.
    let again = CheckoutSnapshot::capture(temp.path()).await.unwrap();
    assert_eq!(snapshot.base_tree, again.base_tree);
    assert_eq!(snapshot.target_tree, again.target_tree);
    assert_eq!(snapshot.overlay, again.overlay);
    assert_eq!(snapshot.overlay.len(), 1);
}

#[tokio::test]
async fn a_checkout_with_nothing_changed_is_its_own_base_tree() {
    let temp = repo_with_history();
    let snapshot = CheckoutSnapshot::capture(temp.path()).await.unwrap();
    assert!(snapshot.overlay.is_empty() && snapshot.deletes.is_empty());
    assert_eq!(snapshot.target_tree, snapshot.base_tree);
    assert_eq!(
        snapshot.base_tree,
        git_ok(temp.path(), &["rev-parse", "HEAD^{tree}"])
    );
    // A change makes the trees differ, and an independent answer agrees on the new one.
    write(temp.path(), "a.txt", "alpha, changed\n");
    let changed = CheckoutSnapshot::capture(temp.path()).await.unwrap();
    assert_ne!(changed.target_tree, changed.base_tree);
    assert_eq!(
        changed.target_tree,
        reference_tree(temp.path(), &["a.txt"], &[])
    );
    // Withholding the only change leaves the base tree as the target.
    std::fs::remove_file(temp.path().join("a.txt")).ok();
    git_ok(temp.path(), &["checkout", "--", "a.txt"]);
    write(temp.path(), ".env", "TOKEN=abc\n");
    let withheld = CheckoutSnapshot::capture(temp.path()).await.unwrap();
    assert_eq!(withheld.withheld.len(), 1);
    assert_eq!(withheld.target_tree, withheld.base_tree);
}

#[tokio::test]
async fn begin_names_the_folder_and_refuses_what_is_not_a_repository() {
    let temp = repo_with_history();
    let start = CheckoutSnapshot::begin(&temp.path().join("src"))
        .await
        .unwrap();
    assert_eq!(start.folder(), "src");
    assert_eq!(
        std::fs::canonicalize(start.root()).unwrap(),
        std::fs::canonicalize(temp.path()).unwrap()
    );
    let not_a_repo = tempfile::tempdir().unwrap();
    assert!(matches!(
        CheckoutSnapshot::begin(not_a_repo.path()).await,
        Err(SnapshotError::NotARepository(_))
    ));
}

#[tokio::test]
async fn a_repository_before_its_first_commit_is_its_own_empty_base() {
    let temp = tempfile::tempdir().unwrap();
    git_ok(temp.path(), &["init", "-q"]);
    let snapshot = CheckoutSnapshot::capture(temp.path()).await.unwrap();
    assert_eq!(snapshot.base_tree, EMPTY_TREE);
    assert_eq!(snapshot.target_tree, EMPTY_TREE);
    write(temp.path(), "first.txt", "hello\n");
    let with_file = CheckoutSnapshot::capture(temp.path()).await.unwrap();
    assert_eq!(with_file.base_tree, EMPTY_TREE);
    assert_eq!(with_file.overlay.len(), 1);
    assert_eq!(
        with_file.target_tree,
        reference_tree(temp.path(), &["first.txt"], &[])
    );
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The digest a snapshot of `dir` names its repository with.
async fn named_as(dir: &Path) -> String {
    let identity = CheckoutSnapshot::begin(dir).await.unwrap().identity();
    identity["repo"]["origin_sha256"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The ids of the first commits of `dir`, sorted.
fn root_commits(dir: &Path) -> Vec<String> {
    let mut ids: Vec<String> = git_ok(dir, &["rev-list", "--max-parents=0", "HEAD"])
        .lines()
        .map(str::to_string)
        .collect();
    ids.sort();
    ids
}

/// A commit with the tree of HEAD and no parent, made without touching any branch.
fn parentless_commit(dir: &Path, message: &str) -> String {
    let tree = git_ok(dir, &["rev-parse", "HEAD^{tree}"]);
    git_ok(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit-tree",
            &tree,
            "-m",
            message,
        ],
    )
}

#[tokio::test]
async fn a_repository_with_an_origin_is_named_by_a_digest_of_the_origin() {
    let temp = repo_with_history();
    let url = "git@example.com:acme/app.git";
    git_ok(temp.path(), &["remote", "add", "origin", url]);
    assert_eq!(named_as(temp.path()).await, sha(url));
    // Another copy of the same origin is the same repository, whatever its history.
    let other = tempfile::tempdir().unwrap();
    git_ok(other.path(), &["init", "-q"]);
    git_ok(other.path(), &["remote", "add", "origin", url]);
    assert_eq!(named_as(other.path()).await, sha(url));
    // The digest, not the URL, is all the identity holds.
    let identity = CheckoutSnapshot::begin(temp.path())
        .await
        .unwrap()
        .identity();
    assert!(!identity.to_string().contains("example.com"), "{identity}");
}

#[tokio::test]
async fn without_an_origin_the_first_commit_names_the_repository() {
    let temp = repo_with_history();
    let first = git_ok(temp.path(), &["rev-parse", "HEAD"]);
    let named = sha(&format!("root:{first}"));
    assert_eq!(named_as(temp.path()).await, named);
    // Later commits do not change it.
    write(temp.path(), "more.txt", "more\n");
    commit_all(temp.path(), "second");
    assert_eq!(named_as(temp.path()).await, named);
    // It is no longer the digest of the empty string.
    assert_ne!(named, origin_digest(""));
    // A copy made in another folder, with the remote taken off, is the same repository.
    let parent = tempfile::tempdir().unwrap();
    git_ok(
        parent.path(),
        &["clone", "-q", temp.path().to_str().unwrap(), "another-name"],
    );
    let copy = parent.path().join("another-name");
    git_ok(&copy, &["remote", "remove", "origin"]);
    assert_eq!(named_as(&copy).await, named);
}

#[tokio::test]
async fn an_origin_that_is_blank_is_no_origin() {
    let temp = repo_with_history();
    let first = git_ok(temp.path(), &["rev-parse", "HEAD"]);
    git_ok(temp.path(), &["config", "remote.origin.url", " "]);
    assert_eq!(named_as(temp.path()).await, sha(&format!("root:{first}")));
}

#[tokio::test]
async fn several_first_commits_are_all_in_the_name_sorted() {
    let temp = repo_with_history();
    let dir = temp.path();
    let second_root = parentless_commit(dir, "second root");
    let third_root = parentless_commit(dir, "third root");
    let tree = git_ok(dir, &["rev-parse", "HEAD^{tree}"]);
    let join = git_ok(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-p",
            &second_root,
            "-p",
            &third_root,
            "-m",
            "join",
        ],
    );
    git_ok(dir, &["update-ref", "HEAD", &join]);
    let ids = root_commits(dir);
    assert_eq!(ids.len(), 3, "{ids:?}");
    assert_eq!(
        named_as(dir).await,
        sha(&format!("root:{}", ids.join(","))),
        "{ids:?}"
    );
}

/// The inputs and digests that ContextCode pins in its own tests, character for
/// character: the two name a repository the same way, so a change to one of these
/// values is a change to both.
#[test]
fn the_digests_of_the_shared_inputs_are_fixed() {
    let digest = |identity: &[u8]| hex::encode(Sha256::digest(identity));
    // An origin URL, as the digest of the URL itself (and of its trimmed form).
    assert_eq!(
        origin_digest("git@github.com:acme/app.git"),
        "ac4dee71355abf0a1f7c0da63d264fdff4f107b83d8c124a09ccef3bf693eedb"
    );
    assert_eq!(
        origin_digest(" git@github.com:acme/app.git\n"),
        origin_digest("git@github.com:acme/app.git")
    );
    // The first commits' ids: one root, then two roots listed out of order.
    let one = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(
        digest(root_identity(&format!("{one}\n")).unwrap().as_bytes()),
        "8714f0af35167c2165576d0b8918a5246398b20d14e764172e15e87d74859649"
    );
    let low = "1111111111111111111111111111111111111111";
    let high = "2222222222222222222222222222222222222222";
    assert_eq!(
        digest(
            root_identity(&format!("{high}\n{low}\n"))
                .unwrap()
                .as_bytes()
        ),
        "10fe543afe15e64e64f60cac97f7b0781618525cb724580f9847ef8cc05d5c17"
    );
    // The folder, before the first commit.
    assert_eq!(
        digest(&path_identity(Path::new("/work/app"))),
        "613c761bfc946f685fac386a0cad288aaea1a1a4f0d2a02d6b0f4b94729c9fea"
    );
}

#[test]
fn the_first_commits_are_named_in_sorted_order_whatever_git_printed() {
    assert_eq!(root_identity("bbb\naaa\n").as_deref(), Some("root:aaa,bbb"));
    assert_eq!(root_identity("c\nb\na").as_deref(), Some("root:a,b,c"));
    assert_eq!(root_identity("abc\r\n").as_deref(), Some("root:abc"));
    assert_eq!(root_identity(""), None);
    assert_eq!(root_identity("\n  \n"), None);
}

#[test]
fn a_windows_path_loses_the_prefix_that_resolving_it_adds() {
    assert_eq!(without_verbatim_prefix(r"\\?\C:\work\app"), r"C:\work\app");
    assert_eq!(
        without_verbatim_prefix(r"\\?\UNC\host\share\app"),
        r"\\host\share\app"
    );
    assert_eq!(without_verbatim_prefix(r"C:\work\app"), r"C:\work\app");
    assert_eq!(without_verbatim_prefix("/home/a/app"), "/home/a/app");
    assert_eq!(
        without_verbatim_prefix(r"\\?\Volume{1}\app"),
        r"\\?\Volume{1}\app"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn before_the_first_commit_the_folder_names_the_repository() {
    let temp = tempfile::tempdir().unwrap();
    git_ok(temp.path(), &["init", "-q"]);
    let folder = std::fs::canonicalize(temp.path()).unwrap();
    let before = named_as(temp.path()).await;
    assert_eq!(before, sha(&format!("path:{}", folder.to_str().unwrap())));
    assert_ne!(before, origin_digest(""));
    // Files that are not committed change nothing.
    write(temp.path(), "a.txt", "alpha\n");
    assert_eq!(named_as(temp.path()).await, before);
    // The first commit gives it the name its history gives.
    commit_all(temp.path(), "first");
    let first = git_ok(temp.path(), &["rev-parse", "HEAD"]);
    assert_eq!(named_as(temp.path()).await, sha(&format!("root:{first}")));
}

#[cfg(unix)]
#[tokio::test]
async fn two_empty_repositories_in_folders_of_one_name_are_two_repositories() {
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    for parent in [&one, &two] {
        let dir = parent.path().join("app");
        std::fs::create_dir(&dir).unwrap();
        git_ok(&dir, &["init", "-q"]);
    }
    let first = named_as(&one.path().join("app")).await;
    let second = named_as(&two.path().join("app")).await;
    assert_ne!(first, second);
    assert_eq!(first, named_as(&one.path().join("app")).await);
}

#[cfg(unix)]
#[tokio::test]
async fn an_odd_folder_name_is_part_of_the_name_as_it_is() {
    let parent = tempfile::tempdir().unwrap();
    for name in [
        "My App, v2",
        "quote\"and'apostrophe",
        "ünïcode-日本",
        "has\nnewline",
        "a:b;c|d",
        "-leading-dash",
        ".dotted",
        "UPPER Case",
    ] {
        let dir = parent.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        git_ok(&dir, &["init", "-q"]);
        let folder = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(
            named_as(&dir).await,
            sha(&format!("path:{}", folder.to_str().unwrap())),
            "{name:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_folder_is_named_by_the_folder_it_leads_to() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    git_ok(&real, &["init", "-q"]);
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let folder = std::fs::canonicalize(&real).unwrap();
    assert_eq!(
        named_as(&link).await,
        sha(&format!("path:{}", folder.to_str().unwrap()))
    );
    assert_eq!(named_as(&link).await, named_as(&real).await);
}

#[tokio::test]
async fn compute_target_tree_matches_checkout_snapshot_and_withholds_secrets() {
    let outside = tempfile::tempdir().unwrap();
    assert_eq!(compute_target_tree(outside.path()).await, None);

    // Unborn empty repo -> EMPTY_TREE.
    let unborn = tempfile::tempdir().unwrap();
    git_ok(unborn.path(), &["init", "-q"]);
    assert_eq!(
        compute_target_tree(unborn.path()).await.as_deref(),
        Some(EMPTY_TREE)
    );

    // Clean committed repo -> HEAD^{tree}.
    let repo = repo_with_history();
    let dir = repo.path();
    let head_tree = git_ok(dir, &["rev-parse", "HEAD^{tree}"]);
    assert_eq!(
        compute_target_tree(dir).await.as_deref(),
        Some(head_tree.as_str())
    );

    // Dirty checkout with withheld .env, .contextignore, node_modules, Cargo target.
    write(dir, "a.txt", "alpha, modified\n");
    write(dir, ".env", "API_KEY=secret\n");
    write(dir, ".contextignore", "private.txt\n");
    write(dir, "private.txt", "do not include\n");
    write(dir, "web/node_modules/pkg/index.js", "ignored\n");
    write(
        dir,
        "target/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    write(dir, "target/debug/bin", "compiled\n");

    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    let computed = compute_target_tree(dir).await.expect("dirty target tree");
    assert_eq!(computed, snapshot.target_tree);
    assert_ne!(computed, head_tree);
    // .git/index must remain untouched by compute_target_tree.
    assert!(git_ok(dir, &["diff", "--cached", "--name-only"]).is_empty());
}

#[tokio::test]
async fn compute_repo_key_matches_check_tool_sanitization() {
    assert_eq!(
        repo_key("My Repo! v2", &"a1b2c3d4".repeat(8)),
        "my-repo-v2-a1b2c3d4"
    );
    assert_eq!(repo_key("___", &"01234567".repeat(8)), "repo-01234567");
    let long = "a".repeat(60);
    assert_eq!(
        repo_key(&long, &"deadbeef".repeat(8)),
        format!("{}-deadbeef", "a".repeat(40))
    );

    let repo = repo_with_history();
    git_ok(
        repo.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/org/Test_Repo.git",
        ],
    );
    let snapshot = CheckoutSnapshot::capture(repo.path()).await.unwrap();
    let key = compute_repo_key(repo.path()).await.expect("repo_key");
    assert_eq!(key, repo_key(&snapshot.repo_name, &snapshot.origin_sha256));
}

#[tokio::test]
async fn compute_target_tree_excludes_python_caches_and_virtualenvs() {
    let repo = repo_with_history();
    let dir = repo.path();
    let head_tree = git_ok(dir, &["rev-parse", "HEAD^{tree}"]);

    // Untracked Python caches at root and nested depths.
    write(dir, "__pycache__/mod.cpython-312.pyc", "pyc\n");
    write(dir, "pkg/__pycache__/sub.cpython-312.pyc", "pyc\n");
    write(dir, ".mypy_cache/3.12/pkg.meta.json", "{}\n");
    write(dir, "pkg/.mypy_cache/CACHEDIR.TAG", "tag\n");
    write(dir, ".ruff_cache/0.5.0/cache", "ruff\n");
    write(dir, "pkg/.ruff_cache/0.5.0/cache", "ruff\n");
    write(dir, ".pytest_cache/v/cache/lastfailed", "{}\n");
    write(dir, "pkg/.pytest_cache/README.md", "pytest\n");

    // Top-level and 1-level-nested virtualenvs with pyvenv.cfg.
    write(dir, ".venv/pyvenv.cfg", "home = /usr/bin\n");
    write(dir, ".venv/lib/python3.12/site.py", "site\n");
    write(dir, "sub/venv/pyvenv.cfg", "home = /usr/bin\n");
    write(dir, "sub/venv/bin/python", "bin\n");

    // With only Python caches and virtualenvs present, target_tree stays HEAD^{tree}.
    let snapshot_clean = CheckoutSnapshot::capture(dir).await.unwrap();
    assert!(
        snapshot_clean.overlay.is_empty(),
        "{:?}",
        snapshot_clean.overlay
    );
    assert_eq!(snapshot_clean.target_tree, head_tree);
    assert_eq!(
        compute_target_tree(dir).await.as_deref(),
        Some(head_tree.as_str())
    );

    // Real source changes (and dirs without pyvenv.cfg) ARE included while caches/venvs stay excluded.
    write(dir, "sub/not_a_venv/keep.py", "print('hi')\n");
    let snapshot_dirty = CheckoutSnapshot::capture(dir).await.unwrap();
    assert_eq!(
        paths(&snapshot_dirty.overlay),
        vec![("sub/not_a_venv/keep.py".to_string(), "100644".to_string())]
    );
    let expected = reference_tree(dir, &["sub/not_a_venv/keep.py"], &[]);
    assert_eq!(snapshot_dirty.target_tree, expected);
    assert_eq!(
        compute_target_tree(dir).await.as_deref(),
        Some(expected.as_str())
    );
}

/// A Next.js-shaped checkout: its config includes the framework's file and
/// generated types, which git ignores, and the framework has written them.
fn next_checkout() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q"]);
    write(dir, ".gitignore", "node_modules/\nnext-env.d.ts\n.next/\n");
    write(
        dir,
        "tsconfig.json",
        r#"{ "include": ["next-env.d.ts", "**/*.ts", ".next/types/**/*.ts"] }"#,
    );
    write(dir, "app/page.ts", "export {}\n");
    commit_all(dir, "app");
    write(dir, "next-env.d.ts", "/// <reference types=\"next\" />\n");
    write(dir, ".next/types/routes.d.ts", "export {}\n");
    write(dir, ".next/cache/build.bin", "warm\n");
    temp
}

#[tokio::test]
async fn a_type_check_carries_the_ignored_files_its_config_names_and_names_their_paths() {
    let temp = next_checkout();
    let dir = temp.path();
    let mut snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    let before = snapshot.target_tree.clone();
    assert_eq!(
        before,
        reference_tree(dir, &[], &[]),
        "ignored files are in no plain snapshot"
    );

    // Any other command leaves the snapshot as it is.
    snapshot
        .carry_type_check_inputs(None, "npx eslint .")
        .await
        .unwrap();
    assert_eq!(
        (snapshot.target_tree.as_str(), snapshot.exact.len()),
        (before.as_str(), 0)
    );
    assert!(!snapshot.request_fields().contains_key("exact"));

    snapshot
        .carry_type_check_inputs(None, "npx tsc --noEmit 2>&1 | tail -30")
        .await
        .unwrap();
    assert_eq!(snapshot.exact, vec!["next-env.d.ts", ".next/types"]);
    assert_eq!(
        snapshot.target_tree,
        reference_tree(dir, &["next-env.d.ts", ".next/types/routes.d.ts"], &[]),
        "the tree is the checkout's with the compiler's ignored files, and nothing else of .next"
    );
    let fields = snapshot.request_fields();
    assert_eq!(fields["exact"], json!(["next-env.d.ts", ".next/types"]));
    assert_eq!(fields["target_tree"], json!(snapshot.target_tree));
    // The carried blobs go with the first pack, as every change's do.
    let unpacked = unpack(&snapshot.initial_pack().await.unwrap());
    let carried: Vec<&Entry> = snapshot
        .overlay
        .iter()
        .filter(|e| e.path == "next-env.d.ts" || e.path.starts_with(".next/"))
        .collect();
    assert_eq!(carried.len(), 2);
    for entry in carried {
        git_ok(unpacked.path(), &["cat-file", "-e", &entry.oid]);
    }
}

#[tokio::test]
async fn a_type_check_in_its_own_folder_or_with_an_ignored_file_never_sent_says_so() {
    let temp = next_checkout();
    let dir = temp.path();
    // The call's folder, from the root, decides where its config is.
    write(
        dir,
        "web/tsconfig.json",
        r#"{ "include": ["next-env.d.ts"] }"#,
    );
    write(dir, "web/next-env.d.ts", "// web's own\n");
    let mut snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    snapshot
        .carry_type_check_inputs(Some("web"), "npx tsc --noEmit")
        .await
        .unwrap();
    assert_eq!(snapshot.exact, vec!["web/next-env.d.ts"]);
    // A folder that is not one below the root is the snapshot's own.
    let mut snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    snapshot
        .carry_type_check_inputs(Some("../elsewhere"), "npx tsc --noEmit")
        .await
        .unwrap();
    assert_eq!(snapshot.exact, vec!["next-env.d.ts", ".next/types"]);

    // A file the person keeps from ContextStream keeps the check here, with why.
    write(dir, ".contextignore", ".next/types/private.ts\n");
    write(dir, ".next/types/private.ts", "export {}\n");
    let mut snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    let tree = snapshot.target_tree.clone();
    let why = snapshot
        .carry_type_check_inputs(None, "npx tsc --noEmit")
        .await
        .unwrap_err();
    assert!(why.contains("it is listed in .contextignore"), "{why}");
    assert_eq!(
        (snapshot.target_tree, snapshot.exact.len()),
        (tree, 0),
        "nothing carried"
    );
}

/// A repository can name its objects by SHA-256. Its last commit was taken for an empty one, so a
/// check ran on no files, and one that finds nothing to complain about passed.
#[tokio::test]
async fn a_repository_with_sha256_ids_is_refused_and_not_empty() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q", "--object-format=sha256"]);
    for commits in 0..2 {
        write(
            dir,
            "src/lib.rs",
            &format!("pub const N: u8 = {commits};\n"),
        );
        for folder in [dir.to_path_buf(), dir.join("src")] {
            let refused = CheckoutSnapshot::capture(&folder).await.err();
            let said = refused.map(|error| error.to_string()).unwrap_or_default();
            assert!(said.contains("SHA-256"), "{commits} commits: {said}");
            assert_eq!(compute_target_tree(&folder).await, None);
        }
        commit_all(dir, "a commit");
    }
}

/// The tree that `git add -A` would make now, from the repository's own index: what a commit of
/// these files is.
fn tree_git_adds(dir: &Path) -> String {
    let scratch = tempfile::tempdir().unwrap();
    let index = scratch.path().join("index");
    let own = dir.join(".git/index");
    std::fs::copy(&own, &index).unwrap();
    // By the time of its index git knows which files it has to read again.
    let written = std::fs::metadata(&own).unwrap().modified().unwrap();
    let copy = std::fs::File::options().write(true).open(&index).unwrap();
    copy.set_modified(written).unwrap();
    let run = |args: &[&str]| {
        let out = Std::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {said}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run(&["add", "-A"]);
    run(&["write-tree"])
}

async fn is_what_git_adds(dir: &Path, what: &str) {
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    let tree = tree_git_adds(dir);
    if snapshot.target_tree != tree {
        let base = &snapshot.base_tree;
        let added = git_ok(dir, &["diff-tree", "-r", "--no-renames", base, &tree]);
        let asked = ["status", "--porcelain=v2", "--untracked-files=all"];
        panic!(
            "{what}\nsnapshot: {:#?}\ndeleted: {:?}\ngit add: {added}\nstatus: {}",
            snapshot.overlay,
            snapshot.deletes,
            git_ok(dir, &asked)
        );
    }
    // What is sent makes that tree: every blob is there.
    let pack = snapshot.initial_pack().await.unwrap();
    if !snapshot.overlay.is_empty() {
        let store = unpack(&pack);
        for entry in &snapshot.overlay {
            git_ok(store.path(), &["cat-file", "-e", &entry.oid]);
        }
    }
}

#[cfg(unix)]
fn set_executable(file: &Path, yes: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if yes { 0o755 } else { 0o644 };
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// On a disk where every file can be run, or none, `core.fileMode` tells git not to look.
#[cfg(unix)]
#[tokio::test]
async fn a_changed_file_has_the_mode_that_git_would_add_it_with() {
    let repo = repo_with_history();
    let dir = repo.path();
    write(dir, "run.sh", "#!/bin/sh\n");
    set_executable(&dir.join("run.sh"), true);
    commit_all(dir, "a script");
    for looks in ["true", "false"] {
        git_ok(dir, &["config", "core.fileMode", looks]);
        write(dir, "run.sh", &format!("#!/bin/sh\n# {looks}\n"));
        set_executable(&dir.join("run.sh"), false);
        write(dir, "a.txt", &format!("{looks}\n"));
        set_executable(&dir.join("a.txt"), true);
        write(dir, "new.sh", "#!/bin/sh\n");
        set_executable(&dir.join("new.sh"), true);
        is_what_git_adds(dir, looks).await;
        let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
        let (looked, not_looked) = ("100755".to_string(), "100644".to_string());
        let expected = match looks {
            "true" => [&looked, &looked, &not_looked],
            _ => [&not_looked, &not_looked, &looked],
        };
        let modes: Vec<String> = paths(&snapshot.overlay)
            .into_iter()
            .map(|(_, mode)| mode)
            .collect();
        assert_eq!(modes.iter().collect::<Vec<_>>(), expected, "{looks}");
    }
}

/// Git leaves CRLF in a changed file where the index has it, whatever the settings say of new
/// files. A check that reads such a file is to see the same.
#[tokio::test]
async fn lines_end_as_git_would_add_them() {
    for (settings, attributes) in [
        ("false", ""),
        ("true", ""),
        ("input", ""),
        ("false", "* text=auto\n"),
        ("false", "*.txt text\n"),
        ("true", "*.txt -text\n"),
    ] {
        let repo = repo_with_history();
        let dir = repo.path();
        let what = format!("{settings} {attributes:?}");
        git_ok(dir, &["config", "core.autocrlf", "false"]);
        write(dir, "crlf.txt", "one\r\ntwo\r\n");
        write(dir, "lf.txt", "one\ntwo\n");
        write(dir, "staged.txt", "one\r\n");
        commit_all(dir, "both kinds");
        write(dir, "staged.txt", "one\n");
        // This one is not touched again: it stays as it was staged, whatever the settings say now.
        write(dir, "kept.txt", "one\r\n");
        git_ok(dir, &["add", "staged.txt", "kept.txt"]);
        git_ok(dir, &["config", "core.autocrlf", settings]);
        write(dir, ".gitattributes", attributes);
        for path in [
            "crlf.txt",
            "lf.txt",
            "staged.txt",
            "new.txt",
            "a b/\u{fc}.txt",
        ] {
            write(dir, path, "one\r\nthree\r\n");
        }
        is_what_git_adds(dir, &what).await;
    }
}

/// In a merge the index has three versions of a file, and git goes by ours.
#[tokio::test]
async fn a_file_in_a_merge_is_added_as_git_adds_it() {
    let repo = repo_with_history();
    let dir = repo.path();
    let name = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    write(dir, "crlf.txt", "one\r\n");
    commit_all(dir, "with crlf");
    git_ok(dir, &["checkout", "-q", "-b", "other"]);
    write(dir, "crlf.txt", "two\r\n");
    commit_all(dir, "theirs");
    git_ok(dir, &["checkout", "-q", "-"]);
    write(dir, "crlf.txt", "three\r\n");
    commit_all(dir, "ours");
    let merged = Std::new("git")
        .args(name)
        .args(["merge", "-q", "other"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(!merged.status.success(), "the two do not go together");
    git_ok(dir, &["config", "core.autocrlf", "true"]);
    write(dir, "crlf.txt", "two and three\r\n");
    is_what_git_adds(dir, "a merge").await;
}

/// Where links cannot be made, git keeps a tracked one as a file with its target in it.
#[cfg(unix)]
#[tokio::test]
async fn a_link_that_is_kept_as_a_file_is_still_a_link() {
    let repo = repo_with_history();
    let dir = repo.path();
    std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();
    commit_all(dir, "a link");
    git_ok(dir, &["config", "core.symlinks", "false"]);
    std::fs::remove_file(dir.join("link")).unwrap();
    std::fs::write(dir.join("link"), "src/lib.rs").unwrap();
    is_what_git_adds(dir, "a link").await;
    let snapshot = CheckoutSnapshot::capture(dir).await.unwrap();
    let expected = [("link".to_string(), "120000".to_string())];
    assert_eq!(paths(&snapshot.overlay), expected);
}

/// Changes of every kind, under every setting: the tree is the one `git add -A` makes.
///
/// `SNAPSHOT_ROUNDS` runs more of it, `SNAPSHOT_SEED` starts at another place.
#[cfg(unix)]
#[tokio::test]
async fn whatever_changed_the_tree_is_the_one_git_adds() {
    const NAMES: [&str; 8] = [
        "a.txt",
        "run.sh",
        "src/lib.rs",
        "src/deep/x.txt",
        "docs/a b.md",
        "docs/\u{fc}.txt",
        "data.bin",
        "\"quoted\".txt",
    ];
    const TEXTS: [&str; 5] = [
        "one\ntwo\n",
        "one\r\ntwo\r\n",
        "one\r\ntwo\n",
        "one\rtwo",
        "one\0\r\ntwo\r\n",
    ];
    const ATTRIBUTES: [&str; 5] = [
        "",
        "* text=auto\n",
        "* text=auto eol=crlf\n",
        "*.txt text\n*.md -text\n",
        "*.txt text eol=crlf\n",
    ];
    let number = |name: &str| std::env::var(name).ok().and_then(|text| text.parse().ok());
    let rounds: u64 = number("SNAPSHOT_ROUNDS").unwrap_or(24);
    let first: u64 = number("SNAPSHOT_SEED").unwrap_or(1);
    for seed in first..first + rounds {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut roll = |sides: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % sides as u64) as usize
        };
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        git_ok(dir, &["init", "-q"]);
        write(dir, "a.txt", "alpha\n");
        commit_all(dir, "first");
        for step in 0..5 {
            for (name, values) in [
                ("core.autocrlf", &["true", "false", "input"][..]),
                ("core.fileMode", &["true", "true", "false"][..]),
            ] {
                git_ok(dir, &["config", name, values[roll(3)]]);
            }
            if roll(3) == 0 {
                write(dir, ".gitattributes", ATTRIBUTES[roll(ATTRIBUTES.len())]);
            }
            for _ in 0..1 + roll(5) {
                let path = dir.join(NAMES[roll(NAMES.len())]);
                match roll(8) {
                    0 => drop(std::fs::remove_file(&path)),
                    1 if path.is_file() => set_executable(&path, roll(2) == 0),
                    2 => {
                        let _ = std::fs::remove_file(&path);
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                        std::os::unix::fs::symlink("a.txt", &path).unwrap();
                    }
                    3 => drop(
                        Std::new("git")
                            .args(["add", "-A"])
                            .current_dir(dir)
                            .output(),
                    ),
                    _ => {
                        let _ = std::fs::remove_file(&path);
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                        let text = format!("{}{}", TEXTS[roll(TEXTS.len())], roll(3));
                        std::fs::write(&path, text).unwrap();
                    }
                }
            }
            is_what_git_adds(dir, &format!("seed {seed}, step {step}")).await;
            if roll(2) == 0 {
                git_ok(dir, &["add", "-A"]);
                let mut commit = Std::new("git");
                commit.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
                commit.args(["commit", "-q", "--allow-empty", "-m", "some of it"]);
                assert!(commit.current_dir(dir).status().unwrap().success());
            }
        }
    }
}

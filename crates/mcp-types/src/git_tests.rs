use super::command;
use std::path::Path;
use std::process::{Command, Stdio};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn read(dir: &Path, args: &[&str]) -> bool {
    command()
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[cfg(unix)]
#[test]
fn a_content_folder_that_looks_like_a_repository_is_not_used_as_one() {
    let base = tempfile::tempdir().unwrap();
    let repo = base.path().join("repo");
    let inner = repo.join("docs/sample");
    std::fs::create_dir_all(inner.join("objects")).unwrap();
    std::fs::create_dir_all(inner.join("refs")).unwrap();
    std::fs::write(inner.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let ran = base.path().join("ran");
    std::fs::write(
        inner.join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n\
             \tfsmonitor = \"touch '{}'; false\"\n",
            ran.display()
        ),
    )
    .unwrap();
    git(&repo, &["init", "-q"]);

    read(&inner, &["status", "--porcelain"]);
    assert!(!ran.exists(), "a setting of the content folder was used");
}

#[test]
fn a_checkout_its_subfolders_and_a_linked_worktree_are_read_as_before() {
    let base = tempfile::tempdir().unwrap();
    let repo = base.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let bare = base.path().join("bare.git");
    let (from, to) = (repo.to_str().unwrap(), bare.to_str().unwrap());
    git(base.path(), &["clone", "-q", "--bare", from, to]);
    let tree = base.path().join("tree");
    git(&bare, &["worktree", "add", "-q", tree.to_str().unwrap()]);

    for folder in [&repo, &repo.join("src"), &tree] {
        assert!(read(folder, &["status", "--porcelain"]), "{folder:?}");
        assert!(read(folder, &["rev-parse", "HEAD"]), "{folder:?}");
    }
}

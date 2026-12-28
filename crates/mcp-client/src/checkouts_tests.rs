//! Tried on what git itself makes: worktrees, a bare repository, a submodule, a git folder that
//! lies apart.

use super::*;
use tempfile::TempDir;

fn git(folder: &Path, args: &[&str]) {
    let mut git = std::process::Command::new("git");
    for set in [
        "user.name=t",
        "user.email=t@t.example",
        "init.defaultBranch=main",
        "protocol.file.allow=always",
        "commit.gpgsign=false",
    ] {
        git.args(["-c", set]);
    }
    for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(variable);
    }
    let out = git.args(args).current_dir(folder).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repository at `folder` with a commit and a folder `web` in it.
fn repository(folder: &Path) -> PathBuf {
    std::fs::create_dir_all(folder.join("web")).unwrap();
    std::fs::write(folder.join("web/a.txt"), "a\n").unwrap();
    git(folder, &["init", "-q"]);
    git(folder, &["add", "-A"]);
    git(folder, &["commit", "-q", "-m", "start"]);
    folder.to_path_buf()
}

fn desk() -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let top = real(temp.path()).unwrap();
    (temp, top)
}

#[test]
fn a_worktree_and_the_first_checkout_know_of_each_other() {
    let (_temp, desk) = desk();
    let shop = repository(&desk.join("shop"));
    assert!(!has_others(&shop), "nothing beside it yet");
    let side = desk.join("side");
    git(&shop, &["worktree", "add", "-q", "-b", "side", "../side"]);
    assert!(has_others(&shop) && has_others(&side));
    let repository = repository_of(&shop);
    assert!(repository.is_some());
    assert_eq!(repository_of(&side), repository);
    // Its folder is gone, and git has not been told yet.
    std::fs::remove_dir_all(&side).unwrap();
    assert!(shop.join(".git/worktrees/side").is_dir());
    assert!(!has_others(&shop));
}

#[test]
fn a_worktree_that_git_lists_by_a_relative_path_counts() {
    let (_temp, desk) = desk();
    let shop = repository(&desk.join("shop"));
    git(&shop, &["worktree", "add", "-q", "-b", "side", "../side"]);
    let own = shop.join(".git/worktrees/side");
    std::fs::write(own.join("gitdir"), "../../../../side/.git\n").unwrap();
    std::fs::write(
        desk.join("side/.git"),
        "gitdir: ../shop/.git/worktrees/side\n",
    )
    .unwrap();
    assert!(has_others(&shop) && has_others(&desk.join("side")));
}

#[test]
fn a_bare_repository_is_no_checkout_beside_its_only_worktree() {
    let (_temp, desk) = desk();
    let shop = repository(&desk.join("shop"));
    git(&desk, &["clone", "-q", "--bare", "shop", "store.git"]);
    let store = desk.join("store.git");
    git(&store, &["worktree", "add", "-q", "../one", "main"]);
    let one = desk.join("one");
    assert!(!has_others(&one));
    // It says so elsewhere where each checkout has settings of its own.
    git(&store, &["config", "extensions.worktreeConfig", "true"]);
    git(&store, &["config", "--worktree", "core.bare", "true"]);
    git(
        &store,
        &["config", "--file", "config", "--unset", "core.bare"],
    );
    assert!(!has_others(&one));
    git(
        &store,
        &["worktree", "add", "-q", "-b", "two", "../two", "main"],
    );
    assert!(has_others(&one) && has_others(&desk.join("two")));
    // A clone is a repository of its own.
    assert!(!has_others(&shop));
    assert_ne!(repository_of(&shop), repository_of(&one));
}

#[test]
fn a_submodule_and_a_git_folder_that_lies_apart_are_checkouts() {
    let (_temp, desk) = desk();
    let part = repository(&desk.join("part"));
    let shop = repository(&desk.join("shop"));
    git(
        &shop,
        &["submodule", "add", "-q", part.to_str().unwrap(), "part"],
    );
    let inside = shop.join("part");
    assert_eq!(checkout_of(&inside.join("web")), Some(inside.as_path()));
    assert!(!has_others(&inside) && !has_others(&shop));
    let apart = desk.join("apart");
    git(
        &desk,
        &["clone", "-q", "--separate-git-dir", "kept", "shop", "apart"],
    );
    assert_eq!(checkout_of(&apart.join("web")), Some(apart.as_path()));
    assert_eq!(repository_of(&apart), real(&desk.join("kept")));
    assert!(!has_others(&apart));
    git(&apart, &["worktree", "add", "-q", "-b", "side", "../side"]);
    assert!(has_others(&apart) && has_others(&desk.join("side")));
}

#[test]
fn the_top_is_where_git_finds_it() {
    let (_temp, desk) = desk();
    let shop = repository(&desk.join("shop"));
    assert_eq!(checkout_of(&shop.join("web")), Some(shop.as_path()));
    assert_eq!(checkout_of(&desk), None);
    // An empty `.git` makes no checkout, and one that leads nowhere is the end of the search.
    std::fs::create_dir(shop.join("web/.git")).unwrap();
    assert_eq!(checkout_of(&shop.join("web")), Some(shop.as_path()));
    std::fs::remove_dir(shop.join("web/.git")).unwrap();
    std::fs::write(shop.join("web/.git"), "gitdir: /nowhere\n").unwrap();
    let lost = shop.join("web");
    assert_eq!(checkout_of(&lost), Some(lost.as_path()));
    assert_eq!(repository_of(&lost), None);
    assert!(!has_others(&lost));
}

#[cfg(unix)]
#[test]
fn a_link_leads_to_the_folder_itself() {
    let (_temp, desk) = desk();
    let shop = repository(&desk.join("shop"));
    std::os::unix::fs::symlink(&shop, desk.join("link")).unwrap();
    assert_eq!(real(&desk.join("link/web")), Some(shop.join("web")));
    assert_eq!(real(&desk.join("nowhere")), None);
    // The only checkout there is stays the only one by another name.
    git(&desk, &["clone", "-q", "--bare", "shop", "store.git"]);
    git(
        &desk.join("store.git"),
        &["worktree", "add", "-q", "../one", "main"],
    );
    std::os::unix::fs::symlink(desk.join("one"), desk.join("other-name")).unwrap();
    assert!(!has_others(&desk.join("one")) && !has_others(&desk.join("other-name")));
}

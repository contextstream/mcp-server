// Ticket 1c22b5c1: the background indexer left `.git/index.lock` in the user's repository, so
// `git restore`, `git add`, `git commit`, `git stash` and `git checkout` failed until someone
// deleted it.
//
// `git status` takes the index lock to save refreshed stat data (an "optional lock"). The
// indexer asks `git status` whether the checkout is dirty with a time limit and kills the
// command when it runs longer, as it can on a large or freshly cloned repository. A killed git
// cannot remove its lock file. With `GIT_OPTIONAL_LOCKS=0` git never takes the lock.
use super::*;
use std::path::Path;
use std::process::Command as StdCommand;

fn git(repo: &Path, args: &[&str]) {
    let status = StdCommand::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// A repository whose `git status` cannot finish: its exclude file is a FIFO nobody writes
/// to, which git opens while it looks for untracked files, after it has refreshed the index
/// and (when optional locks are allowed) taken `.git/index.lock`. The stand-in for a checkout
/// so large that `git status` runs past the indexer's limit.
fn repo_whose_status_never_finishes(dir: &Path) -> std::path::PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "indexer@example.invalid"]);
    git(&repo, &["config", "user.name", "Indexer"]);
    std::fs::write(repo.join("main.go"), "package main\n").unwrap();
    git(&repo, &["add", "main.go"]);
    git(&repo, &["commit", "-qm", "init"]);
    let fifo = dir.join("exclude.fifo");
    assert!(StdCommand::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    git(
        &repo,
        &["config", "core.excludesFile", fifo.to_str().unwrap()],
    );
    // An untracked file, so git has to consult the exclude file.
    std::fs::write(repo.join("notes.txt"), "untracked\n").unwrap();
    repo
}

/// The fixture does what it is for: plain `git status` holds `.git/index.lock` while it is
/// blocked, and killing it leaves the lock behind. Without this, the test below could pass
/// only because git never took the lock.
#[test]
fn a_killed_git_status_leaves_its_index_lock_behind_unless_optional_locks_are_off() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_whose_status_never_finishes(temp.path());
    let lock = repo.join(".git/index.lock");

    let mut plain = StdCommand::new("git")
        .args(["status", "--porcelain=v1"])
        .current_dir(&repo)
        .env_remove("GIT_OPTIONAL_LOCKS")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // A minute at most: a busy host can be slow to start git, and only a git
    // that never takes the lock runs out the wait.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !lock.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(lock.exists(), "plain git status should hold the index lock");
    plain.kill().unwrap();
    plain.wait().unwrap();
    assert!(lock.exists(), "a killed git cannot remove its lock");
    std::fs::remove_file(&lock).unwrap();

    let mut without_optional_locks = StdCommand::new("git")
        .args(["status", "--porcelain=v1"])
        .current_dir(&repo)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(without_optional_locks.try_wait().unwrap().is_none());
    assert!(!lock.exists());
    without_optional_locks.kill().unwrap();
    without_optional_locks.wait().unwrap();
    assert!(!lock.exists());
}

/// The indexer's own check: `git status` runs past the limit, is killed, and the user's
/// repository has no `.git/index.lock` afterwards, so their next git command works.
#[test]
fn the_indexers_dirty_check_never_leaves_an_index_lock_when_git_is_killed() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_whose_status_never_finishes(temp.path());
    let lock = repo.join(".git/index.lock");

    let started = std::time::Instant::now();
    let dirty = ContextStreamClient::git_dirty(repo.to_str().unwrap());
    assert_eq!(dirty, None, "status ran past the limit and was killed");
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(
        !lock.exists(),
        "the indexer left .git/index.lock in the user's repository"
    );

    // What the user does next works: the ticket's `git restore .` failed with
    // "Unable to create .../.git/index.lock: File exists".
    git(&repo, &["config", "--unset", "core.excludesFile"]);
    std::fs::write(repo.join("main.go"), "package main // edited\n").unwrap();
    git(&repo, &["restore", "."]);
    assert_eq!(
        std::fs::read_to_string(repo.join("main.go")).unwrap(),
        "package main\n"
    );
    // The other read-only git calls of the indexer on the same checkout. Each
    // gets the same limit, which a busy host can spend starting git: the read
    // is asked again, for a minute at most, until it answers.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let head = loop {
        let head = ContextStreamClient::git_head_sha(repo.to_str().unwrap());
        if head.is_some() || std::time::Instant::now() >= deadline {
            break head;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(head.is_some());
    assert!(!lock.exists());
}

/// Every git command the product starts, in any crate, turns git's optional locks off, so none
/// of them can leave `.git/index.lock` behind when it is killed or its process dies: reading a
/// checkout never needs the lock. Each is started by `mcp_types::git::command`, which also
/// keeps a folder of a checkout's content from being used as a repository. Test code builds its
/// own fixtures and is not looked at.
#[test]
fn every_git_command_the_product_starts_turns_optional_locks_off() {
    fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if name != "tests" && name != "target" {
                    rust_files(&path, out);
                }
            } else if name.ends_with(".rs") && !name.ends_with("_tests.rs") && name != "tests.rs" {
                out.push(path);
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).unwrap().flatten() {
        let src = entry.path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    assert!(files.len() > 50, "the workspace's sources were not found");

    let spawn = ["Command::new(", "\"git\")"].concat();
    let shared = "mcp_types::git::command()";
    let mut seen = 0;
    let mut without = Vec::new();
    let mut by_itself = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // The product's code ends where the file's test module starts.
        let end = lines
            .windows(2)
            .position(|pair| {
                pair[0].trim() == "#[cfg(test)]" && pair[1].trim_start().starts_with("mod ")
            })
            .unwrap_or(lines.len());
        for (index, line) in lines[..end].iter().enumerate() {
            if line.contains(&spawn) && !file.ends_with("mcp-types/src/git.rs") {
                by_itself.push(format!("{}:{}", file.display(), index + 1));
            }
            if !line.contains(&spawn) && !line.contains(shared) {
                continue;
            }
            seen += 1;
            // The builder chain of the command: up to the statement's end.
            let chain = lines[index..end.min(index + 30)].join("\n");
            if !chain.contains("GIT_OPTIONAL_LOCKS") {
                without.push(format!(
                    "{}:{}",
                    file.strip_prefix(crates).unwrap().display(),
                    index + 1
                ));
            }
        }
    }
    assert!(seen >= 15, "only {seen} git commands were found");
    assert!(
        by_itself.is_empty(),
        "git commands not started by {shared}: {by_itself:?}"
    );
    assert!(
        without.is_empty(),
        "git commands that may take the user's index lock (add .env(\"GIT_OPTIONAL_LOCKS\", \"0\")): {without:?}"
    );
}

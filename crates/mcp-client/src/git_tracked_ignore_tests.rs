use super::*;
use std::path::Path;
use std::process::Command as StdCommand;

fn git_in(repo: &Path, args: &[&str]) {
    let status = StdCommand::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed in {}", repo.display());
}

fn init_git_repo(root: &Path) {
    git_in(root, &["init", "-q"]);
    git_in(root, &["config", "user.email", "indexer@example.invalid"]);
    git_in(root, &["config", "user.name", "Indexer"]);
}

fn write_file(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dirs");
    }
    std::fs::write(path, content).expect("write fixture file");
}

#[test]
fn tracked_but_ignored_file_is_selected_by_full_scan_and_targeted_ingest(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    // Mirrors go-gitea/gitea: `/custom/*` ignores `custom/conf` so gitignore
    // never re-enters it to evaluate `!/custom/conf/app.example.ini`, yet the
    // file is tracked by git.
    write_file(
        root,
        ".gitignore",
        "/custom/*\n!/custom/conf/app.example.ini\n*.generated.txt\n",
    );
    write_file(root, "src/main.rs", "fn main() {}\n");
    write_file(root, "custom/conf/app.example.ini", "[server]\nHTTP_PORT = 3000\n");
    write_file(root, "tracked.generated.txt", "tracked generated\n");
    git_in(root, &["add", ".gitignore", "src/main.rs"]);
    git_in(
        root,
        &[
            "add",
            "-f",
            "custom/conf/app.example.ini",
            "tracked.generated.txt",
        ],
    );
    git_in(root, &["commit", "-qm", "initial"]);

    // Untracked files remain governed by .gitignore.
    write_file(root, "custom/conf/local.ini", "LOCAL = 1\n");
    write_file(root, "untracked.generated.txt", "untracked generated\n");
    write_file(root, "notes.txt", "plain untracked note\n");

    let indexed = full_scan_paths(root)?;
    let layout = IngestRootLayout::detect(root);

    for expected in [
        "src/main.rs",
        "custom/conf/app.example.ini",
        "tracked.generated.txt",
        "notes.txt",
    ] {
        assert_eq!(
            indexed.iter().filter(|path| path.as_str() == expected).count(),
            1,
            "{expected} must appear exactly once in full scan: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, expected),
                TargetedFileDecision::Upload(_)
            ),
            "{expected} must upload via targeted ingest"
        );
        assert!(
            !ContextStreamClient::ingest_ignores_relative_path(root, expected),
            "{expected} must not be treated as ignored"
        );
        assert!(
            !ContextStreamClient::should_tombstone_absence_candidate(root, &layout, expected),
            "{expected} must not be tombstoned while present"
        );
    }

    for ignored in ["custom/conf/local.ini", "untracked.generated.txt"] {
        assert!(
            !indexed.iter().any(|path| path == ignored),
            "{ignored} is untracked and gitignored, so it must stay out: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, ignored),
                TargetedFileDecision::Delete(path) if path == ignored
            ),
            "{ignored} must be ignored by targeted ingest"
        );
        assert!(
            ContextStreamClient::ingest_ignores_relative_path(root, ignored),
            "{ignored} must be treated as ignored"
        );
        assert!(
            ContextStreamClient::should_tombstone_absence_candidate(root, &layout, ignored),
            "{ignored} must be tombstoned as ignored"
        );
    }

    Ok(())
}

#[test]
fn nested_gitignore_and_negated_rules_apply_to_untracked_files_only(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    write_file(root, ".gitignore", "*.log\n!root-keep.log\n");
    write_file(
        root,
        "nested/.gitignore",
        "*.tmp\n!untracked-negated.tmp\nsecret-dir/\n",
    );
    write_file(root, "tracked.log", "tracked log\n");
    write_file(root, "nested/tracked.tmp", "tracked nested tmp\n");
    write_file(root, "nested/secret-dir/tracked.rs", "pub fn tracked() {}\n");
    git_in(root, &["add", ".gitignore", "nested/.gitignore"]);
    git_in(
        root,
        &[
            "add",
            "-f",
            "tracked.log",
            "nested/tracked.tmp",
            "nested/secret-dir/tracked.rs",
        ],
    );
    git_in(root, &["commit", "-qm", "initial"]);

    // Untracked files exercising root negation, nested negation, nested dir
    // ignore, and non-matching scope outside nested/.
    write_file(root, "root-keep.log", "negated root log\n");
    write_file(root, "root-drop.log", "ignored root log\n");
    write_file(root, "nested/untracked-negated.tmp", "negated nested tmp\n");
    write_file(root, "nested/untracked-drop.tmp", "ignored nested tmp\n");
    write_file(root, "nested/secret-dir/untracked.rs", "pub fn ignored() {}\n");
    write_file(root, "outside.tmp", "outside nested gitignore scope\n");

    let indexed = full_scan_paths(root)?;

    for expected in [
        "tracked.log",
        "nested/tracked.tmp",
        "nested/secret-dir/tracked.rs",
        "root-keep.log",
        "nested/untracked-negated.tmp",
        "outside.tmp",
    ] {
        assert!(
            indexed.iter().any(|path| path == expected),
            "{expected} must be selected by full scan: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, expected),
                TargetedFileDecision::Upload(_)
            ),
            "{expected} must upload via targeted ingest"
        );
        assert!(
            !ContextStreamClient::ingest_ignores_relative_path(root, expected),
            "{expected} must not be ignored"
        );
    }

    for ignored in [
        "root-drop.log",
        "nested/untracked-drop.tmp",
        "nested/secret-dir/untracked.rs",
    ] {
        assert!(
            !indexed.iter().any(|path| path == ignored),
            "{ignored} must remain ignored by full scan: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, ignored),
                TargetedFileDecision::Delete(path) if path == ignored
            ),
            "{ignored} must be ignored by targeted ingest"
        );
        assert!(
            ContextStreamClient::ingest_ignores_relative_path(root, ignored),
            "{ignored} must be ignored"
        );
    }

    Ok(())
}

#[test]
fn non_git_folder_keeps_existing_gitignore_and_negation_behaviour(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();

    write_file(
        root,
        ".gitignore",
        "/custom/*\n!/custom/conf/app.example.ini\n*.log\n!keep.log\n",
    );
    write_file(root, "sub/.gitignore", "*.tmp\n!keep.tmp\n");
    write_file(root, "src/main.rs", "fn main() {}\n");
    write_file(root, "custom/conf/app.example.ini", "PORT = 3000\n");
    write_file(root, "drop.log", "ignored\n");
    write_file(root, "keep.log", "negated\n");
    write_file(root, "sub/drop.tmp", "ignored\n");
    write_file(root, "sub/keep.tmp", "negated\n");

    let indexed = full_scan_paths(root)?;

    for expected in ["src/main.rs", "keep.log", "sub/keep.tmp"] {
        assert!(
            indexed.iter().any(|path| path == expected),
            "{expected} must be selected in non-git folder: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, expected),
                TargetedFileDecision::Upload(_)
            ),
            "{expected} must upload in non-git folder"
        );
    }

    for ignored in ["custom/conf/app.example.ini", "drop.log", "sub/drop.tmp"] {
        assert!(
            !indexed.iter().any(|path| path == ignored),
            "{ignored} must remain ignored in non-git folder: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, ignored),
                TargetedFileDecision::Delete(path) if path == ignored
            ),
            "{ignored} must be ignored by targeted ingest in non-git folder"
        );
        assert!(
            ContextStreamClient::ingest_ignores_relative_path(root, ignored),
            "{ignored} must be ignored in non-git folder"
        );
    }

    Ok(())
}

#[test]
fn explicit_contextstream_ignore_and_safety_filters_still_exclude_tracked_files(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    write_file(
        root,
        INGEST_PROJECT_IGNORE_FILE,
        "excluded-by-contextstream.txt\nprivate-dir/\n",
    );
    write_file(root, ".contextignore", "excluded-by-contextignore.txt\n");
    write_file(root, ".git/info/exclude", "excluded-by-git-info.txt\n");
    write_file(root, "excluded-by-contextstream.txt", "do not index\n");
    write_file(root, "private-dir/tracked.txt", "do not index dir\n");
    write_file(root, "excluded-by-contextignore.txt", "do not index\n");
    write_file(root, "secret.key", "dummy key material\n");
    write_file(root, "excluded-by-git-info.txt", "tracked despite info/exclude\n");

    git_in(
        root,
        &[
            "add",
            "-f",
            ".contextignore",
            "excluded-by-contextstream.txt",
            "private-dir/tracked.txt",
            "excluded-by-contextignore.txt",
            "secret.key",
            "excluded-by-git-info.txt",
        ],
    );
    git_in(root, &["commit", "-qm", "initial"]);

    let indexed = full_scan_paths(root)?;

    assert!(
        indexed.iter().any(|path| path == "excluded-by-git-info.txt"),
        "tracked file matched only by .git/info/exclude must be selected: {indexed:?}"
    );
    assert!(
        matches!(
            targeted_decision(root, "excluded-by-git-info.txt"),
            TargetedFileDecision::Upload(_)
        ),
        "excluded-by-git-info.txt must upload via targeted ingest"
    );

    for excluded in [
        "excluded-by-contextstream.txt",
        "private-dir/tracked.txt",
        "excluded-by-contextignore.txt",
        "secret.key",
    ] {
        assert!(
            !indexed.iter().any(|path| path == excluded),
            "{excluded} must stay excluded even when tracked: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, excluded),
                TargetedFileDecision::Delete(path) if path == excluded
            ),
            "{excluded} must stay excluded in targeted ingest"
        );
    }

    Ok(())
}

#[test]
fn tracked_file_matched_by_dot_ignore_stays_excluded(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    write_file(root, ".ignore", "/options/\nassets/*.json\n");
    write_file(root, "nested/.ignore", "generated.txt\n");
    write_file(root, "src/main.rs", "fn main() {}\n");
    write_file(root, "options/tracked-template", "tracked under .ignore dir\n");
    write_file(root, "assets/generated.json", "{\"generated\":true}\n");
    write_file(root, "nested/generated.txt", "tracked under nested .ignore\n");
    write_file(root, "nested/kept.txt", "kept sibling\n");

    git_in(
        root,
        &[
            "add",
            ".ignore",
            "nested/.ignore",
            "src/main.rs",
            "options/tracked-template",
            "assets/generated.json",
            "nested/generated.txt",
            "nested/kept.txt",
        ],
    );
    git_in(root, &["commit", "-qm", "initial"]);

    // Untracked file under `.ignore` also stays excluded.
    write_file(root, "options/untracked-template", "untracked under .ignore\n");

    let indexed = full_scan_paths(root)?;
    let layout = IngestRootLayout::detect(root);

    for expected in ["src/main.rs", "nested/kept.txt"] {
        assert!(
            indexed.iter().any(|path| path == expected),
            "{expected} must be selected: {indexed:?}"
        );
        assert!(matches!(
            targeted_decision(root, expected),
            TargetedFileDecision::Upload(_)
        ));
        assert!(!ContextStreamClient::ingest_ignores_relative_path(
            root, expected
        ));
    }

    for excluded in [
        "options/tracked-template",
        "options/untracked-template",
        "assets/generated.json",
        "nested/generated.txt",
    ] {
        assert!(
            !indexed.iter().any(|path| path == excluded),
            "{excluded} matched by .ignore must stay out of full scan: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, excluded),
                TargetedFileDecision::Delete(path) if path == excluded
            ),
            "{excluded} matched by .ignore must stay out of targeted ingest"
        );
        assert!(
            ContextStreamClient::ingest_ignores_relative_path(root, excluded),
            "{excluded} matched by .ignore must be treated as ignored"
        );
        assert!(
            ContextStreamClient::should_tombstone_absence_candidate(root, &layout, excluded),
            "{excluded} matched by .ignore must be tombstoned"
        );
    }

    Ok(())
}

#[test]
fn tracked_file_matched_by_both_gitignore_and_dot_ignore_stays_excluded(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    write_file(
        root,
        ".gitignore",
        "/custom/*\n!/custom/conf/app.example.ini\n/generated/\n*.gen.txt\n",
    );
    write_file(root, ".ignore", "/generated/\n*.gen.txt\n");
    write_file(root, "custom/conf/app.example.ini", "[server]\nPORT = 3000\n");
    write_file(root, "generated/tracked.json", "{\"bulk\":1}\n");
    write_file(root, "both.gen.txt", "matched by both\n");

    git_in(root, &["add", ".gitignore", ".ignore"]);
    git_in(
        root,
        &[
            "add",
            "-f",
            "custom/conf/app.example.ini",
            "generated/tracked.json",
            "both.gen.txt",
        ],
    );
    git_in(root, &["commit", "-qm", "initial"]);

    let indexed = full_scan_paths(root)?;
    let layout = IngestRootLayout::detect(root);

    // Matched only by .gitignore -> selected.
    assert!(
        indexed.iter().any(|path| path == "custom/conf/app.example.ini"),
        "tracked file matched only by .gitignore must be selected: {indexed:?}"
    );
    assert!(matches!(
        targeted_decision(root, "custom/conf/app.example.ini"),
        TargetedFileDecision::Upload(_)
    ));
    assert!(!ContextStreamClient::ingest_ignores_relative_path(
        root,
        "custom/conf/app.example.ini"
    ));

    // Matched by both .gitignore and .ignore -> stays out.
    for excluded in ["generated/tracked.json", "both.gen.txt"] {
        assert!(
            !indexed.iter().any(|path| path == excluded),
            "{excluded} matched by both .gitignore and .ignore must stay out: {indexed:?}"
        );
        assert!(
            matches!(
                targeted_decision(root, excluded),
                TargetedFileDecision::Delete(path) if path == excluded
            ),
            "{excluded} matched by both .gitignore and .ignore must stay out of targeted ingest"
        );
        assert!(
            ContextStreamClient::ingest_ignores_relative_path(root, excluded),
            "{excluded} matched by both must be treated as ignored"
        );
        assert!(
            ContextStreamClient::should_tombstone_absence_candidate(root, &layout, excluded),
            "{excluded} matched by both must be tombstoned"
        );
    }

    Ok(())
}

#[test]
fn capped_paged_scan_includes_tracked_but_ignored_files_in_order_without_duplicates(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let _env_guard = env_test_mutex()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    write_file(root, ".gitignore", "a.rs\nc.rs\ne.rs\n");
    write_file(root, "a.rs", "pub fn a() {}\n");
    write_file(root, "b.rs", "pub fn b() {}\n");
    write_file(root, "c.rs", "pub fn c() {}\n");
    write_file(root, "d.rs", "pub fn d() {}\n");
    git_in(root, &["add", ".gitignore", "b.rs", "d.rs"]);
    git_in(root, &["add", "-f", "a.rs", "c.rs"]);
    git_in(root, &["commit", "-qm", "initial"]);
    write_file(root, "e.rs", "pub fn e() {}\n");

    let client = ContextStreamClient::new(Config::default());
    let scope = format!("tracked-paged-{}", Uuid::new_v4());
    let first = client.read_local_files_scoped(
        root.to_string_lossy().as_ref(),
        2,
        false,
        &scope,
        None,
        false,
    )?;
    assert!(!first.complete);
    let first_paths: Vec<String> = first
        .files
        .iter()
        .filter_map(|file| file["path"].as_str().map(str::to_string))
        .collect();
    assert_eq!(first_paths, vec![".gitignore", "a.rs"]);
    ContextStreamClient::apply_scan_cursor_update(&first.cursor_update);

    let second = client.read_local_files_scoped(
        root.to_string_lossy().as_ref(),
        2,
        false,
        &scope,
        None,
        false,
    )?;
    assert!(!second.complete);
    let second_paths: Vec<String> = second
        .files
        .iter()
        .filter_map(|file| file["path"].as_str().map(str::to_string))
        .collect();
    assert_eq!(second_paths, vec!["b.rs", "c.rs"]);
    ContextStreamClient::apply_scan_cursor_update(&second.cursor_update);

    let third = client.read_local_files_scoped(
        root.to_string_lossy().as_ref(),
        2,
        false,
        &scope,
        None,
        false,
    )?;
    assert!(third.complete);
    let third_paths: Vec<String> = third
        .files
        .iter()
        .filter_map(|file| file["path"].as_str().map(str::to_string))
        .collect();
    assert_eq!(third_paths, vec!["d.rs"]);
    assert_eq!(
        third.observed_paths.as_ref().expect("epoch union"),
        &std::collections::HashSet::from([
            ".gitignore".to_string(),
            "a.rs".to_string(),
            "b.rs".to_string(),
            "c.rs".to_string(),
            "d.rs".to_string(),
        ])
    );
    ContextStreamClient::apply_scan_cursor_update(&third.cursor_update);

    Ok(())
}

#[test]
fn tracked_but_ignored_glob_metacharacters_and_deleted_or_symlink_entries_behave_safely(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    write_file(root, ".gitignore", "/custom/*\n");
    write_file(root, "custom/config[1].ini", "KEY = 1\n");
    write_file(root, "custom/deleted.ini", "GONE = 1\n");
    write_file(root, "target.txt", "target\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("target.txt"), root.join("custom/link.ini"))?;

    let mut to_add = vec!["custom/config[1].ini", "custom/deleted.ini", "target.txt"];
    #[cfg(unix)]
    to_add.push("custom/link.ini");
    git_in(root, &["add", ".gitignore"]);
    let mut add_f = vec!["add", "-f"];
    add_f.extend(to_add);
    git_in(root, &add_f);
    git_in(root, &["commit", "-qm", "initial"]);

    // Untracked sibling with same glob stem must stay ignored; deleted tracked
    // file must not break scan completeness.
    write_file(root, "custom/config2.ini", "KEY = 2\n");
    std::fs::remove_file(root.join("custom/deleted.ini"))?;

    let indexed = full_scan_paths(root)?;
    assert!(indexed.iter().any(|path| path == "custom/config[1].ini"));
    assert!(!indexed.iter().any(|path| path == "custom/config2.ini"));
    assert!(!indexed.iter().any(|path| path == "custom/deleted.ini"));
    assert!(!indexed.iter().any(|path| path == "custom/link.ini"));

    assert!(matches!(
        targeted_decision(root, "custom/config[1].ini"),
        TargetedFileDecision::Upload(_)
    ));
    assert!(matches!(
        targeted_decision(root, "custom/config2.ini"),
        TargetedFileDecision::Delete(path) if path == "custom/config2.ini"
    ));

    Ok(())
}

#[test]
fn full_scan_and_targeted_ingest_agree_on_unlisted_extensions_and_rejections(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);

    write_file(root, "templates/home.tmpl", "<h1>{{.Title}}</h1>\n");
    write_file(root, "views/index.gohtml", "<p>{{.Body}}</p>\n");
    write_file(root, "go.mod", "module example.invalid/app\n\ngo 1.23\n");
    write_file(root, "config/app.conf", "port = 8080\n");
    std::fs::write(root.join("blob.tmpl"), [0x00, 0xff, 0xfe])?;
    std::fs::write(root.join("oversized.tmpl"), vec![b'a'; 5 * 1024 * 1024 + 1])?;
    write_file(root, "secret.key", "not a real key\n");
    write_file(root, ".env.local", "TOKEN=placeholder\n");
    git_in(root, &["add", "-A"]);
    git_in(root, &["commit", "-qm", "initial"]);

    let indexed = full_scan_paths(root)?;
    for selected in [
        "templates/home.tmpl",
        "views/index.gohtml",
        "go.mod",
        "config/app.conf",
    ] {
        assert!(
            indexed.iter().any(|path| path == selected),
            "{selected}: {indexed:?}"
        );
        assert!(matches!(
            targeted_decision(root, selected),
            TargetedFileDecision::Upload(_)
        ));
    }
    for rejected in ["blob.tmpl", "oversized.tmpl", "secret.key", ".env.local"] {
        assert!(
            !indexed.iter().any(|path| path == rejected),
            "{rejected}: {indexed:?}"
        );
        assert!(matches!(
            targeted_decision(root, rejected),
            TargetedFileDecision::Delete(path) if path == rejected
        ));
    }

    Ok(())
}

/// A watcher watches the folders `ingest_folders` names and no other, so each
/// file the full scan reads must be in one, and no folder it never enters may
/// be named.
#[test]
fn ingest_folders_are_those_the_full_scan_reads_files_from(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init_git_repo(root);
    write_file(root, ".gitignore", "/custom/*\n/cache/\n");
    write_file(root, ".contextstream/ignore", "/private/\n");
    write_file(root, "docs/.contextignore", "drafts/\n");
    for file in [
        "top.txt",
        "src/deep/er/a.rs",
        "docs/a.md",
        "docs/drafts/b.md",
        "custom/conf/app/tracked.ini",
        "custom/other/untracked.ini",
        "cache/x/y.txt",
        "private/tracked.md",
        "target/debug/a.rs",
        "web/node_modules/p/a.js",
        "web/a.ts",
        "clone/src/a.rs",
        "packages/own/src/a.rs",
    ] {
        write_file(root, file, "text\n");
    }
    git_in(
        root,
        &["add", "-f", "custom/conf/app/tracked.ini", "private/tracked.md"],
    );
    init_git_repo(&root.join("clone"));

    let none = std::collections::BTreeSet::new();
    let names = |paths: &std::collections::BTreeSet<std::path::PathBuf>| -> Vec<String> {
        let mut names: Vec<String> = paths
            .iter()
            .map(|path| path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        names.sort();
        names
    };

    let whole = ContextStreamClient::ingest_folders(root, None, &none, 100);
    assert!(whole.complete);
    assert_eq!(
        names(&whole.folders),
        [
            "", "custom", "custom/conf", "custom/conf/app", "docs", "packages", "packages/own",
            "packages/own/src", "src", "src/deep", "src/deep/er", "web",
        ]
    );
    let scanned = full_scan_paths(root)?;
    assert!(scanned.iter().any(|path| path == "custom/conf/app/tracked.ini"));
    for path in &scanned {
        let folder = root.join(path).parent().unwrap().to_path_buf();
        assert!(whole.folders.contains(&folder), "{path} is in no named folder");
    }

    // A checkout of its own is left out.
    let own = std::collections::BTreeSet::from([root.join("packages/own")]);
    let outer = ContextStreamClient::ingest_folders(root, None, &own, 100);
    assert!(names(&outer.folders).contains(&"packages".to_string()));
    assert!(!names(&outer.folders).iter().any(|name| name.starts_with("packages/")));

    // Only a part, with its files, under the same rules.
    let part = ["custom", "docs", "src/deep", "cache", "clone/src", "target"]
        .iter()
        .map(|name| root.join(name))
        .collect();
    let part = ContextStreamClient::ingest_folders(root, Some(&part), &none, 100);
    assert_eq!(
        names(&part.folders),
        ["custom", "custom/conf", "custom/conf/app", "docs", "src/deep", "src/deep/er"]
    );
    assert_eq!(
        names(&part.files),
        [
            "custom/conf/app/tracked.ini",
            "docs/.contextignore",
            "docs/a.md",
            "src/deep/er/a.rs",
        ]
    );

    // No more than asked for, and it says so.
    let few = ContextStreamClient::ingest_folders(root, None, &none, 4);
    assert_eq!((few.folders.len(), few.complete), (4, false));
    Ok(())
}

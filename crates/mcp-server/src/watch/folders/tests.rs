use super::*;
use std::process::Command;

/// A system that registers folders as long as it has `room`.
#[derive(Clone, Default)]
struct System(Arc<Mutex<SystemState>>);

struct SystemState {
    folders: BTreeSet<PathBuf>,
    room: usize,
    /// Files to write as soon as a folder is registered: what comes up between
    /// the walk of a folder and its registration.
    late: BTreeMap<PathBuf, PathBuf>,
}

impl Default for SystemState {
    fn default() -> Self {
        Self {
            folders: BTreeSet::new(),
            room: usize::MAX,
            late: BTreeMap::new(),
        }
    }
}

impl System {
    fn state(&self) -> std::sync::MutexGuard<'_, SystemState> {
        self.0.lock().unwrap()
    }

    /// The registered folders at and below `base`, named from there.
    fn watched(&self, base: &Path) -> Vec<String> {
        let state = self.state();
        names(
            state.folders.iter().filter(|path| path.starts_with(base)),
            base,
        )
    }
}

impl FolderWatcher for System {
    fn watch_folder(&mut self, folder: &Path) -> notify::Result<()> {
        let mut state = self.state();
        if !folder.is_dir() {
            return Err(notify::Error::path_not_found());
        }
        if !state.folders.contains(folder) && state.folders.len() >= state.room {
            return Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch));
        }
        if let Some(file) = state.late.remove(folder) {
            write(&file);
        }
        state.folders.insert(folder.to_path_buf());
        Ok(())
    }

    fn unwatch_folder(&mut self, folder: &Path) {
        assert!(
            self.state().folders.remove(folder),
            "{} was not registered",
            folder.display()
        );
    }
}

fn names<'a>(paths: impl IntoIterator<Item = &'a PathBuf>, base: &Path) -> Vec<String> {
    let mut names: Vec<String> = paths
        .into_iter()
        .map(|path| path.strip_prefix(base).unwrap().display().to_string())
        .collect();
    names.sort();
    names
}

fn write(file: &Path) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "text\n").unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let done = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git");
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A temporary folder that no rule for folder names keeps out.
fn base() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::Builder::new()
        .prefix("watched")
        .tempdir()
        .unwrap();
    let base = temp.path().canonicalize().unwrap();
    (temp, base)
}

fn watches(limit: usize) -> (System, FolderWatches<System>) {
    let system = System::default();
    (system.clone(), FolderWatches::new(system, limit))
}

fn event(kind: notify::EventKind, path: &Path) -> notify::Event {
    notify::Event::new(kind).add_path(path.to_path_buf())
}

fn news(events: &[notify::Event]) -> FolderNews {
    let mut news = FolderNews::default();
    for event in events {
        news.note(event);
    }
    news
}

const NEW_FOLDER: notify::EventKind = notify::EventKind::Create(notify::event::CreateKind::Folder);
const FOLDER_GONE: notify::EventKind = notify::EventKind::Remove(notify::event::RemoveKind::Folder);
const WRITTEN: notify::EventKind = notify::EventKind::Access(notify::event::AccessKind::Close(
    notify::event::AccessMode::Write,
));

#[test]
fn only_folders_the_scan_reads_are_registered() {
    let (_temp, base) = base();
    let root = base.join("proj");
    for file in [
        "src/bin/main.rs",
        ".github/workflows/ci.yml",
        "node_modules/pkg/lib/index.js",
        "target/debug/deps/x.rs",
        "web/node_modules/pkg/index.js",
        "generated/big/a.txt",
        "generated/kept/deep/tracked.txt",
        "private/notes/a.md",
        "clones/other/src/lib.rs",
        "clones/tree/src/lib.rs",
    ] {
        write(&root.join(file));
    }
    git(&root, &["init", "-q"]);
    git(&root.join("clones/other"), &["init", "-q"]);
    // A linked worktree has a file of that name.
    std::fs::write(root.join("clones/tree/.git"), "gitdir: elsewhere\n").unwrap();
    std::fs::write(root.join(".gitignore"), "/generated/\n").unwrap();
    git(&root, &["add", "-f", "generated/kept/deep/tracked.txt"]);
    std::fs::create_dir_all(root.join(".contextstream")).unwrap();
    std::fs::write(root.join(".contextstream/ignore"), "/private/\n").unwrap();

    let (system, mut watches) = watches(100);
    let report = watches.apply(vec![text(&root)]);

    assert_eq!(report.started, [text(&root)]);
    assert_eq!(
        system.watched(&root),
        [
            "",
            ".github",
            ".github/workflows",
            "clones",
            "generated",
            "generated/kept",
            "generated/kept/deep",
            "src",
            "src/bin",
            "web",
        ]
    );
    assert_eq!(watches.registered, 10);

    // Nothing is new on the next pass.
    assert_eq!(watches.apply(vec![text(&root)]), FolderReport::default());
    // A checkout that is no longer wanted keeps nothing.
    watches.apply(Vec::new());
    assert!(system.watched(&root).is_empty());
    assert_eq!(watches.registered, 0);
}

#[test]
fn a_new_folder_is_registered_and_its_early_files_are_reported() {
    let (_temp, base) = base();
    let root = base.join("proj");
    write(&root.join("src/main.rs"));
    let (system, mut watches) = watches(100);
    watches.apply(vec![text(&root)]);

    // All of it is there before the watcher hears of the first folder, except
    // one file, written after the walk has passed its folder.
    write(&root.join("new/a.rs"));
    write(&root.join("new/deep/er/b.rs"));
    write(&root.join("new/node_modules/pkg/index.js"));
    system
        .state()
        .late
        .insert(root.join("new/deep"), root.join("new/deep/late/c.rs"));
    let report = watches.take_news(news(&[
        event(NEW_FOLDER, &root.join("new")),
        event(NEW_FOLDER, &root.join("node_modules")),
    ]));

    assert_eq!(
        names(&report.files, &root),
        ["new/a.rs", "new/deep/er/b.rs", "new/deep/late/c.rs"]
    );
    assert!(report.scan.is_empty());
    assert_eq!(
        system.watched(&root),
        ["", "new", "new/deep", "new/deep/er", "new/deep/late", "src"]
    );

    // A file of that kind of event, or a folder known already, changes nothing.
    let report = watches.take_news(news(&[
        event(NEW_FOLDER, &root.join("new/deep")),
        event(NEW_FOLDER, &root.join("new/a.rs")),
    ]));
    assert_eq!(report, FolderReport::default());
}

#[test]
fn many_files_in_a_new_folder_ask_for_one_scan() {
    let (_temp, base) = base();
    let root = base.join("proj");
    write(&root.join("main.rs"));
    let (_, mut watches) = watches(100);
    watches.apply(vec![text(&root)]);
    for index in 0..=WATCH_TARGETED_MAX {
        write(&root.join(format!("new/{index}.rs")));
    }
    let report = watches.take_news(news(&[event(NEW_FOLDER, &root.join("new"))]));
    assert!(report.files.is_empty());
    assert_eq!(report.scan, BTreeSet::from([text(&root)]));
}

#[test]
fn removed_and_renamed_folders_are_let_go() {
    let (_temp, base) = base();
    let root = base.join("proj");
    write(&root.join("a/b/x.rs"));
    write(&root.join("a.old/x.rs"));
    write(&root.join("c/d/x.rs"));
    let (system, mut watches) = watches(100);
    watches.apply(vec![text(&root)]);

    use notify::event::{ModifyKind, RenameMode};
    let renamed = |mode| notify::EventKind::Modify(ModifyKind::Name(mode));
    std::fs::rename(root.join("a"), root.join("z")).unwrap();
    std::fs::remove_dir_all(root.join("c")).unwrap();
    // Made anew in the meantime, with other contents.
    write(&root.join("c/e/y.rs"));
    let report = watches.take_news(news(&[
        event(renamed(RenameMode::From), &root.join("a")),
        event(renamed(RenameMode::To), &root.join("z")),
        event(FOLDER_GONE, &root.join("c/d")),
        event(FOLDER_GONE, &root.join("c")),
        event(NEW_FOLDER, &root.join("c")),
    ]));
    assert_eq!(system.watched(&root), ["", "a.old", "c", "c/e", "z", "z/b"]);
    assert_eq!(watches.registered, 6);
    assert_eq!(names(&report.files, &root), ["c/e/y.rs", "z/b/x.rs"]);
}

#[test]
fn a_checkout_removed_and_made_anew_is_watched_again() {
    let (_temp, base) = base();
    let root = base.join("proj");
    write(&root.join("a/x.rs"));
    let (system, mut watches) = watches(100);
    watches.apply(vec![text(&root)]);

    std::fs::remove_dir_all(&root).unwrap();
    let report = watches.take_news(news(&[event(FOLDER_GONE, &root)]));
    assert_eq!(report, FolderReport::default());
    assert!(system.watched(&base).is_empty());

    write(&root.join("b/x.rs"));
    assert_eq!(watches.apply(vec![text(&root)]).started, [text(&root)]);
    assert_eq!(system.watched(&root), ["", "b"]);
}

#[test]
fn changed_ignore_rules_change_what_is_registered() {
    let (_temp, base) = base();
    let root = base.join("proj");
    write(&root.join("docs/a.md"));
    write(&root.join("notes/b.md"));
    let rules = root.join(".gitignore");
    std::fs::write(&rules, "/notes/\n").unwrap();
    let (system, mut watches) = watches(100);
    watches.apply(vec![text(&root)]);
    assert_eq!(system.watched(&root), ["", "docs"]);

    std::fs::write(&rules, "/docs/\n").unwrap();
    let now = Instant::now();
    assert_eq!(watches.poll(now), FolderReport::default());
    watches.take_news(news(&[event(WRITTEN, &rules)]));
    let report = watches.poll(now + LOOK_REST_MIN * 2);
    assert_eq!(system.watched(&root), ["", "notes"]);
    assert_eq!(names(&report.files, &root), ["notes/b.md"]);

    // No event says so when the rules outside the checkout's files change, or
    // when events were lost: the next look finds it.
    std::fs::write(&rules, "").unwrap();
    assert_eq!(watches.poll(Instant::now()), FolderReport::default());
    let report = watches.poll(Instant::now() + LOOK_INTERVAL * 2);
    assert_eq!(names(&report.files, &root), ["docs/a.md"]);

    write(&root.join("lost/c.md"));
    let mut lost = FolderNews::default();
    assert!(lost
        .note(&notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan)));
    watches.take_news(lost);
    let report = watches.poll(Instant::now() + LOOK_INTERVAL / 2);
    assert_eq!(names(&report.files, &root), ["lost/c.md"]);
    assert_eq!(system.watched(&root), ["", "docs", "lost", "notes"]);
}

#[test]
fn the_limit_holds_and_full_scans_cover_the_rest() {
    let (_temp, base) = base();
    let (small, large, larger) = (base.join("small"), base.join("a-large"), base.join("b"));
    write(&small.join("one/x.rs"));
    for index in 0..6 {
        write(&large.join(format!("d{index}/x.rs")));
        write(&larger.join(format!("d{index}/e/x.rs")));
    }
    let (system, mut watches) = watches(6);
    let all = vec![text(&small), text(&large), text(&larger)];
    watches.apply(all.clone());
    // The small one is watched whole although it comes last by name.
    assert_eq!(system.watched(&small).len(), 2);
    assert_eq!(system.state().folders.len(), 6);
    assert_eq!(watches.registered, 6);

    // The others are scanned, one a minute and each every ten minutes.
    let start = Instant::now();
    let mut scans = Vec::new();
    for second in 0..=(2 * SCAN_INTERVAL.as_secs() - 1) {
        let now = start + Duration::from_secs(second);
        for root in watches.poll(now).scan {
            scans.push((second, root));
        }
    }
    let of = |root: &Path| -> Vec<u64> {
        scans
            .iter()
            .filter(|(_, scanned)| *scanned == text(root))
            .map(|(second, _)| *second)
            .collect()
    };
    let (first, second) = (of(&large), of(&larger));
    assert_eq!((first.len(), second.len()), (2, 2), "{scans:?}");
    assert!(of(&small).is_empty(), "{scans:?}");
    assert_eq!(first[1] - first[0], SCAN_INTERVAL.as_secs());
    assert!(first[0].abs_diff(second[0]) >= SCAN_SPACING.as_secs());

    // A folder that finds no room: its files are reported, and it is no reason
    // to register more.
    write(&small.join("two/y.rs"));
    let report = watches.take_news(news(&[event(NEW_FOLDER, &small.join("two"))]));
    assert_eq!(names(&report.files, &small), ["two/y.rs"]);
    assert_eq!(system.state().folders.len(), 6);
    assert!(watches.checkouts[&small].scan_at.is_some());

    // It is said once.
    assert!(!watches.limit_told);
    watches.tell_limit();
    assert!(watches.limit_told);

    // With room again, everything is watched and the scans end.
    watches.apply(vec![text(&small)]);
    let after = Instant::now() + LOOK_INTERVAL * 2;
    watches.poll(after);
    assert_eq!(system.watched(&small), ["", "one", "two"]);
    assert!(watches.poll(after + SCAN_INTERVAL * 2).scan.is_empty());
}

#[test]
fn a_system_without_free_watches_is_asked_again_later() {
    let (_temp, base) = base();
    let root = base.join("proj");
    write(&root.join("a/x.rs"));
    write(&root.join("b/x.rs"));
    let (system, mut watches) = watches(100);
    system.state().room = 1;
    watches.apply(vec![text(&root)]);
    assert_eq!(system.watched(&root), [""]);
    assert_eq!(
        watches.poll(Instant::now()).scan,
        BTreeSet::from([text(&root)])
    );

    system.state().room = 100;
    let later = Instant::now() + LOOK_INTERVAL * 2;
    let report = watches.poll(later);
    assert_eq!(system.watched(&root), ["", "a", "b"]);
    assert_eq!(names(&report.files, &root), ["a/x.rs", "b/x.rs"]);
    assert!(watches.poll(later + SCAN_INTERVAL * 2).scan.is_empty());
}

#[test]
fn a_checkout_inside_another_is_registered_once() {
    let (_temp, base) = base();
    let outer = base.join("outer");
    let inner = outer.join("packages/inner");
    write(&outer.join("src/x.rs"));
    write(&inner.join("lib/y.rs"));
    let everything = [
        "",
        "packages",
        "packages/inner",
        "packages/inner/lib",
        "src",
    ];

    let (system, mut watches) = watches(100);
    watches.apply(vec![text(&outer), text(&inner)]);
    assert_eq!(system.watched(&outer), everything);
    assert_eq!(watches.registered, everything.len());
    assert_eq!(
        names(&watches.checkouts[&inner].folders, &inner),
        ["", "lib"]
    );

    // Its folders go to the outer one when it is no longer wanted, and back.
    watches.apply(vec![text(&outer)]);
    assert_eq!(system.watched(&outer), everything);
    assert_eq!(watches.registered, everything.len());
    watches.apply(vec![text(&outer), text(&inner)]);
    assert_eq!(system.watched(&outer), everything);
    assert_eq!(watches.registered, everything.len());

    // A new folder in it is its own.
    write(&inner.join("new/z.rs"));
    let report = watches.take_news(news(&[event(NEW_FOLDER, &inner.join("new"))]));
    assert_eq!(names(&report.files, &inner), ["new/z.rs"]);
    assert_eq!(
        names(&watches.checkouts[&inner].folders, &inner),
        ["", "lib", "new"]
    );
}

#[test]
fn the_limit_is_a_part_of_what_the_system_allows() {
    assert_eq!(limit_for(Some(8_192)), 2_048);
    assert_eq!(limit_for(Some(120_000)), 30_000);
    assert_eq!(limit_for(Some(1_048_576)), FOLDER_WATCHES_MAX);
    assert_eq!(limit_for(Some(0)), 0);
    assert_eq!(limit_for(None), 2_048);
}

#[test]
fn news_wakes_the_thread_once_and_leaves_out_what_no_index_holds() {
    let mut news = FolderNews::default();
    let root = Path::new("/home/u/proj");
    assert!(!news.note(&event(WRITTEN, &root.join("src/main.rs"))));
    assert!(!news.note(&event(NEW_FOLDER, &root.join("target/debug"))));
    assert!(!news.note(&event(
        notify::EventKind::Create(notify::event::CreateKind::File),
        &root.join("src/new.rs")
    )));
    assert!(news.note(&event(NEW_FOLDER, &root.join("src/new"))));
    assert!(!news.note(&event(FOLDER_GONE, &root.join("src/new"))));

    // More than can be gone through one by one: everything is looked at.
    for index in 0..=CHANGES_GATHERED_MAX {
        news.note(&event(NEW_FOLDER, &root.join(format!("d{index}"))));
    }
    assert!(news.lost);
    assert!(news.appeared.len() < CHANGES_GATHERED_MAX);
}

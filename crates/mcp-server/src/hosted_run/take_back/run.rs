//! The flow of `run --tests-here`: read the line, make the call (once more when what came back was
//! broken), then run the executables.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use mcp_client::check_routing;

use super::super::{
    conclude, not_run, not_run_line, now_unix_ms, quoted_if_needed, remote_only_end, status_code,
    switched_off, try_remote, write_remote_receipt, write_stderr_line, RemoteRunReceipt,
    RunOptions, Tried,
};
use super::bound::{self, There};
use super::line::{TestLine, NO_RUN};
use super::store::{Store, FOLDER};
use super::taking::{Host, Taken, Taking, Verdict};
use super::{here_as_typed, RUNNING};

/// Run `command`, a `cargo test` line, with its tests compiled remotely and run here.
pub(super) async fn tests_here(tool: Option<String>, command: String, options: RunOptions) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let here = |reason: String, shown: bool| here_as_typed(&command, &cwd, reason, shown, options);
    let line = match TestLine::read(&command) {
        Ok(line) => line,
        Err(why) => return here(why, false),
    };
    if let Some(why) = switched_off(&command) {
        return here(why, false);
    }
    let host = match Host::here() {
        Ok(host) => host,
        Err(why) => return here(why, false),
    };
    let Some(root) = checkout_root(&cwd) else {
        return here("this folder is in no git checkout".to_string(), false);
    };
    let store = match Store::open(&root) {
        Ok(store) => store,
        Err(why) => return here(why, false),
    };
    if let Err(why) = could_run_the_last_build(&store, &root, &line) {
        drop(store);
        return here(why, false);
    }
    // The service says where it has the checkout before it compiles there: kept for the next run,
    // which then need not ask, and this call ends where what is built could not run here.
    let runs_at = |at: &Path| {
        store.keep_built_at(at);
        can_run_at(at, &root, &store, &line).map_err(|why| cannot_run(&why, at, &root))
    };
    let mut asked_again = false;
    // Whether the first asking left something that doesn't count: output on the screen. With
    // `--remote-only`, after which nothing runs here, also a run there that showed none: it may
    // have begun.
    let mut before = false;
    loop {
        let mut taking = Taking::new(host.clone(), store.have(), store.held().to_path_buf());
        if !line.no_run {
            taking = taking.stopped_unless(&runs_at);
        }
        // The local queue wrappers the person named, as `run` reads them for the line it sends.
        let mut wrappers = check_routing::queue_wrappers_in_env();
        let Tried {
            remote,
            shown,
            tool: asked,
        } = try_remote(
            tool.as_deref(),
            &line.remote,
            &mut wrappers,
            &cwd,
            options,
            Some(&mut taking),
        )
        .await;
        let wrote = taking.wrote();
        // The folder is let go of before the line runs here: another run in this checkout need
        // not wait for that.
        match taking.verdict(remote, shown) {
            Verdict::Run(taken) => {
                return run_taken(taken, &line, &root, store, &command, &cwd, options)
            }
            Verdict::Again(why) if !asked_again => {
                write_stderr_line(&format!(
                    "contextstream: {why}; asking the service once more"
                ));
                asked_again = true;
                before = wrote || options.remote_only;
            }
            Verdict::Again(why) => {
                drop(store);
                return here(format!("{why}, the second time too"), wrote || before);
            }
            Verdict::Here(why, shown) => {
                drop(store);
                return here(why, shown || before);
            }
            Verdict::Failed(status, said, receipt) => {
                drop(store);
                return ended(&command, &cwd, receipt, &said, status, options);
            }
            Verdict::AsRun(remote, shown) => {
                drop(store);
                return conclude(
                    Tried {
                        remote,
                        shown: shown || before,
                        tool: asked,
                    },
                    command.clone(),
                    cwd.clone(),
                    &wrappers,
                    Instant::now(),
                    options,
                );
            }
        }
    }
}

/// Before the service is asked: why what it builds could not run here, as far as the last build
/// told. The path may have changed since, so what it is kept in is named. Where no path is known,
/// the service says it before it compiles. A line whose tests are not to run is always built.
fn could_run_the_last_build(store: &Store, root: &Path, line: &TestLine) -> Result<(), String> {
    let Some(at) = store.built_at().filter(|_| !line.no_run) else {
        return Ok(());
    };
    can_run_at(&at, root, store, line).map_err(|why| {
        let why = format!(
            "{why}; that path is the last build's, and removing {} has the next run ask for it \
             again",
            bound::quoted(&store.built_at_file())
        );
        cannot_run(&why, &at, root)
    })
}

/// Whether executables built with the checkout at `at` could run here: that path is this checkout,
/// or this user can bind it there for them.
fn can_run_at(at: &Path, root: &Path, store: &Store, line: &TestLine) -> Result<(), String> {
    if bound::resolves_to(at, root) {
        return Ok(());
    }
    can_bind(at, root, &[], store.dir(), &line.assignments)
}

/// Why the tests cannot run at `at`, the path they are built at, how to have their executables all
/// the same, and what an administrator can do.
fn cannot_run(why: &str, at: &Path, root: &Path) -> String {
    format!(
        "the tests cannot run at the path they are built at: {why}; with {NO_RUN} among cargo's \
         arguments their executables come back to {FOLDER} all the same, for you to start; for \
         them to run here with no namespace, {}",
        bound::advice(at, root)
    )
}

/// Run the executables a call brought back, one after the other; where the line says that none is
/// to run, leave them with a word on how to start each.
fn run_taken(
    taken: Taken,
    line: &TestLine,
    root: &Path,
    store: Store,
    command: &str,
    cwd: &Path,
    options: RunOptions,
) -> i32 {
    store.keep_built_at(&taken.tree_at);
    let names: BTreeSet<&str> = taken
        .executables
        .iter()
        .map(|executable| executable.name.as_str())
        .collect();
    store.keep(&names);
    let runs: Vec<(PathBuf, PathBuf)> = taken
        .executables
        .iter()
        .map(|executable| {
            (
                store.dir().join(&executable.name),
                package_folder(root, &executable.package),
            )
        })
        .collect();
    if line.no_run {
        for said in how_to_start(&runs, &taken.tree_at, root, line) {
            write_stderr_line(&format!("contextstream: {said}"));
        }
        let said = last_line(taken.built, None);
        return ended(
            command,
            cwd,
            Some(built_there(0, taken.built, &said)),
            &said,
            0,
            options,
        );
    }
    let mut missing: Vec<String> = Vec::new();
    for library in runs
        .iter()
        .flat_map(|(executable, _)| bound::missing_libraries(executable))
    {
        if !missing.contains(&library) {
            missing.push(library);
        }
    }
    if !missing.is_empty() {
        // Compiling the tests here would not give them any.
        let why = format!(
            "the test executables need what this machine does not have: {}; install it, then run \
             the line again",
            missing.join(", ")
        );
        return if options.remote_only {
            remote_only_end(&not_run_line(&why))
        } else {
            not_run(command, cwd, why)
        };
    }
    let bound_at = if runs.is_empty() || bound::resolves_to(&taken.tree_at, root) {
        None
    } else {
        if let Err(why) = can_bind(&taken.tree_at, root, &runs, store.dir(), &line.assignments) {
            drop(store);
            let why = cannot_run(&why, &taken.tree_at, root);
            return here_as_typed(command, cwd, why, taken.shown, options);
        }
        Some(taken.tree_at.as_path())
    };
    let started = Instant::now();
    let mut exit = 0;
    for (executable, folder) in &runs {
        let mut run = match bound_at {
            Some(at) => bound::command(at, root, folder, executable, &line.test_args),
            None => {
                let mut run = Command::new(executable);
                run.args(&line.test_args).current_dir(folder);
                run
            }
        };
        run.envs(line.assignments.iter().map(|(name, value)| (name, value)))
            .env("CARGO_MANIFEST_DIR", folder);
        let status = run_one(run, executable);
        if status != 0 {
            if exit == 0 {
                exit = status;
            }
            if !line.no_fail_fast {
                break;
            }
        }
    }
    let said = last_line(taken.built, Some(started.elapsed()));
    let receipt = built_there(exit, taken.built, &said);
    ended(command, cwd, Some(receipt), &said, exit, options)
}

/// The receipt of a line built on the service that ended here with `exit` and the line `said`. Its
/// folder and command are put in at its end ([`ended`]).
fn built_there(exit: i32, seconds: Option<f64>, said: &str) -> RemoteRunReceipt {
    RemoteRunReceipt {
        written_at_ms: now_unix_ms(),
        cwd: String::new(),
        command: String::new(),
        exit,
        seconds,
        ran_seconds: None,
        cached: false,
        line: said.to_string(),
        ran_here_because: None,
        hosted_output_shown: false,
        kept_here: false,
        not_run_because: None,
        stays_there: None,
    }
}

/// What a person is told of executables that were brought back and are not run: for each the words
/// that start it as cargo would, the line's own variables and test arguments among them, and where
/// the tests look for the checkout when that is not here.
fn how_to_start(
    runs: &[(PathBuf, PathBuf)],
    tree_at: &Path,
    root: &Path,
    line: &TestLine,
) -> Vec<String> {
    if runs.is_empty() {
        return vec!["the line builds no test executable".to_string()];
    }
    let mut said = vec!["built remotely, and none was run; to start them as cargo would:".into()];
    let set = |(name, value): &(String, String)| format!("{name}={} ", quoted_if_needed(value));
    let variables: String = line.assignments.iter().map(set).collect();
    let word = |word: &String| format!(" {}", quoted_if_needed(word));
    let arguments: String = line.test_args.iter().map(word).collect();
    said.extend(runs.iter().map(|(executable, folder)| {
        let folder = bound::quoted(folder);
        format!(
            "  cd {folder} && {variables}CARGO_MANIFEST_DIR={folder} {}{arguments}",
            bound::quoted(executable)
        )
    }));
    if !bound::resolves_to(tree_at, root) {
        let (leads, reads) = match bound::what_is_at(tree_at) {
            There::Link(other) => (
                format!("leads to {}", other.display()),
                "reads that folder's file, not this checkout's",
            ),
            There::Own => (
                "is a folder of its own".to_string(),
                "reads what lies there, not this checkout's file",
            ),
            There::Dangling | There::Nothing => ("does not lead here".to_string(), "fails"),
            There::Unseen(Some(other), _) => (
                format!("leads to {}, which this user cannot see", other.display()),
                "fails",
            ),
            There::Unseen(None, _) => ("this user cannot see".to_string(), "fails"),
        };
        said.push(format!(
            "their tests look for this checkout at {}, which {leads}: one that reads a file \
             through env!(\"CARGO_MANIFEST_DIR\") {reads}",
            tree_at.display()
        ));
    }
    said
}

/// Whether the executables can run with the checkout bound at `at`: the folders they need stay
/// as they are, and the kernel lets this user enter the namespaces. The kernel is asked with the
/// line's own `assignments`, which the helper that runs each executable has too.
fn can_bind(
    at: &Path,
    root: &Path,
    runs: &[(PathBuf, PathBuf)],
    taken_to: &Path,
    assignments: &[(String, String)],
) -> Result<(), String> {
    stays_in_sight(at, root, runs, taken_to)?;
    let first = runs.first().map_or(root, |(_, folder)| folder.as_path());
    bound::probe(at, root, first, assignments)
}

/// Why binding the checkout at `at` would cover a folder the executables need, when it would:
/// the checkout itself, their working folders, HOME, the temporary folder, or `taken_to`, the
/// take-back folder they are run from. That one is asked by the place it is in, not by its path
/// in the checkout: where `target` is a link, the executables lie where the link leads, and with
/// that covered none of them would be found.
fn stays_in_sight(
    at: &Path,
    root: &Path,
    runs: &[(PathBuf, PathBuf)],
    taken_to: &Path,
) -> Result<(), String> {
    let cover = bound::cover_of(at)
        .ok_or_else(|| format!("{} is not a path this client binds", at.display()))?;
    let home = dirs::home_dir();
    let temporary = std::env::temp_dir();
    let taken_to = std::fs::canonicalize(taken_to).unwrap_or_else(|_| taken_to.to_path_buf());
    let mut kept: Vec<(&str, &Path)> = runs
        .iter()
        .map(|(_, folder)| ("the working folder", folder.as_path()))
        .collect();
    if let Some(home) = &home {
        kept.push(("HOME", home.as_path()));
    }
    kept.push(("the temporary folder", temporary.as_path()));
    kept.push(("the take-back folder", taken_to.as_path()));
    match bound::refusal(at, &cover, root, &kept) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// Run one executable, its streams this process's own, and return its exit status. A signal that
/// ends this process reaches it ([`super::pass_on`]).
fn run_one(mut run: Command, executable: &Path) -> i32 {
    let mut child = match run.spawn() {
        Ok(child) => child,
        Err(error) => {
            write_stderr_line(&format!(
                "contextstream: {} could not be started ({error})",
                executable.display()
            ));
            return 126;
        }
    };
    RUNNING.store(child.id(), Ordering::SeqCst);
    let status = child.wait();
    RUNNING.store(0, Ordering::SeqCst);
    match status {
        Ok(status) => status_code(status),
        Err(error) => {
            write_stderr_line(&format!(
                "contextstream: {} could not be waited for ({error})",
                executable.display()
            ));
            126
        }
    }
}

/// The end of a call whose result is the command's: its receipt, which `--remote-only` leaves
/// none of, then its last line.
fn ended(
    command: &str,
    cwd: &Path,
    receipt: Option<RemoteRunReceipt>,
    said: &str,
    status: i32,
    options: RunOptions,
) -> i32 {
    if let Some(mut receipt) = receipt.filter(|_| !options.remote_only) {
        receipt.cwd = cwd.to_string_lossy().to_string();
        receipt.command = command.to_string();
        write_remote_receipt(&receipt);
    }
    write_stderr_line(said);
    status
}

/// The root of the checkout `cwd` is in, as git names it: the root the snapshot is taken from.
fn checkout_root(cwd: &Path) -> Option<PathBuf> {
    let output = mcp_types::git::command()
        .args(["rev-parse", "--show-toplevel"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let top = String::from_utf8(output.stdout).ok()?;
    let top = top.trim_end_matches(['\n', '\r']);
    (output.status.success() && !top.is_empty()).then(|| PathBuf::from(top))
}

/// The folder of a package, `package` being relative to the checkout's root.
fn package_folder(root: &Path, package: &str) -> PathBuf {
    if package.is_empty() {
        root.to_path_buf()
    } else {
        root.join(package)
    }
}

/// The last line: how long the build took on the service, and the tests here; none for a line whose
/// tests are not to run.
fn last_line(built: Option<f64>, ran: Option<Duration>) -> String {
    let built = built.map_or_else(String::new, |built| format!(": {built:.1} s"));
    match ran {
        Some(ran) => format!(
            "[built remotely{built}; ran here: {:.1} s]",
            ran.as_secs_f64()
        ),
        None => format!("[built remotely{built}; not run ({NO_RUN})]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_line_names_both_halves() {
        assert_eq!(
            last_line(Some(175.04), Some(Duration::from_millis(208_300))),
            "[built remotely: 175.0 s; ran here: 208.3 s]"
        );
        assert_eq!(
            last_line(None, Some(Duration::from_secs(2))),
            "[built remotely; ran here: 2.0 s]"
        );
        assert_eq!(
            last_line(Some(175.04), None),
            "[built remotely: 175.0 s; not run (--no-run)]"
        );
        assert_eq!(
            last_line(None, None),
            "[built remotely; not run (--no-run)]"
        );
    }

    #[test]
    fn executables_that_are_not_run_are_named_with_the_words_that_start_them() {
        let base = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(base.path()).unwrap().join("my repo");
        std::fs::create_dir_all(root.join("crates/api")).unwrap();
        let runs = [
            (root.join("target/take-back/api-1"), root.join("crates/api")),
            (root.join("target/take-back/all-2"), root.clone()),
        ];
        let at = |path: &str| format!("'{}{path}'", root.display());
        let starts = [
            "built remotely, and none was run; to start them as cargo would:".to_string(),
            format!(
                "  cd {} && CARGO_MANIFEST_DIR={} {}",
                at("/crates/api"),
                at("/crates/api"),
                at("/target/take-back/api-1")
            ),
            format!(
                "  cd {} && CARGO_MANIFEST_DIR={} {}",
                at(""),
                at(""),
                at("/target/take-back/all-2")
            ),
        ];
        let line = |typed: &str| TestLine::read(typed).unwrap();
        let plain = line("cargo test --no-run");
        // Built at a path that leads here: they find the checkout.
        assert_eq!(how_to_start(&runs, &root, &root, &plain), starts);
        // At another: that is said, once.
        let (gone, other) = (base.path().join("gone"), base.path().join("other"));
        let (dangling, elsewhere) = (base.path().join("dangling"), base.path().join("elsewhere"));
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&gone, &dangling).unwrap();
        std::os::unix::fs::symlink(&other, &elsewhere).unwrap();
        let other = std::fs::canonicalize(&other).unwrap();
        let to_other = format!("leads to {}: one that reads a file through env!(\"CARGO_MANIFEST_DIR\") reads that folder's file, not this checkout's", other.display());
        for (at, words) in [
            (&gone, "does not lead here: one that reads a file through env!(\"CARGO_MANIFEST_DIR\") fails"),
            (&dangling, "does not lead here: one that reads a file through env!(\"CARGO_MANIFEST_DIR\") fails"),
            (&elsewhere, &to_other),
            (&other, "is a folder of its own: one that reads a file through env!(\"CARGO_MANIFEST_DIR\") reads what lies there, not this checkout's file"),
        ] {
            let said = how_to_start(&runs, at, &root, &plain);
            assert_eq!(said[..3], starts);
            assert_eq!(
                said[3..],
                [format!("their tests look for this checkout at {}, which {words}", at.display())]
            );
        }
        // The line's variables and the tests' arguments are cargo's to hand on.
        let typed = line("RUST_LOG=debug A='x y' cargo test --no-run -- --exact 'one two'");
        assert_eq!(
            how_to_start(&runs[1..], &root, &root, &typed)[1],
            format!(
                "  cd {0} && RUST_LOG=debug A='x y' CARGO_MANIFEST_DIR={0} {1} --exact 'one two'",
                at(""),
                at("/target/take-back/all-2")
            )
        );
        assert_eq!(
            how_to_start(&[], &root, &root, &plain),
            ["the line builds no test executable"]
        );
    }

    /// A `target` that is a link into the folder the tmpfs would go on: bound there, none of the
    /// executables would be found. A `target` of the checkout's own stays in sight.
    #[test]
    fn binding_is_refused_where_it_would_cover_the_take_back_folder() {
        let base = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(base.path()).unwrap();
        let (root, builds) = (base.join("work/repo"), base.join("srv/builds"));
        for folder in [root.join("crates/api"), builds.join("take-back")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let at = base.join("srv/at/family/tree");
        let runs = [(root.join("target/take-back/api-1"), root.join("crates/api"))];
        let taken_to = root.join("target/take-back");
        // Its own folder under the checkout.
        std::fs::create_dir_all(&taken_to).unwrap();
        assert_eq!(stays_in_sight(&at, &root, &runs, &taken_to), Ok(()));
        // A link to where the tmpfs would go.
        std::fs::remove_dir_all(root.join("target")).unwrap();
        std::os::unix::fs::symlink(&builds, root.join("target")).unwrap();
        let why = stays_in_sight(&at, &root, &runs, &taken_to).expect_err("covered");
        let named = format!(
            "the take-back folder {} lies under {}",
            builds.join("take-back").display(),
            base.join("srv").display()
        );
        assert!(why.starts_with(&named), "{why}");
    }

    #[test]
    fn a_package_folder_is_in_the_checkout_and_the_root_is_where_git_says() {
        let root = Path::new("/w/repo");
        assert_eq!(package_folder(root, ""), root);
        assert_eq!(
            package_folder(root, "crates/api"),
            Path::new("/w/repo/crates/api")
        );
        let repo = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::create_dir_all(repo.path().join("crates/api")).unwrap();
        let real = std::fs::canonicalize(repo.path()).unwrap();
        assert_eq!(checkout_root(&repo.path().join("crates/api")), Some(real));
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(checkout_root(outside.path()), None);
    }
}

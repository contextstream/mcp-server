//! The flow of `run --tests-here`: read the line, make the call (once more when what came back was
//! broken), then run the executables.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use mcp_client::check_routing;

use super::super::{
    conclude, not_run, not_run_line, now_unix_ms, remote_only_end, status_code, switched_off,
    try_remote, write_remote_receipt, write_stderr_line, RemoteRunReceipt, RunOptions,
};
use super::bound;
use super::line::TestLine;
use super::store::Store;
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
    if let Err(why) = can_run_what_comes(&store, &root, &line) {
        drop(store);
        return here(why, false);
    }
    let mut asked_again = false;
    loop {
        let mut taking = Taking::new(host.clone(), store.have(), store.held().to_path_buf());
        // The local queue wrappers the person named, as `run` reads them for the line it sends.
        let mut wrappers = check_routing::queue_wrappers_in_env();
        let (remote, shown) = try_remote(
            tool.as_deref(),
            &line.remote,
            &mut wrappers,
            &cwd,
            options,
            Some(&mut taking),
        )
        .await;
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
            }
            Verdict::Again(why) => {
                drop(store);
                return here(format!("{why}, the second time too"), true);
            }
            Verdict::Here(why, shown) => {
                drop(store);
                return here(why, shown);
            }
            Verdict::Failed(status, said, receipt) => {
                drop(store);
                return ended(&command, &cwd, receipt, &said, status, options);
            }
            Verdict::AsRun(remote, shown) => {
                drop(store);
                return conclude(
                    remote,
                    shown,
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

/// Before anything is built: why its executables could not run here, as far as that is known.
/// They carry the path the service builds this checkout at, which the last build told. Where it
/// is not this checkout and the kernel does not let this user bind it, the build would be for
/// nothing; the path may have changed since, so what it is kept in is named. Where no path is
/// known yet, only a build tells it, and with it what an administrator can do: a line says so
/// where the kernel refuses, and the build goes on.
fn can_run_what_comes(store: &Store, root: &Path, line: &TestLine) -> Result<(), String> {
    match store.built_at() {
        Some(at) if bound::resolves_to(&at, root) => Ok(()),
        Some(at) => can_bind(&at, root, &[], store.dir(), &line.assignments).map_err(|why| {
            let why = format!(
                "{why}; that path is the last build's, and removing {} has the next run ask for \
                 it again",
                bound::quoted(&store.built_at_file())
            );
            cannot_bind(&why, &at, root)
        }),
        None => {
            // Asked with a path in a folder made for the question, and empty: what matters is
            // whether the kernel lets this user in at all, and the helper covers the folder it
            // binds in. In the temporary folder itself it would cover a checkout that lies there,
            // and fail for that. Where no such folder can be made, nothing is said.
            let refused = tempfile::tempdir().ok().and_then(|empty| {
                let any = empty.path().join("tree");
                bound::probe(&any, root, root, &line.assignments)
                    .err()
                    .filter(|why| why.starts_with(bound::REFUSED))
            });
            if let Some(why) = refused {
                write_stderr_line(&format!(
                    "contextstream: {why}: the tests can run here only where the path they are \
                     built at leads to this checkout, and this build tells that path"
                ));
            }
            Ok(())
        }
    }
}

/// Why the tests cannot run at `at`, the path they are built at, and what an administrator can do.
fn cannot_bind(why: &str, at: &Path, root: &Path) -> String {
    format!(
        "the tests cannot run at the path they were built at: {why}; for them to run here with \
         no namespace, an administrator can run once: {}",
        bound::advice(at, root)
    )
}

/// Run the executables a call brought back, in cargo's order.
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
    store.keep_only(&names);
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
            not_run(command, cwd, why, true)
        };
    }
    let bound_at = if runs.is_empty() || bound::resolves_to(&taken.tree_at, root) {
        None
    } else {
        if let Err(why) = can_bind(&taken.tree_at, root, &runs, store.dir(), &line.assignments) {
            drop(store);
            let why = cannot_bind(&why, &taken.tree_at, root);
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
    let said = last_line(taken.built, started.elapsed());
    let receipt = RemoteRunReceipt {
        written_at_ms: now_unix_ms(),
        cwd: String::new(),
        command: String::new(),
        exit,
        seconds: taken.built,
        ran_seconds: None,
        cached: false,
        line: said.clone(),
        ran_here_because: None,
        hosted_output_shown: false,
        kept_here: false,
        not_run_because: None,
        stays_there: None,
    };
    ended(command, cwd, Some(receipt), &said, exit, options)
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

/// The last line: how long the build took on the service, and the tests here.
fn last_line(built: Option<f64>, ran: Duration) -> String {
    let ran = ran.as_secs_f64();
    match built {
        Some(built) => format!("[built remotely: {built:.1} s; ran here: {ran:.1} s]"),
        None => format!("[built remotely; ran here: {ran:.1} s]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_line_names_both_halves() {
        assert_eq!(
            last_line(Some(175.04), Duration::from_millis(208_300)),
            "[built remotely: 175.0 s; ran here: 208.3 s]"
        );
        assert_eq!(
            last_line(None, Duration::from_secs(2)),
            "[built remotely; ran here: 2.0 s]"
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

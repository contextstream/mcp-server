//! Running a test executable at the path it was built at.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The hidden subcommand that runs one executable at its bound path.
pub(super) const SUBCOMMAND: &str = "__bound-exec";
/// A test hook: set, the helper acts as a kernel that refuses user namespaces to this user.
pub(super) const REFUSE_FOR_TESTS: &str = "CONTEXTSTREAM_TEST_REFUSE_NAMESPACES";

/// The folder the tmpfs goes on: the deepest folder of `at` that exists here.
pub(super) fn cover_of(at: &Path) -> Option<PathBuf> {
    let _ = at;
    None
}

/// Why the executables cannot run with the checkout bound at `at`, when they cannot.
pub(super) fn refusal(
    at: &Path,
    cover: &Path,
    checkout: &Path,
    kept: &[(&str, &Path)],
) -> Option<String> {
    let _ = (at, cover, checkout, kept);
    None
}

/// Whether `at` is the checkout already: the same folder, or a link to it.
pub(super) fn resolves_to(at: &Path, checkout: &Path) -> bool {
    let _ = (at, checkout);
    false
}

/// The two commands an administrator runs once so that `at` is the checkout, with no namespace.
pub(super) fn advice(at: &Path, checkout: &Path) -> String {
    let _ = (at, checkout);
    String::new()
}

/// This program started again as the helper.
fn helper(probe: bool, at: &Path, checkout: &Path, cwd: &Path) -> Command {
    let _ = (probe, at, checkout, cwd);
    Command::new("/proc/self/exe")
}

/// The command that runs `program` with `args` from `cwd`, with `checkout` bound at `at`.
pub(super) fn command(
    at: &Path,
    checkout: &Path,
    cwd: &Path,
    program: &Path,
    args: &[String],
) -> Command {
    let _ = (program, args);
    helper(false, at, checkout, cwd)
}

/// The libraries `ldd` says are not found.
fn not_found(ldd: &str) -> Vec<String> {
    let _ = ldd;
    Vec::new()
}

/// How many threads `/proc/self/status` says the process has.
fn threads_in(status: &str) -> Option<usize> {
    let _ = status;
    None
}

/// What the helper was asked.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    probe: bool,
    at: PathBuf,
    tree: PathBuf,
    cwd: PathBuf,
    program: Option<(OsString, Vec<OsString>)>,
}

impl Asked {
    fn read(args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let _ = args.count();
        Err("not read yet".to_string())
    }
}

/// `contextstream-mcp __bound-exec ...`: its exit status, when this process was started as that.
pub(super) fn main_if_asked() -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn the_tmpfs_goes_on_the_deepest_folder_of_the_path_that_exists_here() {
        let base = tempfile::tempdir().unwrap();
        let base = real(base.path());
        std::fs::create_dir_all(base.join("srv/mc")).unwrap();
        assert_eq!(
            cover_of(&base.join("srv/mc/t/x/at/f/tree")),
            Some(base.join("srv/mc"))
        );
        assert_eq!(cover_of(&base.join("srv")), Some(base.join("srv")));
        // A file on the way: the folder that holds it.
        std::fs::write(base.join("srv/file"), b"").unwrap();
        assert_eq!(
            cover_of(&base.join("srv/file/at/tree")),
            Some(base.join("srv"))
        );
        // Where nothing of it but the root exists: the root.
        assert_eq!(
            cover_of(Path::new("/no-such-folder-here-for-take-back/at/tree")),
            Some(PathBuf::from("/"))
        );
        // Not a path this client binds.
        for at in ["relative/at/tree", "/", "", "/srv/../etc/tree"] {
            assert_eq!(cover_of(Path::new(at)), None, "{at}");
        }
    }

    #[test]
    fn the_bound_path_is_refused_where_its_tmpfs_would_cover_what_the_tests_need() {
        let base = tempfile::tempdir().unwrap();
        let base = real(base.path());
        for folder in ["srv", "home", "tmp", "work/repo/crates/api"] {
            std::fs::create_dir_all(base.join(folder)).unwrap();
        }
        let at = base.join("srv/mc/at/f/tree");
        let cover = cover_of(&at).unwrap();
        assert_eq!(cover, base.join("srv"));
        let checkout = base.join("work/repo");
        let folder = checkout.join("crates/api");
        let (home, tmp) = (base.join("home"), base.join("tmp"));
        let kept = |home: &Path, tmp: &Path, folder: &Path| -> Vec<(String, PathBuf)> {
            vec![
                ("the working folder".to_string(), folder.to_path_buf()),
                ("HOME".to_string(), home.to_path_buf()),
                ("TMPDIR".to_string(), tmp.to_path_buf()),
            ]
        };
        let refused = |checkout: &Path, kept: &[(String, PathBuf)]| {
            let kept: Vec<(&str, &Path)> = kept
                .iter()
                .map(|(what, path)| (what.as_str(), path.as_path()))
                .collect();
            refusal(&at, &cover, checkout, &kept)
        };
        assert_eq!(refused(&checkout, &kept(&home, &tmp, &folder)), None);
        // Each of them under the folder the tmpfs would cover.
        let under = base.join("srv/under");
        std::fs::create_dir_all(under.join("crates/api")).unwrap();
        let why = refused(&under, &kept(&home, &tmp, &folder)).expect("the checkout");
        assert!(why.contains("checkout") && why.contains(&under.display().to_string()), "{why}");
        for (what, kept) in [
            ("HOME", kept(&under, &tmp, &folder)),
            ("TMPDIR", kept(&home, &under, &folder)),
            ("working folder", kept(&home, &tmp, &under.join("crates/api"))),
        ] {
            let why = refused(&checkout, &kept).unwrap_or_else(|| panic!("{what}"));
            assert!(why.contains(what), "{why}");
            assert!(why.contains(&cover.display().to_string()), "{why}");
        }
        // The bound path inside the checkout would hide part of it.
        let inside = checkout.join("x/tree");
        let inside_cover = cover_of(&inside).unwrap();
        assert!(refusal(&inside, &inside_cover, &checkout, &[]).is_some());
        // Where only the root of the path exists, the tmpfs would cover everything.
        let nowhere = Path::new("/no-such-folder-here-for-take-back/at/tree");
        assert!(refusal(nowhere, Path::new("/"), &checkout, &[]).is_some());
    }

    #[test]
    fn a_path_that_is_the_checkout_already_needs_no_namespace() {
        let base = tempfile::tempdir().unwrap();
        let base = real(base.path());
        let checkout = base.join("repo");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(base.join("srv/at")).unwrap();
        std::os::unix::fs::symlink(&checkout, base.join("srv/at/tree")).unwrap();
        assert!(resolves_to(&checkout, &checkout));
        assert!(resolves_to(&base.join("srv/at/tree"), &checkout));
        assert!(!resolves_to(&base.join("srv/at"), &checkout));
        assert!(!resolves_to(&base.join("srv/at/none"), &checkout));
    }

    #[test]
    fn the_advice_names_the_two_commands_an_administrator_runs_once() {
        assert_eq!(
            advice(
                Path::new("/srv/mc/t/x/at/f/tree"),
                Path::new("/home/u/repo")
            ),
            "mkdir -p /srv/mc/t/x/at/f && ln -s /home/u/repo /srv/mc/t/x/at/f/tree"
        );
    }

    #[test]
    fn the_parent_and_the_helper_agree_on_its_arguments() {
        let (at, tree, cwd) = (Path::new("/srv/at/tree"), Path::new("/w/repo"), Path::new("/w/repo/api"));
        let read = |command: &Command| {
            assert_eq!(command.get_program(), "/proc/self/exe");
            let mut args = command.get_args().map(OsString::from);
            assert_eq!(args.next().as_deref(), Some(std::ffi::OsStr::new(SUBCOMMAND)));
            Asked::read(args)
        };
        let args = ["--exact".to_string(), "one two".to_string()];
        let run = command(at, tree, cwd, Path::new("/w/repo/target/take-back/api-1"), &args);
        assert_eq!(
            read(&run),
            Ok(Asked {
                probe: false,
                at: at.to_path_buf(),
                tree: tree.to_path_buf(),
                cwd: cwd.to_path_buf(),
                program: Some((
                    OsString::from("/w/repo/target/take-back/api-1"),
                    vec![OsString::from("--exact"), OsString::from("one two")]
                )),
            })
        );
        let probe = read(&helper(true, at, tree, cwd)).unwrap();
        assert!(probe.probe && probe.program.is_none(), "{probe:?}");
        // Anything else is refused.
        let strict = |args: &[&str]| Asked::read(args.iter().map(OsString::from));
        let refused: [&[&str]; 6] = [
            &[],
            &["--at", "/a"],
            &["--tree", "/t", "--at", "/a", "--cwd", "/c", "--", "x"],
            &["--at", "/a", "--tree", "/t", "--cwd", "/c"],
            &["--at", "/a", "--tree", "/t", "--cwd", "/c", "--"],
            &["--probe", "--at", "/a", "--tree", "/t", "--cwd", "/c", "--", "x"],
        ];
        for args in refused {
            assert!(strict(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn the_libraries_ldd_does_not_find_are_named() {
        let ldd = "\tlinux-vdso.so.1 (0x00007ffd5d1f2000)\n\
                   \tlibpq.so.5 => not found\n\
                   \tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f0c1a000000)\n\
                   \tlibssl.so.3 => not found\n\
                   /w/api-1: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.41' not found (required by /w/api-1)\n\
                   \tlibpq.so.5 => not found\n";
        assert_eq!(
            not_found(ldd),
            [
                "libpq.so.5",
                "libssl.so.3",
                "/lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.41' not found (required by /w/api-1)"
            ]
        );
        assert!(not_found("\tnot a dynamic executable\n").is_empty());
    }

    #[test]
    fn the_helper_counts_its_threads_before_it_enters_a_namespace() {
        let status = "Name:\tcontextstream-mcp\nUmask:\t0022\nState:\tR (running)\nThreads:\t1\nSigQ:\t0/63\n";
        assert_eq!(threads_in(status), Some(1));
        assert_eq!(threads_in(&status.replace("Threads:\t1", "Threads:\t4")), Some(4));
        assert_eq!(threads_in("Name:\tx\n"), None);
    }
}

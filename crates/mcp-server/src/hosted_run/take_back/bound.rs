//! Running a test executable at the path it was built at.
//!
//! A test executable carries the path its tree had on the runner (`env!("CARGO_MANIFEST_DIR")` is
//! compiled in), and its tests read their files through it. Where that path is not this checkout,
//! the executable runs in a user and mount namespace of its own, the user mapped to itself and not
//! to root: a tmpfs on the deepest folder of the path that exists here, the rest of the path made
//! in it, and the checkout bound at the path. No other process sees any of it.
//!
//! The namespaces are entered by this program started again as the hidden subcommand
//! `__bound-exec`: only a process with one thread may enter a user namespace, so `main` runs it
//! before anything else, and it counts its threads before it starts. Run with `--probe` it enters
//! them and runs nothing, so a refusal is known before any executable runs; a run that cannot
//! enter them after all says why on stderr and ends with 125.

use std::ffi::{CString, OsStr, OsString};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// The hidden subcommand that runs one executable at its bound path.
pub(super) const SUBCOMMAND: &str = "__bound-exec";
/// A test hook: set, the helper acts as a kernel that refuses user namespaces to this user.
pub(super) const REFUSE_FOR_TESTS: &str = "CONTEXTSTREAM_TEST_REFUSE_NAMESPACES";
/// This program as the kernel holds it, even when its file was replaced since it started.
pub(super) const THIS_PROGRAM: &str = "/proc/self/exe";
/// What the kernel's refusal of the namespaces begins with, in words.
pub(super) const REFUSED: &str = "user namespaces are refused here";
/// The helper's exit when it could not enter the namespaces or start the executable.
const NOT_STARTED: i32 = 125;

/// The folder the tmpfs goes on: the deepest folder of `at` that exists here. `None` for a path
/// this client does not bind: not absolute, the root itself, or with `..` in it.
pub(super) fn cover_of(at: &Path) -> Option<PathBuf> {
    let plain = at.is_absolute()
        && at.parent().is_some()
        && at
            .components()
            .skip(1)
            .all(|part| matches!(part, Component::Normal(_)));
    if !plain {
        return None;
    }
    at.ancestors()
        .find(|folder| folder.is_dir())
        .map(Path::to_path_buf)
}

/// Why the executables cannot run with the checkout bound at `at`, when they cannot: the tmpfs on
/// `cover` would hide the checkout or a folder in `kept` (their working folders, HOME, the
/// temporary folder), or the path lies in the checkout itself.
pub(super) fn refusal(
    at: &Path,
    cover: &Path,
    checkout: &Path,
    kept: &[(&str, &Path)],
) -> Option<String> {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let covered = real(cover);
    if covered.starts_with(real(checkout)) {
        return Some(format!(
            "the path they were built at, {}, lies in the checkout {}",
            at.display(),
            checkout.display()
        ));
    }
    std::iter::once(("the checkout", checkout))
        .chain(kept.iter().copied())
        .find(|(_, path)| real(path).starts_with(&covered))
        .map(|(what, path)| {
            format!(
                "{what} {} lies under {}, which binding the checkout at {} would cover",
                path.display(),
                cover.display(),
                at.display()
            )
        })
}

/// Whether `at` is the checkout already: the same folder, or a link to it.
pub(super) fn resolves_to(at: &Path, checkout: &Path) -> bool {
    match (std::fs::canonicalize(at), std::fs::canonicalize(checkout)) {
        (Ok(at), Ok(checkout)) => at == checkout,
        _ => false,
    }
}

/// What stands at `at` when that is not the checkout.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum There {
    Nothing,
    /// A link, and the folder it leads to. The service builds every checkout of a repository at
    /// one path, so it is another one of them for the most part.
    Link(PathBuf),
    /// A link to a folder that is gone.
    Dangling,
    /// A folder or a file of its own.
    Own,
    /// What this user cannot see, and why: the path itself, or what the link at it leads to, as
    /// the link has it. The path may lead to the checkout all the same, or serve somebody else.
    Unseen(Option<PathBuf>, ErrorKind),
}

pub(super) fn what_is_at(at: &Path) -> There {
    match std::fs::symlink_metadata(at) {
        Ok(found) if !found.is_symlink() => There::Own,
        Ok(_) => match std::fs::canonicalize(at) {
            Ok(other) => There::Link(other),
            Err(error) if error.kind() == ErrorKind::NotFound => There::Dangling,
            Err(error) => There::Unseen(std::fs::read_link(at).ok(), error.kind()),
        },
        Err(error) if error.kind() == ErrorKind::NotFound => There::Nothing,
        Err(error) => There::Unseen(None, error.kind()),
    }
}

/// What an administrator does once so that `at` is the checkout, with no namespace. A command is
/// said only where it takes nothing away that this user cannot see.
pub(super) fn advice(at: &Path, checkout: &Path) -> String {
    let (here, path) = (quoted(checkout), quoted(at));
    // `ln -s` alone would leave a link as it is, and put one of its own in what it leads to.
    let instead = |leads_to: &str| {
        format!(
            "an administrator can have that path, which leads to {leads_to} now, lead here: \
             ln -sfn {here} {path}"
        )
    };
    match what_is_at(at) {
        // An administrator's own umask may keep others out of the folders this makes.
        There::Nothing => format!(
            "an administrator can run once: (umask 022; mkdir -p {} && ln -sn {here} {path})",
            quoted(at.parent().unwrap_or(at)),
        ),
        There::Link(other) => instead(&quoted(&other)),
        There::Dangling => instead("a folder that is gone"),
        There::Own => format!("{path} would have to be a link to {here}, and it is no link"),
        There::Unseen(None, why) => format!(
            "an administrator has to look at {path}, which this user cannot see ({why}): it has to \
             be a link to {here}, and this user has to be let into the folders above it"
        ),
        There::Unseen(Some(other), why) => format!(
            "an administrator has to look at {path}: it leads to {} now, which this user cannot \
             see ({why}) and somebody may be using",
            quoted(&other)
        ),
    }
}

/// A path as a shell word.
pub(super) fn quoted(path: &Path) -> String {
    let text = path.display().to_string();
    let plain = text.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'+')
    });
    if plain {
        text
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// This program started again as the helper.
fn helper(probe: bool, at: &Path, checkout: &Path, cwd: &Path) -> Command {
    let mut helper = Command::new(THIS_PROGRAM);
    helper.arg(SUBCOMMAND);
    if probe {
        helper.arg("--probe");
    }
    helper
        .arg("--at")
        .arg(at)
        .arg("--tree")
        .arg(checkout)
        .arg("--cwd")
        .arg(cwd);
    helper
}

/// The command that runs `program` with `args` from `cwd`, with `checkout` bound at `at`.
pub(super) fn command(
    at: &Path,
    checkout: &Path,
    cwd: &Path,
    program: &Path,
    args: &[String],
) -> Command {
    let mut command = helper(false, at, checkout, cwd);
    command.arg("--").arg(program).args(args);
    command
}

/// Enter the namespaces as an executable will, with the line's own `assignments` as the helper
/// that runs it has them, and run nothing: why they cannot be entered here, when they cannot.
pub(super) fn probe(
    at: &Path,
    checkout: &Path,
    cwd: &Path,
    assignments: &[(String, String)],
) -> Result<(), String> {
    let output = helper(true, at, checkout, cwd)
        .envs(assignments.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("the helper that binds the path could not start ({error})"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    Err(said
        .lines()
        .map(|line| line.trim().trim_start_matches("contextstream: "))
        .find_map(mcp_client::frames::display_text)
        .unwrap_or_else(|| {
            format!(
                "the helper that binds the path ended with {}",
                output.status
            )
        }))
}

/// The libraries `executable` needs that are not found here, as `ldd` names them. None when `ldd`
/// is not installed or the file is not linked dynamically: it then says itself what it lacks.
pub(super) fn missing_libraries(executable: &Path) -> Vec<String> {
    let Ok(output) = Command::new("ldd")
        .arg(executable)
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let mut said = String::from_utf8_lossy(&output.stdout).into_owned();
    said.push('\n');
    said.push_str(&String::from_utf8_lossy(&output.stderr));
    not_found(&said)
}

/// The libraries `ldd` says are not found: `name => not found`, and a version a library lacks.
fn not_found(ldd: &str) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    for line in ldd
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("not found"))
    {
        let library = match line.split_once(" => ") {
            Some((library, _)) => library.trim(),
            None => line.split_once(": ").map_or(line, |(_, rest)| rest),
        };
        if !missing.iter().any(|known| known == library) {
            missing.push(library.to_string());
        }
    }
    missing
}

/// How many threads `/proc/self/status` says the process has.
fn threads_in(status: &str) -> Option<usize> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|count| count.trim().parse().ok())
}

/// What the helper was asked: `[--probe] --at <path> --tree <checkout> --cwd <folder>
/// [-- <program> <args>...]`, the program only without `--probe`.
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
        let mut args = args.peekable();
        let probe = args
            .next_if(|arg| arg.as_os_str() == OsStr::new("--probe"))
            .is_some();
        let at = value(&mut args, "--at")?;
        let tree = value(&mut args, "--tree")?;
        let cwd = value(&mut args, "--cwd")?;
        let program = match (args.next(), probe) {
            (None, true) => None,
            (Some(dashes), false) if dashes.as_os_str() == OsStr::new("--") => {
                let program = args.next().ok_or("no program after --")?;
                Some((program, args.collect()))
            }
            (_, true) => return Err("nothing follows --cwd with --probe".to_string()),
            (_, false) => return Err("expected -- and the program to run".to_string()),
        };
        Ok(Self {
            probe,
            at,
            tree,
            cwd,
            program,
        })
    }

    /// Enter the namespaces, then run the program in them; its exit status only when it could not
    /// be started (or for a probe).
    fn run(self) -> i32 {
        if let Err(why) = enter(&self.at, &self.tree) {
            eprintln!("contextstream: {why}");
            return NOT_STARTED;
        }
        let Some((program, args)) = self.program else {
            return 0;
        };
        let error = Command::new(&program)
            .args(&args)
            .current_dir(&self.cwd)
            .exec();
        eprintln!(
            "contextstream: {} could not be started ({error})",
            Path::new(&program).display()
        );
        NOT_STARTED
    }
}

/// The value after `flag`, which must come next.
fn value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<PathBuf, String> {
    match args.next() {
        Some(given) if given.as_os_str() == OsStr::new(flag) => args
            .next()
            .map(PathBuf::from)
            .ok_or_else(|| format!("{flag} needs a value")),
        _ => Err(format!("expected {flag}")),
    }
}

/// `contextstream-mcp __bound-exec ...`: its exit status, when this process was started as that.
pub(super) fn main_if_asked() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != OsStr::new(SUBCOMMAND) {
        return None;
    }
    Some(match Asked::read(args) {
        Ok(asked) => asked.run(),
        Err(why) => {
            eprintln!("contextstream-mcp {SUBCOMMAND}: {why}");
            2
        }
    })
}

/// Enter a user and mount namespace of this process's own, the user mapped to itself, and bind
/// `tree` at `at` in it: a tmpfs on the deepest folder of `at` that exists, the rest of `at` made
/// in that, and `tree` bound there with what is mounted under it.
fn enter(at: &Path, tree: &Path) -> Result<(), String> {
    if std::env::var_os(REFUSE_FOR_TESTS).is_some_and(|value| !value.is_empty()) {
        return Err(format!("{REFUSED} ({REFUSE_FOR_TESTS} is set)"));
    }
    let cover =
        cover_of(at).ok_or_else(|| format!("{} is not a path this client binds", at.display()))?;
    let threads = std::fs::read_to_string("/proc/self/status")
        .ok()
        .as_deref()
        .and_then(threads_in);
    if let Some(threads) = threads.filter(|&count| count != 1) {
        return Err(format!(
            "the helper has {threads} threads, and only a process with one enters a user namespace"
        ));
    }
    // SAFETY: getuid and getgid only read this process's own ids.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    // SAFETY: unshare takes flags and no pointer, and changes this process alone, which has one
    // thread.
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
        return Err(format!(
            "{REFUSED} (unshare: {})",
            std::io::Error::last_os_error()
        ));
    }
    // The user is mapped to itself, not to root: what the tests make is its own, and no
    // capability outlives the exec. A kernel before 3.19 has no setgroups file, and needs none.
    if let Err(error) = std::fs::write("/proc/self/setgroups", "deny") {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(refused("/proc/self/setgroups", &error));
        }
    }
    for (map, id) in [("uid_map", uid), ("gid_map", gid)] {
        let path = format!("/proc/self/{map}");
        std::fs::write(&path, format!("{id} {id} 1")).map_err(|error| refused(&path, &error))?;
    }
    // Nothing done here is seen outside, and nothing mounted outside later comes in.
    mount(
        Path::new("none"),
        Path::new("/"),
        None,
        libc::MS_REC | libc::MS_PRIVATE,
    )?;
    mount(Path::new("tmpfs"), &cover, Some("tmpfs"), 0)?;
    std::fs::create_dir_all(at)
        .map_err(|error| format!("{} could not be made in its tmpfs ({error})", at.display()))?;
    mount(tree, at, None, libc::MS_BIND | libc::MS_REC)
}

/// A step of [`enter`] the kernel refused.
fn refused(what: &str, error: &std::io::Error) -> String {
    format!("{REFUSED} ({what}: {error})")
}

/// mount(2), its errors in words.
fn mount(
    source: &Path,
    target: &Path,
    kind: Option<&str>,
    flags: libc::c_ulong,
) -> Result<(), String> {
    let c_string = |text: &OsStr| {
        CString::new(text.as_bytes())
            .map_err(|_| format!("{} holds a NUL byte", Path::new(text).display()))
    };
    let source = c_string(source.as_os_str())?;
    let target_c = c_string(target.as_os_str())?;
    let kind = kind.map(|kind| c_string(OsStr::new(kind))).transpose()?;
    // SAFETY: each pointer is a NUL-terminated string that outlives the call, or null for no file
    // system type; no data is passed.
    let done = unsafe {
        libc::mount(
            source.as_ptr(),
            target_c.as_ptr(),
            kind.as_ref().map_or(std::ptr::null(), |kind| kind.as_ptr()),
            flags,
            std::ptr::null(),
        )
    };
    if done != 0 {
        return Err(refused(
            &format!("mount on {}", target.display()),
            &std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
        assert!(
            why.contains("checkout") && why.contains(&under.display().to_string()),
            "{why}"
        );
        for (what, kept) in [
            ("HOME", kept(&under, &tmp, &folder)),
            ("TMPDIR", kept(&home, &under, &folder)),
            (
                "working folder",
                kept(&home, &tmp, &under.join("crates/api")),
            ),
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

    /// Every checkout of a repository is built at one path, so a link that an administrator made
    /// for one stands in the way of the next: `ln -s` alone would leave it as it is and put a link
    /// into that other checkout. The words that are said make the path lead here.
    #[test]
    fn what_an_administrator_is_told_to_run_has_the_path_lead_here() {
        let base = tempfile::tempdir().unwrap();
        let base = real(base.path());
        let (checkout, other) = (base.join("my repo"), base.join("other"));
        for folder in [&checkout, &other] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let at = |name: &str| base.join("srv/at").join(name).join("tree");
        for (name, leads_to) in [("linked", &other), ("dangling", &base.join("gone"))] {
            std::fs::create_dir_all(at(name).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(leads_to, at(name)).unwrap();
        }
        let here = format!("'{}'", checkout.display());
        for (name, stands, said) in [
            ("nothing", There::Nothing, "an administrator can run once: (umask 022; mkdir -p "),
            (
                "linked",
                There::Link(other.clone()),
                &format!("an administrator can have that path, which leads to {} now, lead here: ln -sfn ", other.display()),
            ),
            (
                "dangling",
                There::Dangling,
                "an administrator can have that path, which leads to a folder that is gone now, lead here: ln -sfn ",
            ),
        ] {
            let path = at(name);
            assert_eq!(what_is_at(&path), stands, "{name}");
            let words = advice(&path, &checkout);
            assert!(words.starts_with(said), "{words}");
            let end = format!(" {here} {}", path.display());
            assert!(words.trim_end_matches(')').ends_with(&end), "{words}");
            let command = words.rsplit_once(": ").unwrap().1;
            // As an administrator whose own umask keeps everybody else out, and once more.
            let run = || {
                let line = format!("umask 077; {command}");
                Command::new("sh").args(["-c", &line]).status().unwrap()
            };
            assert!(run().success(), "{command}");
            assert!(resolves_to(&path, &checkout), "{command}");
            if name == "nothing" {
                let made = std::fs::metadata(path.parent().unwrap()).unwrap();
                let mode = made.permissions().mode();
                assert_eq!(mode & 0o055, 0o055, "others may enter: {mode:o}");
            }
            assert_eq!(run().success(), name != "nothing", "{command}");
            assert!(resolves_to(&path, &checkout), "{command}");
        }
        for folder in [&checkout, &other] {
            assert_eq!(
                std::fs::read_dir(folder).unwrap().count(),
                0,
                "nothing was put into {}",
                folder.display()
            );
        }
        // A folder of its own is nobody's to replace by a link.
        std::fs::create_dir_all(at("own")).unwrap();
        assert_eq!(what_is_at(&at("own")), There::Own);
        assert_eq!(
            advice(&at("own"), &checkout),
            format!(
                "{} would have to be a link to {here}, and it is no link",
                at("own").display()
            )
        );
    }

    /// Any error at the path was read as "nothing there", and at the end of its link as "gone":
    /// the words told an administrator to make a link that was made already, or to take the path
    /// from somebody whose folder this user may not enter.
    #[test]
    fn what_this_user_cannot_see_is_not_said_to_be_missing() {
        let base = tempfile::tempdir().unwrap();
        let base = real(base.path());
        let (checkout, closed) = (base.join("repo"), base.join("closed"));
        for folder in [&checkout, &closed.join("theirs")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let link = |leads_to: &Path, name: &str| {
            let at = base.join(name);
            std::os::unix::fs::symlink(leads_to, &at).unwrap();
            at
        };
        let to_theirs = link(&closed.join("theirs"), "to-theirs");
        let round = link(&base.join("round"), "round");
        std::fs::write(base.join("file"), "").unwrap();
        // A link that an administrator made for this checkout, in a folder closed to others.
        let made = closed.join("tree");
        std::os::unix::fs::symlink(&checkout, &made).unwrap();
        let mode = |mode: u32| {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        // Root enters every folder.
        let everything_is_open = std::fs::symlink_metadata(&made).is_ok();
        let looped = std::fs::canonicalize(&round).unwrap_err().kind();
        let (denied, no_folder) = (ErrorKind::PermissionDenied, ErrorKind::NotADirectory);
        for (at, needs_a_user, stands) in [
            (made, true, There::Unseen(None, denied)),
            (
                to_theirs,
                true,
                There::Unseen(Some(closed.join("theirs")), denied),
            ),
            (
                base.join("file/tree"),
                false,
                There::Unseen(None, no_folder),
            ),
            (round.clone(), false, There::Unseen(Some(round), looped)),
        ] {
            if needs_a_user && everything_is_open {
                eprintln!("skipped: run as root, who may enter {}", closed.display());
                continue;
            }
            assert_eq!(what_is_at(&at), stands);
            let words = advice(&at, &checkout);
            let There::Unseen(leads_to, why) = stands else {
                unreachable!()
            };
            let start = format!("an administrator has to look at {}", at.display());
            assert!(words.starts_with(&start), "{words}");
            assert!(
                words.contains(&format!("this user cannot see ({why})")),
                "{words}"
            );
            for command in ["mkdir", "ln -s", "gone"] {
                assert!(!words.contains(command), "{words}");
            }
            let names = |folder: &Path| words.contains(&folder.display().to_string());
            match leads_to {
                Some(folder) => assert!(names(&folder), "{words}"),
                None => assert!(names(&checkout), "{words}"),
            }
        }
        mode(0o755);
    }

    #[test]
    fn the_parent_and_the_helper_agree_on_its_arguments() {
        let (at, tree, cwd) = (
            Path::new("/srv/at/tree"),
            Path::new("/w/repo"),
            Path::new("/w/repo/api"),
        );
        let read = |command: &Command| {
            assert_eq!(command.get_program(), "/proc/self/exe");
            let mut args = command.get_args().map(OsString::from);
            assert_eq!(
                args.next().as_deref(),
                Some(std::ffi::OsStr::new(SUBCOMMAND))
            );
            Asked::read(args)
        };
        let args = ["--exact".to_string(), "one two".to_string()];
        let run = command(
            at,
            tree,
            cwd,
            Path::new("/w/repo/target/take-back/api-1"),
            &args,
        );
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
            &[
                "--probe", "--at", "/a", "--tree", "/t", "--cwd", "/c", "--", "x",
            ],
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
        assert_eq!(
            threads_in(&status.replace("Threads:\t1", "Threads:\t4")),
            Some(4)
        );
        assert_eq!(threads_in("Name:\tx\n"), None);
    }
}

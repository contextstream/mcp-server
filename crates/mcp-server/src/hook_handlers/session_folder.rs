//! The folder a session's ContextStream connection is made for, as `hook
//! mcp-headers` finds it (`super::mcp_headers`).
//!
//! Claude Code runs the headers command (`headersHelper`) of an entry in a
//! project's `.mcp.json`, of a folder's own entry in `~/.claude.json` and of
//! `--mcp-config` in the session's folder. The command of its user entry
//! (`~/.claude.json`, `mcpServers`: the one setup writes) it runs in its own
//! config folder instead: `~/.claude`, or `CLAUDE_CONFIG_DIR` when that is
//! set, with `PWD` the same and nothing in its environment that names the
//! session's folder, through `sh -c` started in that folder too (seen with
//! Claude Code 2.1.352 and 2.1.353 on Linux). Decided by the config folder,
//! every connection of a machine under the setting `projects` was off, and a
//! folder turned off under `everywhere` listed the tools. So the folder is
//! ([`of_connection`]):
//!
//! 1. The command's own working folder, unless it is Claude Code's config
//!    folder. Every other entry, and anything else that runs the command,
//!    gets what it got before.
//! 2. Else the working folder of the Claude Code process: the command's
//!    parent, or, where that is in the config folder too (the shell), the
//!    parent's parent ([`walk`]). Two at most, so that the walk never goes
//!    past Claude Code's own process to whatever started it. Linux reads
//!    `/proc/<pid>/cwd`, macOS asks `proc_pidinfo`; elsewhere this finds
//!    nothing.
//! 3. Else the folder the session's start recorded for the session's process
//!    ([`started`]), named by what tells that process apart
//!    (`super::mcp_headers::process_anchor`, from the messaging socket Claude
//!    Code names to the command and to its hooks alike), waited for while the
//!    start may still be writing it. A session started in the config folder
//!    itself is found here.
//! 4. Else nothing: the folder is unknown. The command then says `default`,
//!    as a connection that names no folder would, and the hooks still decide
//!    for each folder.
//!
//! The record is `~/.contextstream/session-folders/<digest>`, readable by
//! the person alone: the folder of the process's first session start (a
//! startup or a resume), which is the folder the process connects from. A
//! record nothing touched for a week goes when another is made. Nothing is
//! sent anywhere.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::durable_capture::state_dir;

/// The folder of the records, in `~/.contextstream`.
const RECORDS: &str = "session-folders";

/// How often the command looks again for a record that is not there yet.
const POLL: Duration = Duration::from_millis(15);

/// How far up the walk looks: the command's parent, and that one's parent
/// where a shell sits between.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const WALK_LEVELS: usize = 2;

/// What a record holds.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    /// The folder of the session start.
    folder: PathBuf,
}

fn records_dir() -> Option<PathBuf> {
    Some(state_dir()?.join(RECORDS))
}

// ---------------------------------------------------------------------------
// The headers command's side.

/// The folder the connection the headers command answers for is made from,
/// by the sources in the module's notes; `None` when none of them finds it.
/// A record that is not written yet is waited for until `until`.
pub(crate) fn of_connection(until: Instant) -> Option<PathBuf> {
    let config = super::durable_paths::claude_config_dir();
    resolve(
        std::env::current_dir().ok(),
        config.as_deref(),
        || claude_code_folder(config.as_deref()),
        || recorded(until),
    )
}

/// The sources in their order: the command's own folder (`own`) unless it
/// is the config folder, the Claude Code process's (`claude_code`), the
/// session start's record (`recorded`). Each is asked only when the one
/// before found nothing.
fn resolve(
    own: Option<PathBuf>,
    config: Option<&Path>,
    claude_code: impl FnOnce() -> Option<PathBuf>,
    recorded: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(own) = own.filter(|own| !is_config(own, config)) {
        return Some(own);
    }
    claude_code().or_else(recorded)
}

/// Whether `folder` is Claude Code's config folder, `config`.
fn is_config(folder: &Path, config: Option<&Path>) -> bool {
    config.is_some_and(|config| same_folder(folder, config))
}

/// The same folder, by its path or by where its path leads.
fn same_folder(one: &Path, other: &Path) -> bool {
    one == other
        || matches!(
            (one.canonicalize(), other.canonicalize()),
            (Ok(one), Ok(other)) if one == other
        )
}

/// The working folder of the Claude Code process that runs this command
/// ([`walk`] from this process's parent).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn claude_code_folder(config: Option<&Path>) -> Option<PathBuf> {
    walk(&System, std::os::unix::process::parent_id(), |folder| {
        is_config(folder, config)
    })
}

/// No other process's working folder can be read here.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn claude_code_folder(_config: Option<&Path>) -> Option<PathBuf> {
    None
}

/// What the walk reads of a process.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
trait Processes {
    /// The process that started `pid`.
    fn parent_of(&self, pid: u32) -> Option<u32>;
    /// The working folder of `pid`.
    fn folder_of(&self, pid: u32) -> Option<PathBuf>;
}

/// The working folder of the first of `parent` and the process above it
/// ([`WALK_LEVELS`]) that is not in a folder `skip` names. Nothing when one
/// cannot be read: the walk never reads past a process it cannot see.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn walk(processes: &impl Processes, parent: u32, skip: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut pid = parent;
    for level in 1..=WALK_LEVELS {
        if pid == 0 {
            return None;
        }
        let folder = processes.folder_of(pid)?;
        if !skip(&folder) {
            return Some(folder);
        }
        if level < WALK_LEVELS {
            pid = processes.parent_of(pid)?;
        }
    }
    None
}

/// The processes of this machine.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct System;

#[cfg(target_os = "linux")]
impl Processes for System {
    fn parent_of(&self, pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The process's name comes second, in parentheses, and may hold
        // spaces and parentheses itself: its state and its parent follow
        // the last closing one.
        stat.get(stat.rfind(')')? + 1..)?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    fn folder_of(&self, pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
}

#[cfg(target_os = "macos")]
impl Processes for System {
    fn parent_of(&self, pid: u32) -> Option<u32> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
        // SAFETY: the buffer is a zeroed `proc_bsdshortinfo` of `size`
        // bytes, and the call writes no more than the size it is given.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if filled != size {
            return None;
        }
        // SAFETY: zeroed, then filled whole by the call; every field is a
        // plain number.
        Some(unsafe { info.assume_init() }.pbsi_ppid)
    }

    fn folder_of(&self, pid: u32) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        let pid = libc::c_int::try_from(pid).ok()?;
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
        // SAFETY: as in `parent_of`, for a `proc_vnodepathinfo`.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if filled != size {
            return None;
        }
        // SAFETY: zeroed, then filled whole by the call; every field is a
        // plain number or an array of them.
        let info = unsafe { info.assume_init() };
        // The working folder's path, MAXPATHLEN bytes that `libc` keeps as
        // 32 rows of 32, up to its first zero byte.
        let bytes: Vec<u8> = info
            .pvi_cdir
            .vip_path
            .iter()
            .flatten()
            .map(|byte| *byte as u8)
            .take_while(|byte| *byte != 0)
            .collect();
        (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
}

/// The folder the session's start recorded for this process, waited for
/// until `until` while it is not there.
fn recorded(until: Instant) -> Option<PathBuf> {
    let (dir, process) = (records_dir()?, super::connected_off::this_process()?);
    recorded_in(&dir, &process, until)
}

fn recorded_in(dir: &Path, process: &str, until: Instant) -> Option<PathBuf> {
    let path = dir.join(process);
    loop {
        let record = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Record>(&text).ok());
        if let Some(record) = record {
            return Some(record.folder);
        }
        let left = until.checked_duration_since(Instant::now())?;
        std::thread::sleep(left.min(POLL));
    }
}

// ---------------------------------------------------------------------------
// The session start's side.

/// A session start of Claude Code that starts the session's connection (a
/// startup or a resume): its folder is recorded for its process, unless a
/// session start of that process recorded one before, as the process
/// connects from the folder it started in. Nothing where Claude Code names no
/// process (another client, Windows, an older Claude Code). Local files only.
pub(crate) fn started(input: &Value) {
    use super::connected_off::{cwd_of, session_of, source_of, this_process};
    if !matches!(source_of(input), "startup" | "resume") || session_of(input).is_none() {
        return;
    }
    let (Some(dir), Some(process), Some(folder)) = (records_dir(), this_process(), cwd_of(input))
    else {
        return;
    };
    started_in(&dir, &process, &folder);
}

fn started_in(dir: &Path, process: &str, folder: &Path) {
    let path = dir.join(process);
    if path.exists() || std::fs::create_dir_all(dir).is_err() {
        return;
    }
    super::connected_off::prune(dir);
    let _ = super::connected_off::write_whole(
        &path,
        &Record {
            folder: folder.to_path_buf(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A process table of a test: each process's parent and working folder.
    #[derive(Default)]
    struct Table(HashMap<u32, (u32, Option<PathBuf>)>);

    impl Table {
        fn with(mut self, pid: u32, parent: u32, folder: Option<&str>) -> Self {
            self.0.insert(pid, (parent, folder.map(PathBuf::from)));
            self
        }
    }

    impl Processes for Table {
        fn parent_of(&self, pid: u32) -> Option<u32> {
            self.0.get(&pid).map(|(parent, _)| *parent)
        }

        fn folder_of(&self, pid: u32) -> Option<PathBuf> {
            self.0.get(&pid).and_then(|(_, folder)| folder.clone())
        }
    }

    const CONFIG: &str = "/home/person/.claude";
    const SESSION: &str = "/home/person/code/billing";

    fn in_config(folder: &Path) -> bool {
        folder == Path::new(CONFIG)
    }

    /// As Claude Code 2.1.353 runs its user entry's command: `sh -c` in the
    /// config folder, Claude Code in the session's folder above it, and the
    /// person's shell above that.
    fn claude_code_with_a_shell_between() -> Table {
        Table::default()
            .with(30, 20, Some(CONFIG))
            .with(20, 10, Some(SESSION))
            .with(10, 1, Some("/home/person"))
    }

    #[test]
    fn the_walk_finds_the_folder_of_claude_code_above_the_shell_it_started() {
        let table = claude_code_with_a_shell_between();
        assert_eq!(walk(&table, 30, in_config), Some(PathBuf::from(SESSION)));
        // Claude Code itself as the parent (a shell that runs the line in
        // its own place).
        assert_eq!(walk(&table, 20, in_config), Some(PathBuf::from(SESSION)));
    }

    #[test]
    fn the_walk_stops_at_claude_code_and_never_reads_what_started_it() {
        // A session started in the config folder itself: the shell and
        // Claude Code are both there. The person's shell above them is not
        // the session's folder, and is never read.
        let table = Table::default()
            .with(30, 20, Some(CONFIG))
            .with(20, 10, Some(CONFIG))
            .with(10, 1, Some("/home/person"));
        assert_eq!(walk(&table, 30, in_config), None);
    }

    #[test]
    fn the_walk_finds_nothing_where_a_process_cannot_be_read() {
        // The parent's folder cannot be read.
        let table = Table::default()
            .with(30, 20, None)
            .with(20, 10, Some(SESSION));
        assert_eq!(walk(&table, 30, in_config), None);
        // Nothing is known of the parent's parent.
        let table = Table::default().with(30, 20, Some(CONFIG));
        assert_eq!(walk(&table, 30, in_config), None);
        // No parent at all.
        assert_eq!(
            walk(&claude_code_with_a_shell_between(), 0, in_config),
            None
        );
        assert_eq!(walk(&Table::default(), 30, in_config), None);
    }

    #[test]
    fn the_sources_are_asked_in_their_order_and_only_as_needed() {
        let config = Some(Path::new(CONFIG));
        let session = || Some(PathBuf::from(SESSION));
        let never =
            || -> Option<PathBuf> { panic!("not asked when a source before found the folder") };
        // Run in any folder but the config folder: that folder.
        assert_eq!(
            resolve(Some(PathBuf::from("/work/app")), config, never, never),
            Some(PathBuf::from("/work/app"))
        );
        // Run in the config folder: the Claude Code process's folder.
        assert_eq!(
            resolve(Some(PathBuf::from(CONFIG)), config, session, never),
            session()
        );
        // Not found that way: the session start's record.
        assert_eq!(
            resolve(Some(PathBuf::from(CONFIG)), config, || None, session),
            session()
        );
        // An own folder that cannot be read counts as none.
        assert_eq!(resolve(None, config, || None, session), session());
        // Nothing found: unknown.
        assert_eq!(
            resolve(Some(PathBuf::from(CONFIG)), config, || None, || None),
            None
        );
        // No config folder known (no home): the command's own folder.
        assert_eq!(
            resolve(Some(PathBuf::from(CONFIG)), None, never, never),
            Some(PathBuf::from(CONFIG))
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_config_folder_is_known_by_where_its_path_leads() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let config = base.join("home/.claude");
        std::fs::create_dir_all(&config).unwrap();
        std::os::unix::fs::symlink(base.join("home"), base.join("link")).unwrap();
        assert!(is_config(&config, Some(&base.join("link/.claude"))));
        assert!(is_config(&base.join("link/.claude"), Some(&config)));
        assert!(!is_config(&base.join("home"), Some(&config)));
        assert!(!is_config(&config.join("skills"), Some(&config)));
        assert!(!is_config(&config, None));
    }

    /// The table of this machine, read for a process this test starts in a
    /// folder of its own.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn this_machines_processes_are_read() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&folder)
            .spawn()
            .unwrap();
        let pid = child.id();
        let (parent, read) = (System.parent_of(pid), System.folder_of(pid));
        // The walk from it finds its folder, which is not a config folder.
        let walked = walk(&System, pid, |_| false);
        let _ = child.kill();
        let _ = child.wait();
        let canonical = |found: Option<PathBuf>| found.map(|found| found.canonicalize().unwrap());
        assert_eq!(parent, Some(std::process::id()));
        assert_eq!(canonical(read), Some(folder.clone()));
        assert_eq!(canonical(walked), Some(folder));
    }

    #[test]
    fn a_record_keeps_the_folder_of_the_first_session_start_of_a_process() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(RECORDS);
        let soon = || Instant::now() + Duration::from_millis(30);
        assert_eq!(recorded_in(&dir, "process-a", soon()), None);
        started_in(&dir, "process-a", Path::new(SESSION));
        // A later session start of the same process (a resume in it) keeps
        // it: the process connects from where it started.
        started_in(&dir, "process-a", Path::new("/home/person/code/website"));
        assert_eq!(
            recorded_in(&dir, "process-a", soon()),
            Some(PathBuf::from(SESSION))
        );
        // Another process has its own.
        assert_eq!(recorded_in(&dir, "process-b", soon()), None);
        // Readable by the person alone.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("process-a"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
    }

    #[test]
    fn a_record_written_while_the_command_waits_is_found() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(RECORDS);
        let writer = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                started_in(&dir, "process-a", Path::new(SESSION));
            })
        };
        let started = Instant::now();
        let found = recorded_in(&dir, "process-a", started + Duration::from_secs(5));
        writer.join().unwrap();
        assert_eq!(found, Some(PathBuf::from(SESSION)));
        assert!(started.elapsed() < Duration::from_secs(5));
        // One that never comes is waited for no longer than it is given.
        let started = Instant::now();
        assert_eq!(
            recorded_in(&dir, "process-b", started + Duration::from_millis(100)),
            None
        );
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

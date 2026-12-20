//! Keeping the copy of `contextstream-mcp` the editor runs current, for a
//! person on the hosted connection.
//!
//! Every hook an editor runs, and the sync bridge, run the copy in
//! `~/.contextstream/bin` ([`crate::setup::managed_binary_path`]). A local
//! stdio server updates itself from `init`; on the hosted connection no local
//! server runs, so that copy stayed on the release setup or the last typed
//! `contextstream-mcp update` put there, and a hook fix reached nobody who
//! did not type it.
//!
//! So a hook run by that copy, at a session start or a prompt, starts a
//! detached `contextstream-mcp update-helper` ([`COMMAND`]) at most once a day
//! ([`start_if_due`]) and goes on with its answer. That process, under a lock,
//! and only on a machine on the hosted connection (no local server of ours in
//! any editor's global config, see [`on_the_hosted_connection`]):
//! - reads the latest release and installs it into that folder when it is
//!   newer than the copy there: never an older one, nor the same again;
//! - checks it as `update` does, before it replaces anything: the release's
//!   `checksums.txt`, then the version the staged binary reports; the copy is
//!   replaced in one step, so a hook never runs half a file;
//! - installs as this user, never with sudo, into that folder only;
//! - then runs, with the new binary, what a typed update runs after
//!   installing: the hooks, the global rules and the sync bridge's
//!   registration, for the editors setup configured.
//!
//! `CONTEXTSTREAM_DISABLE_SELF_UPDATE` ([`mcp_types::config::DISABLE_SELF_UPDATE_ENV`]),
//! which the npm launcher sets and a person can set, turns it off, as it turns
//! off a local server's own update.
//!
//! When the copy the shell runs is older than the one just installed, the
//! next session start tells the person once ([`pending_notice`]).
//!
//! Its files are in `~/.contextstream/helper-update/` ([`Paths`]).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::update_install::{self, DirAccess};

/// The hidden command a hook starts: `contextstream-mcp update-helper`.
pub const COMMAND: &str = "update-helper";

/// How often the copy is checked: at most once a day.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// How long after a hook started an update another hook may start one when
/// that one recorded no check (it could not start, or was stopped first).
pub const START_AGAIN_AFTER: Duration = Duration::from_secs(60 * 60);

/// The hooks whose run starts an update when one is due: the session start
/// and the prompt, which every editor with hooks runs (Windsurf, Cline and
/// Roo Code have no session start).
pub fn starts_an_update(hook: &str) -> bool {
    matches!(
        hook,
        "session-start" | "session-init" | "user-prompt-submit" | "agy-session-start"
    )
}

/// The files of the update, in `~/.contextstream/helper-update/`.
#[derive(Debug, Clone)]
pub struct Paths {
    dir: PathBuf,
}

impl Paths {
    /// Under the ContextStream folder `contextstream_dir`.
    pub fn under(contextstream_dir: &Path) -> Self {
        Self {
            dir: contextstream_dir.join("helper-update"),
        }
    }

    /// This user's.
    pub fn current() -> Option<Self> {
        dirs::home_dir().map(|home| Self::under(&home.join(".contextstream")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// When a hook last started an update (seconds since the epoch).
    pub fn claimed(&self) -> PathBuf {
        self.dir.join("claimed")
    }

    /// When an update last began its check, under the lock.
    pub fn checked(&self) -> PathBuf {
        self.dir.join("checked")
    }

    /// Held by the update that runs.
    pub fn lock(&self) -> PathBuf {
        self.dir.join("lock")
    }

    /// What the last update did, and the notice it left ([`State`]).
    pub fn state(&self) -> PathBuf {
        self.dir.join("state.json")
    }

    /// The notice the person was last told.
    pub fn told(&self) -> PathBuf {
        self.dir.join("told")
    }

    /// What the last update printed.
    pub fn log(&self) -> PathBuf {
        self.dir.join("log")
    }
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Whether self-update is turned off for this process:
/// `CONTEXTSTREAM_DISABLE_SELF_UPDATE`, the switch a local server's own
/// update honours.
pub fn opted_out() -> bool {
    mcp_types::config::self_update_disabled_by(
        std::env::var(mcp_types::config::DISABLE_SELF_UPDATE_ENV)
            .ok()
            .as_deref(),
    )
}

/// Whether a stamp taken at `stamp` (seconds since the epoch) is `every` old
/// at `now`. A missing stamp is, and so is one further in the future than
/// `every` (a clock set back), which would otherwise hold for that long.
pub fn stale(stamp: Option<u64>, now: u64, every: Duration) -> bool {
    let every = every.as_secs();
    match stamp {
        None => true,
        Some(stamp) if stamp > now => stamp - now > every,
        Some(stamp) => now - stamp >= every,
    }
}

/// Whether a hook starts an update: the last check is a day old, and no hook
/// started one in the last hour.
pub fn hook_should_start(checked: Option<u64>, claimed: Option<u64>, now: u64) -> bool {
    stale(checked, now, CHECK_EVERY) && stale(claimed, now, START_AGAIN_AFTER)
}

/// The time a stamp file holds.
pub fn read_stamp(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Write `at` into the stamp file `path`, whole.
pub fn write_stamp(path: &Path, at: u64) -> std::io::Result<()> {
    write_whole(path, at.to_string().as_bytes())
}

/// Write `bytes` to `path` through a file beside it, renamed into place, so a
/// reader never sees half of it.
fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no folder"))?;
    std::fs::create_dir_all(dir)?;
    let mut staged = tempfile::Builder::new()
        .prefix(".helper-update-")
        .tempfile_in(dir)?;
    std::io::Write::write_all(&mut staged, bytes)?;
    staged.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Whether `running` (this process's binary) is the copy the editor runs,
/// `managed`: on Linux a binary replaced while it runs is named
/// "<path> (deleted)".
pub fn is_the_editors_copy(running: &Path, managed: &Path) -> bool {
    let running = running
        .to_str()
        .and_then(|text| text.strip_suffix(" (deleted)"))
        .map(PathBuf::from)
        .unwrap_or_else(|| running.to_path_buf());
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(&running) == canonical(managed)
}

/// From a hook (one of [`starts_an_update`]): when the copy the editor runs
/// is the binary that runs this hook, and its last check is a day old, start
/// [`COMMAND`] detached, in the home folder, and return. Nothing waits for
/// it: the hook pays for reading two small files, and once a day for
/// starting a process. Never in a unit test.
pub fn start_if_due() -> bool {
    if cfg!(test) || opted_out() {
        return false;
    }
    let Ok(running) = std::env::current_exe() else {
        return false;
    };
    let managed = crate::setup::managed_binary_path();
    if !is_the_editors_copy(&running, &managed) {
        return false;
    }
    let (Some(paths), Some(home)) = (Paths::current(), dirs::home_dir()) else {
        return false;
    };
    let now = now_secs();
    if !hook_should_start(
        read_stamp(&paths.checked()),
        read_stamp(&paths.claimed()),
        now,
    ) {
        return false;
    }
    // A machine set up for a local server: that server updates itself.
    if crate::setup::read_setup_transport_marker()
        == Some(crate::setup::SetupTransportPreference::LocalBinary)
    {
        return false;
    }
    // Claimed before it starts: a process that cannot start, or dies at
    // once, is not started again by every hook of the hour.
    if write_stamp(&paths.claimed(), now).is_err() {
        return false;
    }
    spawn(&managed, &paths, &home)
}

/// Start `managed update-helper` detached, in `home`, its output appended to
/// the update's log.
fn spawn(managed: &Path, paths: &Paths, home: &Path) -> bool {
    use std::process::{Command, Stdio};
    let output = || -> Option<(std::fs::File, std::fs::File)> {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths.log())
            .ok()?;
        Some((log.try_clone().ok()?, log))
    };
    let mut command = Command::new(managed);
    command.arg(COMMAND).current_dir(home).stdin(Stdio::null());
    match output() {
        Some((stdout, stderr)) => {
            command.stdout(stdout).stderr(stderr);
        }
        None => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    // What the dispatcher set for this hook is not the update's.
    for name in [
        "HOOK_EVENT_NAME",
        "CONTEXTSTREAM_HOOK_ARGS",
        "CONTEXTSTREAM_MANAGED_HOOK_INVOCATION",
    ] {
        command.env_remove(name);
    }
    // Its own process group: the client reaping the hook's group, or the
    // person's Ctrl-C there, does not stop it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    command.spawn().is_ok()
}

/// The update's lock, held while it lives.
pub struct Lock {
    file: std::fs::File,
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file alone can leave the lock held until a child
        // spawned on another thread has closed its inherited descriptor.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// The update's lock, when no other process holds it.
pub fn try_lock(paths: &Paths) -> std::io::Result<Option<Lock>> {
    std::fs::create_dir_all(paths.dir())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.lock())?;
    Ok(fs2::FileExt::try_lock_exclusive(&file)
        .ok()
        .map(|()| Lock { file }))
}

/// The update's lock, waiting up to `wait` for another process to let it go:
/// `None` when it did not, or when it cannot be had at all.
pub fn lock_waiting(paths: &Paths, wait: Duration) -> Option<Lock> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match try_lock(paths) {
            Ok(Some(lock)) => return Some(lock),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(250));
            }
            _ => return None,
        }
    }
}

/// Empty the log for this run: what is printed next is appended to it.
pub fn start_log(paths: &Paths) {
    if let Ok(log) = std::fs::OpenOptions::new().write(true).open(paths.log()) {
        let _ = log.set_len(0);
    }
}

/// How the setup of this machine connects its editors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Setup chose the hosted connection.
    Hosted,
    /// Setup chose a local server.
    Local,
    /// Setup recorded no choice (a machine set up before it did).
    Unknown,
}

/// Why the update installed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    /// `CONTEXTSTREAM_DISABLE_SELF_UPDATE` is set.
    OptedOut,
    /// A local server of ours is registered (the editors named, or setup
    /// chose one): it updates itself.
    LocalServer(Vec<String>),
    /// Nothing says this machine uses the hosted connection.
    NotOnTheHostedConnection,
    /// There is no copy in `~/.contextstream/bin` to keep current.
    NoEditorCopy,
    /// The copy there reports no version.
    EditorCopyReportsNoVersion,
    /// This user cannot write its folder.
    FolderNotWritable(PathBuf),
    /// The latest release is not newer than the copy there.
    UpToDate { installed: String, latest: String },
}

impl Skip {
    /// The result recorded for it.
    pub fn result(&self) -> &'static str {
        match self {
            Skip::UpToDate { .. } => "up_to_date",
            _ => "skipped",
        }
    }
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Skip::OptedOut => write!(
                f,
                "{} is set, so nothing is updated automatically",
                mcp_types::config::DISABLE_SELF_UPDATE_ENV
            ),
            Skip::LocalServer(editors) => write!(
                f,
                "a local ContextStream server is registered ({}); it updates itself",
                editors.join(", ")
            ),
            Skip::NotOnTheHostedConnection => {
                f.write_str("no editor here uses the hosted connection")
            }
            Skip::NoEditorCopy => f.write_str("there is no copy in ~/.contextstream/bin"),
            Skip::EditorCopyReportsNoVersion => {
                f.write_str("the copy in ~/.contextstream/bin reports no version")
            }
            Skip::FolderNotWritable(dir) => write!(
                f,
                "this user cannot write {}, and the update never uses sudo",
                dir.display()
            ),
            Skip::UpToDate { installed, latest } => write!(
                f,
                "the copy is v{installed} and the latest release is v{latest}: nothing to install"
            ),
        }
    }
}

/// Whether this machine is on the hosted connection, and so has no updater of
/// its own: no local server of ours in any editor's global config (one
/// updates itself, and two updaters must not race), setup did not choose a
/// local server, and either setup chose the hosted connection or an editor's
/// global config names it (directly or through the relay, which runs no
/// update of its own).
pub fn on_the_hosted_connection(
    transport: Transport,
    local_servers: &[String],
    hosted_entries: usize,
) -> Result<(), Skip> {
    if transport == Transport::Local {
        return Err(Skip::LocalServer(vec![
            "setup chose a local server for this machine".to_string(),
        ]));
    }
    if !local_servers.is_empty() {
        return Err(Skip::LocalServer(local_servers.to_vec()));
    }
    if transport == Transport::Hosted || hosted_entries > 0 {
        Ok(())
    } else {
        Err(Skip::NotOnTheHostedConnection)
    }
}

/// What the update knows before it asks for the latest release.
#[derive(Debug, Clone)]
pub struct Facts {
    pub opted_out: bool,
    pub transport: Transport,
    /// The editors whose global config registers a local server of ours.
    pub local_servers: Vec<String>,
    /// How many editors' global configs name the hosted connection.
    pub hosted_entries: usize,
    /// `~/.contextstream/bin/contextstream-mcp`.
    pub editor_copy: PathBuf,
    pub editor_copy_exists: bool,
    /// Its `--version` line.
    pub editor_copy_reports: Option<String>,
}

impl Facts {
    /// This machine's, as the files say now. It runs the copy the editor
    /// runs once, with `--version`.
    pub fn gather() -> Self {
        use crate::setup::{editors::Editor, mcp_config, SetupTransportPreference};
        let transport = match crate::setup::read_setup_transport_marker_result() {
            Ok(Some(SetupTransportPreference::HostedRemote)) => Transport::Hosted,
            Ok(Some(SetupTransportPreference::LocalBinary)) => Transport::Local,
            // A marker that cannot be read says nothing either way.
            Ok(None) | Err(_) => Transport::Unknown,
        };
        let mut local_servers = Vec::new();
        let mut hosted_entries = 0;
        for editor in Editor::all() {
            match mcp_config::global_connection(editor) {
                Some(mcp_config::GlobalConnection::LocalServer) => {
                    local_servers.push(editor.display_name().to_string())
                }
                Some(mcp_config::GlobalConnection::Hosted) => hosted_entries += 1,
                None => {}
            }
        }
        let editor_copy = crate::setup::managed_binary_path();
        let editor_copy_exists = editor_copy.is_file();
        Self {
            opted_out: opted_out(),
            transport,
            local_servers,
            hosted_entries,
            editor_copy_reports: editor_copy_exists
                .then(|| update_install::query_version(&editor_copy))
                .flatten(),
            editor_copy_exists,
            editor_copy,
        }
    }
}

/// Before the network: the version of the copy to update, or why there is
/// nothing to do.
pub fn plan_before_check(facts: &Facts, dirs: &impl DirAccess) -> Result<String, Skip> {
    if facts.opted_out {
        return Err(Skip::OptedOut);
    }
    on_the_hosted_connection(facts.transport, &facts.local_servers, facts.hosted_entries)?;
    if !facts.editor_copy_exists {
        return Err(Skip::NoEditorCopy);
    }
    let installed = facts
        .editor_copy_reports
        .as_deref()
        .and_then(version_in)
        .ok_or(Skip::EditorCopyReportsNoVersion)?;
    let dir = facts
        .editor_copy
        .parent()
        .unwrap_or(&facts.editor_copy)
        .to_path_buf();
    if !dirs.writable(&dir) {
        return Err(Skip::FolderNotWritable(dir));
    }
    Ok(installed)
}

/// With the latest release named: install it only when it is newer than the
/// copy's, never an older one nor the same again.
pub fn plan_with_latest(installed: &str, latest: &str) -> Result<(), Skip> {
    match (
        update_install::release_number(installed),
        update_install::release_number(latest),
    ) {
        (Some(have), Some(newest)) if newest > have => Ok(()),
        _ => Err(Skip::UpToDate {
            installed: installed.to_string(),
            latest: latest.to_string(),
        }),
    }
}

/// The release a `--version` line names: `1.0.63` of `contextstream-mcp 1.0.63`.
pub fn version_in(line: &str) -> Option<String> {
    line.split_whitespace()
        .map(|token| token.trim_start_matches('v'))
        .find(|token| update_install::release_number(token).is_some())
        .map(str::to_string)
}

/// What a session start tells the person, once, after an update of the copy
/// the editor runs when the copy the shell runs is older.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// The release installed: the person is told once per release.
    pub editor_version: String,
    pub shell_copy: PathBuf,
    pub shell_version: String,
    /// The one command that updates the shell's copy, when this user can.
    pub command: Option<String>,
    /// The shell copy's size and modification time when the notice was made:
    /// a copy that changed since is not described.
    pub shell_copy_len: u64,
    pub shell_copy_modified: u64,
}

impl Notice {
    /// The line the person is told.
    pub fn line(&self) -> String {
        let fix = match &self.command {
            Some(command) => format!(": run `{command}` to update it."),
            None => {
                let folder = self.shell_copy.parent().unwrap_or(&self.shell_copy);
                format!(
                    ", and this user cannot update it: its folder, {}, belongs to another user.",
                    folder.display()
                )
            }
        };
        format!(
            "Your editor now runs contextstream-mcp {}. The copy your shell runs, {}, is {}{fix}",
            self.editor_version,
            self.shell_copy.display(),
            self.shell_version
        )
    }
}

/// The one command that updates the copy in `dir`, for this user: plain
/// `update` in a folder this user can write; `update --sudo` in one of root's
/// (`--sudo` is in every release since 1.0.152, so an older copy takes it
/// too); none in another user's.
pub fn command_for(dir: &Path, dirs: &impl DirAccess) -> Option<String> {
    if dirs.writable(dir) {
        Some("contextstream-mcp update".to_string())
    } else if dirs.owned_by_root(dir) {
        Some("contextstream-mcp update --sudo".to_string())
    } else {
        None
    }
}

/// A copy of the binary on the PATH, as the update saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCopy {
    pub path: PathBuf,
    /// Its `--version` line.
    pub reports: Option<String>,
    pub len: u64,
    pub modified: u64,
}

impl ShellCopy {
    /// The copy `contextstream-mcp` runs on `path`, when it is not `editor_copy`.
    pub fn first_on(path: Option<&OsStr>, editor_copy: &Path) -> Option<Self> {
        let first = update_install::find_on_path(update_install::binary_name(), path)?;
        if is_the_editors_copy(&first, editor_copy) {
            return None;
        }
        let (len, modified) = size_and_time(&first)?;
        Some(Self {
            reports: update_install::query_version(&first),
            path: first,
            len,
            modified,
        })
    }
}

fn size_and_time(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((metadata.len(), modified))
}

/// After installing `installed` into the copy the editor runs: the notice
/// for the copy the shell runs, when that one reports an older release.
pub fn notice_for(installed: &str, shell: &ShellCopy, dirs: &impl DirAccess) -> Option<Notice> {
    let shell_version = shell.reports.as_deref().and_then(version_in)?;
    let older = update_install::release_number(&shell_version)?
        < update_install::release_number(installed)?;
    if !older {
        return None;
    }
    let dir = shell.path.parent().unwrap_or(&shell.path);
    Some(Notice {
        editor_version: installed.to_string(),
        shell_copy: shell.path.clone(),
        shell_version,
        command: command_for(dir, dirs),
        shell_copy_len: shell.len,
        shell_copy_modified: shell.modified,
    })
}

/// What the last update did ([`Paths::state`]). Written by the update only,
/// under its lock.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub checked_at: u64,
    pub finished_at: u64,
    /// `installed`, `up_to_date`, `skipped` or `failed`.
    pub result: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The notice of the last install, kept until a later install replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<Notice>,
    /// The release installed whose refresh of the editors has not finished:
    /// the process was stopped (the machine slept, the editor that started
    /// it closed), or the refresh failed. The next check refreshes them
    /// while the copy still reports it ([`refresh_still_due`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_pending: Option<String>,
}

/// Whether the editors are still to be refreshed for the copy that reports
/// `installed`: the last install of that release did not finish refreshing
/// them (`pending`, [`State::refresh_pending`]).
pub fn refresh_still_due(pending: Option<&str>, installed: &str) -> bool {
    pending.is_some_and(|pending| {
        update_install::release_number(pending).is_some()
            && update_install::release_number(pending) == update_install::release_number(installed)
    })
}

pub fn read_state(paths: &Paths) -> Option<State> {
    serde_json::from_str(&std::fs::read_to_string(paths.state()).ok()?).ok()
}

pub fn write_state(paths: &Paths, state: &State) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(state).map_err(std::io::Error::other)?;
    write_whole(&paths.state(), text.as_bytes())
}

/// A notice the person has not been told.
#[derive(Debug, Clone)]
pub struct PendingNotice {
    notice: Notice,
    told: PathBuf,
}

impl PendingNotice {
    pub fn line(&self) -> String {
        self.notice.line()
    }

    /// Once it is printed: not again for this release.
    pub fn mark_told(&self) {
        let _ = write_whole(&self.told, self.notice.editor_version.as_bytes());
    }
}

/// The notice the last update left, when the person has not been told it
/// and the copy the shell runs is still the one it describes. Local files
/// only, nothing is run: a session start pays for reading two small files.
pub fn pending_notice() -> Option<PendingNotice> {
    pending_notice_in(&Paths::current()?)
}

pub fn pending_notice_in(paths: &Paths) -> Option<PendingNotice> {
    let notice = read_state(paths)?.notice?;
    let told = std::fs::read_to_string(paths.told()).unwrap_or_default();
    if told.trim() == notice.editor_version {
        return None;
    }
    let pending = PendingNotice {
        told: paths.told(),
        notice,
    };
    // The shell's copy changed since (updated, or removed): there is nothing
    // to say about it any more.
    if size_and_time(&pending.notice.shell_copy)
        != Some((
            pending.notice.shell_copy_len,
            pending.notice.shell_copy_modified,
        ))
    {
        pending.mark_told();
        return None;
    }
    Some(pending)
}

/// Remove what an earlier replace of a running binary left beside the copy
/// in `dir` (on Windows the old file is renamed aside and cannot be removed
/// while it runs). Best effort.
pub fn remove_old_copies(dir: &Path) {
    let prefix = format!("{}.contextstream.old.", update_install::binary_name());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;
    const HOUR: u64 = 60 * 60;
    const NOW: u64 = 1_800_000_000;

    /// Folders as a test describes them: `writable` ones this user can
    /// write, `root` ones belong to root; every other folder belongs to
    /// another user, and none is looked at.
    #[derive(Default)]
    struct Described {
        writable: Vec<PathBuf>,
        root: Vec<PathBuf>,
    }

    impl DirAccess for Described {
        fn exists(&self, _dir: &Path) -> bool {
            true
        }
        fn writable(&self, dir: &Path) -> bool {
            self.writable.iter().any(|d| d == dir)
        }
        fn owned_by_root(&self, dir: &Path) -> bool {
            self.root.iter().any(|d| d == dir)
        }
    }

    fn facts() -> Facts {
        Facts {
            opted_out: false,
            transport: Transport::Hosted,
            local_servers: Vec::new(),
            hosted_entries: 1,
            editor_copy: PathBuf::from("/home/ada/.contextstream/bin/contextstream-mcp"),
            editor_copy_exists: true,
            editor_copy_reports: Some("contextstream-mcp 1.0.170".to_string()),
        }
    }

    fn writable_bin() -> Described {
        Described {
            writable: vec![PathBuf::from("/home/ada/.contextstream/bin")],
            ..Described::default()
        }
    }

    #[test]
    fn a_stamp_holds_for_its_period_and_a_clock_set_back_does_not_hold_it_longer() {
        let every = CHECK_EVERY;
        assert!(stale(None, NOW, every));
        assert!(!stale(Some(NOW), NOW, every));
        assert!(!stale(Some(NOW - DAY + 1), NOW, every));
        assert!(stale(Some(NOW - DAY), NOW, every));
        // A little in the future (another machine's clock, a write in flight).
        assert!(!stale(Some(NOW + HOUR), NOW, every));
        // Much further: the clock was set back.
        assert!(stale(Some(NOW + 2 * DAY), NOW, every));
    }

    #[test]
    fn a_hook_starts_an_update_once_a_day_and_not_again_within_the_hour() {
        // Never checked, never started.
        assert!(hook_should_start(None, None, NOW));
        // Checked today: not again, whatever the claim says.
        assert!(!hook_should_start(Some(NOW - HOUR), None, NOW));
        assert!(!hook_should_start(
            Some(NOW - DAY + 60),
            Some(NOW - 2 * DAY),
            NOW
        ));
        // Due, but a hook started one ten minutes ago that has not checked
        // yet (or could not start): not again until the hour is up.
        assert!(!hook_should_start(
            Some(NOW - 2 * DAY),
            Some(NOW - 600),
            NOW
        ));
        assert!(hook_should_start(
            Some(NOW - 2 * DAY),
            Some(NOW - HOUR),
            NOW
        ));
    }

    #[test]
    fn the_session_start_and_the_prompt_start_it() {
        for hook in ["session-start", "session-init", "user-prompt-submit"] {
            assert!(starts_an_update(hook), "{hook}");
        }
        for hook in [
            "pre-tool-use",
            "post-tool-use",
            "stop",
            "session-end",
            "mcp-headers",
        ] {
            assert!(!starts_an_update(hook), "{hook}");
        }
    }

    #[test]
    fn only_a_machine_on_the_hosted_connection_updates_its_editors_copy() {
        assert_eq!(on_the_hosted_connection(Transport::Hosted, &[], 0), Ok(()));
        assert_eq!(on_the_hosted_connection(Transport::Unknown, &[], 2), Ok(()));
        // A local server of ours updates itself: two updaters must not race.
        assert_eq!(
            on_the_hosted_connection(Transport::Hosted, &["Cursor".to_string()], 3),
            Err(Skip::LocalServer(vec!["Cursor".to_string()]))
        );
        assert!(matches!(
            on_the_hosted_connection(Transport::Local, &[], 1),
            Err(Skip::LocalServer(_))
        ));
        // Nothing says it uses the hosted connection.
        assert_eq!(
            on_the_hosted_connection(Transport::Unknown, &[], 0),
            Err(Skip::NotOnTheHostedConnection)
        );
    }

    #[test]
    fn before_the_check_the_copy_must_be_there_report_a_version_and_be_this_users() {
        assert_eq!(
            plan_before_check(&facts(), &writable_bin()),
            Ok("1.0.170".to_string())
        );
        let mut opted_out = facts();
        opted_out.opted_out = true;
        assert_eq!(
            plan_before_check(&opted_out, &writable_bin()),
            Err(Skip::OptedOut)
        );
        let mut missing = facts();
        missing.editor_copy_exists = false;
        assert_eq!(
            plan_before_check(&missing, &writable_bin()),
            Err(Skip::NoEditorCopy)
        );
        let mut mute = facts();
        mute.editor_copy_reports = None;
        assert_eq!(
            plan_before_check(&mute, &writable_bin()),
            Err(Skip::EditorCopyReportsNoVersion)
        );
        // Never sudo, so never a folder this user cannot write.
        assert_eq!(
            plan_before_check(&facts(), &Described::default()),
            Err(Skip::FolderNotWritable(PathBuf::from(
                "/home/ada/.contextstream/bin"
            )))
        );
        let mut local = facts();
        local.local_servers = vec!["Claude Code".to_string()];
        assert!(matches!(
            plan_before_check(&local, &writable_bin()),
            Err(Skip::LocalServer(_))
        ));
    }

    #[test]
    fn only_a_newer_release_is_installed_never_an_older_one_nor_the_same() {
        assert_eq!(plan_with_latest("1.0.170", "1.0.178"), Ok(()));
        assert_eq!(plan_with_latest("1.0.178", "1.1.0"), Ok(()));
        for latest in ["1.0.178", "1.0.177", "0.9.999", "not a version"] {
            assert_eq!(
                plan_with_latest("1.0.178", latest),
                Err(Skip::UpToDate {
                    installed: "1.0.178".to_string(),
                    latest: latest.to_string()
                }),
                "{latest}"
            );
        }
        assert_eq!(
            Skip::UpToDate {
                installed: "1.0.178".to_string(),
                latest: "1.0.178".to_string()
            }
            .result(),
            "up_to_date"
        );
    }

    #[test]
    fn a_version_line_names_its_release() {
        assert_eq!(
            version_in("contextstream-mcp 1.0.177").as_deref(),
            Some("1.0.177")
        );
        assert_eq!(
            version_in("contextstream-mcp v1.0.9").as_deref(),
            Some("1.0.9")
        );
        assert_eq!(version_in("contextstream-mcp"), None);
    }

    fn shell_copy(path: &str, reports: &str) -> ShellCopy {
        ShellCopy {
            path: PathBuf::from(path),
            reports: Some(reports.to_string()),
            len: 47_973_712,
            modified: NOW - 30 * DAY,
        }
    }

    #[test]
    fn the_notice_names_the_shells_older_copy_and_the_one_command_that_updates_it() {
        let root_folder = Described {
            root: vec![PathBuf::from("/usr/local/bin")],
            ..Described::default()
        };
        let notice = notice_for(
            "1.0.178",
            &shell_copy(
                "/usr/local/bin/contextstream-mcp",
                "contextstream-mcp 1.0.169",
            ),
            &root_folder,
        )
        .expect("an older copy");
        assert_eq!(
            notice.line(),
            "Your editor now runs contextstream-mcp 1.0.178. The copy your shell runs, \
             /usr/local/bin/contextstream-mcp, is 1.0.169: run `contextstream-mcp update --sudo` \
             to update it."
        );

        // A copy in a folder of this user's: plain `update`.
        let own = Described {
            writable: vec![PathBuf::from("/home/ada/.local/bin")],
            ..Described::default()
        };
        let notice = notice_for(
            "1.0.178",
            &shell_copy(
                "/home/ada/.local/bin/contextstream-mcp",
                "contextstream-mcp 1.0.170",
            ),
            &own,
        )
        .expect("an older copy");
        assert!(
            notice
                .line()
                .ends_with("is 1.0.170: run `contextstream-mcp update` to update it."),
            "{}",
            notice.line()
        );

        // Another user's: no command this user could run.
        let notice = notice_for(
            "1.0.178",
            &shell_copy("/opt/tools/contextstream-mcp", "contextstream-mcp 1.0.170"),
            &Described::default(),
        )
        .expect("an older copy");
        assert!(notice.command.is_none());
        assert!(
            notice.line().ends_with(
                "and this user cannot update it: its folder, /opt/tools, belongs to another user."
            ),
            "{}",
            notice.line()
        );

        // The same release, a newer one, or one that reports none: nothing.
        for reports in [
            "contextstream-mcp 1.0.178",
            "contextstream-mcp 1.0.180",
            "contextstream-mcp",
        ] {
            assert_eq!(
                notice_for(
                    "1.0.178",
                    &shell_copy("/usr/local/bin/contextstream-mcp", reports),
                    &root_folder
                ),
                None,
                "{reports}"
            );
        }
    }

    #[test]
    fn a_notice_is_told_once_and_not_once_the_shells_copy_changed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(temp.path());
        let shell = temp.path().join("bin").join("contextstream-mcp");
        std::fs::create_dir_all(shell.parent().unwrap()).unwrap();
        std::fs::write(&shell, "#!/bin/sh\necho 'contextstream-mcp 1.0.169'\n").unwrap();
        let (len, modified) = size_and_time(&shell).expect("metadata");
        let notice = Notice {
            editor_version: "1.0.178".to_string(),
            shell_copy: shell.clone(),
            shell_version: "1.0.169".to_string(),
            command: Some("contextstream-mcp update".to_string()),
            shell_copy_len: len,
            shell_copy_modified: modified,
        };
        let state = State {
            result: "installed".to_string(),
            notice: Some(notice.clone()),
            ..State::default()
        };
        write_state(&paths, &state).expect("state");
        assert_eq!(read_state(&paths), Some(state.clone()));

        let pending = pending_notice_in(&paths).expect("not told yet");
        assert_eq!(pending.line(), notice.line());
        pending.mark_told();
        assert!(pending_notice_in(&paths).is_none(), "told twice");

        // The next release's notice is told again, once.
        let mut next = state.clone();
        next.notice = Some(Notice {
            editor_version: "1.0.179".to_string(),
            ..notice.clone()
        });
        write_state(&paths, &next).expect("state");
        assert!(pending_notice_in(&paths).is_some());

        // The person updated the shell's copy since: nothing to say.
        std::fs::write(
            &shell,
            "#!/bin/sh\necho 'contextstream-mcp 1.0.179 (rebuilt)'\n",
        )
        .unwrap();
        assert!(pending_notice_in(&paths).is_none());
        assert!(pending_notice_in(&paths).is_none());
    }

    #[test]
    fn a_refresh_left_pending_is_due_while_the_copy_reports_that_release() {
        assert!(refresh_still_due(Some("1.0.178"), "1.0.178"));
        assert!(refresh_still_due(Some("v1.0.178"), "1.0.178"));
        // A later install replaced it: its own refresh is what counts.
        assert!(!refresh_still_due(Some("1.0.178"), "1.0.179"));
        assert!(!refresh_still_due(None, "1.0.178"));
        assert!(!refresh_still_due(Some("not a release"), "not a release"));
        // Kept in the state across runs until done.
        let state = State {
            refresh_pending: Some("1.0.178".to_string()),
            ..State::default()
        };
        let text = serde_json::to_string(&state).unwrap();
        assert_eq!(serde_json::from_str::<State>(&text).unwrap(), state);
        assert!(!serde_json::to_string(&State::default())
            .unwrap()
            .contains("refresh_pending"));
    }

    // A concurrent process launch can keep a copy of the open file until
    // exec. Reproduce that overlap without racing a real child process.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_update_releases_its_lock_while_a_duplicate_file_is_open() {
        let temp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(temp.path());
        let first = try_lock(&paths).unwrap().expect("free");
        let inherited = first.file.try_clone().unwrap();
        assert!(try_lock(&paths).unwrap().is_none());
        drop(first);
        let second = try_lock(&paths)
            .unwrap()
            .expect("released by the first update");
        drop(inherited);
        assert!(try_lock(&paths).unwrap().is_none());
        drop(second);
        assert!(try_lock(&paths).unwrap().is_some());
    }

    #[test]
    fn one_update_holds_the_lock_at_a_time() {
        let temp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(temp.path());
        let first = try_lock(&paths).expect("lock file").expect("free");
        assert!(try_lock(&paths).expect("lock file").is_none());
        assert!(lock_waiting(&paths, Duration::from_millis(300)).is_none());
        drop(first);
        assert!(try_lock(&paths).expect("lock file").is_some());
    }

    #[test]
    fn a_stamp_is_written_whole_and_read_back() {
        let temp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(temp.path());
        assert_eq!(read_stamp(&paths.checked()), None);
        write_stamp(&paths.checked(), NOW).expect("stamp");
        assert_eq!(read_stamp(&paths.checked()), Some(NOW));
        std::fs::write(paths.claimed(), "garbage").unwrap();
        assert_eq!(read_stamp(&paths.claimed()), None);
    }

    #[test]
    fn the_editors_copy_is_known_by_its_file_even_replaced_while_it_runs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let managed = temp.path().join("bin").join("contextstream-mcp");
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(&managed, "binary").unwrap();
        assert!(is_the_editors_copy(&managed, &managed));
        let deleted = PathBuf::from(format!("{} (deleted)", managed.display()));
        assert!(is_the_editors_copy(&deleted, &managed));
        assert!(!is_the_editors_copy(
            &temp.path().join("other").join("contextstream-mcp"),
            &managed
        ));
    }

    #[test]
    fn what_an_earlier_replace_left_beside_the_copy_is_removed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let binary = update_install::binary_name();
        let kept = [binary.to_string(), "notes.txt".to_string()];
        let left = format!("{binary}.contextstream.old.4242.0");
        for name in kept.iter().chain([&left]) {
            std::fs::write(temp.path().join(name), "x").unwrap();
        }
        remove_old_copies(temp.path());
        let mut names: Vec<String> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let mut expected = kept.to_vec();
        expected.sort();
        assert_eq!(names, expected);
    }
}

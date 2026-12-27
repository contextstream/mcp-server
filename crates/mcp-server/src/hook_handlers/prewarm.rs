//! Predictive remote workspace pre-warming (`:prepare`) from editor hooks.
//!
//! Editor hooks run as one-shot processes whose Tokio runtime exits as soon as
//! the hook returns. `maybe_spawn` checks local gates in <1ms and launches a
//! detached `contextstream-mcp hook hosted-prepare` process group so the hook
//! never blocks on network or snapshot work.
//!
//! Three hooks start it: the session start, an edit to a dependency manifest,
//! and a person's message ([`on_prompt`]). The message's trigger is for a
//! person who comes back to an open session after a break: the machine
//! paused while they were away (after 15 minutes without a call), and the
//! agent's first remote command would wait for it to resume (4.5 s
//! measured). It wakes a checkout's machine only when the hosted runner ran
//! one of the checkout's commands this week ([`HOSTED_RUN_WINDOW`]), nothing
//! used the machine in the last [`PROMPT_WAKE_AFTER`], and a hosted run came
//! after the last wake it started: at most one wake per hosted run.
//!
//! The message's trigger never makes the prompt hook's answer later. Its
//! local reads run on a thread the hook never waits for
//! ([`beside_the_answer`]): they start with the hook's own context request
//! and can run past its answer. When they have not finished by the time the
//! hook ends, that message wakes nothing. A read the kernel holds (some
//! FUSE mounts) can keep the hook's process, though not its answer, until
//! it returns.
//!
//! That thread must not panic: a release build aborts on a panic
//! (`panic = "abort"`), which would end the hook with no answer. So this
//! file denies the lints below outside its tests.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::arithmetic_side_effects
)]

use anyhow::Result;
use mcp_client::{check_routing, command_hints, ContextStreamClient};
use mcp_session::SessionManager;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use super::common;

pub(crate) const PREPARE_HOOK: &str = "hosted-prepare";

/// A prompt wakes the checkout's machine when nothing is known to have used
/// it for this long: 10 minutes.
///
/// - Below the 15 minutes after which the machine pauses, with 5 to spare: a
///   prompt that comes when the last use is under 10 minutes old does
///   nothing, and the agent's first remote command, which usually follows
///   its prompt within a minute or two, still finds the machine awake.
/// - Not below the 10 minutes a successful `:prepare` keeps its checkout
///   from being prepared again (`PREWARM_DEDUP_TTL` in mcp-tools): a worker
///   this trigger starts is never turned away by the last successful one,
///   since that one marked the checkout used when it ended.
///
/// A message that comes 10 to 15 minutes after the last use sends a
/// `:prepare` the machine did not need yet; it is free, and keeps the
/// machine awake for the agent's next command.
pub(crate) const PROMPT_WAKE_AFTER: Duration = Duration::from_secs(600);

/// A message wakes a checkout's machine only if the hosted runner ran one of
/// the checkout's commands this recently: a week, as long as the check
/// timings count as evidence of where a command runs. A checkout whose
/// checks stopped going to the hosted runner, or never went, is left alone.
/// Stamps older than this are cleared.
pub(crate) const HOSTED_RUN_WINDOW: Duration = check_routing::EVIDENCE_MAX_AGE;

pub(crate) fn can_prewarm_locally(cwd: &str) -> bool {
    if cwd.trim().is_empty() {
        return false;
    }
    if command_hints::switched_off(std::env::var(command_hints::ENV_SWITCH).ok().as_deref()) {
        return false;
    }
    let config = common::load_config(cwd);
    if !config.is_configured() {
        return false;
    }
    let identity = command_hints::local_identity(&config.api_key);
    if let Some(cache) = command_hints::read(&identity, &config.api_url) {
        if cache.is_fresh(mcp_client::hosted_tools::KNOWN_TTL)
            && cache.tool_named("check").is_none()
        {
            return false;
        }
    }
    true
}

/// Spawn a detached background `:prepare` worker for `cwd` without blocking the hook.
pub(crate) fn maybe_spawn(cwd: &str) {
    if cfg!(test) || !can_prewarm_locally(cwd) {
        return;
    }
    spawn_worker(cwd);
}

/// Whether the session-start hook is switched off
/// (`CONTEXTSTREAM_SESSION_INIT_ENABLED=false`, read as that hook reads it):
/// its `:prepare` trigger is then off, and so is the prompt's.
fn session_init_switched_off() -> bool {
    std::env::var("CONTEXTSTREAM_SESSION_INIT_ENABLED")
        .map(|v| v == "false")
        .unwrap_or(false)
}

/// The prompt hook's trigger, for a person's message: wake the machine of
/// the checkout at `cwd` in the background ([`wake_on_prompt`] says when).
///
/// It returns at once: the local reads (two stamps, the check timings, the
/// settings) run on a thread of their own that the hook never waits for
/// ([`beside_the_answer`]). The hook calls it just before its context
/// request, so the reads, well under a millisecond on a disk that answers,
/// start with that request (20 to 50 ms) and can run past the answer. Nothing is started, and nothing
/// is written, when the session-start trigger's switches say no
/// (`CONTEXTSTREAM_SESSION_INIT_ENABLED=false`, `CONTEXTSTREAM_HOSTED_TOOLS`
/// or `CONTEXTSTREAM_REMOTE_CHECKS` off), outside a Git checkout, without
/// credentials, or when the cached catalog has no `check`.
pub(crate) fn on_prompt(cwd: String) {
    beside_the_answer(move || {
        wake_on_prompt(&cwd, SystemTime::now(), spawn_worker);
    });
}

/// Start `gate` on a thread of its own and return at once. Nothing waits
/// for that thread: the hook answers when its own work is done, and the
/// thread ends on its own or with the process. A `gate` still running when
/// the hook ends stops there and starts no worker. One exception in timing,
/// not in the answer: a read or write the kernel holds and will not interrupt (a
/// FUSE daemon that answers late, say) keeps the process from exiting until
/// it returns, after the answer has been printed. A thread that
/// cannot be started runs no `gate`.
fn beside_the_answer(gate: impl FnOnce() + Send + 'static) {
    // No `catch_unwind` around `gate`: a release build aborts on a panic, so
    // there would be nothing to catch. Its path is kept free of panics.
    let _ = std::thread::Builder::new()
        .name("contextstream-prewarm".to_string())
        .spawn(gate);
}

/// [`on_prompt`]'s decision for the checkout at `cwd` at `now`: whether it
/// started a worker (`spawn`). It wakes the machine when
///
/// 1. the hosted runner ran one of the checkout's commands in the last
///    [`HOSTED_RUN_WINDOW`] (the check timings),
/// 2. nothing used the machine in the last [`PROMPT_WAKE_AFTER`]: no hosted
///    run ended, no `:prepare` succeeded, and
/// 3. a hosted run ended after the last wake a message started.
///
/// So a chat with no remote command in it wakes the machine once, however
/// long it runs, and in all at most once per hosted run. The stamps go
/// first: a message in a checkout used lately costs a few `stat`s.
///
/// Three things it leaves as they are:
///
/// - The wake is stamped before the worker starts. When the worker then
///   fails to start, or the hook ends between the stamp and the start
///   ([`beside_the_answer`]), the stamp stands and no `:prepare` was sent:
///   no later message wakes the machine until the next hosted run, and the
///   agent's first remote command waits for the machine to resume, as it
///   did before this trigger. The other order could start a worker with
///   every message while a stamp cannot be written.
/// - Two messages at the same moment (two sessions in one checkout) can
///   both read the stamps before either writes one, and both start a
///   worker. `:prepare` itself keeps one call per checkout in flight
///   (`fire_and_forget_prepare`'s claim), so the second worker sends no
///   `:prepare`.
/// - A wake stamped more than [`PROMPT_WAKE_AFTER`] ahead of `now` is
///   forgotten, so after the clock is set back by more than that, a hosted
///   run from before the change can be followed by one more wake. Kept, such a stamp would hold off every wake
///   until the clock caught up with it, a year for a clock a year ahead.
fn wake_on_prompt(cwd: &str, now: SystemTime, spawn: impl FnOnce(&str)) -> bool {
    if session_init_switched_off() || command_hints::off_in_env() {
        return false;
    }
    let (Some(checkout), Some(dir)) = (git_checkout(cwd), prewarm_dir()) else {
        return false;
    };
    let stamps = Stamps::of(&dir, &checkout);
    let (Ok(used), Ok(woke)) = (stamp_time(&stamps.used), stamp_time(&stamps.woke)) else {
        return false;
    };
    if within(used, now, PROMPT_WAKE_AFTER) {
        return false;
    }
    // A wake stamped further ahead than the window was stamped by a clock
    // that was ahead: it is no wake this clock knows of.
    let woke = woke.filter(|at| *at <= now || within(Some(*at), now, PROMPT_WAKE_AFTER));
    let not_after = now.checked_add(PROMPT_WAKE_AFTER).unwrap_or(now);
    let Some(hosted) = check_routing::store_path()
        .map(|path| check_routing::Store::read(&path))
        .and_then(|store| store.last_hosted_run(&checkout, not_after))
    else {
        return false;
    };
    if !within(Some(hosted), now, HOSTED_RUN_WINDOW)
        || within(Some(hosted), now, PROMPT_WAKE_AFTER)
        || woke.is_some_and(|woke| woke >= hosted)
    {
        return false;
    }
    if !can_prewarm_locally(cwd) {
        return false;
    }
    // Marked before the worker starts, or no worker: the messages that
    // follow leave the machine be until a hosted run, also when the worker
    // below does not start or the hook ends first (this run's wake is then
    // lost, not repeated).
    if !mark_at(&stamps.woke, now) {
        return false;
    }
    // The worker first: a clear that a slow disk drags out past the hook
    // never keeps the wake just recorded from being sent.
    spawn(cwd);
    clear_old_stamps(&dir, now);
    true
}

/// The checkout `cwd` is in, as the check timings name it; `None` outside a
/// Git checkout, where `:prepare` has nothing to send.
fn git_checkout(cwd: &str) -> Option<String> {
    if cwd.trim().is_empty() {
        return None;
    }
    let checkout = check_routing::checkout_key(Path::new(cwd));
    Path::new(&checkout)
        .join(".git")
        .exists()
        .then_some(checkout)
}

fn prewarm_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".contextstream").join("prewarm"))
}

/// What the trigger keeps for one checkout, beside `:prepare`'s own dedup
/// stamps: two times, each as a file's modification time.
struct Stamps {
    /// The last wake a message started.
    woke: PathBuf,
    /// The last `:prepare` that succeeded, from any hook.
    used: PathBuf,
}

impl Stamps {
    fn of(dir: &Path, checkout: &str) -> Self {
        let digest = hex::encode(Sha256::digest(checkout.as_bytes()));
        let name = format!("checkout-{}", digest.get(..32).unwrap_or(&digest));
        Self {
            woke: dir.join(format!("{name}.woke")),
            used: dir.join(format!("{name}.used")),
        }
    }
}

/// A stamp's time, `None` without one; `Err` when the path holds anything
/// but a plain file, which is never read or written through.
fn stamp_time(path: &Path) -> Result<Option<SystemTime>, ()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(meta.modified().ok()),
        Ok(_) => Err(()),
        Err(_) => Ok(None),
    }
}

/// Whether `at` is within `window` of `now`, either side (a clock set back
/// counts as recent until it is more than `window` ahead).
fn within(at: Option<SystemTime>, now: SystemTime, window: Duration) -> bool {
    at.is_some_and(|at| match now.duration_since(at) {
        Ok(age) => age < window,
        Err(ahead) => ahead.duration() < window,
    })
}

/// How far a stamp's time read back may be from the time set: the coarsest
/// file system clock in use (FAT keeps 2 s).
const STAMP_PRECISION: Duration = Duration::from_secs(2);

/// Set `stamp`'s time to `at`: whether it did, as read back. The stamp is
/// this user's alone (0600), in a folder only they can open (0700).
fn mark_at(stamp: &Path, at: SystemTime) -> bool {
    mark_at_with(stamp, at, |file, at| file.set_modified(at))
}

/// [`mark_at`], given what sets the open file's time.
fn mark_at_with(
    stamp: &Path,
    at: SystemTime,
    set_time: impl FnOnce(&std::fs::File, SystemTime) -> std::io::Result<()>,
) -> bool {
    let Some(dir) = stamp.parent() else {
        return false;
    };
    if !private_dir(dir) || stamp_time(stamp).is_err() {
        return false;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    // A file system can take the new time without an error and keep the
    // old one; an old wake would then hold the gate open for good.
    options.open(stamp).is_ok_and(|file| {
        set_time(&file, at).is_ok()
            && file
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|kept| within(Some(kept), at, STAMP_PRECISION))
    })
}

/// `dir`, made if missing, as a folder only this user can open (0700 on
/// Unix): whether it is one. A link there is never followed.
fn private_dir(dir: &Path) -> bool {
    if let Some(parent) = dir.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(dir) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return false;
        }
    }
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0
            && std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_err()
        {
            return false;
        }
    }
    true
}

/// Clear the stamps in `dir` older than [`HOSTED_RUN_WINDOW`]: this
/// trigger's, which no longer decide anything, and `:prepare`'s dedup
/// stamps, which live for minutes. Nothing else there is touched.
fn clear_old_stamps(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        let stamp = path
            .extension()
            .is_some_and(|ext| ext == "woke" || ext == "used" || ext == "stamp");
        let old = std::fs::symlink_metadata(&path).is_ok_and(|meta| {
            meta.is_file()
                && meta
                    .modified()
                    .is_ok_and(|at| at < now && !within(Some(at), now, HOSTED_RUN_WINDOW))
        });
        if stamp && old {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// After a `:prepare` that succeeded, from any hook: the checkout's machine
/// was used now.
fn mark_checkout_awake(cwd: &str) {
    if let (Some(checkout), Some(dir)) = (git_checkout(cwd), prewarm_dir()) {
        mark_at(&Stamps::of(&dir, &checkout).used, SystemTime::now());
    }
}

/// Launch the detached worker; never in a test build.
fn spawn_worker(cwd: &str) {
    if cfg!(test) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = worker_command(&exe, cwd).spawn();
}

/// The detached worker for the folder `cwd`, which it is given when it
/// starts, as its one argument: nothing is written to it afterwards, so a
/// worker always prepares the folder it was started for, whenever the
/// process that started it ends.
fn worker_command(exe: &Path, cwd: &str) -> Command {
    let mut command = Command::new(exe);
    command
        .args(["hook", PREPARE_HOOK, cwd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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
    command
}

/// The folder a worker was started for: its one argument
/// ([`worker_command`]). Without one, or with an empty one, there is none,
/// and the worker prepares nothing: never the folder it happens to run in.
pub(super) fn worker_folder(args: &[String]) -> Option<&str> {
    match args {
        [folder] if !folder.trim().is_empty() => Some(folder.as_str()),
        _ => None,
    }
}

/// Detached worker entrypoint for `contextstream-mcp hook hosted-prepare <folder>`.
pub(crate) async fn run_background_prepare() -> Result<()> {
    let args = super::git_common::hook_args();
    let Some(cwd) = worker_folder(&args).map(String::from) else {
        return Ok(());
    };
    let config = common::load_config(&cwd);
    if !config.is_configured() {
        return Ok(());
    }
    let client_config = mcp_types::Config {
        api_url: config.api_url,
        api_key: Some(config.api_key),
        default_workspace_id: config
            .workspace_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        default_project_id: config
            .project_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        ..Default::default()
    };
    let client = ContextStreamClient::new(client_config.clone());
    let session = SessionManager::new(client.clone(), client_config);
    if mcp_tools::domains::hosted_tools::fire_and_forget_prepare(&client, &session, Path::new(&cwd))
        .await
    {
        // Whichever hook started it: a prompt in the next 10 minutes leaves
        // the machine be.
        mark_checkout_awake(&cwd);
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const KEY: &str = "cs_test_prewarm_key";
    const API: &str = "https://api.example.invalid";
    const MIN: Duration = Duration::from_secs(60);
    const DAY: Duration = Duration::from_secs(24 * 3600);

    /// The environment the prompt trigger reads, in a HOME of its own with
    /// credentials and no catalog cached; put back when dropped.
    struct PromptEnv {
        home: tempfile::TempDir,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl PromptEnv {
        const VARS: [&'static str; 6] = [
            "HOME",
            "CONTEXTSTREAM_API_KEY",
            "CONTEXTSTREAM_API_URL",
            "CONTEXTSTREAM_SESSION_INIT_ENABLED",
            command_hints::ENV_SWITCH,
            command_hints::ENV_SWITCH_ALSO,
        ];

        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let saved = Self::VARS
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect();
            std::env::set_var("HOME", home.path());
            std::env::set_var("CONTEXTSTREAM_API_KEY", KEY);
            std::env::set_var("CONTEXTSTREAM_API_URL", API);
            std::env::remove_var("CONTEXTSTREAM_SESSION_INIT_ENABLED");
            std::env::remove_var(command_hints::ENV_SWITCH);
            std::env::remove_var(command_hints::ENV_SWITCH_ALSO);
            Self { home, saved }
        }

        /// A Git checkout (a `.git` folder is all the trigger looks for).
        fn checkout(&self, name: &str) -> String {
            let root = self.home.path().join("work").join(name);
            std::fs::create_dir_all(root.join(".git")).unwrap();
            std::fs::create_dir_all(root.join("crates/api")).unwrap();
            root.to_str().unwrap().to_string()
        }

        fn prewarm_dir(&self) -> PathBuf {
            self.home.path().join(".contextstream/prewarm")
        }

        /// What the trigger keeps under `~/.contextstream/prewarm/`.
        fn stamps(&self) -> Vec<PathBuf> {
            let mut stamps: Vec<PathBuf> = std::fs::read_dir(self.prewarm_dir())
                .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
                .unwrap_or_default();
            stamps.sort();
            stamps
        }

        fn only_stamp(&self) -> PathBuf {
            let stamps = self.stamps();
            assert_eq!(stamps.len(), 1, "{stamps:?}");
            stamps[0].clone()
        }
    }

    impl Drop for PromptEnv {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// One person's prompt at `now`: the folders it started a worker for.
    fn prompt_at(cwd: &str, now: SystemTime) -> Vec<String> {
        let mut spawned = Vec::new();
        let started = wake_on_prompt(cwd, now, |cwd| spawned.push(cwd.to_string()));
        assert_eq!(started, !spawned.is_empty());
        spawned
    }

    /// The hosted runner ran a check of `cwd`'s checkout, ending at `at`.
    fn hosted_run(cwd: &str, at: SystemTime) {
        check_routing::remember_at(
            &check_routing::store_path().unwrap(),
            Path::new(cwd),
            "cargo test",
            check_routing::Outcome::RanHosted(Duration::from_secs(30)),
            at,
        );
    }

    fn set_time(path: &Path, at: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn unix_secs(at: SystemTime) -> u64 {
        at.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
    }

    fn catalog(tools: Vec<command_hints::CachedTool>) {
        let identity = command_hints::local_identity(KEY);
        command_hints::write(&command_hints::Cache::new(&identity, API, tools)).unwrap();
    }

    fn check_tool() -> command_hints::CachedTool {
        command_hints::CachedTool {
            name: "check".into(),
            transport: "stream".into(),
            attachments: vec!["checkout_snapshot".into()],
            hints: command_hints::Hints {
                argument: "command".into(),
                cwd_argument: Some("cwd".into()),
                never: Vec::new(),
                patterns: vec!["^cargo check$".into()],
            },
        }
    }

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// A chat with no remote command in it costs one wake, whatever its
    /// length; the next needs a hosted run after that one.
    #[test]
    fn a_person_back_after_a_break_wakes_the_machine_once_per_hosted_run() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let subfolder = format!("{repo}/crates/api");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);

        // An hour after the last hosted run: the machine has paused. Wake it.
        assert_eq!(prompt_at(&repo, t0), vec![repo.clone()]);
        assert!(prompt_at(&subfolder, t0 + MIN).is_empty());
        // The chat goes on with no remote command: no prompt wakes it again,
        // after 11 minutes or after a day.
        assert!(prompt_at(&repo, t0 + 11 * MIN).is_empty());
        assert!(prompt_at(&subfolder, t0 + 40 * MIN).is_empty());
        assert!(prompt_at(&repo, t0 + DAY).is_empty());

        // The agent ran a check remotely: while it is in use, nothing; after
        // the next break, one wake again.
        hosted_run(&repo, t0 + DAY);
        assert!(prompt_at(&repo, t0 + DAY + 5 * MIN).is_empty());
        assert_eq!(
            prompt_at(&subfolder, t0 + DAY + PROMPT_WAKE_AFTER),
            vec![subfolder.clone()]
        );
        assert!(prompt_at(&repo, t0 + DAY + 30 * MIN).is_empty());

        // Another checkout keeps its own count.
        let other = env.checkout("other");
        hosted_run(&other, t0 - 20 * MIN);
        assert_eq!(prompt_at(&other, t0), vec![other.clone()]);
    }

    /// A checkout that has not used MachineStream lately is never woken from
    /// a prompt.
    #[test]
    fn only_a_checkout_the_hosted_runner_ran_for_this_week_is_woken() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();

        assert!(prompt_at(&repo, t0).is_empty(), "never ran remotely");
        hosted_run(&repo, t0 - 8 * DAY);
        assert!(
            prompt_at(&repo, t0).is_empty(),
            "last ran remotely 8 days ago"
        );
        // A check that ran here is no use of the hosted runner.
        check_routing::remember_at(
            &check_routing::store_path().unwrap(),
            Path::new(&repo),
            "cargo check",
            check_routing::Outcome::RanHere(Duration::from_secs(4)),
            t0 - 30 * MIN,
        );
        assert!(prompt_at(&repo, t0).is_empty(), "ran here only");
        assert!(
            env.stamps().is_empty(),
            "nothing written: {:?}",
            env.stamps()
        );

        hosted_run(&repo, t0 - 6 * DAY);
        assert_eq!(prompt_at(&repo, t0), vec![repo.clone()]);
    }

    /// A time out of `SystemTime`'s range in check-times.json is read without
    /// a panic on the trigger's thread (a release build aborts on a panic,
    /// which would end the prompt hook with no answer, on every prompt), and
    /// hides no good time beside it.
    #[test]
    fn a_damaged_check_times_store_is_read_without_a_panic() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let other = env.checkout("other");
        let t0 = SystemTime::now();
        let key = |cwd: &str| check_routing::checkout_key(Path::new(cwd));
        let far_ahead = unix_secs(t0) + 100 * 365 * 24 * 3600;
        let store = serde_json::json!({
            "version": 1,
            "checkouts": {
                key(&repo): {
                    "cargo test": {"there_ms": 1000, "there_at": u64::MAX},
                    "cargo doc": {"there_ms": 1000, "there_at": far_ahead},
                },
                key(&other): {
                    "cargo test": {"there_ms": 1000, "there_at": u64::MAX},
                    "cargo doc": {"there_ms": 1000, "there_at": far_ahead},
                    "cargo clippy": {"there_ms": 1000, "there_at": unix_secs(t0 - 60 * MIN)},
                },
            }
        });
        let path = check_routing::store_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, store.to_string()).unwrap();

        // No time it can read: no hosted run, so no wake, and no panic.
        assert!(prompt_at(&repo, t0).is_empty());
        // The damaged entries hide no good one.
        assert_eq!(prompt_at(&other, t0), vec![other.clone()]);
    }

    /// Every switch the session-start trigger reads turns the prompt's
    /// trigger off too, under both names of the hosted-tools switch.
    #[test]
    fn a_prompt_starts_nothing_and_writes_nothing_when_the_switches_say_no() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);

        std::env::set_var("CONTEXTSTREAM_SESSION_INIT_ENABLED", "false");
        assert!(prompt_at(&repo, t0).is_empty(), "session init off");
        std::env::remove_var("CONTEXTSTREAM_SESSION_INIT_ENABLED");
        std::env::set_var(command_hints::ENV_SWITCH, "off");
        assert!(prompt_at(&repo, t0).is_empty(), "hosted tools off");
        std::env::remove_var(command_hints::ENV_SWITCH);
        std::env::set_var(command_hints::ENV_SWITCH_ALSO, "off");
        assert!(prompt_at(&repo, t0).is_empty(), "remote checks off");
        std::env::remove_var(command_hints::ENV_SWITCH_ALSO);
        // A fresh catalog without `check`: remote checks are off for the account.
        catalog(vec![]);
        assert!(prompt_at(&repo, t0).is_empty(), "no check in the catalog");
        assert!(
            env.stamps().is_empty(),
            "nothing written: {:?}",
            env.stamps()
        );

        // With every switch on again, the next prompt wakes it.
        catalog(vec![check_tool()]);
        assert_eq!(prompt_at(&repo, t0), vec![repo.clone()]);
    }

    /// Without credentials nothing is written, also right after a hosted
    /// run.
    #[test]
    fn a_prompt_without_credentials_writes_nothing() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        std::env::remove_var("CONTEXTSTREAM_API_KEY");
        hosted_run(&repo, t0 - 60 * MIN);
        assert!(prompt_at(&repo, t0).is_empty(), "after a break");
        hosted_run(&repo, t0 - 3 * MIN);
        assert!(prompt_at(&repo, t0).is_empty(), "in use");
        assert!(
            env.stamps().is_empty(),
            "nothing written: {:?}",
            env.stamps()
        );

        std::env::set_var("CONTEXTSTREAM_API_KEY", KEY);
        assert_eq!(prompt_at(&repo, t0 + 15 * MIN), vec![repo.clone()]);
    }

    /// A stamp that cannot be written would let every prompt start a worker (whose own in-flight claim fails open the same
    /// way). No stamp, no worker.
    #[test]
    fn a_prompt_whose_stamp_cannot_be_written_starts_no_worker() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);

        // A file where the stamps' folder goes.
        std::fs::write(env.prewarm_dir(), "").unwrap();
        assert!(prompt_at(&repo, t0).is_empty());
        assert!(prompt_at(&repo, t0 + 20 * MIN).is_empty());
        std::fs::remove_file(env.prewarm_dir()).unwrap();

        // The folder is a link to another: never written through.
        #[cfg(unix)]
        {
            let elsewhere = env.home.path().join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, env.prewarm_dir()).unwrap();
            assert!(prompt_at(&repo, t0).is_empty());
            assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
            std::fs::remove_file(env.prewarm_dir()).unwrap();
        }

        assert_eq!(prompt_at(&repo, t0), vec![repo.clone()]);
    }

    /// The stamps are this user's alone, and those older than the week a
    /// hosted run counts for are cleared when a stamp is written.
    #[test]
    fn stamps_are_private_and_week_old_ones_are_cleared() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);
        let dir = env.prewarm_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let old = ["checkout-0a.woke", "checkout-0b.used", "0c.stamp"];
        let kept = ["0d.stamp", "notes.txt"];
        for name in old.iter().chain(kept.iter()) {
            std::fs::write(dir.join(name), "").unwrap();
        }
        for name in old.iter().chain(["notes.txt"].iter()) {
            set_time(&dir.join(name), t0 - 8 * DAY);
        }

        assert_eq!(prompt_at(&repo, t0), vec![repo.clone()]);
        let names: Vec<String> = env
            .stamps()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        for name in old {
            assert!(!names.contains(&name.to_string()), "{name} kept: {names:?}");
        }
        for name in kept {
            assert!(
                names.contains(&name.to_string()),
                "{name} cleared: {names:?}"
            );
        }
        let written: Vec<&String> = names
            .iter()
            .filter(|name| !kept.contains(&name.as_str()))
            .collect();
        assert_eq!(written.len(), 1, "{names:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700, "the folder");
            assert_eq!(mode(&dir.join(written[0])), 0o600, "the stamp");
        }
    }

    /// A `:prepare` that succeeded, from any hook, is a use of the machine;
    /// so is one whose stamp is a little ahead of this clock, and not one
    /// far ahead of it.
    #[test]
    fn a_successful_prepare_counts_as_a_use_within_the_window_either_side() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);

        mark_checkout_awake(&repo);
        let used = env.only_stamp();
        assert!(prompt_at(&repo, t0 + 9 * MIN).is_empty());
        set_time(&used, t0 + 5 * MIN);
        assert!(prompt_at(&repo, t0).is_empty(), "5 minutes ahead: recent");
        set_time(&used, t0 + 60 * MIN);
        assert_eq!(
            prompt_at(&repo, t0),
            vec![repo.clone()],
            "an hour ahead: no use this clock knows of"
        );
        set_time(&used, t0 - DAY);

        // A wake stamped far ahead (by a clock that was ahead) is none this
        // clock knows of: a hosted run since lets the next break wake it.
        let woke = env
            .stamps()
            .into_iter()
            .find(|path| path.to_string_lossy().ends_with(".woke"))
            .unwrap();
        set_time(&woke, t0 + 2 * DAY);
        hosted_run(&repo, t0 + 60 * MIN);
        assert_eq!(prompt_at(&repo, t0 + 71 * MIN), vec![repo.clone()]);
        // A wake stamped a little ahead is one: with no hosted run after
        // it, no other wake.
        let t1 = t0 + 3 * 60 * MIN;
        set_time(&woke, t1 + 5 * MIN);
        hosted_run(&repo, t1 - 30 * MIN);
        assert!(prompt_at(&repo, t1).is_empty(), "a wake 5 minutes ahead");
    }

    /// A hosted run stamped up to 10 minutes ahead of this clock (one set
    /// back a little since) is a use now, and an older run does not stand in
    /// for it.
    #[test]
    fn a_hosted_run_a_little_ahead_of_the_clock_is_a_use_now() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);
        check_routing::remember_at(
            &check_routing::store_path().unwrap(),
            Path::new(&repo),
            "cargo clippy",
            check_routing::Outcome::RanHosted(Duration::from_secs(30)),
            t0 + 5 * MIN,
        );
        assert!(prompt_at(&repo, t0).is_empty());
        assert!(env.stamps().is_empty(), "{:?}", env.stamps());
    }

    /// The worker starts before old stamps are cleared, so a long clear on a
    /// slow disk never leaves a wake recorded and unsent.
    #[test]
    fn the_worker_starts_before_old_stamps_are_cleared() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);
        let dir = env.prewarm_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("0e.stamp");
        std::fs::write(&old, "").unwrap();
        set_time(&old, t0 - 8 * DAY);

        let mut there_when_started = None;
        assert!(wake_on_prompt(&repo, t0, |_| {
            there_when_started = Some(old.exists());
        }));
        assert_eq!(
            there_when_started,
            Some(true),
            "the old stamps were cleared before the worker started"
        );
        assert!(!old.exists(), "and cleared after it");
    }

    /// A file system that takes a new time without an error but keeps the
    /// old one would leave an old wake in place and the gate open forever.
    /// Such a mark is not made.
    #[test]
    fn a_stamp_whose_time_did_not_take_is_not_marked() {
        let _guard = lock();
        let env = PromptEnv::new();
        let stamp = env.prewarm_dir().join("checkout-0f.woke");
        let t0 = SystemTime::now();
        let time_of = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
        assert!(mark_at(&stamp, t0 - DAY));

        assert!(
            !mark_at_with(&stamp, t0, |_, _| Ok(())),
            "a time that did not take"
        );
        assert!(within(
            Some(time_of(&stamp)),
            t0 - DAY,
            Duration::from_secs(2)
        ));
        assert!(mark_at_with(&stamp, t0, |file, at| file.set_modified(at)));
        assert!(within(Some(time_of(&stamp)), t0, Duration::from_secs(2)));
    }

    /// The window ends at 10 minutes exactly: a use that long ago no longer
    /// keeps a message from waking the machine.
    #[test]
    fn a_use_ten_minutes_ago_exactly_is_no_longer_recent() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        let t0 = SystemTime::now();
        hosted_run(&repo, t0 - 60 * MIN);
        mark_checkout_awake(&repo);
        set_time(&env.only_stamp(), t0 - PROMPT_WAKE_AFTER);
        assert_eq!(prompt_at(&repo, t0), vec![repo.clone()]);
    }

    /// The hook never waits for the trigger's thread: starting it returns
    /// at once while its reads are held up for 2 s, and reads that are not
    /// held up run to their end beside the hook.
    #[test]
    fn starting_the_trigger_returns_at_once_whatever_its_reads_take() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        beside_the_answer(move || {
            let _ = held.recv_timeout(Duration::from_secs(2));
            let _ = done.send(());
        });
        let returned = started.elapsed();
        assert!(
            returned < Duration::from_millis(300),
            "waited for the trigger: {returned:?}"
        );
        // Released, it runs on: nothing ended it when the start returned.
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(30)).unwrap();
    }

    /// A worker is given its folder when it starts, as its one argument,
    /// and nothing on stdin; started without one, it has no folder, and
    /// prepares nothing rather than the folder it runs in.
    #[test]
    fn a_worker_gets_its_folder_at_start_and_prepares_nothing_without_one() {
        let command = worker_command(Path::new("/opt/contextstream-mcp"), "/work/api");
        let args: Vec<&str> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(args, ["hook", PREPARE_HOOK, "/work/api"]);

        assert_eq!(worker_folder(&["/work/api".into()]), Some("/work/api"));
        assert_eq!(worker_folder(&[]), None);
        assert_eq!(worker_folder(&[String::new()]), None);
        assert_eq!(worker_folder(&[" ".into()]), None);
        assert_eq!(
            worker_folder(&["/work/api".into(), "/work/web".into()]),
            None
        );
    }

    #[test]
    fn the_wake_window_ends_before_the_machine_pauses_and_not_before_the_prepare_dedup() {
        // The machine pauses after 15 minutes without a call (`on_idle_timeout`).
        assert!(PROMPT_WAKE_AFTER < Duration::from_secs(15 * 60));
        assert!(PROMPT_WAKE_AFTER >= mcp_tools::domains::hosted_tools::PREWARM_DEDUP_TTL);
        assert_eq!(HOSTED_RUN_WINDOW, 7 * DAY);
    }

    /// A person's prompt returns at once and its trigger decides on its own
    /// thread, within the time a context request takes (a test build starts
    /// no worker; the wake's stamp says it decided to).
    #[test]
    fn a_prompt_returns_at_once_and_its_trigger_decides_beside_it() {
        let _guard = lock();
        let env = PromptEnv::new();
        let repo = env.checkout("repo");
        hosted_run(&repo, SystemTime::now() - 60 * MIN);
        let started = Instant::now();
        on_prompt(repo);
        let returned = started.elapsed();
        assert!(
            returned < Duration::from_millis(300),
            "waited for the trigger: {returned:?}"
        );
        // The environment is this test's until the trigger has read it.
        let deadline = Instant::now() + Duration::from_secs(30);
        while env.stamps().is_empty() {
            assert!(Instant::now() < deadline, "the trigger never decided");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(env.stamps().len(), 1, "{:?}", env.stamps());
    }
}

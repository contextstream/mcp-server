//! A hook's one answer, printed once: by the hook, or by its deadline with
//! what the hook had by then.
//!
//! A hook that records what it shows (a notice delivered, a standing line
//! shown in this window, a notice told once, an agent suggested) must not
//! record it before the person has it. A deadline answering for the hook, a
//! client's kill or a crash between the record and the print would leave it
//! counted as shown and never seen. So a hook builds its answer step by step
//! and [`publish`]es each version with the records that version makes
//! ([`Answer::recording_all`]). Whoever prints, the hook ([`give`]) or its
//! deadline ([`answer_by`]), prints one version, and makes that version's
//! records only once its bytes are written and flushed. A record that is not
//! made costs a line shown again, never one lost.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// What an answer records once it has been printed. Run at most once, by
/// whichever thread printed the answer.
pub(crate) type Record = Arc<dyn Fn() + Send + Sync>;

/// One version of a hook's answer: the line it prints and what it records.
#[derive(Clone, Default)]
pub(crate) struct Answer {
    /// The line printed, without its newline; `None` prints nothing (an
    /// editor that reads the exit code alone).
    line: Option<String>,
    /// A line printed on stderr after it (Windsurf reads a hook's text
    /// there).
    error_line: Option<String>,
    records: Vec<Record>,
}

impl Answer {
    pub(crate) fn new(line: Option<String>) -> Self {
        Self {
            line,
            error_line: None,
            records: Vec::new(),
        }
    }

    /// This answer, with `line` printed on stderr after its own.
    pub(crate) fn with_error_line(mut self, line: Option<String>) -> Self {
        self.error_line = line;
        self
    }

    /// This answer, making each of `records` once it is printed.
    pub(crate) fn recording_all(mut self, records: impl IntoIterator<Item = Record>) -> Self {
        self.records.extend(records);
        self
    }
}

/// What the process still waits for once its answer is printed and its
/// records made, whoever printed it: work the answer does not carry (state
/// kept in order, a send to note as unsettled). Each wait has a limit of its
/// own, and the deadline's `end_by` ends them all. Work the deadline must
/// not cut holds the end instead ([`hold_the_end`]).
static BEFORE_END: Mutex<Vec<Record>> = Mutex::new(Vec::new());

/// How many holds on the end of the process are taken and not let go of
/// ([`hold_the_end`]).
static HOLDS: Mutex<usize> = Mutex::new(0);
/// Told whenever a hold is let go of.
static HOLD_LET_GO: Condvar = Condvar::new();

/// The end of the process, held while this lives ([`hold_the_end`]).
#[must_use = "the end of the process is held only while this lives"]
pub(crate) struct EndHold(());

impl Drop for EndHold {
    fn drop(&mut self) {
        let mut holds = holds();
        *holds = holds.saturating_sub(1);
        HOLD_LET_GO.notify_all();
    }
}

fn holds() -> MutexGuard<'static, usize> {
    HOLDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Hold the end of the process until the hold is dropped: for local file
/// work that must be done before the process ends, however slow the machine
/// (a prompt written to the session's transcript queue). Every end waits for
/// it, whoever ends the process: the hook's own thread ([`hook_done`]) or its
/// deadline ([`end_now`]), after the answer is printed and the output let go
/// of. The waits before the end ([`wait_before_ending`]) are cut at the
/// deadline's `end_by`; a hold is not, only at the latest the process ends
/// ([`PROCESS_END_LIMIT`] from its start), inside the editor's own limit: a
/// hold still taken then is stuck on a disk that does not answer. Take it
/// before the hook's deadline is set ([`answer_by`]): an end that came first
/// would not know of it.
pub(crate) fn hold_the_end() -> EndHold {
    *holds() += 1;
    EndHold(())
}

/// Wait until every hold on the end of the process is let go of, or until
/// the latest the process ends ([`hold_the_end`]).
fn wait_for_the_holds() {
    let latest = process_started() + PROCESS_END_LIMIT;
    let mut holds = holds();
    while *holds > 0 {
        let left = latest.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        holds = HOLD_LET_GO
            .wait_timeout(holds, left)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0;
    }
}

/// Make the process wait for `wait` before it ends (see [`BEFORE_END`]).
pub(crate) fn wait_before_ending(wait: Record) {
    BEFORE_END
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(wait);
}

/// Make `record` once the hook's answer is printed, whoever prints it: state
/// the hook keeps in order (a sweep of old entries, the touch that keeps one
/// from retention) that its answer must not wait for. Run with the waits
/// before the end ([`wait_before_ending`]), and cut as they are.
pub(crate) fn after_the_answer(record: Record) {
    wait_before_ending(record);
}

fn waits_before_end() -> Vec<Record> {
    std::mem::take(
        &mut *BEFORE_END
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

/// Taken by whichever prints first, the hook or its deadline: the editor
/// reads one answer.
static ANSWERED: AtomicBool = AtomicBool::new(false);

/// The version the deadline prints if it comes first.
struct Ready {
    answer: Answer,
    /// A deadline that comes before this waits for a newer version until
    /// then ([`publish_held`]).
    held_until: Option<Instant>,
}

static READY: Mutex<Option<Ready>> = Mutex::new(None);
/// Told whenever a version is published or an answer printed: a deadline
/// that holds its answer waits on it.
static CHANGED: Condvar = Condvar::new();
/// Set when the deadline takes the answer (with `ANSWERED`, under
/// [`READY`]'s lock): when it ends the process at the latest. From then on
/// the process is the deadline's to end: its print, and the records after
/// it, are cut by any other end.
static DEADLINE_ENDS_BY: OnceLock<Instant> = OnceLock::new();
fn ready() -> MutexGuard<'static, Option<Ready>> {
    READY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Make `answer` the one the deadline prints if it comes before the hook's
/// own. Nothing once an answer was printed.
pub(crate) fn publish(answer: Answer) {
    publish_held(answer, None);
}

/// [`publish`] `answer`, held until `until`: a deadline that comes before
/// then waits for the hook to publish a newer version (the decision of a
/// rule it is still reading for) or to answer itself, and prints `answer`
/// only if neither came by `until`. `None` is not held.
pub(crate) fn publish_held(answer: Answer, until: Option<Instant>) {
    let mut ready = ready();
    if !ANSWERED.load(Ordering::SeqCst) {
        *ready = Some(Ready {
            answer,
            held_until: until,
        });
        CHANGED.notify_all();
    }
}

/// Print the hook's own answer and make its records, unless the deadline
/// printed first. Whether `answer` was the one printed. The editor's pipes
/// are let go of once the answer is out: the records, and a helper thread
/// still inside the kernel, would otherwise keep the editor waiting for the
/// process to end. When the deadline took the answer, this never returns:
/// the deadline ends the process once its answer is printed and recorded.
pub(crate) fn give(answer: Answer) -> bool {
    {
        let mut ready = ready();
        if ANSWERED.swap(true, Ordering::SeqCst) {
            leave_the_end_to_the_deadline(ready);
            return false;
        }
        *ready = None;
        CHANGED.notify_all();
    }
    let printed = print(&answer).is_ok();
    let_go_of_output();
    if printed {
        for record in &answer.records {
            record();
        }
    }
    for wait in waits_before_end() {
        wait();
    }
    true
}

/// The hook's own thread is done, and is about to end the process. A
/// deadline that has not taken the answer by now does not take it: the
/// process would end in the middle of its print. One that took it ends the
/// process itself, once its answer is printed and recorded: this waits for
/// that, and never returns. Otherwise this returns once the holds on the end
/// are let go of ([`hold_the_end`]).
pub(crate) fn hook_done() {
    {
        let ready = ready();
        if ANSWERED.swap(true, Ordering::SeqCst) {
            leave_the_end_to_the_deadline(ready);
        } else {
            CHANGED.notify_all();
        }
    }
    wait_for_the_holds();
}

/// If the deadline took the answer, wait for it to end the process (by its
/// `end_by`), and never return. `ready` is [`READY`]'s lock, under which
/// `ANSWERED` was found taken; it is let go of before the wait.
fn leave_the_end_to_the_deadline(ready: MutexGuard<'static, Option<Ready>>) {
    let ends_by = DEADLINE_ENDS_BY.get().copied();
    drop(ready);
    if let Some(end_by) = ends_by {
        std::thread::sleep(end_by.saturating_duration_since(Instant::now()));
        end_now();
    }
}

/// Write the answer's line and its newline, then its stderr line, and
/// flush. A write that fails (the editor has gone) is an answer nobody read:
/// its records are not made.
fn print(answer: &Answer) -> std::io::Result<()> {
    if let Some(line) = answer.line.as_deref() {
        let mut out = std::io::stdout().lock();
        out.write_all(line.as_bytes())?;
        out.write_all(b"\n")?;
        out.flush()?;
        super::host::answer_printed();
    }
    if let Some(line) = answer.error_line.as_deref() {
        let mut err = std::io::stderr().lock();
        err.write_all(line.as_bytes())?;
        err.write_all(b"\n")?;
        err.flush()?;
    }
    Ok(())
}

/// At `deadline`, unless the hook has answered by then, print the version it
/// published last and end the process with success: the hook's own thread
/// may be inside a call (a lock, the disk) that no timeout of its runtime can
/// cut, so the deadline keeps a thread of its own. A version published held
/// ([`publish_held`]) is waited on until it is replaced, the hook answers, or
/// its hold ends. The printed version's records are made after the print,
/// until `end_by` at most (moved as late as the print was held), and the
/// hook's own thread waits for them ([`give`], [`hook_done`]): only this
/// thread ends a process whose answer it took. A hook that answered itself
/// is ended at `end_by` too, whatever it is still recording: the editor's
/// own limit is near. Either end waits past `end_by` for the holds on it
/// alone ([`hold_the_end`]), with its output already let go of, and only
/// until the latest the process ends.
pub(crate) fn answer_by(deadline: Instant, end_by: Instant) {
    let _ = std::thread::Builder::new()
        .name("contextstream-hook-deadline".to_string())
        .spawn(move || {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            let mut end_by = end_by;
            let mut held = false;
            let taken = {
                let mut ready = ready();
                loop {
                    if ANSWERED.load(Ordering::SeqCst) {
                        break None;
                    }
                    let now = Instant::now();
                    match ready.as_ref().and_then(|ready| ready.held_until) {
                        Some(until) if now < until => {
                            held = true;
                            ready = CHANGED
                                .wait_timeout(ready, until - now)
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .0;
                        }
                        _ => {
                            ANSWERED.store(true, Ordering::SeqCst);
                            if held {
                                // Held for a rule that is still reading: the
                                // machine is stuck on something, and the
                                // process ends soon after the print.
                                end_by = end_by.max(now + HELD_RECORD_TIME);
                            }
                            let _ = DEADLINE_ENDS_BY.set(end_by);
                            break Some(ready.take().map(|ready| ready.answer).unwrap_or_default());
                        }
                    }
                }
            };
            if taken.is_none() && held {
                // The hook answered while the deadline held for it: its
                // process ends as long after that answer as after one at
                // the deadline.
                end_by = end_by.max(process_end(process_started(), Instant::now()));
            }
            match taken {
                Some(answer) => {
                    let printed = print(&answer).is_ok();
                    let_go_of_output();
                    let mut work = if printed { answer.records } else { Vec::new() };
                    // After a held print the state the hook keeps in order
                    // waits for a later hook: it would read what is stuck.
                    if !held {
                        work.extend(waits_before_end());
                    }
                    if !work.is_empty() {
                        record_until(work, end_by);
                    }
                }
                None => std::thread::sleep(end_by.saturating_duration_since(Instant::now())),
            }
            end_now();
        });
}

/// Make `records` (and the waits before the end) on a thread of their own,
/// and wait for them until `end_by`: one stuck on the disk is left behind
/// (the process is about to end), and what it did not record is shown again.
fn record_until(records: Vec<Record>, end_by: Instant) {
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let started = std::thread::Builder::new()
        .name("contextstream-hook-records".to_string())
        .spawn(move || {
            for record in &records {
                record();
            }
            let _ = done.send(());
        });
    if started.is_ok() {
        let _ = finished.recv_timeout(end_by.saturating_duration_since(Instant::now()));
    }
}

/// Let go of the editor's pipes: a thread still inside the kernel (waiting
/// for the disk) would otherwise hold them open until it returns.
#[cfg(unix)]
fn let_go_of_output() {
    use std::os::fd::AsRawFd;
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        // SAFETY: dup2 replaces each descriptor atomically; the answer was
        // written and flushed, and nothing is written to either after this.
        unsafe {
            libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO);
            libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO);
        }
    }
}

#[cfg(not(unix))]
fn let_go_of_output() {}

/// End the process with success, as soon as the holds on its end are let go
/// of, or at the latest the process ends ([`hold_the_end`]).
#[cfg(unix)]
fn end_now() -> ! {
    let_go_of_output();
    wait_for_the_holds();
    // SAFETY: `_exit` ends the process without running handlers that could
    // wait for a lock the hook's own thread holds.
    unsafe { libc::_exit(0) }
}

#[cfg(not(unix))]
fn end_now() -> ! {
    wait_for_the_holds();
    std::process::exit(0)
}

/// How long after its deadline a hook's process may still make the records
/// of the answer it printed. The process ends then, and inside the 5 s Claude
/// Code and Cursor give a prompt or tool-call hook however late the deadline
/// was set ([`PROCESS_END_LIMIT`]).
const RECORD_TIME: Duration = Duration::from_millis(500);
/// The same, after an answer the deadline held for a rule that never
/// decided ([`publish_held`]): what made it wait is likely to hold the
/// records too, and the editor has waited long enough.
const HELD_RECORD_TIME: Duration = Duration::from_millis(100);
/// The latest a hook's process ends, counted from its start: 350 ms inside
/// the client's 5 s, for the shell the client starts the hook in, and for
/// a busy machine's scheduling. A hold on the end ([`hold_the_end`]) keeps
/// the process past the deadline's `end_by`, until then at the latest.
const PROCESS_END_LIMIT: Duration = Duration::from_millis(4_650);

/// Whether this system reads when a hook's process began
/// ([`process_started`]): Linux. On macOS and Windows (and any other
/// system) the clock starts at `main`, and what came before it (exec, the
/// binary's page-in, a first run's malware scan: seconds on a busy machine)
/// is not counted.
pub(crate) const START_IS_READ: bool = cfg!(target_os = "linux");

/// How much shorter a hook's default budget is where its process's start
/// is not read ([`START_IS_READ`]). With the tool and prompt hooks' 3 s, the
/// answer is printed by the client's 5 s after up to 2 s before `main` where
/// the start is read, and after up to 3 s (the process ends after up to
/// 2.5 s) where it is not and the budget is 2 s.
pub(crate) const UNSEEN_START_MARGIN: Duration = Duration::from_millis(1_000);

/// A hook's default `budget` on a system that reads its process's start
/// (`start_is_read`, [`START_IS_READ`]), or that much less
/// [`UNSEEN_START_MARGIN`] where its deadline counts from `main`. A budget
/// the person sets is theirs, and is not shortened.
pub(crate) const fn default_budget(budget: Duration, start_is_read: bool) -> Duration {
    if start_is_read {
        budget
    } else {
        budget.saturating_sub(UNSEEN_START_MARGIN)
    }
}

/// When this process began, for the hooks' deadlines: a client's time limit
/// runs from when it started the hook, and exec, the binary's page-in, the
/// command line and the runtime come before any handler runs (seconds, on a
/// stalled disk). On Linux it is the start time in `/proc/self/stat`;
/// elsewhere, or when that cannot be read or makes no sense, the first time
/// it was asked: `main` asks first thing ([`super::note_process_start`]).
pub(crate) fn process_started() -> Instant {
    static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *STARTED.get_or_init(|| {
        let now = Instant::now();
        process_age()
            .and_then(|age| now.checked_sub(age))
            .unwrap_or(now)
    })
}

/// A process this old when it first asks ([`process_started`]) is not
/// counted from its start: its clock reading is off, or what ran in it
/// before the hook (a wrapper that ends in `exec`) is not the hook's.
const MAX_PROCESS_AGE: Duration = Duration::from_secs(60);

/// How long ago this process began ([`age_from_stat`]).
#[cfg(target_os = "linux")]
fn process_age() -> Option<Duration> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // SAFETY: sysconf reads a constant of the system.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec for the call to fill.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return None;
    }
    let since_boot = Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    );
    age_from_stat(&stat, per_second, since_boot)
}

/// How long ago a process began, from its `/proc/<pid>/stat` line (field
/// 22: its start, in clock ticks after boot, `per_second` of them a second)
/// and the time since boot now. `None` when the line cannot be read, the
/// start is after now, or the age is past [`MAX_PROCESS_AGE`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn age_from_stat(
    stat: &str,
    per_second: std::ffi::c_long,
    since_boot: Duration,
) -> Option<Duration> {
    // The command name (field 2) may hold spaces and parentheses: the
    // fields after it start at the last ')'. Field 22 is the 20th of those.
    let after_name = &stat[stat.rfind(')')? + 1..];
    let ticks: u64 = after_name.split_whitespace().nth(19)?.parse().ok()?;
    if per_second <= 0 {
        return None;
    }
    let began = Duration::from_secs_f64(ticks as f64 / per_second as f64);
    since_boot
        .checked_sub(began)
        .filter(|age| *age <= MAX_PROCESS_AGE)
}

#[cfg(not(target_os = "linux"))]
fn process_age() -> Option<Duration> {
    None
}

/// When the process of a hook that `started` with `deadline` ends at the
/// latest.
pub(crate) fn process_end(started: Instant, deadline: Instant) -> Instant {
    (deadline + RECORD_TIME)
        .min(started + PROCESS_END_LIMIT)
        .max(deadline)
}

/// The latest a hook that holds its answer for one of its own rules (still
/// reading what it decides from) prints it, counted from its process's
/// start where that is read ([`START_IS_READ`]): with the records after the
/// print ([`HELD_RECORD_TIME`]) the process ends by [`PROCESS_END_LIMIT`],
/// inside the client's 5 s (measured on Linux over 189 runs on a slow disk,
/// `tool_hook_slow_disk`: the latest process end was 4.504 s after the
/// start, against 4.004 s with a hold of 4 s). A rule that decides later than
/// this gets "could not check", where the released hook still answered
/// before 5 s: the later the hold, the fewer such calls.
const HOLD_LIMIT: Duration = Duration::from_millis(4_500);
/// The same where the start is not read (macOS, Windows): counted from
/// `main`, which may come seconds after the client started the hook.
const UNSEEN_START_HOLD_LIMIT: Duration = Duration::from_millis(3_000);

/// When a hook that `started` prints at the latest an answer it holds for a
/// rule ([`publish_held`]).
pub(crate) fn hold_limit(started: Instant) -> Instant {
    started + hold_limit_for(START_IS_READ)
}

/// How long after its start a hook prints at the latest an answer it holds,
/// on a system that reads its process's start (`start_is_read`) or not.
const fn hold_limit_for(start_is_read: bool) -> Duration {
    if start_is_read {
        HOLD_LIMIT
    } else {
        UNSEEN_START_HOLD_LIMIT
    }
}

/// How long a record made after the answer waits for a state file's lock.
/// The answer is out; a record not made shows a line again.
pub(crate) const RECORD_LOCK_WAIT: Duration = Duration::from_millis(500);

#[cfg(test)]
mod tests {
    use super::*;

    /// A `/proc/<pid>/stat` line whose command name holds spaces and
    /// parentheses, started `ticks` clock ticks after boot.
    fn stat(ticks: u64) -> String {
        format!(
            "4242 (hook (a) b) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 0 0 0 20 0 1 0 {ticks} 1000 10 18446744073709551615"
        )
    }

    #[test]
    fn a_process_age_is_read_from_its_start_after_boot() {
        assert_eq!(
            age_from_stat(&stat(10_000), 100, Duration::from_millis(101_500)),
            Some(Duration::from_millis(1_500))
        );
        // Started later than now, or so long ago that the hook is not what
        // ran in it: not counted from its start.
        assert_eq!(
            age_from_stat(&stat(10_000), 100, Duration::from_secs(99)),
            None
        );
        assert_eq!(
            age_from_stat(&stat(10_000), 100, Duration::from_secs(161)),
            None
        );
        assert_eq!(
            age_from_stat(&stat(10_000), 100, Duration::from_secs(160)),
            Some(MAX_PROCESS_AGE)
        );
        assert_eq!(
            age_from_stat(&stat(10_000), 0, Duration::from_secs(101)),
            None
        );
        assert_eq!(age_from_stat("4242 (hook) S 1", 100, Duration::ZERO), None);
    }

    #[test]
    fn a_default_budget_is_shorter_where_the_process_start_is_not_read() {
        assert_eq!(
            default_budget(Duration::from_secs(3), true),
            Duration::from_secs(3)
        );
        assert_eq!(
            default_budget(Duration::from_secs(3), false),
            Duration::from_secs(2)
        );
        assert_eq!(
            default_budget(Duration::from_secs(12), false),
            Duration::from_secs(11)
        );
        assert_eq!(
            default_budget(Duration::from_millis(400), false),
            Duration::ZERO
        );
        // The start is read on Linux alone ([`process_age`]).
        assert_eq!(START_IS_READ, cfg!(target_os = "linux"));
    }

    // The end of a process whose answer the deadline took. Each case runs
    // in a child process of this test binary (the answer is process-wide
    // and the case ends its process): `CHILD` names the case to run,
    // `RECORD` the file its deadline's record writes.

    #[cfg(unix)]
    const CHILD: &str = "CONTEXTSTREAM_ANSWER_TEST_CHILD";
    #[cfg(unix)]
    const RECORD: &str = "CONTEXTSTREAM_ANSWER_TEST_RECORD";
    #[cfg(unix)]
    const DEADLINE_ANSWER: &str = "<<the deadline's answer>>";
    #[cfg(unix)]
    const HOOK_ANSWER: &str = "<<the hook's answer>>";

    /// How the child running `case` ended: its exit code (`None` when it
    /// was still running after 10 s), what it printed, and whether its
    /// deadline's record was made.
    #[cfg(unix)]
    fn run_child(case: &str) -> (Option<i32>, String, bool) {
        use std::io::Read as _;
        let folder = tempfile::tempdir().unwrap();
        let record = folder.path().join("recorded");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                format!("hook_handlers::answer::tests::{case}").as_str(),
                "--exact",
                "--test-threads=1",
                "--quiet",
            ])
            .env(CHILD, case)
            .env(RECORD, &record)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let exit = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.code();
            }
            if started.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut printed = String::new();
        let _ = child.stdout.take().unwrap().read_to_string(&mut printed);
        (exit, printed, record.exists())
    }

    /// In the child: a deadline 30 ms away, ending the process by 1.5 s,
    /// whose published answer's record takes 300 ms and then writes
    /// `RECORD`.
    #[cfg(unix)]
    fn deadline_in_30_ms() {
        let now = Instant::now();
        let record = std::path::PathBuf::from(std::env::var_os(RECORD).unwrap());
        publish(
            Answer::new(Some(DEADLINE_ANSWER.to_string())).recording_all([Arc::new(move || {
                std::thread::sleep(Duration::from_millis(300));
                let _ = std::fs::write(&record, "recorded");
            })
                as Record]),
        );
        answer_by(
            now + Duration::from_millis(30),
            now + Duration::from_millis(1_500),
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    /// The hook's own answer comes after the deadline took it, while the
    /// deadline is still recording: `give` does not return, and the process
    /// ends once the deadline's record is made (review 3's S1).
    #[cfg(unix)]
    #[test]
    fn a_hook_that_gives_after_the_deadline_waits_for_the_deadlines_record() {
        if std::env::var_os(CHILD).is_some() {
            deadline_in_30_ms();
            give(Answer::new(Some(HOOK_ANSWER.to_string())));
            std::process::exit(3);
        }
        let (exit, printed, recorded) =
            run_child("a_hook_that_gives_after_the_deadline_waits_for_the_deadlines_record");
        assert_eq!(exit, Some(0), "give returned (3), or the process hung");
        assert_eq!(printed.matches(DEADLINE_ANSWER).count(), 1, "{printed:?}");
        assert!(!printed.contains(HOOK_ANSWER), "{printed:?}");
        assert!(recorded, "the process ended before the deadline's record");
    }

    /// The hook's thread is done (`main`, about to end the process) after
    /// the deadline took the answer: it waits for the deadline's record,
    /// and the deadline ends the process.
    #[cfg(unix)]
    #[test]
    fn a_hook_done_after_the_deadline_waits_for_the_deadlines_record() {
        if std::env::var_os(CHILD).is_some() {
            deadline_in_30_ms();
            hook_done();
            std::process::exit(4);
        }
        let (exit, printed, recorded) =
            run_child("a_hook_done_after_the_deadline_waits_for_the_deadlines_record");
        assert_eq!(exit, Some(0), "hook_done returned (4), or the process hung");
        assert_eq!(printed.matches(DEADLINE_ANSWER).count(), 1, "{printed:?}");
        assert!(recorded, "the process ended before the deadline's record");
    }

    /// A deadline that comes while its answer is held waits: the version the
    /// hook publishes meanwhile (a rule decided) is the one printed.
    #[cfg(unix)]
    #[test]
    fn a_held_answer_waits_for_the_version_the_hook_publishes() {
        if std::env::var_os(CHILD).is_some() {
            let now = Instant::now();
            publish_held(
                Answer::new(Some(DEADLINE_ANSWER.to_string())),
                Some(now + Duration::from_millis(1_500)),
            );
            answer_by(
                now + Duration::from_millis(30),
                now + Duration::from_millis(500),
            );
            std::thread::sleep(Duration::from_millis(200));
            publish(Answer::new(Some(HOOK_ANSWER.to_string())));
            std::thread::sleep(Duration::from_secs(5));
            std::process::exit(7);
        }
        let started = Instant::now();
        let (exit, printed, _) =
            run_child("a_held_answer_waits_for_the_version_the_hook_publishes");
        assert_eq!(exit, Some(0), "{printed:?}");
        assert_eq!(printed.matches(HOOK_ANSWER).count(), 1, "{printed:?}");
        assert!(!printed.contains(DEADLINE_ANSWER), "{printed:?}");
        assert!(
            started.elapsed() < Duration::from_millis(1_400),
            "held to its end"
        );
    }

    /// Where the process's start is read (Linux), a held answer is printed
    /// by 4.5 s after the start (a read that decides by then gets its own
    /// answer, not "could not check"); elsewhere by 3 s after `main`. With
    /// the records after it, the process ends by 4.65 s, 350 ms inside the
    /// client's 5 s, however late the hook answers itself.
    #[test]
    fn a_held_answer_is_printed_by_its_limit_and_the_process_ends_well_inside_five_seconds() {
        let started = Instant::now();
        let expected = if START_IS_READ { 4_500 } else { 3_000 };
        assert_eq!(
            hold_limit(started) - started,
            Duration::from_millis(expected)
        );
        let latest_end = started + Duration::from_millis(4_650);
        assert!(hold_limit(started) + HELD_RECORD_TIME <= latest_end);
        for answered_ms in [3_000, 4_000, 4_400, 4_500] {
            let answered = started + Duration::from_millis(answered_ms);
            assert!(
                process_end(started, answered) <= latest_end,
                "answered at {answered_ms} ms: ends {:?} after the start",
                process_end(started, answered) - started
            );
        }
    }

    /// A held answer nothing replaces is printed when its hold ends, not
    /// before, and the process ends soon after: the records it waits for
    /// are its own, for a moment, and not the waits before the end (state
    /// kept in order, which would read what is stuck).
    #[cfg(unix)]
    #[test]
    fn a_held_answer_is_printed_when_its_hold_ends() {
        if std::env::var_os(CHILD).is_some() {
            let now = Instant::now();
            wait_before_ending(Arc::new(|| std::thread::sleep(Duration::from_secs(5))));
            publish_held(
                Answer::new(Some(DEADLINE_ANSWER.to_string())),
                Some(now + Duration::from_millis(400)),
            );
            answer_by(
                now + Duration::from_millis(30),
                now + Duration::from_millis(100),
            );
            std::thread::sleep(Duration::from_secs(5));
            std::process::exit(8);
        }
        let started = Instant::now();
        let (exit, printed, _) = run_child("a_held_answer_is_printed_when_its_hold_ends");
        let took = started.elapsed();
        assert_eq!(exit, Some(0), "{printed:?}");
        assert_eq!(printed.matches(DEADLINE_ANSWER).count(), 1, "{printed:?}");
        assert!(
            took >= Duration::from_millis(400),
            "printed before its hold ended: {took:?}"
        );
        assert!(took < Duration::from_millis(1_500), "{took:?}");
    }

    /// The hook answers itself while the deadline holds, past the end the
    /// deadline was set with: its answer is printed, and its records get as
    /// long after it as after an answer at the deadline.
    #[cfg(unix)]
    #[test]
    fn a_hook_that_answers_while_the_deadline_holds_keeps_its_record_time() {
        if std::env::var_os(CHILD).is_some() {
            let now = Instant::now();
            let record = std::path::PathBuf::from(std::env::var_os(RECORD).unwrap());
            publish_held(
                Answer::new(Some(DEADLINE_ANSWER.to_string())),
                Some(now + Duration::from_secs(2)),
            );
            answer_by(
                now + Duration::from_millis(30),
                now + Duration::from_millis(200),
            );
            std::thread::sleep(Duration::from_millis(300));
            give(
                Answer::new(Some(HOOK_ANSWER.to_string())).recording_all([Arc::new(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    let _ = std::fs::write(&record, "recorded");
                })
                    as Record]),
            );
            std::process::exit(6);
        }
        let (exit, printed, recorded) =
            run_child("a_hook_that_answers_while_the_deadline_holds_keeps_its_record_time");
        assert_eq!(
            exit,
            Some(6),
            "the deadline ended the hook mid-record: {printed:?}"
        );
        assert_eq!(printed.matches(HOOK_ANSWER).count(), 1, "{printed:?}");
        assert!(!printed.contains(DEADLINE_ANSWER), "{printed:?}");
        assert!(recorded);
    }

    /// A hold on the end (a prompt still being written to its queue on a
    /// slow machine) keeps the deadline from ending the process past its
    /// `end_by` until the hold is let go of; the deadline's answer is printed
    /// at the deadline all the same. The end used to cut such work.
    #[cfg(unix)]
    #[test]
    fn the_deadline_ends_the_process_once_its_holds_are_let_go_of() {
        if std::env::var_os(CHILD).is_some() {
            let now = Instant::now();
            let record = std::path::PathBuf::from(std::env::var_os(RECORD).unwrap());
            let hold = hold_the_end();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                let _ = std::fs::write(&record, "recorded");
                drop(hold);
            });
            publish(Answer::new(Some(DEADLINE_ANSWER.to_string())));
            answer_by(
                now + Duration::from_millis(30),
                now + Duration::from_millis(100),
            );
            std::thread::sleep(Duration::from_secs(5));
            std::process::exit(9);
        }
        let (exit, printed, recorded) =
            run_child("the_deadline_ends_the_process_once_its_holds_are_let_go_of");
        assert_eq!(
            exit,
            Some(0),
            "the deadline did not end the process: {printed:?}"
        );
        assert_eq!(printed.matches(DEADLINE_ANSWER).count(), 1, "{printed:?}");
        assert!(recorded, "the process ended before its hold was let go of");
    }

    /// The same when the hook answered itself: its thread, about to end the
    /// process, waits for the holds on the end before it does.
    #[cfg(unix)]
    #[test]
    fn a_hook_that_answered_itself_ends_once_its_holds_are_let_go_of() {
        if std::env::var_os(CHILD).is_some() {
            let record = std::path::PathBuf::from(std::env::var_os(RECORD).unwrap());
            let hold = hold_the_end();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let _ = std::fs::write(&record, "recorded");
                drop(hold);
            });
            give(Answer::new(Some(HOOK_ANSWER.to_string())));
            hook_done();
            std::process::exit(6);
        }
        let (exit, printed, recorded) =
            run_child("a_hook_that_answered_itself_ends_once_its_holds_are_let_go_of");
        assert_eq!(exit, Some(6), "{printed:?}");
        assert_eq!(printed.matches(HOOK_ANSWER).count(), 1, "{printed:?}");
        assert!(
            recorded,
            "the hook ended the process before its hold was let go of"
        );
    }

    /// A hold never let go of (a prompt's queue on a disk that does not
    /// answer) keeps the process only until the latest it ends, inside the
    /// editor's own limit: the deadline ends it then, its answer printed.
    #[cfg(unix)]
    #[test]
    fn a_hold_never_let_go_of_keeps_the_process_only_until_its_latest_end() {
        if std::env::var_os(CHILD).is_some() {
            let now = Instant::now();
            let _hold = hold_the_end();
            publish(Answer::new(Some(DEADLINE_ANSWER.to_string())));
            answer_by(
                now + Duration::from_millis(30),
                now + Duration::from_millis(100),
            );
            std::thread::sleep(Duration::from_secs(8));
            std::process::exit(9);
        }
        let started = Instant::now();
        let (exit, printed, _) =
            run_child("a_hold_never_let_go_of_keeps_the_process_only_until_its_latest_end");
        let took = started.elapsed();
        assert_eq!(
            exit,
            Some(0),
            "the deadline did not end the process: {printed:?}"
        );
        assert_eq!(printed.matches(DEADLINE_ANSWER).count(), 1, "{printed:?}");
        assert!(
            took >= Duration::from_secs(4),
            "the process ended {took:?} after it began, with its hold still taken"
        );
    }

    /// The hook's thread is done before its deadline: the deadline does not
    /// print later (the process is ending), and the hook's thread goes on to
    /// end the process its own way.
    #[cfg(unix)]
    #[test]
    fn a_hook_done_before_its_deadline_keeps_the_deadline_from_printing() {
        if std::env::var_os(CHILD).is_some() {
            let now = Instant::now();
            publish(Answer::new(Some(DEADLINE_ANSWER.to_string())));
            answer_by(
                now + Duration::from_millis(100),
                now + Duration::from_millis(1_500),
            );
            hook_done();
            std::thread::sleep(Duration::from_millis(300));
            let _ = std::fs::write(std::env::var_os(RECORD).unwrap(), "went on");
            std::process::exit(5);
        }
        let (exit, printed, went_on) =
            run_child("a_hook_done_before_its_deadline_keeps_the_deadline_from_printing");
        assert_eq!(exit, Some(5), "{printed:?}");
        assert!(went_on);
        assert!(!printed.contains(DEADLINE_ANSWER), "{printed:?}");
    }
}

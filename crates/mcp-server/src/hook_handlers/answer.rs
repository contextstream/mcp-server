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
use std::sync::{Arc, Mutex};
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
/// records made, whoever printed it: work the answer does not carry that the
/// end of the process must not cut (a prompt being queued for the
/// transcript). Each wait has a limit of its own, and the deadline's
/// `end_by` ends them all.
static BEFORE_END: Mutex<Vec<Record>> = Mutex::new(Vec::new());

/// Make the process wait for `wait` before it ends (see [`BEFORE_END`]).
pub(crate) fn wait_before_ending(wait: Record) {
    BEFORE_END
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(wait);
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
static READY: Mutex<Option<Answer>> = Mutex::new(None);

fn ready() -> std::sync::MutexGuard<'static, Option<Answer>> {
    READY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Make `answer` the one the deadline prints if it comes before the hook's
/// own. Nothing once an answer was printed.
pub(crate) fn publish(answer: Answer) {
    let mut ready = ready();
    if !ANSWERED.load(Ordering::SeqCst) {
        *ready = Some(answer);
    }
}

/// Print the hook's own answer and make its records, unless the deadline
/// printed first. Whether `answer` was the one printed. The editor's pipes
/// are let go of once the answer is out: the records, and a helper thread
/// still inside the kernel, would otherwise keep the editor waiting for the
/// process to end.
pub(crate) fn give(answer: Answer) -> bool {
    {
        let mut ready = ready();
        if ANSWERED.swap(true, Ordering::SeqCst) {
            return false;
        }
        *ready = None;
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

/// Write the answer's line and its newline, then its stderr line, and
/// flush. A write that fails (the editor has gone) is an answer nobody read:
/// its records are not made.
fn print(answer: &Answer) -> std::io::Result<()> {
    if let Some(line) = answer.line.as_deref() {
        let mut out = std::io::stdout().lock();
        out.write_all(line.as_bytes())?;
        out.write_all(b"\n")?;
        out.flush()?;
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
/// cut, so the deadline keeps a thread of its own. The printed version's
/// records are made after the print, until `end_by` at most. A hook that
/// answered itself is ended at `end_by` too, whatever it is still recording:
/// the editor's own limit is near.
pub(crate) fn answer_by(deadline: Instant, end_by: Instant) {
    let _ = std::thread::Builder::new()
        .name("contextstream-hook-deadline".to_string())
        .spawn(move || {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            let taken = {
                let mut ready = ready();
                (!ANSWERED.swap(true, Ordering::SeqCst)).then(|| ready.take().unwrap_or_default())
            };
            match taken {
                Some(answer) => {
                    let printed = print(&answer).is_ok();
                    let_go_of_output();
                    let mut work = if printed { answer.records } else { Vec::new() };
                    work.extend(waits_before_end());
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

/// End the process at once, with success.
#[cfg(unix)]
fn end_now() -> ! {
    let_go_of_output();
    // SAFETY: `_exit` ends the process without running handlers that could
    // wait for a lock the hook's own thread holds.
    unsafe { libc::_exit(0) }
}

#[cfg(not(unix))]
fn end_now() -> ! {
    std::process::exit(0)
}

/// How long after its deadline a hook's process may still make the records
/// of the answer it printed. The process ends then, and inside the 5 s Claude
/// Code and Cursor give a prompt or tool-call hook however late the deadline
/// was set ([`PROCESS_END_LIMIT`]).
const RECORD_TIME: Duration = Duration::from_millis(500);
const PROCESS_END_LIMIT: Duration = Duration::from_millis(4_750);

/// When the process of a hook that `started` with `deadline` ends at the
/// latest.
pub(crate) fn process_end(started: Instant, deadline: Instant) -> Instant {
    (deadline + RECORD_TIME)
        .min(started + PROCESS_END_LIMIT)
        .max(deadline)
}

/// How long a record made after the answer waits for a state file's lock.
/// The answer is out; a record not made shows a line again.
pub(crate) const RECORD_LOCK_WAIT: Duration = Duration::from_millis(500);

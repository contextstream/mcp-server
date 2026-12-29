//! `contextstream-mcp run -- <command>`: run a command through the tool the
//! account has for it, and where there is none (or it declines, or cannot be
//! reached) run it right here, as the shell would.
//!
//! The tool is found in the hints shared with the editor hook
//! (`mcp_client::command_hints`), refreshed from the API when stale. The command
//! must be one a tool says it takes, or the tool can be named with `--tool`.
//! A local queue wrapper in front of the check (`queue-slot cargo test`, named
//! in `CONTEXTSTREAM_QUEUE_WRAPPERS`) that is a program on `PATH` is left
//! out of what is matched and sent; wherever the command runs here, it runs as
//! typed, wrapper included. A command a tool takes as typed is sent as typed.
//! The call describes the checkout to the API and sends it on its stream,
//! just as a tool call does. Output is written as it arrives, with a first
//! line on stderr, and the process ends with the command's own exit status.
//! When the host declines or says a failure was its own, the command runs
//! here after a line that says why, unless a program it needs is not
//! installed here: then nothing runs, a line says so, and it ends with 75.
//!
//! With `--remote-only` the command never runs here. The service is asked
//! whatever the times kept for the command say, and what the command came to
//! there is the end, also where the host doubts it, which the last line says
//! ([`outcome_there`]). Where there is no result of the command's own, a line
//! says why and the process ends with 78. No receipt is left: the editor hooks
//! read one only after a line they wrote, and those never have the flag.
//!
//! A run whose stream breaks before its result is joined again when the
//! service kept it (`mcp_tools::domains::hosted_tools::drive_run`): one line
//! says so, and the output goes on where it stopped. A signal that ends this
//! process while the command runs remotely (Ctrl-C, a caller's timeout) first
//! closes the stream with a closing frame, so the service stops the run at
//! once instead of keeping it for a caller that will not come back.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mcp_client::check_routing::{self, Outcome, Route, Why};
use mcp_client::checkout_snapshot::SnapshotError;
use mcp_client::command_hints::{self, CachedTool};
use mcp_client::frames::{self, Delivery, Event};
use mcp_client::grant_session;
use mcp_client::type_check_inputs;
use mcp_client::typed_builds;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_tools::domains::hosted_tools::{
    begin_snapshot, call_api, command_hints_for_remote_only, command_hints_for_run,
    drive_run_noting, format_diagnostic_report, stream_call, Attachment, CallRefusal, Driven,
    HostedTool, NoResult, SessionGrant, Transport, ADD_CREDITS, CREDIT_MESSAGE,
};
use mcp_types::tool::ContentItem;
use serde_json::Value;

mod take_back;
use take_back::TakeBack;
pub use take_back::{helper_if_asked, run_tests_here};

/// How long a command will wait to discover the caller's hosted tools.
const HINTS_BUDGET: Duration = Duration::from_millis(1500);
/// The same with `--remote-only`: the command has nowhere else to go, so a slow answer is waited for.
const REMOTE_ONLY_HINTS_BUDGET: Duration = Duration::from_secs(10);

/// Maximum age of a local remote-run receipt consumed by PostToolUse / PostToolUseFailure.
const RECEIPT_MAX_AGE_MS: u64 = 30_000;

/// Local receipt written when `contextstream-mcp run` completes remotely so
/// Claude Code's `PostToolUse` / `PostToolUseFailure` hooks can surface a
/// user-visible `systemMessage` even when Bash output is collapsed or piped
/// through `grep`/`head`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteRunReceipt {
    pub written_at_ms: u64,
    pub cwd: String,
    pub command: String,
    pub exit: i32,
    pub seconds: Option<f64>,
    pub ran_seconds: Option<f64>,
    pub cached: bool,
    pub line: String,
    /// Set when the hosted run was not used and the command ran here: why.
    /// The command's own output can be cut by a pipe (`2>&1 | grep ...`), which
    /// took the line that says so with it; the hook after the command reads
    /// this and tells the agent and the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_here_because: Option<String>,
    /// Whether the hosted run had already printed output when it was dropped.
    #[serde(default)]
    pub hosted_output_shown: bool,
    /// Set with `ran_here_because` when the reason is about the command itself
    /// and was remembered: for the next day it runs here without asking the
    /// service.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept_here: bool,
    /// Set when the command ran nowhere: the service did not run it and a
    /// program it needs is not installed here. Its exit is [`NOT_RUN_EXIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_run_because: Option<String>,
    /// What a remote run made that is there and not here
    /// ([`typed_builds::stays_there`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stays_there: Option<String>,
}

/// The exit status of a command that ran nowhere (EX_TEMPFAIL): no result of the command's own.
const NOT_RUN_EXIT: i32 = 75;

/// The exit status of `--remote-only` where the service has no result of the command's own
/// (EX_CONFIG): it was not asked, it did not run the command, or the run ended without one.
const REMOTE_ONLY_EXIT: i32 = 78;

/// How `run` was asked to treat the command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// Name the remote call, and say why a command that is not sent runs here (`-v`).
    pub verbose: bool,
    /// Never run the command here (`--remote-only`).
    pub remote_only: bool,
}

/// Why a command the service was asked to run is run here instead.
#[derive(Debug, PartialEq)]
struct Declined {
    /// In words for the person.
    reason: String,
    /// What it says of the next call. A refusal about the command itself (the
    /// gateway does not take it as written, or its tree stood in the way)
    /// would be given again, and a run that did not count because the command
    /// needs what the host lacks would end the same way: the command then
    /// stays here for a day ([`check_routing::Store::record`]). `None` for a
    /// busy machine, none to be had, the host's own trouble or a broken
    /// stream: those are for now only, and the next call asks again.
    next: Option<Outcome>,
}

impl Declined {
    /// A reason that says nothing about the next call.
    fn for_now(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            next: None,
        }
    }

    /// The checkout has no snapshot, so none of it was sent. The person reads what it is about their
    /// checkout or their settings, and not what git or the disk said.
    fn without_a_snapshot(error: &SnapshotError) -> Self {
        let theirs = match error {
            SnapshotError::Git { .. } | SnapshotError::Io(_) | SnapshotError::NotHeld => None,
            _ => frames::display_text(&error.to_string()),
        };
        Self::for_now(theirs.unwrap_or_else(|| "this checkout could not be described".into()))
    }

    /// The reason given for the service's `result` frame of a run that did not run.
    fn of_frame(reason: String, frame: &Value) -> Self {
        Self {
            reason,
            next: frames::refused_for_the_command(frame).then_some(Outcome::HostRefused),
        }
    }

    /// The reason given for a run that the service made and does not stand by.
    fn of_a_doubt(reason: String, frame: &Value) -> Self {
        let lasts = frame
            .get("environment")
            .is_some_and(frames::doubted_for_the_command);
        Self {
            reason,
            next: lasts.then_some(Outcome::RunDidNotCount),
        }
    }

    /// Keep for the next routing decision (the hook's too) what `tool`, which was asked, says of
    /// the next call. Whether the command now stays here for a day. It does not where every check
    /// is sent whatever is known of it.
    fn remember(&self, command: &str, cwd: &Path, tool: Option<&str>) -> bool {
        let stays_here = self
            .next
            .is_some_and(|outcome| check_routing::remember_of(tool, cwd, command, outcome));
        stays_here && !check_routing::forced_in_env() && !check_routing::forced_in_command(command)
    }
}

/// How a try at running the command on the service came out.
#[derive(Debug, PartialEq)]
enum Remote {
    /// The service ran it: its exit status, the line said after its output, and metadata for the receipt (`None`
    /// where the run leaves neither a receipt nor a time).
    Ran(i32, String, Option<RemoteRunReceipt>),
    /// With `--remote-only`: the service ran it and does not stand by the run, which is the command's end all the same
    /// ([`outcome_there`]). Its exit status, the line said after its output, and what it says of the next call
    /// ([`Declined::next`]).
    Doubted(i32, String, Option<Outcome>),
    /// The service was not asked to run it: why, in words for the person. It runs here as it
    /// would without ContextStream.
    NotAsked(String),
    /// The service was asked and did not run it, or does not stand by the run: it runs here.
    Here(Declined),
    /// It started on the service and ended there without a result, its output already written (or,
    /// with `--remote-only`, none): how it ended, and why it was not joined again when that was tried.
    Broken(String),
    /// A signal asked this process to stop while the command ran on the service: its stream was closed.
    Stopped,
    OutOfCredits,
}

impl Remote {
    /// The same end, with nothing said of the next call.
    fn for_this_call_alone(self) -> Self {
        match self {
            Remote::Doubted(status, said, _) => Remote::Doubted(status, said, None),
            Remote::Here(declined) => Remote::Here(Declined::for_now(declined.reason)),
            other => other,
        }
    }
}

fn write_stderr_line(line: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{line}");
    let _ = stderr.flush();
}

/// The most lines of what the service says for the person that one call shows.
const SAID_MOST: usize = 20;

/// What the service said for the person in one call ([`Event::Info`]), as `run` shows it: each
/// text once, [`SAID_MOST`] of them at most, then one line that says the rest is left out.
#[derive(Debug, Default)]
struct Said {
    shown: Vec<String>,
    left_out: bool,
}

impl Said {
    /// The line to write for `text`, when one is written for it.
    fn line(&mut self, text: String) -> Option<String> {
        if self.shown.contains(&text) {
            return None;
        }
        if self.shown.len() >= SAID_MOST {
            let first = !std::mem::replace(&mut self.left_out, true);
            return first.then(|| {
                format!(
                    "contextstream: the service said more than these {SAID_MOST} lines, and \
                     the rest is left out"
                )
            });
        }
        let line = format!("contextstream: {text}");
        self.shown.push(text);
        Some(line)
    }
}

/// Run `command` and return the process's exit status.
pub async fn run(tool: Option<String>, command: String) -> i32 {
    run_with(tool, command, RunOptions::default()).await
}

/// The command line of the words typed after `run --`. One word is a shell command line, read as it is. Several are the
/// words of one command, which the person's shell already took apart, so each keeps its text: a word the shell would
/// read something into (a space, a `|`, a `(`, a `$`) is quoted again. Joined bare, `run -- go test -run '^(A|B)$' ./x`
/// was a syntax error. A leading `NAME=value` stays an assignment. On Windows, where the line runs here with cmd, the
/// words are joined as they are.
pub fn command_line(words: &[String]) -> String {
    if words.len() < 2 || cfg!(windows) {
        return words.join(" ");
    }
    let mut before_program = true;
    words
        .iter()
        .map(|word| {
            let assigned = word
                .split_once('=')
                .filter(|(name, _)| before_program && is_variable_name(name));
            match assigned {
                Some((name, value)) => format!("{name}={}", quoted_if_needed(value)),
                None => {
                    before_program = false;
                    quoted_if_needed(word)
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_variable_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `word` as one word of a POSIX shell's line: as it is when the shell reads nothing into it.
fn quoted_if_needed(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        word.to_string()
    } else {
        command_hints::shell_quote(word)
    }
}

/// Run the command as `options` ask and return the process's exit status.
pub async fn run_with(tool: Option<String>, command: String, options: RunOptions) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    // A command typed with no tool named (`contextstream-mcp run -- cmd`, as
    // editors without the rewriting hook are told to write it) goes where the
    // evidence says. One that names its tool was routed already: by the hook,
    // or by the person. It too stays here where the last try found that this
    // tool cannot do it, as `run` then said it would.
    // With the switch off nothing is asked and nothing is kept.
    let off = command_hints::off_in_env() || command_hints::off_in_command(&command);
    // The local queue wrappers the person named: none unless named. Once a
    // tool's hints are read, those that apply to this line (see `try_remote`).
    let mut wrappers = check_routing::queue_wrappers_in_env();
    // Asked never to run here, the service is asked whatever the evidence says.
    if !off && !options.remote_only {
        let evidence = check_routing::evidence(&command, &wrappers, &cwd);
        let its_word = |tool: &str| evidence.refused_by.as_deref() == Some(tool);
        match check_routing::decide(&evidence) {
            Route::Here(why)
                if tool
                    .as_deref()
                    .is_none_or(|tool| why == Why::HostRefusedIt && its_word(tool)) =>
            {
                if options.verbose {
                    write_stderr_line(&here_line(&why.words(&evidence)));
                }
                return run_here_timed(&command, &cwd);
            }
            _ => {}
        }
    }
    let started = Instant::now();
    let tried = try_remote(
        tool.as_deref(),
        &command,
        &mut wrappers,
        &cwd,
        options,
        None,
    )
    .await;
    conclude(tried, command, cwd, &wrappers, started, options)
}

/// The line `-v` says for a command that is not sent: why it runs here.
fn here_line(why: &str) -> String {
    format!("contextstream: running it here: {why}")
}

/// End `run` as its try on the service came out: the command's own status, its receipt and its
/// last line. The command runs here when the service did not run it, unless `options` say that
/// it never does ([`without_result`]). `wrappers` are the local queue wrappers that apply to the
/// line, as [`try_remote`] left them.
fn conclude(
    tried: Tried,
    command: String,
    cwd: PathBuf,
    wrappers: &[String],
    started: Instant,
    options: RunOptions,
) -> i32 {
    let Tried {
        remote,
        shown: hosted_output_shown,
        tool,
    } = tried;
    let tool = tool.as_deref();
    // Nothing keeps a command here that lacks a program here.
    let can_run_here = || missing_program(&command, wrappers).is_none();
    if options.remote_only {
        if let Some(line) = without_result(&remote, hosted_output_shown) {
            // A refusal about the command itself is remembered as always.
            if let Remote::Here(declined) = &remote {
                if can_run_here() {
                    declined.remember(&command, &cwd, tool);
                }
            }
            return remote_only_end(&line);
        }
    }
    match remote {
        Remote::Ran(status, said, receipt) => {
            let sent = check_routing::without_queue_wrapper(&command, wrappers);
            let there = typed_builds::stays_there(&sent, &cwd, status == 0);
            if let Some(mut receipt) = receipt {
                // An answer from the host's cache says nothing of how long the check takes.
                if !receipt.cached {
                    let ran = Outcome::RanHosted(started.elapsed());
                    check_routing::remember_of(tool, &cwd, &command, ran);
                }
                if !options.remote_only {
                    receipt.cwd = cwd.to_string_lossy().to_string();
                    receipt.command = command.clone();
                    receipt.line = with_what_stays_there(receipt.line, there, options);
                    receipt.stays_there = there.map(str::to_owned);
                    write_remote_receipt(&receipt);
                }
            }
            write_stderr_line(&with_what_stays_there(said, there, options));
            status
        }
        Remote::Doubted(status, said, next) => {
            if let Some(outcome) = next.filter(|_| can_run_here()) {
                check_routing::remember_of(tool, &cwd, &command, outcome);
            }
            let sent = check_routing::without_queue_wrapper(&command, wrappers);
            let there = typed_builds::stays_there(&sent, &cwd, status == 0);
            write_stderr_line(&with_what_stays_there(said, there, options));
            status
        }
        Remote::OutOfCredits => {
            if let Some(program) = missing_program(&command, wrappers) {
                let reason = format!("{CREDIT_MESSAGE} {ADD_CREDITS}");
                let why = declined_and_not_here(&reason, &program);
                return not_run(&command, &cwd, why, false);
            }
            write_stderr_line(&out_of_credits_line());
            run_here_timed(&command, &cwd)
        }
        Remote::Broken(how) => {
            write_stderr_line(&broken_line(&how));
            1
        }
        Remote::Stopped => end_stopped(),
        // No hosted tool was asked (the switch is off, no account, no tool
        // takes it): the command runs as it would without ContextStream.
        Remote::NotAsked(why) => {
            if options.verbose {
                write_stderr_line(&here_line(&why));
            }
            run_here(&command, &cwd)
        }
        Remote::Here(declined) => {
            // A program it needs that is not installed here would end it with
            // the shell's 127, which reads as a broken build: nothing runs.
            if let Some(program) = missing_program(&command, wrappers) {
                let why = declined_and_not_here(&declined.reason, &program);
                return not_run(&command, &cwd, why, hosted_output_shown);
            }
            let stays_here = declined.remember(&command, &cwd, tool);
            let reason = declined.reason;
            write_stderr_line(&instead_line(&reason, stays_here));
            let ran = Instant::now();
            let status = run_here_timed(&command, &cwd);
            write_remote_receipt(&ran_here_receipt(
                &command,
                &cwd,
                status,
                ran.elapsed(),
                &reason,
                hosted_output_shown,
                stays_here,
            ));
            status
        }
    }
}

/// The line before a command that the service did not run, or whose run there does not count, runs
/// here: why, and that it now `stays_here` for a day. The calls of that day say nothing any more.
fn instead_line(reason: &str, stays_here: bool) -> String {
    let next = match stays_here {
        true => "; for the next day it runs here right away",
        false => "",
    };
    format!("contextstream: running it here instead ({reason}){next}")
}

/// The last line of `--remote-only` where the service gave no result of the command's own; `None`
/// for the command's own end there and for a signal. It says "not run" where nothing is known to
/// have run, and "no result" where a run had begun: its output was shown (`shown`) and then
/// dropped, or its stream ended before a result.
fn without_result(remote: &Remote, shown: bool) -> Option<String> {
    let no_result = |why: &str| format!("contextstream: no result: {}", kept_off(why));
    Some(match remote {
        Remote::Ran(..) | Remote::Doubted(..) | Remote::Stopped => return None,
        Remote::NotAsked(why) => not_run_line(&kept_off(why)),
        Remote::OutOfCredits => not_run_line(&kept_off(&format!("{CREDIT_MESSAGE} {ADD_CREDITS}"))),
        Remote::Here(declined) if shown => no_result(&declined.reason),
        Remote::Here(declined) => not_run_line(&kept_off(&format!(
            "the service gave no result ({})",
            declined.reason
        ))),
        Remote::Broken(how) => no_result(&format!(
            "the remote run ended without one, so its outcome is not known ({how})"
        )),
    })
}

/// End `--remote-only` without a result of the command's own: `line` says why. Nothing runs here,
/// no time is kept, since none was taken, and no receipt is left.
fn remote_only_end(line: &str) -> i32 {
    write_stderr_line(line);
    REMOTE_ONLY_EXIT
}

/// What `--remote-only` says of a command without a result, and `why` there is none: the reason
/// comes last, since it can end with a command to copy.
fn kept_off(why: &str) -> String {
    format!("--remote-only keeps it off this machine, and {why}")
}

/// The last line of a command that ran nowhere, and `why`.
fn not_run_line(why: &str) -> String {
    format!("contextstream: not run: {why}")
}

/// Why a command the service declined does not run here either: `program`, which it needs, is
/// not installed here.
fn declined_and_not_here(reason: &str, program: &str) -> String {
    format!("the service declined it ({reason}), and {program} is not installed on this machine")
}

/// End a command that ran nowhere, saying `why`. Nothing is remembered for its routing.
fn not_run(command: &str, cwd: &Path, why: String, hosted_output_shown: bool) -> i32 {
    write_stderr_line(&not_run_line(&why));
    write_remote_receipt(&not_run_receipt(command, cwd, why, hosted_output_shown));
    NOT_RUN_EXIT
}

/// The receipt of a command that ran nowhere, and `why`.
fn not_run_receipt(
    command: &str,
    cwd: &Path,
    why: String,
    hosted_output_shown: bool,
) -> RemoteRunReceipt {
    RemoteRunReceipt {
        written_at_ms: now_unix_ms(),
        cwd: cwd.to_string_lossy().to_string(),
        command: command.to_string(),
        exit: NOT_RUN_EXIT,
        seconds: None,
        ran_seconds: None,
        cached: false,
        line: format!("[not run: {why}; exit {NOT_RUN_EXIT}]"),
        ran_here_because: None,
        hosted_output_shown,
        kept_here: false,
        not_run_because: Some(why),
        stays_there: None,
    }
}

/// Run the command here and remember how long it took, for the next routing decision, where that
/// tells how long it takes ([`check_routing::tells_how_long`]).
fn run_here_timed(command: &str, cwd: &Path) -> i32 {
    let started = Instant::now();
    let status = run_here(command, cwd);
    let took = started.elapsed();
    if check_routing::tells_how_long(Some(status), took) {
        check_routing::remember(cwd, command, Outcome::RanHere(took));
    }
    status
}

/// The receipt of a command the hosted runner did not complete and this machine then ran.
fn ran_here_receipt(
    command: &str,
    cwd: &Path,
    exit: i32,
    took: Duration,
    reason: &str,
    hosted_output_shown: bool,
    kept_here: bool,
) -> RemoteRunReceipt {
    let seconds = took.as_secs_f64();
    RemoteRunReceipt {
        written_at_ms: now_unix_ms(),
        cwd: cwd.to_string_lossy().to_string(),
        command: command.to_string(),
        exit,
        seconds: Some(seconds),
        ran_seconds: None,
        cached: false,
        line: format!(
            "[ran here in {seconds:.1} s, exit {exit}: the hosted run was not used ({reason})]"
        ),
        ran_here_because: Some(reason.to_string()),
        hosted_output_shown,
        kept_here,
        not_run_because: None,
        stays_there: None,
    }
}

/// The line for a run that started on the service and came to no result: it says why.
fn broken_line(how: &str) -> String {
    format!("contextstream: the remote run ended without a result ({how})")
}

/// The signal that asked this process to stop; 0 while there was none.
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// Whether a command is running on the service: its stream is closed before the process ends.
static REMOTE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// How long a remote run is given to close its stream once a signal came.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// From here to the end of the process, a signal that would end it (Ctrl-C, a hang-up, a
/// caller's timeout) first gives the returned stop, so a remote run in flight closes its stream
/// with a closing frame: the service then stops the run at once, where a stream that just
/// breaks leaves a kept run going for a caller that will not come back. The process then ends
/// as that signal ends it. With no remote run in flight it ends at once, as it always did. The
/// stop's other end comes with it, for a caller that has no use for the run any more.
///
/// The signals are waited for on a thread of their own: the command may later run here, and that
/// blocks the thread everything else is on. They are watched before this returns, however late
/// that thread starts: they are registered here, on the runtime the thread then runs, and a
/// signal that comes before the thread does waits for it. The stream used to open after a fixed
/// wait for the thread to register them, unwatched whenever a busy host started it later. On
/// Windows, Ctrl-C and Ctrl-Break are watched the same way.
fn stop_on_signal() -> (frames::Stopper, frames::Stop) {
    let (stopper, stop) = frames::stop_switch();
    let switch = (stopper.clone(), stop);
    REMOTE_IN_FLIGHT.store(true, Ordering::SeqCst);
    let (hand_over, handed) = std::sync::mpsc::channel::<(tokio::runtime::Runtime, StopSignals)>();
    let watch = move || {
        #[cfg(test)]
        stop_seam::wait_while_watchers_are_held();
        let Ok((runtime, mut signals)) = handed.recv() else {
            return;
        };
        runtime.block_on(async move {
            let signal = signals.first().await;
            STOP_SIGNAL.store(signal, Ordering::SeqCst);
            stopper.stop();
            let asked = Instant::now();
            while REMOTE_IN_FLIGHT.load(Ordering::SeqCst) && asked.elapsed() < STOP_GRACE {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            take_back::pass_on(signal);
            end_by_signal(signal)
        });
    };
    // Without the thread nothing is watched and a signal ends the process as before. It is
    // started first, so that a signal is never taken over with nobody to act on it.
    if std::thread::Builder::new()
        .name("contextstream-stop".to_string())
        .spawn(watch)
        .is_err()
    {
        return switch;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return switch;
    };
    let signals = {
        let _context = runtime.enter();
        StopSignals::watch()
    };
    if let Err(std::sync::mpsc::SendError((runtime, _))) = hand_over.send((runtime, signals)) {
        // Only a thread that already ended refuses them. A runtime is not dropped on the thread
        // of another runtime.
        runtime.shutdown_background();
    }
    switch
}

/// Whether a signal asked this process to stop.
fn stopped_by_signal() -> bool {
    STOP_SIGNAL.load(Ordering::SeqCst) != 0
}

/// The signals that ask this process to stop.
#[cfg(unix)]
struct StopSignals {
    interrupt: Option<tokio::signal::unix::Signal>,
    terminate: Option<tokio::signal::unix::Signal>,
    hangup: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
impl StopSignals {
    /// Watch them from now on. A signal that cannot be watched keeps its own action.
    fn watch() -> Self {
        use tokio::signal::unix::{signal, SignalKind};
        let signals = Self {
            interrupt: signal(SignalKind::interrupt()).ok(),
            terminate: signal(SignalKind::terminate()).ok(),
            hangup: signal(SignalKind::hangup()).ok(),
        };
        #[cfg(test)]
        stop_seam::WATCHES.fetch_add(1, Ordering::SeqCst);
        signals
    }

    /// The first one that comes.
    async fn first(&mut self) -> i32 {
        async fn came(signal: &mut Option<tokio::signal::unix::Signal>) {
            match signal {
                Some(signal) => {
                    signal.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            () = came(&mut self.interrupt) => libc::SIGINT,
            () = came(&mut self.terminate) => libc::SIGTERM,
            () = came(&mut self.hangup) => libc::SIGHUP,
        }
    }
}

/// The console events that ask this process to stop: Ctrl-C and Ctrl-Break.
#[cfg(windows)]
struct StopSignals {
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

#[cfg(windows)]
impl StopSignals {
    /// Watch them from now on: each is watched as soon as it is created, as
    /// on Unix. One that cannot be watched keeps its own action.
    fn watch() -> Self {
        let signals = Self {
            ctrl_c: tokio::signal::windows::ctrl_c().ok(),
            ctrl_break: tokio::signal::windows::ctrl_break().ok(),
        };
        #[cfg(test)]
        stop_seam::WATCHES.fetch_add(1, Ordering::SeqCst);
        signals
    }

    /// The first one that comes.
    async fn first(&mut self) -> i32 {
        async fn ctrl_c(signal: &mut Option<tokio::signal::windows::CtrlC>) {
            match signal {
                Some(signal) => {
                    signal.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        async fn ctrl_break(signal: &mut Option<tokio::signal::windows::CtrlBreak>) {
            match signal {
                Some(signal) => {
                    signal.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            () = ctrl_c(&mut self.ctrl_c) => 2,
            () = ctrl_break(&mut self.ctrl_break) => 21,
        }
    }
}

#[cfg(not(any(unix, windows)))]
struct StopSignals;

#[cfg(not(any(unix, windows)))]
impl StopSignals {
    fn watch() -> Self {
        #[cfg(test)]
        stop_seam::WATCHES.fetch_add(1, Ordering::SeqCst);
        Self
    }

    async fn first(&mut self) -> i32 {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
        2
    }
}

/// End the process the way `signal` ends one that does not handle it.
#[cfg(unix)]
fn end_by_signal(signal: i32) -> ! {
    // SAFETY: both calls take a valid signal number and no pointer of ours; the default action is
    // restored first, so raising the signal ends the process as it would have without a handler.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
    std::process::exit(128 + signal)
}

#[cfg(not(unix))]
fn end_by_signal(_signal: i32) -> ! {
    // The status of a console process ended by Ctrl-C.
    std::process::exit(0xC000_013A_u32 as i32)
}

/// The end of a run a signal stopped: the process ends as that signal ends it.
fn end_stopped() -> i32 {
    match STOP_SIGNAL.load(Ordering::SeqCst) {
        0 => 130,
        signal => end_by_signal(signal),
    }
}

fn out_of_credits_line() -> String {
    format!("contextstream: {CREDIT_MESSAGE} Running the command locally. {ADD_CREDITS}")
}

/// A try at running a command on the service.
struct Tried {
    /// How it came out.
    remote: Remote,
    /// Whether the hosted run's output was already written when it was not used.
    shown: bool,
    /// The tool that was asked. Its word on the next call is its own alone.
    tool: Option<String>,
}

/// What is known of a try whatever it comes to.
#[derive(Default)]
struct Seen {
    /// Output of the hosted run was written.
    wrote: bool,
    /// The tool that was asked.
    tool: Option<String>,
}

/// Ask the service to run `command`. `wrappers` is left as the local queue
/// wrappers that apply to the line: without its own program where a tool's
/// hints take it as typed. `take` is given for a call that takes the test
/// executables back (`run --tests-here`).
async fn try_remote(
    tool: Option<&str>,
    command: &str,
    wrappers: &mut Vec<String>,
    cwd: &Path,
    options: RunOptions,
    take: Option<&mut dyn TakeBack>,
) -> Tried {
    let mut seen = Seen::default();
    let remote = try_remote_inner(tool, command, wrappers, cwd, options, take, &mut seen).await;
    Tried {
        shown: seen.wrote && matches!(remote, Remote::Here(_)),
        remote,
        tool: seen.tool,
    }
}

async fn try_remote_inner(
    tool: Option<&str>,
    command: &str,
    wrappers: &mut Vec<String>,
    cwd: &Path,
    options: RunOptions,
    mut take: Option<&mut dyn TakeBack>,
    seen: &mut Seen,
) -> Remote {
    if let Some(why) = switched_off(command) {
        return Remote::NotAsked(why);
    }
    let config = crate::hook_handlers::common::load_config(&cwd.to_string_lossy());
    if !config.is_configured() {
        return Remote::NotAsked("no ContextStream account is set up for this folder".into());
    }
    let identity = command_hints::local_identity(&config.api_key);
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
    let hints = if options.remote_only {
        command_hints_for_remote_only(&client, &session, &identity, REMOTE_ONLY_HINTS_BUDGET).await
    } else {
        command_hints_for_run(&client, &session, &identity, HINTS_BUDGET).await
    };
    let Some(cache) = hints else {
        return Remote::NotAsked("the service could not be asked what it takes".into());
    };
    // The service is sent the check: a local queue wrapper has no queue there, and is no command it takes.
    // A wrapper that is no program here is left in: what it does cannot be told, as before.
    // A line a tool takes as typed is the check already: a listed name that is its own program
    // (`cargo`) is not read past, or `cargo test` would be sent as `test`, and where it falls back
    // here `cargo clippy` would be taken for a `clippy` program that is not installed.
    if cache.tool_for(command).is_some() {
        *wrappers = check_routing::queue_wrappers_of_check(command, wrappers);
    }
    let sent = check_routing::without_queue_wrapper_in(
        command,
        wrappers,
        cwd,
        std::env::var_os("PATH").as_deref(),
    );
    let own = cache.tool_for(&sent);
    let cached = match tool {
        Some(name) => cache.tool_named(name),
        None => own,
    };
    let Some(cached) = cached else {
        return Remote::NotAsked(match tool {
            Some(name) => format!("this account has no hosted tool named {name}"),
            None => "no hosted tool of this account takes the command".into(),
        });
    };
    let Some(tool) = hosted_tool(cached) else {
        return Remote::NotAsked(format!(
            "the hosted tool {} does not run commands on a stream",
            cached.name
        ));
    };

    seen.tool = Some(cached.name.clone());
    // Asked by its name where the command has a tool of its own, to which every call goes that names none: those are
    // not to go by what this one says.
    let beside_its_own = own.is_some_and(|own| own.name != cached.name);

    // The call is made while the rest of the snapshot is taken: it needs only who the repository is.
    let pending = match begin_snapshot(&tool, cwd).await {
        Ok(Some(pending)) => pending,
        Ok(None) => {
            return Remote::NotAsked(format!("the hosted tool {} takes no checkout", tool.name))
        }
        Err(error) => return Remote::Here(Declined::without_a_snapshot(&error)),
    };
    let mut arguments = serde_json::Map::new();
    arguments.insert(
        cached.hints.argument.clone(),
        Value::String(sent.into_owned()),
    );
    if let Some(name) = cached
        .hints
        .cwd_argument
        .as_ref()
        .filter(|_| !pending.folder.is_empty())
    {
        arguments.insert(name.clone(), Value::String(pending.folder.clone()));
    }
    let arguments = Value::Object(arguments);
    let checkout = pending.identity.clone();
    // THE SESSION GRANT (`SessionGrant`): a command the API described to a process before this
    // one, in a workspace whose grant is kept on disk with a minute or more left, goes straight
    // to the grant's session: one connection, one stream, and no word to the API. Any other is
    // made as before, and the API is asked for the workspace's grant beside the call, on a task
    // this process does not wait for. A call that takes test executables back is always made
    // as before: the API says with each call what it may take.
    let grant = if take.is_none() && !grant_session::off_in_env() {
        SessionGrant::of(&client, &session, &tool, &arguments, Some(&checkout), None).await
    } else {
        None
    };
    let mut pending = Some(pending);
    let mut taken: Option<mcp_client::checkout_snapshot::CheckoutSnapshot> = None;
    let mut session_tried = false;
    let mut stopping: Option<(frames::Stopper, frames::Stop)> = None;
    // Twice at most: a call its session left unmade, with nothing run and nothing shown, is
    // made once more, as before.
    loop {
        let held = match &grant {
            Some(grant) if !session_tried => grant.held_call(grant_session::REFRESH_UNDER_S).await,
            _ => None,
        };
        let on_session = held.is_some();
        session_tried |= on_session;
        let data = match held {
            Some(data) => data,
            None => {
                if let Some(grant) = &grant {
                    grant.ask_beside(grant_session::REFRESH_UNDER_S).await;
                }
                match call_api(&client, &session, &tool, &arguments, Some(checkout.clone())).await {
                    Ok(data) => {
                        if let Some(grant) = &grant {
                            grant.learn(&data);
                        }
                        data
                    }
                    Err(CallRefusal::OutOfCredits) => return Remote::OutOfCredits,
                    Err(CallRefusal::Other(result)) => {
                        let reason = result.content.iter().find_map(|item| match item {
                            ContentItem::Text { text } => frames::display_text(text),
                            _ => None,
                        });
                        return Remote::Here(Declined::for_now(
                            reason.unwrap_or_else(|| "the call was not taken".into()),
                        ));
                    }
                }
            }
        };
        // A call that takes the test executables back asks for them only where the account may, and
        // every hello of its run asks the same, a call that comes back for the run too.
        let mut data = data;
        if let Some(take) = take.as_deref_mut() {
            if let Err(reason) = take.prepare(&mut data) {
                return Remote::Here(Declined::for_now(reason));
            }
        }
        let take_again = take.as_deref().map(|take| take.request());
        // What such a call takes of the executables is said to the service as it is taken.
        let acknowledged = take.as_deref().map(|take| take.acknowledged());
        if options.verbose {
            if let Some(id) = ["/call/id", "/stream/request/id"]
                .into_iter()
                .find_map(|path| {
                    data.pointer(path)
                        .and_then(Value::as_str)
                        .and_then(frames::display_text)
                })
            {
                write_stderr_line(&format!("contextstream: remote call {id}"));
            }
        }
        let call = match stream_call(&data) {
            Ok(call) => call,
            Err(message) => return Remote::Here(Declined::for_now(message)),
        };
        if let Some(begun) = pending.take() {
            taken = match begun.finish().await {
                Ok(snapshot) => Some(snapshot),
                Err(error) => return Remote::Here(Declined::without_a_snapshot(&error)),
            };
            // A type check's inputs that git ignores go with it, exactly as they are here: read
            // from the command the service is sent.
            let sent = arguments[cached.hints.argument.as_str()]
                .as_str()
                .unwrap_or(command);
            if let Some(snapshot) = taken.as_mut() {
                if let Err(why) = snapshot.carry_type_check_inputs(None, sent).await {
                    return Remote::Here(Declined::for_now(why));
                }
            }
        }
        let Some(snapshot) = taken.as_ref() else {
            return Remote::Here(Declined::for_now("this checkout could not be described"));
        };

        let (stopper, stop) = match &stopping {
            Some(switch) => {
                REMOTE_IN_FLIGHT.store(true, Ordering::SeqCst);
                switch.clone()
            }
            None => stopping.insert(stop_on_signal()).clone(),
        };
        let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
        let writer = async {
            let mut wrote = false;
            let mut said = Said::default();
            let stdout = std::io::stdout();
            while let Some(event) = inbox.recv().await {
                match event {
                    Event::Output(bytes) => {
                        if !wrote {
                            if let Some(mark) = output_mark(DELIVERY, options.remote_only) {
                                write_stderr_line(mark);
                            }
                        }
                        let mut out = stdout.lock();
                        // A reader that went away is no reason to stop the run.
                        let _ = out.write_all(&bytes).and_then(|_| out.flush());
                        wrote = true;
                    }
                    // The stream broke and the run is being joined again: one line, where the output stopped.
                    Event::Notice(text) => write_stderr_line(&format!("contextstream: {text}")),
                    // What the service says for the person and is no part of the output: a line of
                    // `run`'s own, where it came.
                    Event::Info(text) => {
                        if let Some(line) = said.line(text) {
                            write_stderr_line(&line);
                        }
                    }
                    // The files a call takes back, and the rest the receiver has no use for. A call
                    // that would bring it nothing it can use is stopped, as Ctrl-C stops one.
                    event => {
                        if let Some(take) = take.as_deref_mut() {
                            if !take.receive(event) {
                                stopper.stop();
                            }
                        }
                    }
                }
            }
            wrote
        };
        // A call that comes back for the run is a new call of the same tool with the same arguments.
        let call_again = || async {
            call_api(&client, &session, &tool, &arguments, Some(checkout.clone()))
                .await
                .map(|mut again| {
                    if let Some(take) = &take_again {
                        take_back::ask_in(&mut again, take);
                    }
                    again
                })
                .map_err(|refusal| refusal.reason())
        };
        let mut unmade = None;
        let (result, wrote) = tokio::join!(
            drive_run_noting(
                &call,
                snapshot,
                DELIVERY,
                events,
                stop,
                acknowledged,
                call_again,
                &mut unmade,
            ),
            writer
        );
        REMOTE_IN_FLIGHT.store(false, Ordering::SeqCst);
        // The session did not carry the call: nothing of it ran and nothing was shown.
        if on_session && unmade.is_some() && !wrote {
            continue;
        }
        if on_session {
            // This process makes no other call: its session ends with a closing frame.
            grant_session::Sessions::global().end_all().await;
        }
        seen.wrote = wrote;
        if let Some(take) = take {
            take.ended(&result, wrote);
        }
        let result = match result {
            Ok(Driven {
                mut frame,
                joined_call,
            }) => {
                // A run that was joined again is recorded under the call that got its result.
                let answered = joined_call.as_ref().unwrap_or(&data);
                // A call that ran on a session has no record at the API to look its failure up by.
                if joined_call.is_some() || !on_session {
                    mcp_tools::domains::hosted_tools::enrich_frame_diagnostics(
                        &client,
                        mcp_tools::domains::hosted_tools::call_id_of(answered),
                        config.workspace_id.as_deref(),
                        config.project_id.as_deref(),
                        mcp_tools::domains::hosted_tools::repo_key_of(answered),
                        &mut frame,
                    )
                    .await;
                }
                Ok(frame)
            }
            Err(failure) => Err(failure),
        };
        let remote = if options.remote_only {
            outcome_there(result, wrote)
        } else {
            outcome(result, wrote)
        };
        return match beside_its_own {
            true => remote.for_this_call_alone(),
            false => remote,
        };
    }
}

/// Why the service is not asked to run `command`, when a switch turns that off: the one that is set.
fn switched_off(command: &str) -> Option<String> {
    command_hints::off_switch(command).map(|switch| format!("hosted tools are off ({switch})"))
}

/// Stream output so a failure is visible while the check runs. If the host later
/// rejects the result, `outcome` explains the fallback after the streamed output.
const DELIVERY: Delivery = Delivery::Streamed;

/// The line said on stderr before the first byte of the run's output, when it is shown as it prints: also what
/// follows output that is not the result, which is a run here or, with `--remote-only`, an end with 78.
fn output_mark(delivery: Delivery, remote_only: bool) -> Option<&'static str> {
    (delivery == Delivery::Streamed).then_some(if remote_only {
        "contextstream: running remotely on MachineStream (output as it prints; without a result this ends with 78)"
    } else {
        "contextstream: running remotely on MachineStream (output as it prints; if the host does not stand by it, it runs here)"
    })
}

/// Why the service did not stand by the output it already sent.
fn refusal_reason(frame: &Value) -> String {
    frames::declined_reason(frame)
        .or_else(|| {
            ["refused", "refused_code"].into_iter().find_map(|key| {
                frame
                    .get(key)
                    .and_then(Value::as_str)
                    .and_then(frames::display_text)
            })
        })
        .unwrap_or_else(|| "the service did not finish it".to_string())
}

/// What the host says when a run's failure was its own (mcd's `environment` on the result): its detail, else its code.
/// None when the host names a program it lacks that this machine lacks too ([`missing_here_too`]), and when a run
/// that passed names a variable that is not set here either ([`unset_here_too`]).
fn host_fault(frame: &Value) -> Option<String> {
    let cause = frame.get("environment").filter(|cause| cause.is_object())?;
    if missing_here_too(cause, std::env::var_os("PATH").as_deref()) {
        return None;
    }
    let passed = frame.get("exit").and_then(Value::as_i64) == Some(0);
    if passed && unset_in_this_session(cause) {
        return None;
    }
    Some(match cause_in_words(cause) {
        Some(why) => format!("the host's fault, not your change: {why}"),
        None => "the host's fault, not your change".to_string(),
    })
}

/// The host's `cause` for a failure of its own, as it says it: its detail, else its code.
fn cause_in_words(cause: &Value) -> Option<String> {
    ["detail", "refused_code"].into_iter().find_map(|key| {
        cause
            .get(key)
            .and_then(Value::as_str)
            .and_then(frames::display_text)
    })
}

/// Whether the host's cause is a program it lacks (`command_missing`, "<name> is not on the host") that is not
/// installed here either. Running the command here would then meet the same gap, so the host's result stands. The
/// host finds such a name in the output of a failed run. A test suite that runs a missing program on purpose
/// ("bash: no-such-command-here-x: command not found") made a cargo test whose real failure was another test's run
/// here, on a machine with no cargo, and end with 127. On Windows, where names carry extensions, the host's word is
/// taken as before.
fn missing_here_too(cause: &Value, path_var: Option<&std::ffi::OsStr>) -> bool {
    if cfg!(windows) || cause.get("refused_code").and_then(Value::as_str) != Some("command_missing")
    {
        return false;
    }
    let Some(name) = cause
        .get("detail")
        .and_then(Value::as_str)
        .and_then(|detail| detail.strip_suffix(" is not on the host"))
    else {
        return false;
    };
    let plain = !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'));
    plain && path_var.is_some() && !installed_here(name, path_var)
}

/// Whether the host's cause is a variable it has not set (`env_var_needed`, "the run reads <NAME>, which the session
/// sets and the host doesn't") that is not set here either, as `may_be_set` says. The host is never told which
/// variables a session has, so it says this of every line of the output that calls one not set, and `go test -v`
/// prints such a line for each test it skips for want of an opt-in variable. A run that passed would skip the same
/// tests here, so its result stands.
fn unset_here_too(cause: &Value, may_be_set: impl Fn(&str) -> bool) -> bool {
    if cause.get("refused_code").and_then(Value::as_str) != Some("env_var_needed") {
        return false;
    }
    let Some(name) = cause
        .get("detail")
        .and_then(Value::as_str)
        .and_then(|detail| detail.strip_prefix("the run reads "))
        .and_then(|rest| rest.strip_suffix(", which the session sets and the host doesn't"))
    else {
        return false;
    };
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    plain && !may_be_set(name)
}

/// [`unset_here_too`], asked of this process and its folder.
fn unset_in_this_session(cause: &Value) -> bool {
    unset_here_too(cause, |name| {
        std::env::current_dir().map_or(true, |folder| may_be_set_here(name, &folder))
    })
}

/// The largest `.env` file read for a variable's name.
const MAX_ENV_FILE_BYTES: u64 = 256 * 1024;

/// Whether a command run in `folder` may have the variable `name`: this process has it, or a `.env` file in `folder`
/// or a folder above it, up to the top of the repository, names it. Test tools load those files themselves, and the
/// host has only the ones git tracks. They are read on this machine only: nothing of them is sent or shown.
fn may_be_set_here(name: &str, folder: &Path) -> bool {
    if std::env::var_os(name).is_some() {
        return true;
    }
    for folder in folder.ancestors() {
        if an_env_file_names(folder, name) {
            return true;
        }
        if folder.join(".git").exists() {
            break;
        }
    }
    false
}

/// Whether a `.env` file of `folder` (`.env`, `.env.local`, `.envrc`; not an example of one) gives `name` a value. One
/// that cannot be read, or is too large to be one, is taken as naming it.
fn an_env_file_names(folder: &Path, name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        let an_example = [".example", ".sample", ".template", ".dist"]
            .iter()
            .any(|end| file.ends_with(end));
        if !file.starts_with(".env") || an_example || !entry.path().is_file() {
            return false;
        }
        let small = entry
            .path()
            .metadata()
            .is_ok_and(|about| about.len() <= MAX_ENV_FILE_BYTES);
        let Some(text) = small
            .then(|| std::fs::read_to_string(entry.path()).ok())
            .flatten()
        else {
            return true;
        };
        text.lines().any(|line| {
            let line = line.trim_start();
            line.strip_prefix("export ")
                .map_or(line, str::trim_start)
                .strip_prefix(name)
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        })
    })
}

/// Why a `result` frame that says the command ran, and names no exit status, is no result.
const NO_EXIT: &str = "the service said that it ran, and not how it ended";

/// What the service's `result` frame (or the reason there is none) comes to, and whether output was already written.
fn outcome(result: Result<Value, NoResult>, wrote: bool) -> Remote {
    match result {
        Ok(frame) if says_it_ran(&frame) => match (host_fault(&frame), exit_status(&frame)) {
            // The output shown is not the verdict: the command runs here, after a last line that says why.
            (Some(said), _) => Remote::Here(Declined::of_a_doubt(said, &frame)),
            (None, Some(exit)) => ran(exit, &frame),
            // As where the stream was cut before the result.
            (None, None) if wrote => Remote::Broken(NO_EXIT.to_string()),
            (None, None) => Remote::Here(Declined::for_now(NO_EXIT)),
        },
        // Refused after its output was shown (mcd's checks after the run): the output does not count; it runs here.
        Ok(frame) if wrote => Remote::Here(Declined::of_frame(
            format!(
                "the host did not stand by the output above: {}",
                refusal_reason(&frame)
            ),
            &frame,
        )),
        Ok(frame) => Remote::Here(Declined::of_frame(
            frames::declined_reason(&frame)
                .map(|reason| frames::decline_explanation(&reason).to_string())
                .unwrap_or_else(|| "the service declined to run it".to_string()),
            &frame,
        )),
        Err(failure) if failure.stopped => Remote::Stopped,
        Err(failure) if wrote => Remote::Broken(failure.how()),
        Err(failure) => Remote::Here(Declined::for_now(failure.words())),
    }
}

/// [`outcome`] with `--remote-only`. No run here can settle a doubt the host has about its own run, so the run there
/// stands as it ended, whatever this machine has: a pass is a pass, and a failure has its own exit. The line says the
/// doubt ([`doubted_line`]), but for a pass that names a variable that is not set here either: the host only supposes
/// that this session sets it. A stream that was open and ended before a result is no refusal, whether or not output
/// came: the command may have run. Nor is an answer that is not believed: it did.
fn outcome_there(result: Result<Value, NoResult>, wrote: bool) -> Remote {
    match result {
        Ok(frame) if says_it_ran(&frame) => {
            let cause = frame.get("environment").filter(|cause| cause.is_object());
            match (exit_status(&frame), cause) {
                (Some(0), Some(cause)) if unset_in_this_session(cause) => ran(0, &frame),
                (Some(exit), Some(cause)) => {
                    let line = doubted_line(exit, &frame, cause);
                    // How long a run took that its host doubts is no time of the command. What it says of the next
                    // call is said to the calls without the flag alone, so it is what one of those would have been told.
                    let next =
                        host_fault(&frame).and_then(|said| Declined::of_a_doubt(said, &frame).next);
                    Remote::Doubted(exit, with_diagnostics(exit, &frame, line), next)
                }
                (Some(exit), None) => ran(exit, &frame),
                (None, cause) => Remote::Broken(match cause.and_then(cause_in_words) {
                    Some(why) => format!("{NO_EXIT}: {why}"),
                    None => NO_EXIT.to_string(),
                }),
            }
        }
        Err(failure)
            if !failure.stopped
                && (failure.ended.is_some() || failure.reason == type_check_inputs::UNHEARD) =>
        {
            Remote::Broken(failure.how())
        }
        result => outcome(result, wrote),
    }
}

/// Whether the service's `result` frame says that the command ran.
fn says_it_ran(frame: &Value) -> bool {
    frame.get("ran").and_then(Value::as_bool) == Some(true)
}

/// A run the service made and stands by: the command's own `exit`, the last line, and the receipt.
fn ran(exit: i32, frame: &Value) -> Remote {
    let line = ran_line(frame);
    let receipt = RemoteRunReceipt {
        written_at_ms: now_unix_ms(),
        cwd: String::new(),
        command: String::new(),
        exit,
        seconds: frame.get("seconds").and_then(Value::as_f64),
        ran_seconds: frame.get("ran_seconds").and_then(Value::as_f64),
        cached: frame.get("cache").and_then(Value::as_str) == Some("hit"),
        line: line.clone(),
        ran_here_because: None,
        hosted_output_shown: false,
        kept_here: false,
        not_run_because: None,
        stays_there: None,
    };
    Remote::Ran(exit, with_diagnostics(exit, frame, line), Some(receipt))
}

/// The last `line` of a run, after what the service found of its failures.
fn with_diagnostics(exit: i32, frame: &Value, line: String) -> String {
    let found = (exit != 0)
        .then(|| format_diagnostic_report(frame, ""))
        .flatten();
    match found {
        Some(found) => format!("{found}\n{line}"),
        None => line,
    }
}

/// The tool a cached entry describes, when this command can use it (a stream).
fn hosted_tool(cached: &CachedTool) -> Option<HostedTool> {
    if cached.transport != "stream" {
        return None;
    }
    Some(HostedTool {
        name: cached.name.clone(),
        title: None,
        description: String::new(),
        input_schema: serde_json::json!({"type": "object"}),
        annotations: None,
        transport: Transport::Stream,
        attachments: cached
            .attachments
            .iter()
            .filter(|name| name.as_str() == "checkout_snapshot")
            .map(|_| Attachment::CheckoutSnapshot)
            .collect(),
        command_hints: Some(cached.hints.clone()),
    })
}

/// The command's own exit status, from the service's `result` frame; `None` when it names none.
fn exit_status(frame: &Value) -> Option<i32> {
    let status = frame.get("exit")?.as_i64()?;
    Some(match status {
        0..=255 => status as i32,
        _ => 1,
    })
}

/// One line, after the output, that says where it ran and how long it took.
fn ran_line(frame: &Value) -> String {
    let seconds = frame.get("seconds").and_then(Value::as_f64);
    let cached = frame.get("cache").and_then(Value::as_str) == Some("hit");
    let ran_seconds = frame.get("ran_seconds").and_then(Value::as_f64);
    match (seconds, cached, ran_seconds) {
        (Some(seconds), true, Some(ran_s)) => format!(
            "[ran remotely: {seconds:.1} s, verified exact-tree cache hit (previously ran in {ran_s:.1} s; identical git tree and command, no rerun needed)]"
        ),
        (Some(seconds), true, None) => format!(
            "[ran remotely: {seconds:.1} s, verified exact-tree cache hit (identical git tree and command, no rerun needed)]"
        ),
        (Some(seconds), false, _) => format!("[ran remotely: {seconds:.1} s]"),
        (None, _, _) => "[ran remotely]".to_string(),
    }
}

/// [`ran_line`] of a run its host doubts, for a `cause` it names: also what that means for how the run ended, and the
/// host's word. A run can pass because it skipped what needs a variable, a service or a program the host lacks.
fn doubted_line(exit: i32, frame: &Value, cause: &Value) -> String {
    let ran = ran_line(frame);
    let doubt = if exit == 0 {
        "it passed, but may have skipped what the host lacks".to_string()
    } else {
        format!("exit {exit} may be the host's fault, not your change's")
    };
    let why = cause_in_words(cause).map_or_else(String::new, |why| format!(": {why}"));
    format!("{}; {doubt}{why}]", ran.trim_end_matches(']'))
}

/// The last line of a run that ends in `]`, with what the run made that is not on this machine, and how to have it here
/// (not to one who said that nothing is to run here). It stands inside the brackets, so that a `| tail -1` keeps it.
fn with_what_stays_there(said: String, what: Option<&str>, options: RunOptions) -> String {
    let (Some(ran), Some(what)) = (said.strip_suffix(']'), what) else {
        return said;
    };
    let how = match options.remote_only {
        true => "",
        false => ": to have them here, put CONTEXTSTREAM_HOSTED_TOOLS=off in front of the command",
    };
    format!("{ran}; {what} are there, not here{how}]")
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn receipt_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".contextstream"))
}

fn receipt_path_in(dir: &Path, command: &str) -> PathBuf {
    let digest = hex::encode(Sha256::digest(command.trim().as_bytes()));
    dir.join(format!("remote-run-receipt-{}.json", &digest[..16]))
}

fn write_remote_receipt(receipt: &RemoteRunReceipt) {
    if let Some(dir) = receipt_dir() {
        write_remote_receipt_in(&dir, receipt);
    }
}

/// Persist a remote-run receipt atomically under `dir`.
pub(crate) fn write_remote_receipt_in(dir: &Path, receipt: &RemoteRunReceipt) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = receipt_path_in(dir, &receipt.command);
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(receipt) else {
        return;
    };
    let tmp = dir.join(format!(
        ".remote-run-receipt-{}-{}.tmp",
        std::process::id(),
        now_unix_ms()
    ));
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
    else {
        return;
    };
    if file.write_all(&bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    drop(file);
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub(crate) fn take_remote_receipt_in(
    dir: &Path,
    command: &str,
    cwd: &str,
    now_ms: u64,
) -> Option<RemoteRunReceipt> {
    let path = receipt_path_in(dir, command);
    if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let raw = std::fs::read(&path).ok()?;
    let receipt: RemoteRunReceipt = serde_json::from_slice(&raw).ok()?;
    let age = now_ms.saturating_sub(receipt.written_at_ms);
    if age > RECEIPT_MAX_AGE_MS {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    if !cwd.is_empty() && !receipt.cwd.is_empty() {
        let receipt_path = Path::new(&receipt.cwd);
        let hook_path = Path::new(cwd);
        if receipt_path != hook_path
            && !receipt_path.starts_with(hook_path)
            && !hook_path.starts_with(receipt_path)
        {
            return None;
        }
    }
    let _ = std::fs::remove_file(&path);
    Some(receipt)
}

/// Extract inner command string(s) wrapped by `... run --tool <tool> -- <quoted_cmd>`
/// in a shell command executed by Claude Code's Bash tool.
pub(crate) fn extract_run_commands(shell_command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = shell_command;
    while let Some(idx) = rest.find(" run --tool ") {
        let after_tool_flag = &rest[idx + " run --tool ".len()..];
        let Some((_, after_tool)) = take_shell_word(after_tool_flag.trim_start()) else {
            rest = after_tool_flag;
            continue;
        };
        let after_tool = after_tool.trim_start();
        let Some(after_sep) = after_tool.strip_prefix("--") else {
            rest = after_tool;
            continue;
        };
        let Some(after_sep) = after_sep
            .strip_prefix(' ')
            .or_else(|| after_sep.strip_prefix('\t'))
        else {
            rest = after_tool;
            continue;
        };
        if let Some((cmd, tail)) = take_shell_word(after_sep.trim_start()) {
            if !cmd.trim().is_empty() {
                out.push(cmd);
            }
            rest = tail;
        } else {
            break;
        }
    }
    out
}

/// Parse one POSIX shell word (supporting adjacent `'...'`, `"..."`, and backslash escapes)
/// and return `(unquoted_word, remaining_slice)`.
fn take_shell_word(input: &str) -> Option<(String, &str)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return None;
    }
    let mut i = 0;
    let mut word = String::new();
    while i < len {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'<' | b'>' => break,
            b'\'' => {
                i += 1;
                let start = i;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                if i >= len {
                    return None;
                }
                word.push_str(&input[start..i]);
                i += 1;
            }
            b'"' => {
                i += 1;
                while i < len && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 1;
                    }
                    let ch = input[i..].chars().next()?;
                    word.push(ch);
                    i += ch.len_utf8();
                }
                if i >= len {
                    return None;
                }
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= len {
                    return None;
                }
                let ch = input[i..].chars().next()?;
                word.push(ch);
                i += ch.len_utf8();
            }
            _ => {
                let ch = input[i..].chars().next()?;
                word.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    if i == 0 {
        None
    } else {
        Some((word, &input[i..]))
    }
}

/// Format a concise user-facing banner for Claude Code's `systemMessage` field
/// (shown outside collapsed Bash output).
pub(crate) fn format_user_notice(receipt: &RemoteRunReceipt) -> String {
    if let Some(why) = receipt.not_run_because.as_deref() {
        return format!("MachineStream: not run: {why} (exit {})", receipt.exit);
    }
    if let Some(reason) = receipt.ran_here_because.as_deref() {
        return format!(
            "MachineStream: not used ({reason}); ran here (exit {})",
            receipt.exit
        );
    }
    let timing = match (receipt.seconds, receipt.cached, receipt.ran_seconds) {
        (Some(s), true, Some(ran_s)) => format!(
            "ran remotely in {s:.1} s (verified exact-tree cache hit; previously ran in {ran_s:.1} s)"
        ),
        (Some(s), true, None) => format!("ran remotely in {s:.1} s (verified exact-tree cache hit)"),
        (Some(s), false, _) => format!("ran remotely in {s:.1} s"),
        (None, true, _) => "ran remotely (verified exact-tree cache hit)".to_string(),
        (None, false, _) => "ran remotely".to_string(),
    };
    let exit = match receipt.exit {
        0 => String::new(),
        exit => format!(" (exit {exit})"),
    };
    let there = receipt.stays_there.as_deref();
    let there = there.map_or_else(String::new, |what| format!("; {what} are there, not here"));
    format!("MachineStream: {timing}{exit}{there}")
}

/// Extract a `[ran remotely...]` line directly from tool output when no local
/// receipt file is present.
pub(crate) fn extract_ran_remotely_line(text: &str) -> Option<String> {
    let start = text.rfind("[ran remotely")?;
    let tail = &text[start..];
    let end = tail.find(']')?;
    Some(tail[..=end].to_string())
}

fn extract_hook_output_text(input: &Value) -> String {
    let mut parts = Vec::new();
    for key in [
        "tool_response",
        "response",
        "output",
        "stdout",
        "stderr",
        "error",
        "tool_error",
    ] {
        match input.get(key) {
            Some(Value::String(s)) if !s.is_empty() => parts.push(s.as_str()),
            Some(Value::Object(map)) => {
                for sub in ["stdout", "stderr", "output", "text", "error"] {
                    if let Some(s) = map.get(sub).and_then(Value::as_str) {
                        if !s.is_empty() {
                            parts.push(s);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// Inspect a finished Claude Code `Bash` hook payload for `contextstream-mcp run`
/// invocations and return `(system_message_for_user, optional_additional_context_for_agent)`.
///
/// The `system_message` is always shown outside Claude Code's collapsed Bash output
/// so the user immediately sees that MachineStream ran the check remotely.
/// `additional_context` is emitted when the command's output does not already contain
/// `[ran remotely` (for example, when `2>&1 | grep ... | head` filtered out stderr).
pub(crate) fn remote_run_hook_feedback(
    input: &Value,
    command: &str,
    cwd: &str,
) -> Option<(String, Option<String>)> {
    let dir = receipt_dir();
    remote_run_hook_feedback_in(input, command, cwd, dir.as_deref(), now_unix_ms())
}

pub(crate) fn remote_run_hook_feedback_in(
    input: &Value,
    command: &str,
    cwd: &str,
    dir: Option<&Path>,
    now_ms: u64,
) -> Option<(String, Option<String>)> {
    let inner_cmds = extract_run_commands(command);
    if inner_cmds.is_empty() {
        return None;
    }
    let output_text = extract_hook_output_text(input);
    let output_shows_remote = output_text.contains("[ran remotely");

    let mut receipts = Vec::new();
    if let Some(dir) = dir {
        for inner in &inner_cmds {
            if let Some(receipt) = take_remote_receipt_in(dir, inner, cwd, now_ms) {
                receipts.push(receipt);
            }
        }
    }

    if !receipts.is_empty() {
        let user_msg = receipts
            .iter()
            .map(format_user_notice)
            .collect::<Vec<_>>()
            .join(" · ");
        // A hosted run that was dropped and run again here is said every
        // time: the command's own line about it may have been cut by a pipe,
        // and what the hosted run printed before it was dropped is still in
        // the output.
        let ran_here: Vec<String> = receipts
            .iter()
            .filter_map(|receipt| {
                if let Some(why) = receipt.not_run_because.as_deref() {
                    let shown = if receipt.hosted_output_shown {
                        " The output holds what the hosted run printed before it was dropped: it does not count."
                    } else {
                        ""
                    };
                    return Some(format!(
                        "`{}` was not run, neither by the hosted runner nor on this machine: {why}. Nothing ran, so its exit {} is not a build or test result.{shown}",
                        receipt.command, receipt.exit
                    ));
                }
                let reason = receipt.ran_here_because.as_deref()?;
                let shown = if receipt.hosted_output_shown {
                    " The output holds what the hosted run printed before it was dropped, then the run on this machine: only the later part counts."
                } else {
                    ""
                };
                let next = if receipt.kept_here {
                    "This command will run here for the next day; do not run it again to check."
                } else {
                    "Its result stands; do not run it again to check."
                };
                Some(format!(
                    "The hosted runner did not complete `{}` ({reason}), so it ran on this machine instead: exit {}.{shown} {next}",
                    receipt.command, receipt.exit
                ))
            })
            .collect();
        let agent_ctx = if !ran_here.is_empty() {
            Some(ran_here.join(" "))
        } else if output_shows_remote {
            None
        } else {
            let lines = receipts
                .iter()
                .map(|r| r.line.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let files = match receipts.iter().any(|receipt| receipt.stays_there.is_some()) {
                true => " or need those files here",
                false => "",
            };
            Some(format!(
                "MachineStream ran this check remotely ({lines}). Do not rerun locally unless you changed code{files}."
            ))
        };
        return Some((user_msg, agent_ctx));
    }

    // Fallback when no receipt file was present: parse `[ran remotely...]` from tool output.
    let line = extract_ran_remotely_line(&output_text)?;
    let trimmed = line.trim_start_matches('[').trim_end_matches(']').trim();
    let user_msg = format!("MachineStream: {trimmed}");
    Some((user_msg, None))
}

/// The first program `command` would run that is not installed here, when
/// that can be told with confidence. `None` when every program it runs is
/// here, and when the line is beyond a simple reading of it: then it runs here
/// as it always did. Not on Windows, where it runs with cmd. A local queue
/// wrapper among `wrappers` is read past to the program it runs.
fn missing_program(command: &str, wrappers: &[String]) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    // bash reads functions from these before the command, and a name may be one of them.
    if std::env::var_os("BASH_ENV").is_some_and(|value| !value.is_empty())
        || std::env::vars_os().any(|(name, _)| name.to_string_lossy().starts_with("BASH_FUNC_"))
    {
        return None;
    }
    missing_program_in(command, wrappers, std::env::var_os("PATH").as_deref())
}

/// [`missing_program`], with `PATH` given: every step of the line must be
/// read, or nothing is said.
fn missing_program_in(
    command: &str,
    wrappers: &[String],
    path_var: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let mut programs = Vec::new();
    for step in shell_steps(command)? {
        programs.extend(step_programs(&step, wrappers)?);
    }
    programs
        .into_iter()
        .find(|program| !installed_here(program, path_var))
}

/// Whether `program` can be run here: when it names a path, an absolute one
/// that exists (a relative one is taken as there); else a file in a folder of
/// `path_var`. A relative folder in `PATH`, or no `PATH`, is taken as holding it.
fn installed_here(program: &str, path_var: Option<&std::ffi::OsStr>) -> bool {
    if program.contains('/') {
        let path = Path::new(program);
        return !path.is_absolute() || path.exists();
    }
    let Some(path_var) = path_var else {
        return true;
    };
    std::env::split_paths(path_var)
        .any(|folder| !folder.is_absolute() || folder.join(program).is_file())
}

/// bash's builtins: a step that starts with one runs no program by its name.
const SHELL_BUILTINS: &[&str] = &[
    ":",
    ".",
    "[",
    "alias",
    "bg",
    "bind",
    "break",
    "builtin",
    "caller",
    "cd",
    "command",
    "compgen",
    "complete",
    "compopt",
    "continue",
    "declare",
    "dirs",
    "disown",
    "echo",
    "enable",
    "eval",
    "exec",
    "exit",
    "export",
    "false",
    "fc",
    "fg",
    "getopts",
    "hash",
    "help",
    "history",
    "jobs",
    "kill",
    "let",
    "local",
    "logout",
    "mapfile",
    "popd",
    "printf",
    "pushd",
    "pwd",
    "read",
    "readarray",
    "readonly",
    "return",
    "set",
    "shift",
    "shopt",
    "source",
    "suspend",
    "test",
    "times",
    "trap",
    "true",
    "type",
    "typeset",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "wait",
];

/// bash's reserved words: a step that starts with one is beyond this reading.
const SHELL_KEYWORDS: &[&str] = &[
    "!", "[[", "]]", "{", "}", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while",
];

/// A word of a command line, as the shell reads it.
#[derive(Debug, Default)]
struct ShellWord {
    /// Its text, its quotes taken off.
    text: String,
    /// The shell could make something else of it: a `$`, a glob, a brace, a leading `~`.
    expands: bool,
    /// A quote or an escape was met in it.
    quoted: bool,
    /// The bytes of `text` before its first quote or escape: an assignment's `=` is among them.
    bare: usize,
}

impl ShellWord {
    /// `NAME=value` (or `NAME+=value`), its name and `=` unquoted.
    fn is_assignment(&self) -> bool {
        self.text[..self.bare]
            .split_once('=')
            .is_some_and(|(name, _)| {
                let name = name.strip_suffix('+').unwrap_or(name);
                name.bytes()
                    .next()
                    .is_some_and(|first| !first.is_ascii_digit())
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
    }
}

/// The steps of a command line being read, and the word being read.
#[derive(Default)]
struct StepReader {
    steps: Vec<Vec<ShellWord>>,
    step: Vec<ShellWord>,
    word: Option<ShellWord>,
    /// A redirection was read: the next word is its target, no word of the command.
    target: bool,
}

impl StepReader {
    fn word(&mut self) -> &mut ShellWord {
        self.word.get_or_insert_with(ShellWord::default)
    }

    fn push(&mut self, ch: char) {
        let word = self.word();
        word.text.push(ch);
        if !word.quoted {
            word.bare = word.text.len();
        }
    }

    fn push_quoted(&mut self, ch: char) {
        let word = self.word();
        word.quoted = true;
        word.text.push(ch);
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take() {
            if !std::mem::take(&mut self.target) {
                self.step.push(word);
            }
        }
    }

    fn redirect(&mut self) -> Option<()> {
        self.end_word();
        if self.target {
            return None;
        }
        self.target = true;
        Some(())
    }

    fn end_step(&mut self) -> Option<()> {
        self.end_word();
        if self.target {
            return None;
        }
        let step = std::mem::take(&mut self.step);
        if !step.is_empty() {
            self.steps.push(step);
        }
        Some(())
    }
}

/// The steps of a command line (what `&&`, `||`, `;`, `&`, `|` and a newline
/// separate), each as its words, its redirections taken out. `None` for a
/// line beyond this simple reading: a subshell, a group, a substitution, a
/// here-document, a comment, an unclosed quote.
fn shell_steps(line: &str) -> Option<Vec<Vec<ShellWord>>> {
    let mut reader = StepReader::default();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' => reader.end_word(),
            ';' if chars.peek() == Some(&';') => return None,
            '\n' | ';' => reader.end_step()?,
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                reader.redirect()?;
            }
            '&' | '|' => {
                if matches!(
                    (ch, chars.peek()),
                    ('&', Some('&')) | ('|', Some('|' | '&'))
                ) {
                    chars.next();
                }
                reader.end_step()?;
            }
            '>' | '<' => {
                // A descriptor's number just before it is the redirection's own.
                if reader.word.as_ref().is_some_and(|word| {
                    !word.quoted
                        && !word.text.is_empty()
                        && word.text.bytes().all(|b| b.is_ascii_digit())
                }) {
                    reader.word = None;
                }
                match (ch, chars.peek()) {
                    ('<', Some('<' | '(')) | ('>', Some('(')) => return None,
                    ('>', Some('>' | '&' | '|')) | ('<', Some('&' | '>')) => {
                        chars.next();
                    }
                    _ => {}
                }
                reader.redirect()?;
            }
            '\'' => {
                reader.word().quoted = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        inner => reader.push_quoted(inner),
                    }
                }
            }
            '"' => {
                reader.word().quoted = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '`' => return None,
                        '$' if matches!(chars.peek(), Some('(')) => return None,
                        '$' => {
                            reader.word().expands = true;
                            reader.push_quoted('$');
                        }
                        '\\' => match chars.next()? {
                            '\n' => {}
                            escaped @ ('$' | '`' | '"' | '\\') => reader.push_quoted(escaped),
                            other => {
                                reader.push_quoted('\\');
                                reader.push_quoted(other);
                            }
                        },
                        inner => reader.push_quoted(inner),
                    }
                }
            }
            '\\' => match chars.next()? {
                // The line goes on.
                '\n' => {}
                escaped => reader.push_quoted(escaped),
            },
            '$' if matches!(chars.peek(), Some('(' | '{' | '\'' | '"')) => return None,
            '`' | '(' | ')' => return None,
            '#' if reader.word.is_none() => return None,
            '$' | '*' | '?' | '[' | '{' | '}' => {
                reader.word().expands = true;
                reader.push(ch);
            }
            '~' if reader.word.is_none() => {
                reader.word().expands = true;
                reader.push(ch);
            }
            other => reader.push(other),
        }
    }
    reader.end_step()?;
    Some(reader.steps)
}

/// The programs one step runs by name or by path: its first word after its
/// assignments, and the command an `env` or a `timeout` in front of it runs, or
/// the local queue wrapper among `wrappers` that is its first word, the
/// wrapper too.
/// None for a builtin (`cd`, `echo`, `export`, ...). `None` for a step beyond
/// this reading: a reserved word (`if`, `for`, `{`, ...), a program word the
/// shell would expand, a wrapper's option this does not know.
fn step_programs(words: &[ShellWord], wrappers: &[String]) -> Option<Vec<String>> {
    let mut programs = Vec::new();
    let mut rest = words;
    loop {
        let start = rest.iter().take_while(|word| word.is_assignment()).count();
        // A step that sets its own PATH finds its program where this one does not look.
        if rest[..start].iter().any(|word| {
            word.text[..word.bare].starts_with("PATH=")
                || word.text[..word.bare].starts_with("PATH+=")
        }) {
            return None;
        }
        let Some((first, after)) = rest[start..].split_first() else {
            return Some(programs);
        };
        let text = first.text.as_str();
        if SHELL_KEYWORDS.contains(&text) {
            return None;
        }
        if SHELL_BUILTINS.contains(&text) {
            return Some(programs);
        }
        if first.expands || text.is_empty() {
            return None;
        }
        programs.push(text.to_string());
        rest = match text.rsplit('/').next().unwrap_or(text) {
            "env" => after_env(after)?,
            "timeout" => after_timeout(after)?,
            // A wrapper stands in front of the step's command, as the hook and `run` read one: a
            // listed name after it (`queue-slot cargo clippy`, `cargo` listed) is that command.
            name if programs.len() == 1 && wrappers.iter().any(|wrapper| wrapper == name) => {
                after_queue_wrapper(after)?
            }
            _ => return Some(programs),
        };
    }
}

/// What a local queue wrapper runs: the words after it, which start with the
/// command (it takes no options, and runs its first word as a program).
fn after_queue_wrapper(words: &[ShellWord]) -> Option<&[ShellWord]> {
    match words.first() {
        Some(word) if word.text.starts_with('-') || word.is_assignment() => None,
        _ => Some(words),
    }
}

/// What `env` runs: the words after its options (its assignments are read as a step's).
fn after_env(words: &[ShellWord]) -> Option<&[ShellWord]> {
    let mut rest = words;
    while let Some((word, after)) = rest.split_first() {
        match word.text.as_str() {
            "-i" | "--ignore-environment" | "-" => rest = after,
            "-u" | "--unset" => rest = after.get(1..)?,
            "--" => return Some(after),
            option if option.starts_with("--unset=") || option.starts_with("-u") => rest = after,
            option if option.starts_with('-') => return None,
            _ => break,
        }
    }
    Some(rest)
}

/// What `timeout` runs: the words after its options and its duration.
fn after_timeout(words: &[ShellWord]) -> Option<&[ShellWord]> {
    let mut rest = words;
    loop {
        let (word, after) = rest.split_first()?;
        match word.text.as_str() {
            "-k" | "-s" | "--kill-after" | "--signal" => rest = after.get(1..)?,
            "-v" | "--verbose" | "--preserve-status" | "--foreground" => rest = after,
            "--" => {
                rest = after;
                break;
            }
            option
                if option.starts_with("--kill-after=")
                    || option.starts_with("--signal=")
                    || option.starts_with("-k")
                    || option.starts_with("-s") =>
            {
                rest = after
            }
            option if option.starts_with('-') => return None,
            _ => break,
        }
    }
    rest.get(1..)
}

/// The shell a command runs with here, outside Windows: bash, the shell the
/// host, ContextCode's own fallback and mc-pilot run it with. With sh (dash on
/// most Linux) a command written for bash failed here and passed everywhere
/// else.
const LOCAL_SHELL: &str = "bash";

/// Run the command here, in `cwd`, as a shell would: its own streams, its own exit status.
pub fn run_here(command: &str, cwd: &Path) -> i32 {
    run_here_with(LOCAL_SHELL, command, cwd)
}

fn run_here_with(local_shell: &str, command: &str, cwd: &Path) -> i32 {
    let mut shell = if cfg!(windows) {
        let mut shell = std::process::Command::new("cmd");
        shell.arg("/C").arg(command);
        shell
    } else {
        let mut shell = std::process::Command::new(local_shell);
        shell.arg("-c").arg(command);
        shell
    };
    match shell.current_dir(cwd).status() {
        Ok(status) => status_code(status),
        // The folder is there, so it is the shell that is missing: say so and
        // run nothing. sh in its place would read some commands differently.
        Err(error)
            if !cfg!(windows) && error.kind() == std::io::ErrorKind::NotFound && cwd.is_dir() =>
        {
            write_stderr_line(&missing_shell_message(local_shell));
            127
        }
        Err(error) => {
            eprintln!("contextstream: could not run it here: {error}");
            127
        }
    }
}

/// What is said when the shell a command runs with here is not installed.
fn missing_shell_message(local_shell: &str) -> String {
    format!(
        "contextstream: {local_shell} is not installed here, so the command was not run. \
         It runs with {local_shell} wherever else it runs; install {local_shell} \
         (sh would read some commands differently)."
    )
}

#[cfg(unix)]
fn status_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

#[cfg(not(unix))]
fn status_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// Test seam: a host too busy to start the thread that waits for the stop
/// signals, and a count of the times they were watched.
#[cfg(test)]
mod stop_seam {
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};

    /// How many times the stop signals were watched (`StopSignals::watch`).
    pub(super) static WATCHES: AtomicUsize = AtomicUsize::new(0);

    static HELD: Mutex<bool> = Mutex::new(false);
    static LET_GO: Condvar = Condvar::new();

    /// Until the returned guard is dropped, a watcher thread waits before it
    /// does anything.
    pub(super) fn hold_watchers() -> HeldWatchers {
        *HELD.lock().unwrap() = true;
        HeldWatchers
    }

    pub(super) struct HeldWatchers;

    impl Drop for HeldWatchers {
        fn drop(&mut self) {
            *HELD.lock().unwrap() = false;
            LET_GO.notify_all();
        }
    }

    pub(super) fn wait_while_watchers_are_held() {
        let mut held = HELD.lock().unwrap();
        while *held {
            held = LET_GO.wait(held).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Why a command runs here, when that says nothing about the next call.
    fn for_now(reason: String) -> Declined {
        Declined::for_now(reason)
    }

    /// The stream of a remote run opens as soon as `stop_on_signal` returns,
    /// and a signal that comes once it is open must close it with a closing
    /// frame. Here the thread that waits for the signals does not start
    /// until after the call, as on a busy host: the signals must be watched
    /// by the time the call returns all the same, or such a signal ends the
    /// process as the system ends it, and the service keeps the run going.
    #[tokio::test]
    async fn the_stop_signals_are_watched_before_a_late_watcher_thread_starts() {
        let watched_before = stop_seam::WATCHES.load(Ordering::SeqCst);
        let held = stop_seam::hold_watchers();
        let (_, stop) = stop_on_signal();
        let watched = stop_seam::WATCHES.load(Ordering::SeqCst) - watched_before;
        drop(held);
        // No remote run is in flight in this test process any more.
        REMOTE_IN_FLIGHT.store(false, Ordering::SeqCst);
        drop(stop);
        assert_eq!(
            watched, 1,
            "the stream would open with no stop signal watched"
        );
    }

    /// Each text once, twenty of them at most in one call, then one line for all the rest.
    #[test]
    fn what_the_service_says_is_shown_once_and_no_more_than_twenty_lines_of_it() {
        let mut said = Said::default();
        assert_eq!(
            said.line("this machine lacks libpq.so.5".to_string()),
            Some("contextstream: this machine lacks libpq.so.5".to_string())
        );
        assert_eq!(said.line("this machine lacks libpq.so.5".to_string()), None);
        for note in 2..=SAID_MOST {
            assert_eq!(
                said.line(format!("note {note}")),
                Some(format!("contextstream: note {note}"))
            );
        }
        assert_eq!(
            said.line("one more".to_string()),
            Some(
                "contextstream: the service said more than these 20 lines, and the rest is left \
                 out"
                .to_string()
            )
        );
        assert_eq!(said.line("and another".to_string()), None);
        // One that was shown is still not said again, nor counted as more.
        assert_eq!(said.line("note 2".to_string()), None);
        // Another call starts again.
        assert!(Said::default().line("one more".to_string()).is_some());
    }

    #[test]
    fn credit_fallback_explains_the_local_run() {
        assert_eq!(out_of_credits_line(), "contextstream: Your account is out of Context Credits for remote checks. Running the command locally. Add credits at https://contextstream.io/account/billing");
    }

    #[test]
    fn the_commands_own_status_is_the_services() {
        assert_eq!(exit_status(&json!({"exit": 0})), Some(0));
        assert_eq!(exit_status(&json!({"exit": 101})), Some(101));
        assert_eq!(exit_status(&json!({"exit": 255})), Some(255));
        assert_eq!(exit_status(&json!({"exit": 256})), Some(1));
        assert_eq!(exit_status(&json!({"exit": -1})), Some(1));
        // One that is not named is not a success.
        assert_eq!(exit_status(&json!({})), None);
        assert_eq!(exit_status(&json!({"exit": null})), None);
    }

    /// Mark streamed output so the caller knows when it can see failures and when a local retry may follow.
    #[test]
    fn the_output_comes_as_it_prints_under_a_mark_that_says_so() {
        assert_eq!(DELIVERY, Delivery::Streamed);
        for (remote_only, then) in [
            (false, "if the host does not stand by it, it runs here)"),
            (true, "without a result this ends with 78)"),
        ] {
            let mark =
                output_mark(DELIVERY, remote_only).expect("a streamed run's output is marked");
            assert!(mark.starts_with("contextstream: "), "{mark}");
            assert!(mark.contains("as it prints"), "{mark}");
            // the last line is not always the verdict: after a run the host does not stand by, the command runs here
            assert!(!mark.contains("the verdict is the last line"), "{mark}");
            assert!(mark.ends_with(then), "{mark}");
            assert_eq!(output_mark(Delivery::Buffered, remote_only), None);
        }
    }

    /// When the host says a failure was its own (mcd's `environment` on a streamed result), the last line says so and
    /// the command runs here: the output already shown is not the verdict.
    #[test]
    fn a_failure_the_host_calls_its_own_is_said_to_be_the_hosts_and_runs_here() {
        let frame = json!({"ran": true, "exit": 1, "seconds": 3.2, "environment": {
            "refused_code": "host_oom", "detail": "the host ran out of memory during the run", "stage": "after the run"}});
        match outcome(Ok(frame), true) {
            Remote::Here(Declined {
                reason: said,
                next: None,
            }) => {
                assert!(
                    said.starts_with("the host's fault, not your change"),
                    "{said}"
                );
                assert!(
                    said.contains("the host ran out of memory during the run"),
                    "{said}"
                );
            }
            other => panic!("{other:?}"),
        }
        // with no detail, its code
        let frame = json!({"ran": true, "exit": 1, "environment": {"refused_code": "host_disk"}});
        assert_eq!(
            outcome(Ok(frame), true),
            Remote::Here(for_now(
                "the host's fault, not your change: host_disk".to_string()
            ))
        );
        // and with nothing in it, the words alone
        let frame = json!({"ran": true, "exit": 1, "environment": {}});
        assert_eq!(
            outcome(Ok(frame), false),
            Remote::Here(for_now("the host's fault, not your change".to_string()))
        );
    }

    /// A program the host says it lacks, that this machine lacks too, is no difference between the two: the host's
    /// result stands, and the command does not run here.
    #[test]
    fn a_program_missing_on_the_host_and_here_too_leaves_the_hosts_result_standing() {
        let frame = json!({"ran": true, "exit": 101, "seconds": 27.3, "environment": {
            "refused_code": "command_missing", "refused_class": "repo",
            "detail": "no-such-command-here-x is not on the host"}});
        match outcome(Ok(frame), true) {
            Remote::Ran(101, _, _) => {}
            other => panic!("{other:?}"),
        }
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("jq"), "").unwrap();
        let path = std::env::join_paths([folder.path()]).unwrap();
        let named = |detail: &str| json!({"refused_code": "command_missing", "refused_class": "repo", "detail": detail});
        // Here too: no difference.
        assert!(missing_here_too(
            &named("no-such-command-here-x is not on the host"),
            Some(&path)
        ));
        // Here and not there: the host's gap, so it runs here as before.
        assert!(!missing_here_too(
            &named("jq is not on the host"),
            Some(&path)
        ));
        // A name the host could not give, another cause, or no PATH: the host's word as before.
        assert!(!missing_here_too(
            &named("a tool the command needs is not on the host"),
            Some(&path)
        ));
        assert!(!missing_here_too(
            &json!({"refused_code": "host_oom", "detail": "x is not on the host"}),
            Some(&path)
        ));
        assert!(!missing_here_too(
            &named("no-such-command-here-x is not on the host"),
            None
        ));
    }

    /// A run that passed printed that a variable is not set (a test it skipped), and it is not set here either: the
    /// pass stands, and the command does not run a second time here.
    #[test]
    fn a_pass_stands_when_the_variable_it_names_is_not_set_here_either() {
        let named = |name: &str, exit: i64| {
            json!({"ran": true, "exit": exit, "seconds": 383.3, "environment": {
                "refused_code": "env_var_needed", "refused_class": "repo", "stage": "after the run",
                "detail": format!("the run reads {name}, which the session sets and the host doesn't")}})
        };
        const NOT_SET: &str = "CONTEXTSTREAM_NOT_SET_IN_ANY_TEST";
        match outcome(Ok(named(NOT_SET, 0)), true) {
            Remote::Ran(0, line, Some(_)) => assert!(line.starts_with("[ran remotely"), "{line}"),
            other => panic!("{other:?}"),
        }
        // Set here: the tests it skipped may run here, so it runs here, and the line is true.
        match outcome(Ok(named("PATH", 0)), true) {
            Remote::Here(Declined { reason, .. }) => {
                assert!(
                    reason.contains("the run reads PATH, which the session sets"),
                    "{reason}"
                );
            }
            other => panic!("{other:?}"),
        }
        // A run that failed runs here as before, set here or not.
        for name in [NOT_SET, "PATH"] {
            let failed = outcome(Ok(named(name, 1)), true);
            assert!(matches!(failed, Remote::Here(_)), "{failed:?}");
        }
        // A name the host could not give, or another cause: the host's word as before.
        let unset = |_: &str| false;
        assert!(unset_here_too(&named(NOT_SET, 0)["environment"], unset));
        assert!(!unset_here_too(&named("?", 0)["environment"], unset));
        assert!(!unset_here_too(
            &json!({"refused_code": "service_needed", "detail": named(NOT_SET, 0)["environment"]["detail"]}),
            unset
        ));
        assert!(!unset_here_too(
            &json!({"refused_code": "env_var_needed"}),
            unset
        ));
    }

    /// A `.env` file beside the command, or above it in its repository, may set the variable for the test tool.
    #[test]
    fn a_variable_a_dotenv_file_names_may_be_set_here() {
        const NAME: &str = "CONTEXTSTREAM_NOT_SET_IN_ANY_TEST";
        let outside = tempfile::tempdir().unwrap();
        let top = outside.path().join("repo");
        let deep = top.join("packages/api");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(top.join(".git")).unwrap();
        let write = |folder: &Path, file: &str, text: &str| {
            std::fs::write(folder.join(file), text).unwrap();
        };
        assert!(!may_be_set_here(NAME, &deep));
        // Above the repository, an example, a comment, another name that begins the same: none sets it.
        write(outside.path(), ".env", &format!("{NAME}=1\n"));
        write(&deep, ".env.example", &format!("{NAME}=1\n"));
        write(&deep, ".env", &format!("# {NAME}=1\n{NAME}_TOO=1\n"));
        assert!(!may_be_set_here(NAME, &deep));
        for (folder, file, text) in [
            (&deep, ".env.local", format!("A=1\n{NAME}=postgres://x\n")),
            (&top, ".envrc", format!("  export  {NAME}=1\n")),
            (&top, ".env", format!("{NAME} = \"1\"\n")),
        ] {
            write(folder, file, &text);
            assert!(may_be_set_here(NAME, &deep), "{file}: {text}");
            std::fs::remove_file(folder.join(file)).unwrap();
            assert!(!may_be_set_here(NAME, &deep), "{file} is gone");
        }
        // One too large to be read is taken as naming it.
        write(
            &top,
            ".env.test",
            &"x".repeat(MAX_ENV_FILE_BYTES as usize + 1),
        );
        assert!(may_be_set_here(NAME, &deep));
    }

    /// Several words after `run --` are one command's words, each with its text; one word is a shell line.
    #[test]
    #[cfg(not(windows))]
    fn the_words_after_run_keep_their_text() {
        let line =
            |words: &[&str]| command_line(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        assert_eq!(
            line(&["go", "test", "-run", "^(TestA|TestB)$", "./internal/x"]),
            "go test -run '^(TestA|TestB)$' ./internal/x"
        );
        // Nothing the shell reads anything into: the line is the words, as before.
        assert_eq!(
            line(&["cargo", "test", "-p", "api", "--", "--nocapture", "a::b"]),
            "cargo test -p api -- --nocapture a::b"
        );
        // One word is a line of the shell's, as the hook passes it.
        assert_eq!(
            line(&["cd x && npm test | tail -5"]),
            "cd x && npm test | tail -5"
        );
        assert_eq!(
            line(&["FOO=a b", "BAR=1", "npm", "test", "X=a b", "it's", ""]),
            "FOO='a b' BAR=1 npm test 'X=a b' 'it'\\''s' ''"
        );
    }

    #[test]
    fn a_run_the_host_stands_by_is_its_exit_and_the_ran_line() {
        let frame = json!({"ran": true, "exit": 101, "seconds": 4.26, "environment": null});
        match outcome(Ok(frame), true) {
            Remote::Ran(101, line, Some(receipt)) => {
                assert_eq!(line, "[ran remotely: 4.3 s]");
                assert_eq!(receipt.exit, 101);
                assert!(!receipt.cached);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(
            outcome(Ok(json!({"ran": false})), true),
            Remote::Here(for_now(
                "the host did not stand by the output above: the service did not finish it"
                    .to_string()
            ))
        );
        assert_eq!(
            outcome(Ok(json!({"ran": false})), false),
            Remote::Here(for_now("the service declined to run it".to_string()))
        );
        let gone = NoResult {
            reason: "gone".to_string(),
            ended: None,
            not_joined: None,
            stopped: false,
        };
        assert_eq!(
            outcome(Err(gone.clone()), true),
            Remote::Broken("gone".to_string())
        );
        assert_eq!(
            outcome(Err(gone), false),
            Remote::Here(for_now("gone".to_string()))
        );
    }

    /// A result that says the command ran and names no exit status was taken for a success. It is no result, and ends
    /// as a stream that was cut does: without a result where output was shown, here where none was.
    #[test]
    fn a_run_whose_end_is_not_named_is_no_success() {
        for frame in [
            json!({"ran": true}),
            json!({"ran": true, "exit": null, "seconds": 2.0}),
        ] {
            assert_eq!(
                outcome(Ok(frame.clone()), true),
                Remote::Broken(NO_EXIT.to_string()),
                "{frame}"
            );
            assert_eq!(
                outcome(Ok(frame.clone()), false),
                Remote::Here(for_now(NO_EXIT.to_string())),
                "{frame}"
            );
            // Never here with `--remote-only`, and never "not run": it ran there.
            for wrote in [true, false] {
                assert_eq!(
                    outcome_there(Ok(frame.clone()), wrote),
                    Remote::Broken(NO_EXIT.to_string()),
                    "{frame}"
                );
            }
        }
        // Where the host names a cause of its own, that is what is said, as before.
        let frame = json!({"ran": true, "environment": {"refused_code": "host_oom", "detail": "out of memory"}});
        assert_eq!(
            outcome(Ok(frame.clone()), true),
            Remote::Here(for_now(
                "the host's fault, not your change: out of memory".to_string()
            ))
        );
        assert_eq!(
            outcome_there(Ok(frame), true),
            Remote::Broken(format!("{NO_EXIT}: out of memory"))
        );
    }

    /// With `--remote-only` nothing runs here to settle a doubt of the host's: the run there stands as it ended,
    /// whatever this machine has, and the line says the doubt. `sh` and `PATH` are here, which sends the same results
    /// here without the flag.
    #[test]
    fn with_remote_only_the_run_there_stands_whatever_this_machine_has() {
        let frame = |exit: i64, code: &str, detail: &str| {
            json!({"ran": true, "exit": exit, "seconds": 3.2,
                "environment": {"refused_code": code, "detail": detail}})
        };
        let sh = "sh is not on the host";
        let path = "the run reads PATH, which the session sets and the host doesn't";
        for (code, detail) in [
            ("env_var_needed", path),
            ("command_missing", sh),
            ("host_oom", "the host ran out of memory"),
        ] {
            let pass = frame(0, code, detail);
            assert!(matches!(outcome(Ok(pass.clone()), true), Remote::Here(_)));
            // How long such a run took is not kept, as where it runs here again.
            assert_eq!(
                outcome_there(Ok(pass), true),
                Remote::Doubted(
                    0,
                    format!("[ran remotely: 3.2 s; it passed, but may have skipped what the host lacks: {detail}]"),
                    None
                )
            );
            // A failure has its own exit.
            assert_eq!(
                outcome_there(Ok(frame(101, code, detail)), true),
                Remote::Doubted(
                    101,
                    format!("[ran remotely: 3.2 s; exit 101 may be the host's fault, not your change's: {detail}]"),
                    None
                )
            );
        }
        // With no words of the host's.
        for (exit, line) in [
            (
                0,
                "[ran remotely; it passed, but may have skipped what the host lacks]",
            ),
            (
                1,
                "[ran remotely; exit 1 may be the host's fault, not your change's]",
            ),
        ] {
            assert_eq!(
                outcome_there(
                    Ok(json!({"ran": true, "exit": exit, "environment": {}})),
                    true
                ),
                Remote::Doubted(exit, line.to_string(), None)
            );
        }
        // The host is not told which variables this session has: one that is not set here either is no doubt.
        let unset = "the run reads CONTEXTSTREAM_NOT_SET_IN_ANY_TEST, which the session sets and the host doesn't";
        match outcome_there(Ok(frame(0, "env_var_needed", unset)), true) {
            Remote::Ran(0, line, Some(_)) => assert_eq!(line, "[ran remotely: 3.2 s]"),
            other => panic!("{other:?}"),
        }
        // That the host lacks a program is true whether or not it is here.
        let missing = "no-such-program-here is not on the host";
        assert_eq!(
            outcome_there(Ok(frame(0, "command_missing", missing)), true),
            Remote::Doubted(
                0,
                format!("[ran remotely: 3.2 s; it passed, but may have skipped what the host lacks: {missing}]"),
                None
            )
        );
        // Everything else is as without the flag, but for a stream that was open and ended with nothing shown, and an
        // answer that is not believed: the service said that it ran.
        let open = |ended: Option<&str>| NoResult {
            reason: "the connection ended before a result".to_string(),
            ended: ended.map(str::to_string),
            not_joined: None,
            stopped: false,
        };
        assert_eq!(
            outcome_there(
                Err(open(Some("the stream was cut 3 s into the call"))),
                false
            ),
            Remote::Broken("the stream was cut 3 s into the call".to_string())
        );
        let unheard = NoResult {
            reason: type_check_inputs::UNHEARD.to_string(),
            ..open(None)
        };
        assert_eq!(
            outcome_there(Err(unheard), false),
            Remote::Broken(type_check_inputs::UNHEARD.to_string())
        );
        assert_eq!(
            outcome_there(Err(open(None)), false),
            Remote::Here(for_now("the connection ended before a result".to_string()))
        );
        let stopped = NoResult {
            stopped: true,
            ..open(Some("the stream was cut 3 s into the call"))
        };
        assert_eq!(outcome_there(Err(stopped), false), Remote::Stopped);
        assert_eq!(
            outcome_there(
                Ok(json!({"ran": false, "exit": 75, "refused": "busy"})),
                false
            ),
            Remote::Here(for_now("busy".to_string()))
        );
    }

    /// Two runs of over ten minutes ended "the remote run ended without a result" with nothing more. The line now
    /// says how the stream ended and, when a call came back for the run, why it was not joined again.
    #[test]
    fn a_run_that_ended_without_a_result_says_why() {
        let cut = NoResult {
            reason: "the connection ended before a result".to_string(),
            ended: Some(
                "the stream was cut 624 s into the call, with no closing exchange".to_string(),
            ),
            not_joined: None,
            stopped: false,
        };
        let Remote::Broken(how) = outcome(Err(cut.clone()), true) else {
            panic!("its output was shown, so it does not run here");
        };
        assert_eq!(
            broken_line(&how),
            "contextstream: the remote run ended without a result (the stream was cut 624 s into the call, with no closing exchange)"
        );
        // With no output shown it runs here, as before, and the reason carries the same words.
        assert_eq!(
            outcome(Err(cut.clone()), false),
            Remote::Here(for_now(
                "the connection ended before a result: the stream was cut 624 s into the call, with no closing exchange"
                    .to_string()
            ))
        );
        let gone = NoResult {
            not_joined: Some("the service no longer had it".to_string()),
            ..cut.clone()
        };
        let Remote::Broken(how) = outcome(Err(gone), true) else {
            panic!("its output was shown, so it does not run here");
        };
        assert_eq!(
            broken_line(&how),
            "contextstream: the remote run ended without a result (the stream was cut 624 s into the call, with no closing exchange; the run could not be joined again: the service no longer had it)"
        );
        // A run this process was asked to stop is neither: nothing runs here after it.
        let stopped = NoResult {
            reason: "it was stopped here".to_string(),
            ended: None,
            not_joined: None,
            stopped: true,
        };
        assert_eq!(outcome(Err(stopped.clone()), true), Remote::Stopped);
        assert_eq!(outcome(Err(stopped), false), Remote::Stopped);
    }

    /// Report the local retry from the post-command hook even if a shell pipe filtered out
    /// the runner's notice. Otherwise the caller may repeat a check that already finished.
    #[test]
    fn a_hosted_run_that_was_dropped_and_run_here_is_never_silent() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = "go test -count=1 -run TestPullMerge gitea.dev/tests/integration";
        let receipt = ran_here_receipt(
            cmd,
            Path::new("/work/gitea"),
            0,
            Duration::from_millis(6900),
            "the host's fault, not your change: the test database is not set",
            true,
            false,
        );
        assert_eq!(
            format_user_notice(&receipt),
            "MachineStream: not used (the host's fault, not your change: the test database is not set); ran here (exit 0)"
        );
        write_remote_receipt_in(tmp.path(), &receipt);

        // What the agent typed, as the hook rewrote it; the pipe kept only test lines.
        let wrapped = format!(
            "'/usr/local/bin/contextstream-mcp' run --tool 'check' -- '{cmd}' 2>&1 | grep -E \"^(--- |FAIL|ok)\""
        );
        let input = json!({"tool_response": {"stdout": "--- FAIL: TestPullMerge (0.21s)\nFAIL\nok  \tgitea.dev/tests/integration\t4.577s"}});
        let (user, agent) = remote_run_hook_feedback_in(
            &input,
            &wrapped,
            "/work/gitea",
            Some(tmp.path()),
            receipt.written_at_ms + 1_000,
        )
        .expect("the hook says what happened");
        assert!(
            user.contains("not used") && user.contains("ran here"),
            "{user}"
        );
        let agent = agent.expect("the agent is told, though the output shows test results");
        for said in [
            "did not complete",
            "the test database is not set",
            "ran on this machine instead: exit 0",
            "only the later part counts",
            "do not run it again",
        ] {
            assert!(agent.contains(said), "missing {said:?} in: {agent}");
        }

        // With no hosted output shown, there is nothing above to discount.
        let quiet = ran_here_receipt(
            cmd,
            Path::new("/work/gitea"),
            1,
            Duration::from_secs(2),
            "the service declined to run it",
            false,
            false,
        );
        write_remote_receipt_in(tmp.path(), &quiet);
        let (_, agent) = remote_run_hook_feedback_in(
            &input,
            &wrapped,
            "/work/gitea",
            Some(tmp.path()),
            quiet.written_at_ms + 1_000,
        )
        .unwrap();
        let agent = agent.unwrap();
        assert!(
            agent.contains("exit 1") && !agent.contains("only the later part counts"),
            "{agent}"
        );
    }

    /// Review of ee2f156 (review-lever8-mcp): with the output streamed, mcd's refusals after a run (a tool missing on
    /// the host, a run that wrote the tree) come after the output, as `ran: false` and 75. On main such a command ran
    /// here; it still does, and the last line says the output shown does not count, with the host's own reason.
    #[test]
    fn a_run_the_host_refuses_after_its_output_runs_here_and_the_output_does_not_count() {
        let frame = json!({"type": "result", "ran": false, "exit": 75, "refused_code": "command_missing",
            "refused": "command not found on the check host (exit 127); the session runs it itself"});
        assert_eq!(
            outcome(Ok(frame.clone()), true),
            Remote::Here(for_now(
                "the host did not stand by the output above: command not found on the check host (exit 127); \
                 the session runs it itself"
                    .to_string()
            ))
        );
        let frame =
            json!({"type": "result", "ran": false, "exit": 75, "refused_code": "run_wrote_tree"});
        assert_eq!(
            outcome(Ok(frame), true),
            Remote::Here(for_now(
                "the host did not stand by the output above: run_wrote_tree".to_string()
            ))
        );
        // With nothing shown yet, give the reason on its own.
        assert_eq!(
            outcome(
                Ok(json!({"ran": false, "exit": 75, "refused": "busy"})),
                false
            ),
            Remote::Here(for_now("busy".to_string()))
        );
    }

    /// The gateway's refusal of a command's shape (exit 2) read "the service declined to run it": its own reason is
    /// said now, and as a refusal about the command itself.
    #[test]
    fn a_command_the_gateway_does_not_run_says_the_gateways_reason() {
        let reason = "this gateway does not run that command (a quoted argument it does not take)";
        let frame = json!({"type": "result", "ran": false, "exit": 2, "refused": reason});
        assert_eq!(
            outcome(Ok(frame), false),
            Remote::Here(Declined {
                reason: reason.to_string(),
                next: Some(Outcome::HostRefused),
            })
        );
        // With no words of its own, the generic line, still about the command.
        assert_eq!(
            outcome(Ok(json!({"ran": false, "exit": 2})), false),
            Remote::Here(Declined {
                reason: "the service declined to run it".to_string(),
                next: Some(Outcome::HostRefused),
            })
        );
    }

    /// A busy workspace pinned the command to this machine for a day. Only a refusal about the command itself (exit
    /// 2, or class `repo`) is remembered; the next call asks the service again after any other, the hook's too. A run
    /// that the host does not stand by is remembered for the same reasons and for a call of the network: it was made
    /// again at every call, to be dropped again.
    #[test]
    fn only_what_is_about_the_command_keeps_it_here_for_a_day() {
        use mcp_client::check_routing::{decide, evidence_with, Route, Store, Why};
        let lasting = [
            json!({"ran": false, "exit": 2, "refused": "this gateway does not run that command"}),
            json!({"ran": false, "exit": 75, "refused_class": "repo", "refused_code": "run_wrote_tree",
                "refused": "the run wrote to the tree"}),
        ];
        let passing = [
            json!({"ran": false, "exit": 75, "refused": "the repo-fddfdca1 workspace is busy"}),
            json!({"ran": false, "exit": 75, "refused": "no machine could be had"}),
            json!({"ran": false, "exit": 75, "refused_class": "host", "refused_code": "host_disk",
                "refused": "the host's disk is full"}),
            json!({"ran": false, "exit": 75, "refused_class": "session", "refused": "Node 26 here"}),
        ];
        let declined = |frame: &Value, wrote: bool| match outcome(Ok(frame.clone()), wrote) {
            Remote::Here(declined) => declined,
            other => panic!("{other:?}"),
        };
        for frame in &lasting {
            for wrote in [false, true] {
                assert_eq!(
                    declined(frame, wrote).next,
                    Some(Outcome::HostRefused),
                    "{frame} {wrote}"
                );
            }
        }
        for frame in &passing {
            for wrote in [false, true] {
                assert_eq!(declined(frame, wrote).next, None, "{frame} {wrote}");
            }
        }
        // A run that did not count, whether it passed or failed and whether or not its output was shown.
        let doubted = |exit: i32, class: &str, code: &str| {
            json!({"ran": true, "exit": exit, "environment": {"refused_class": class, "refused_code": code,
                "detail": "the run needs a service at localhost:5432", "stage": "after the run"}})
        };
        let doubts = [
            doubted(1, "repo", "service_needed"),
            doubted(0, "repo", "git_metadata_needed"),
            doubted(1, "session", "node_api_unavailable"),
            doubted(101, "transient", "network_failed"),
        ];
        let troubles = [
            doubted(1, "host", "host_resources"),
            doubted(1, "transient", "host_contended"),
            json!({"ran": true, "exit": 1, "environment": {"refused_code": "host_oom"}}),
        ];
        for wrote in [false, true] {
            for frame in &doubts {
                let declined = declined(frame, wrote);
                assert_eq!(
                    declined.next,
                    Some(Outcome::RunDidNotCount),
                    "{frame} {wrote}"
                );
                assert!(
                    declined.reason.starts_with("the host's fault"),
                    "{declined:?}"
                );
            }
            // The host's own fault is for now only.
            for frame in &troubles {
                assert_eq!(declined(frame, wrote).next, None, "{frame} {wrote}");
            }
        }
        // Nor a broken stream or a call that was not taken.
        let cut = NoResult {
            reason: "the connection ended before a result".to_string(),
            ended: None,
            not_joined: None,
            stopped: false,
        };
        assert_eq!(
            outcome(Err(cut), false),
            Remote::Here(for_now("the connection ended before a result".to_string()))
        );

        // What the routing (the hook's) makes of each, for a command installed here and never timed.
        let folder = tempfile::tempdir().unwrap();
        let bin = folder.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("make"), "").unwrap();
        let path_var = std::env::join_paths([&bin]).unwrap();
        let command = "make check";
        let now = SystemTime::now();
        let route_after = |frame: &Value| {
            let mut store = Store::default();
            let checkout = check_routing::checkout_key(folder.path());
            if let Some(remembered) = declined(frame, false).next {
                assert!(store.record(&checkout, command, remembered, now), "{frame}");
            }
            decide(&evidence_with(
                &store,
                command,
                &[],
                folder.path(),
                Some(path_var.as_os_str()),
                None,
                |_| None,
                false,
                now,
            ))
        };
        for frame in lasting.iter().chain(&doubts) {
            assert_eq!(
                route_after(frame),
                Route::Here(Why::HostRefusedIt),
                "{frame}"
            );
        }
        for frame in passing.iter().chain(&troubles) {
            assert!(route_after(frame).is_hosted(), "{frame}");
        }
    }

    /// With `--remote-only` a doubted run is the command's end, and the next call without it is told what it would have
    /// been told by its own: nothing where that one would have let the run stand, for the program that the host
    /// lacks is not here either.
    #[test]
    fn a_doubted_run_that_is_the_end_says_the_same_of_the_next_call() {
        let next = |exit: i32, class: &str, code: &str, detail: &str| {
            let frame = json!({"ran": true, "exit": exit, "seconds": 3.2, "environment": {
                "refused_class": class, "refused_code": code, "detail": detail}});
            let without = match outcome(Ok(frame.clone()), true) {
                Remote::Here(declined) => declined.next,
                Remote::Ran(..) => None,
                other => panic!("{other:?}"),
            };
            match outcome_there(Ok(frame), true) {
                Remote::Doubted(ended, _, next) => {
                    assert_eq!((ended, next), (exit, without), "{class} {code}");
                    next
                }
                other => panic!("{other:?}"),
            }
        };
        let kept = Some(Outcome::RunDidNotCount);
        let service = "the run needs a service at localhost:5432";
        assert_eq!(next(1, "repo", "service_needed", service), kept);
        assert_eq!(next(0, "repo", "git_metadata_needed", ""), kept);
        assert_eq!(next(1, "transient", "network_failed", ""), kept);
        assert_eq!(next(1, "host", "host_resources", ""), None);
        for (name, expected) in [("sh", kept), ("no-such-program-here", None)] {
            let detail = format!("{name} is not on the host");
            // On Windows the host's word is taken for any name.
            let expected = if cfg!(windows) { kept } else { expected };
            assert_eq!(next(1, "repo", "command_missing", &detail), expected);
        }
    }

    /// The line says that the next calls go another way only where they do.
    #[test]
    fn the_line_before_a_run_here_says_the_next_day_when_the_command_stays() {
        assert_eq!(
            instead_line("no machine could be had", false),
            "contextstream: running it here instead (no machine could be had)"
        );
        assert_eq!(
            instead_line("the run needs a service at localhost:5432", true),
            "contextstream: running it here instead (the run needs a service at localhost:5432); for the next day it runs here right away"
        );
    }

    /// The receipt and the hook's words for a command that ran nowhere: not a build or test result.
    #[test]
    fn a_command_that_ran_nowhere_is_said_to_be_no_result() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = "cargo check -p mcp-server";
        let why = "the service declined it (the repo-fddfdca1 workspace is busy), and cargo is not installed on this machine";
        let receipt = not_run_receipt(
            cmd,
            Path::new("/work/mcp"),
            declined_and_not_here("the repo-fddfdca1 workspace is busy", "cargo"),
            false,
        );
        assert_eq!(receipt.exit, NOT_RUN_EXIT);
        assert_eq!(receipt.not_run_because.as_deref(), Some(why));
        assert_eq!(receipt.ran_here_because, None);
        assert_eq!(receipt.line, format!("[not run: {why}; exit 75]"));
        assert_eq!(
            format_user_notice(&receipt),
            format!("MachineStream: not run: {why} (exit 75)")
        );
        write_remote_receipt_in(tmp.path(), &receipt);
        let wrapped = format!("'/usr/local/bin/contextstream-mcp' run --tool 'check' -- '{cmd}'");
        let (user, agent) = remote_run_hook_feedback_in(
            &json!({"tool_response": {"stderr": ""}}),
            &wrapped,
            "/work/mcp",
            Some(tmp.path()),
            receipt.written_at_ms + 1_000,
        )
        .expect("the hook says what happened");
        assert!(
            user.contains("not run") && !user.contains("ran here"),
            "{user}"
        );
        let agent = agent.expect("the agent is told");
        assert!(agent.contains(why), "{agent}");
        assert!(agent.contains("not a build or test result"), "{agent}");
        assert!(!agent.contains("ran on this machine"), "{agent}");
        // An older receipt, without the newer fields, is still read.
        let old: RemoteRunReceipt = serde_json::from_value(json!({
            "written_at_ms": 1, "cwd": "/w", "command": "c", "exit": 0, "seconds": null,
            "ran_seconds": null, "cached": false, "line": "[ran remotely]"
        }))
        .unwrap();
        assert!(!old.kept_here && old.not_run_because.is_none());
    }

    /// `--remote-only` ends with 78 whenever there is no result of the command's own, and says why: every way out of
    /// a try but the command's own end and a signal. "not run" is said only where no run is known to have begun.
    #[test]
    fn remote_only_has_a_line_for_every_end_without_a_result() {
        const KEPT_OFF: &str = "--remote-only keeps it off this machine, and";
        let credits = format!("{CREDIT_MESSAGE} {ADD_CREDITS}");
        for (remote, shown, what, why) in [
            (
                Remote::NotAsked("no hosted tool of this account takes the command".into()),
                false,
                "not run",
                "no hosted tool of this account takes the command",
            ),
            (Remote::OutOfCredits, false, "not run", credits.as_str()),
            (
                Remote::Here(Declined::for_now("no machine could be had")),
                false,
                "not run",
                "the service gave no result (no machine could be had)",
            ),
            (
                Remote::Here(Declined::for_now(
                    "the host did not stand by the output above: run_wrote_tree",
                )),
                true,
                "no result",
                "the host did not stand by the output above: run_wrote_tree",
            ),
            (
                Remote::Broken("the stream was cut".into()),
                false,
                "no result",
                "the remote run ended without one, so its outcome is not known (the stream was cut)",
            ),
        ] {
            assert_eq!(
                without_result(&remote, shown),
                Some(format!("contextstream: {what}: {KEPT_OFF} {why}")),
                "{remote:?}"
            );
        }
        let ran = Remote::Ran(78, "[ran remotely]".into(), None);
        assert_eq!(without_result(&ran, false), None);
        assert_eq!(without_result(&Remote::Stopped, false), None);
    }

    /// The hook said "this command will run here for the next day" after every refusal; only after one about the
    /// command itself is that so.
    #[test]
    fn the_hook_says_the_next_day_only_when_the_command_is_kept_here() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = "cargo test --workspace";
        let wrapped = format!("'/usr/local/bin/contextstream-mcp' run --tool 'check' -- '{cmd}'");
        for kept in [true, false] {
            let receipt = ran_here_receipt(
                cmd,
                Path::new("/work/x"),
                0,
                Duration::from_secs(3),
                "a reason",
                false,
                kept,
            );
            write_remote_receipt_in(tmp.path(), &receipt);
            let (_, agent) = remote_run_hook_feedback_in(
                &json!({}),
                &wrapped,
                "/work/x",
                Some(tmp.path()),
                receipt.written_at_ms + 1_000,
            )
            .unwrap();
            let agent = agent.unwrap();
            assert_eq!(agent.contains("for the next day"), kept, "{agent}");
            assert!(agent.contains("do not run it again"), "{agent}");
        }
    }

    /// A declined command whose program is not installed here (no Rust toolchain, a declined `cargo check`) ended
    /// `cargo: command not found`, 127, as if the build were broken. The program of every step is found; a line it
    /// cannot read with confidence says nothing, and runs here as before.
    #[test]
    fn the_programs_a_declined_command_needs_are_found_on_path() {
        let folder = tempfile::tempdir().unwrap();
        let bin = folder.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for name in ["present", "env", "timeout", "tail", "grep"] {
            std::fs::write(bin.join(name), "").unwrap();
        }
        let path_var = std::env::join_paths([&bin]).unwrap();
        let missing = |line: &str| missing_program_in(line, &[], Some(path_var.as_os_str()));
        let absent = Some("absent".to_string());

        for line in [
            "absent check --workspace",
            "'absent' check",
            "cd crates/x && absent check",
            "RUSTFLAGS=-Dwarnings FOO='a b' absent clippy -- -D warnings",
            "present fmt --check && absent test",
            "present a; absent b",
            "present a || absent b",
            "present a & absent b",
            "present a\nabsent b",
            "present a \\\n  --flag && absent b",
            "absent test 2>&1 | tail -n 20",
            "present 2>&1 | absent",
            ">out absent",
            "absent >>log 2>/dev/null",
            "absent &>log",
            "env FOO=1 absent test",
            "env -i -u HOME -- absent test",
            "timeout 600 absent test",
            "timeout -k 5 --signal=KILL 10m absent test",
            "echo \"exit: ${PIPESTATUS[0]}\"; absent",
        ] {
            assert_eq!(missing(line), absent, "{line:?}");
        }
        assert_eq!(
            missing("/no/such/folder/absent run"),
            Some("/no/such/folder/absent".to_string())
        );
        // Every program is here, or the step runs none by its name.
        for line in [
            "present test",
            "present build 2>&1 | tail -n 20",
            "present test 2>&1 | grep -E '^(FAIL|ok)' | tail -n 40",
            "timeout --preserve-status 60 present",
            "env A=1 present",
            "cd sub && export A=1 && echo hi && [ -d x ] && test -f y && present",
            "A+=1 present",
            "present &",
            "./gradlew test",
            "sub/tool run",
            "",
        ] {
            assert_eq!(missing(line), None, "{line:?}");
        }
        // Beyond this reading: nothing is said, even with a program that is not here.
        for line in [
            "absent $(present)",
            "absent `present`",
            "absent && $(present)",
            "(absent)",
            "{ absent; }",
            "f() { absent; }; f",
            "if absent; then present; fi",
            "for i in 1; do absent; done",
            "case x in x) absent;; esac",
            "[[ -f x ]] && absent",
            "time absent",
            "! absent",
            "absent <<EOF\nx\nEOF",
            "absent <<< x",
            "absent <(present)",
            "absent 'unclosed",
            "absent \"unclosed",
            "$TOOL test; absent",
            "${TOOL} test",
            "$'absent' x",
            "abs* test",
            "~/bin/absent",
            "absent # a comment",
            "env -S 'absent x'",
            "timeout",
            "present >",
            "a=(x y) absent",
            "PATH=/opt/tools/bin absent test",
            "PATH+=:/opt/tools/bin absent test",
            "env PATH=/opt/tools/bin absent test",
            "cd x && PATH=\"/opt/tools/bin\" absent test",
        ] {
            assert_eq!(missing(line), None, "{line:?}");
        }
        // A folder of PATH that is relative, or no PATH, may hold anything.
        let relative =
            std::env::join_paths([Path::new("node_modules/.bin"), bin.as_path()]).unwrap();
        assert_eq!(
            missing_program_in("absent", &[], Some(relative.as_os_str())),
            None
        );
        assert_eq!(missing_program_in("absent", &[], None), None);
    }

    /// A check queued for a local slot (`queue-slot cargo test`) needs the
    /// wrapper and the program it runs, as one behind `env` or `timeout` does,
    /// when the wrapper is named; with none named, the wrapper is the program.
    #[test]
    fn a_queued_check_needs_its_wrapper_and_its_program_here() {
        let folder = tempfile::tempdir().unwrap();
        let bin = folder.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for name in ["queue-slot", "present", "timeout", "tail"] {
            std::fs::write(bin.join(name), "").unwrap();
        }
        let path_var = std::env::join_paths([&bin]).unwrap();
        let slots = check_routing::queue_wrappers(Some("queue-slot"));
        let missing = |line: &str| missing_program_in(line, &slots, Some(path_var.as_os_str()));
        for line in [
            "queue-slot absent test --locked -p api",
            "FOO=1 queue-slot absent test",
            "queue-slot timeout 560 absent test",
            "cd crates/x && queue-slot absent test 2>&1 | tail -5",
        ] {
            assert_eq!(missing(line), Some("absent".to_string()), "{line:?}");
            assert_eq!(
                missing_program_in(line, &[], Some(path_var.as_os_str())),
                None,
                "{line:?}"
            );
        }
        assert_eq!(missing("queue-slot present test"), None);
        // The wrapper runs its first word: an option or an assignment there is beyond this reading.
        for line in [
            "queue-slot -n 2 absent test",
            "queue-slot FOO=1 absent test",
        ] {
            assert_eq!(missing(line), None, "{line:?}");
        }
        // Without the wrapper here, the line as typed cannot start here.
        std::fs::remove_file(bin.join("queue-slot")).unwrap();
        assert_eq!(
            missing("queue-slot present test"),
            Some("queue-slot".to_string())
        );
    }

    /// A named wrapper is read past only in front of a step's command, as the hook and `run` read
    /// one: a name listed beside it that stands after it (a check's own program, `cargo`) is that
    /// command. Read past too, `queue-slot cargo clippy` would need a `clippy` program here, and
    /// a declined check would end unrun.
    #[test]
    fn only_the_wrapper_in_front_of_a_step_is_read_past() {
        let folder = tempfile::tempdir().unwrap();
        let bin = folder.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for name in ["queue-slot", "cargo", "tail"] {
            std::fs::write(bin.join(name), "").unwrap();
        }
        let path_var = std::env::join_paths([&bin]).unwrap();
        let named = check_routing::queue_wrappers(Some("cargo,queue-slot"));
        let missing = |line: &str| missing_program_in(line, &named, Some(path_var.as_os_str()));
        for line in [
            "queue-slot cargo clippy --workspace",
            "RUSTFLAGS=-Dwarnings queue-slot cargo clippy --workspace",
            "cd crates/x && queue-slot cargo check -p api 2>&1 | tail -5",
            "queue-slot cargo build && queue-slot cargo nextest run",
        ] {
            assert_eq!(missing(line), None, "{line:?}");
        }
        // The wrapper in front is still read past to the program it runs.
        assert_eq!(
            missing("queue-slot absent clippy"),
            Some("absent".to_string())
        );
    }

    #[test]
    fn the_ran_line_names_no_host() {
        let line =
            ran_line(&json!({"seconds": 4.26, "cache": "miss", "host": "a-host", "warm": true}));
        assert_eq!(line, "[ran remotely: 4.3 s]");
        assert_eq!(
            ran_line(&json!({"seconds": 0.04, "cache": "hit"})),
            "[ran remotely: 0.0 s, verified exact-tree cache hit (identical git tree and command, no rerun needed)]"
        );
        assert_eq!(
            ran_line(&json!({"seconds": 0.81, "cache": "hit", "ran_seconds": 12.93})),
            "[ran remotely: 0.8 s, verified exact-tree cache hit (previously ran in 12.9 s; identical git tree and command, no rerun needed)]"
        );
        assert_eq!(ran_line(&json!({})), "[ran remotely]");
    }

    #[test]
    fn a_build_that_ran_there_is_not_said_to_need_no_run_here() {
        let files = Some("the files it built");
        let with = |said: &str, what, remote_only| {
            let options = RunOptions {
                remote_only,
                ..RunOptions::default()
            };
            with_what_stays_there(said.to_string(), what, options)
        };
        let ran = "2 warnings\n[ran remotely: 4.3 s]";
        let said = with(ran, files, false);
        let line = "[ran remotely: 4.3 s; the files it built are there, not here: to have them here, put CONTEXTSTREAM_HOSTED_TOOLS=off in front of the command]";
        assert_eq!(said, format!("2 warnings\n{line}"));
        assert_eq!(extract_ran_remotely_line(&said).as_deref(), Some(line));
        for (said, what) in [(ran, None), ("no such line", files)] {
            assert_eq!(with(said, what, false), said);
        }
        // Where nothing is to run here, there is no advice to run it here.
        assert_eq!(
            with(ran, files, true),
            "2 warnings\n[ran remotely: 4.3 s; the files it built are there, not here]"
        );

        let tmp = tempfile::tempdir().unwrap();
        let mut receipt = ran_here_receipt(
            "npm run build",
            Path::new("/work/app"),
            0,
            Duration::ZERO,
            "",
            false,
            false,
        );
        receipt.ran_here_because = None;
        receipt.seconds = Some(4.3);
        receipt.line = line.to_string();
        receipt.stays_there = files.map(str::to_owned);
        assert_eq!(
            format_user_notice(&receipt),
            "MachineStream: ran remotely in 4.3 s; the files it built are there, not here"
        );
        let feedback = |receipt: &RemoteRunReceipt| {
            write_remote_receipt_in(tmp.path(), receipt);
            let wrapped =
                "'/bin/contextstream-mcp' run --tool 'check' -- 'npm run build' > b.log 2>&1";
            let now = receipt.written_at_ms + 1;
            let dir = Some(tmp.path());
            remote_run_hook_feedback_in(&json!({}), wrapped, "/work/app", dir, now)
                .and_then(|(_, agent)| agent)
                .unwrap()
        };
        let told = feedback(&receipt);
        assert!(told.contains(line), "{told}");
        assert!(
            told.ends_with("unless you changed code or need those files here."),
            "{told}"
        );
        receipt.stays_there = None;
        assert!(feedback(&receipt).ends_with("unless you changed code."));
    }

    #[test]
    fn remote_run_receipt_round_trips_extracts_wrapped_commands_and_formats_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = "CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets";
        let receipt = RemoteRunReceipt {
            written_at_ms: 1_700_000_000_000,
            cwd: "/work/ruff/crates/ruff".to_string(),
            command: cmd.to_string(),
            exit: 0,
            seconds: Some(0.81),
            ran_seconds: Some(12.93),
            cached: true,
            line: "[ran remotely: 0.8 s, verified exact-tree cache hit (previously ran in 12.9 s; identical git tree and command, no rerun needed)]".to_string(),
            ran_here_because: None,
            hosted_output_shown: false,
            kept_here: false,
            not_run_because: None,
            stays_there: None,
        };
        write_remote_receipt_in(tmp.path(), &receipt);

        // Unrelated directory cannot consume the receipt.
        assert!(
            take_remote_receipt_in(tmp.path(), cmd, "/other/repo", 1_700_000_001_000).is_none()
        );
        // Repo root consumes receipt written from a subdirectory (`cd crates/ruff && ...`).
        let loaded =
            take_remote_receipt_in(tmp.path(), cmd, "/work/ruff", 1_700_000_001_000).unwrap();
        assert_eq!(loaded, receipt);
        // Consumed once.
        assert!(take_remote_receipt_in(tmp.path(), cmd, "/work/ruff", 1_700_000_001_000).is_none());

        // Expired receipt is dropped.
        write_remote_receipt_in(tmp.path(), &receipt);
        assert!(take_remote_receipt_in(tmp.path(), cmd, "/work/ruff", 1_700_000_060_000).is_none());

        assert_eq!(
            format_user_notice(&receipt),
            "MachineStream: ran remotely in 0.8 s (verified exact-tree cache hit; previously ran in 12.9 s)"
        );
        let mut failed = receipt.clone();
        failed.cached = false;
        failed.exit = 101;
        failed.seconds = Some(14.4);
        assert_eq!(
            format_user_notice(&failed),
            "MachineStream: ran remotely in 14.4 s (exit 101)"
        );

        let wrapped = r#"cd crates/ruff && '/usr/local/bin/contextstream-mcp' run --tool 'check' -- 'CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets' 2>&1 | grep error | head -n 40; echo "exit: ${PIPESTATUS[0]}""#;
        assert_eq!(extract_run_commands(wrapped), vec![cmd.to_string()]);

        // Piped output that stripped stderr still gets both user systemMessage AND agent additionalContext.
        write_remote_receipt_in(tmp.path(), &receipt);
        let piped_input = json!({"tool_response": {"stdout": "exit: 0\n", "stderr": ""}});
        let (user_msg, agent_ctx) = remote_run_hook_feedback_in(
            &piped_input,
            wrapped,
            "/work/ruff",
            Some(tmp.path()),
            1_700_000_001_000,
        )
        .unwrap();
        assert!(user_msg.contains("MachineStream: ran remotely in 0.8 s"));
        let ctx = agent_ctx.expect("piped output without [ran remotely] should inform the agent");
        assert!(ctx.contains("verified exact-tree cache hit"));

        // Unpiped output that already shows [ran remotely] gets systemMessage without duplicate agent context.
        write_remote_receipt_in(tmp.path(), &receipt);
        let unpiped_input =
            json!({"tool_response": {"stdout": "", "stderr": format!("{}\n", receipt.line)}});
        let (user_msg, agent_ctx) = remote_run_hook_feedback_in(
            &unpiped_input,
            wrapped,
            "/work/ruff",
            Some(tmp.path()),
            1_700_000_001_000,
        )
        .unwrap();
        assert!(user_msg.contains("MachineStream: ran remotely in 0.8 s"));
        assert!(agent_ctx.is_none());

        // Fallback when no receipt file exists parses [ran remotely...] from tool output.
        let (user_msg, agent_ctx) = remote_run_hook_feedback_in(
            &json!({"tool_response": "ok\n[ran remotely: 12.9 s]\n"}),
            wrapped,
            "/work/ruff",
            Some(tmp.path()),
            1_700_000_001_000,
        )
        .unwrap();
        assert_eq!(user_msg, "MachineStream: ran remotely: 12.9 s");
        assert!(agent_ctx.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn here_a_command_runs_in_its_folder_with_its_own_status() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("marker"), "x").unwrap();
        assert_eq!(run_here("test -f marker", folder.path()), 0);
        assert_eq!(run_here("test -f nothing", folder.path()), 1);
        assert_eq!(run_here("exit 7", folder.path()), 7);
        assert_eq!(run_here("kill -9 $$", folder.path()), 128 + 9);
        // A word the shell does not know is the shell's 127.
        assert_eq!(run_here("no-such-command-here-x", folder.path()), 127);
    }

    /// A command the host did not take ran here with sh (dash), and a bash-only
    /// command failed here and passed everywhere else (ticket d177b042). It
    /// runs with bash; without bash it is said, and nothing runs.
    #[cfg(unix)]
    #[test]
    fn a_bash_only_command_runs_here_as_everywhere_else_and_no_bash_is_said() {
        let folder = tempfile::tempdir().unwrap();
        // Arrays, [[ ]] and $'..' are bash's; dash refuses each of them.
        assert_eq!(
            run_here(
                "a=(x y); [[ ${#a[@]} -eq 2 && $'a\\tb' == *$'\\t'* ]]",
                folder.path()
            ),
            0
        );
        // A missing tool reads as bash says it, as on the host.
        assert_eq!(run_here("no-such-command-here-x", folder.path()), 127);

        // No bash: the command is not run at all, by sh or anything else.
        assert_eq!(
            run_here_with("no-such-shell-here-x", "touch ran", folder.path()),
            127
        );
        assert!(!folder.path().join("ran").exists());
        let said = missing_shell_message("bash");
        assert!(said.contains("bash is not installed here, so the command was not run"));
        assert!(said.contains("install bash"));
    }

    #[test]
    fn a_cached_tool_that_is_not_a_stream_is_not_run_here() {
        let hints = command_hints::Hints {
            argument: "command".to_string(),
            cwd_argument: None,
            never: Vec::new(),
            patterns: vec!["^x$".to_string()],
        };
        let mut cached = CachedTool {
            name: "check".to_string(),
            transport: "api".to_string(),
            attachments: vec!["checkout_snapshot".to_string(), "other".to_string()],
            hints,
        };
        assert!(hosted_tool(&cached).is_none());
        cached.transport = "stream".to_string();
        let tool = hosted_tool(&cached).unwrap();
        assert_eq!(tool.attachments, vec![Attachment::CheckoutSnapshot]);
        assert_eq!(tool.transport, Transport::Stream);
    }

    #[test]
    fn outcome_appends_compact_diagnostic_header_on_failing_run_with_diagnostics() {
        let frame = json!({
            "ran": true,
            "exit": 101,
            "seconds": 2.4,
            "failing_on_base": {
                "known": true,
                "base_exit": 101,
                "old": [{"file": "src/old.rs", "line": 3, "error_code": "E0425"}],
                "new": [{"file": "src/new.rs", "line": 12, "symbol": "check", "error_code": "E0308", "message": "type mismatch"}]
            },
            "diagnostics": {
                "new_failures_count": 1,
                "base_failures_suppressed": 1,
                "new_failures": [{"file": "src/new.rs", "line": 12, "symbol": "check", "error_code": "E0308", "message": "type mismatch"}],
                "commits": [{"sha": "deadbeef", "message": "update check()"}],
                "decisions": [],
                "lessons": []
            }
        });
        match outcome(Ok(frame), true) {
            Remote::Ran(101, said, _) => {
                assert!(
                    said.contains("[diagnostics: 1 new failure(s), 1 base failure(s) suppressed]"),
                    "{said}"
                );
                assert!(said.contains("commits: deadbeef update check()"), "{said}");
                assert!(said.contains("src/new.rs:12 [E0308] (check)"), "{said}");
                assert!(said.contains("[ran remotely: 2.4 s]"), "{said}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test]
    async fn enrich_frame_diagnostics_and_outcome_fetch_diagnose_when_j_frame_has_none() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen_paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let seen_clone = seen_paths.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen_clone = seen_clone.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len = head
                        .lines()
                        .skip(1)
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    let body: Value =
                        serde_json::from_slice(&buf[header_end..]).unwrap_or(Value::Null);
                    seen_clone.lock().unwrap().push((path.clone(), body));
                    let resp_body = if path == "/api/v1/mcp/hosted-tools/calls/call-run-1/diagnose"
                    {
                        json!({
                            "success": true,
                            "data": {
                                "call_id": "00000000-0000-0000-0000-000000000001",
                                "new_failures_count": 1,
                                "base_failures_suppressed": 1,
                                "new_failures": [{
                                    "file": "src/new.rs",
                                    "line": 12,
                                    "symbol": "check",
                                    "error_code": "E0308",
                                    "message": "type mismatch",
                                    "callers": ["main::dispatch"]
                                }],
                                "commits": [{"sha": "deadbeef", "message": "update check()", "matched_by": "symbol"}],
                                "decisions": [{"id": "00000000-0000-0000-0000-000000000002", "summary": "Keep check strict"}],
                                "lessons": [{"id": "00000000-0000-0000-0000-000000000003", "title": "Borrow &str in check", "prevention": "Use &str"}],
                                "elapsed_ms": 11,
                                "timed_out": false
                            }
                        })
                        .to_string()
                    } else {
                        "{}".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let client = ContextStreamClient::new(mcp_types::Config {
            api_url: url,
            api_key: Some("run-test-key".to_string()),
            ..Default::default()
        });
        let call_data = json!({
            "call": {"id": "call-run-1"},
            "stream": {"request": {"id": "call-run-1", "repo_key": "repo-1234abcd"}}
        });
        let mut frame = json!({
            "ran": true,
            "exit": 101,
            "seconds": 2.4,
            "failures": [{"file": "src/new.rs", "line": 12, "symbol": "check", "error_code": "E0308", "message": "type mismatch"}],
            "failing_on_base": {
                "known": true,
                "base_exit": 101,
                "old": [{"file": "src/old.rs", "line": 3, "error_code": "E0425"}],
                "new": [{"file": "src/new.rs", "line": 12, "symbol": "check", "error_code": "E0308", "message": "type mismatch"}]
            }
        });
        assert!(frame.get("diagnostics").is_none());

        // The production bound is 95 ms, round trip included; on a loaded host
        // that ran out before the request left (no request seen, no
        // diagnostics). What is checked here is the request and the
        // enrichment, so this waits for the stub's answer; the bound is
        // tested on a frozen clock in mcp-tools.
        mcp_tools::domains::hosted_tools::enrich_frame_diagnostics_within(
            std::time::Duration::from_secs(30),
            &client,
            mcp_tools::domains::hosted_tools::call_id_of(&call_data),
            Some("550e8400-e29b-41d4-a716-446655440000"),
            Some("660e8400-e29b-41d4-a716-446655440000"),
            mcp_tools::domains::hosted_tools::repo_key_of(&call_data),
            &mut frame,
        )
        .await;

        let seen = seen_paths.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].0,
            "/api/v1/mcp/hosted-tools/calls/call-run-1/diagnose"
        );
        assert_eq!(seen[0].1["budget_ms"], 65);
        assert_eq!(
            seen[0].1["workspace_id"],
            "550e8400-e29b-41d4-a716-446655440000"
        );

        match outcome(Ok(frame), true) {
            Remote::Ran(101, said, _) => {
                assert!(
                    said.contains("[diagnostics: 1 new failure(s), 1 base failure(s) suppressed]"),
                    "{said}"
                );
                assert!(said.contains("commits: deadbeef update check()"), "{said}");
                assert!(said.contains("decisions: Keep check strict"), "{said}");
                assert!(
                    said.contains("lessons: Borrow &str in check: Use &str"),
                    "{said}"
                );
                assert!(said.contains("callers: main::dispatch"), "{said}");
                assert!(said.contains("[ran remotely: 2.4 s]"), "{said}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
}

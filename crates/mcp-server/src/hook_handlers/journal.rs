//! The session journal: a record of what a session's tool calls did, kept on
//! this machine. Only the optional upload sends selected fields. Off as shipped ([`SESSION_JOURNAL_DEFAULT`]);
//! `CONTEXTSTREAM_SESSION_JOURNAL=on` turns it on.
//!
//! Each session has a folder of its own, `~/.contextstream/journal/<digest>/`,
//! named by the SHA-256 of `session:` and the client's session id, with these
//! files:
//! - `state.json` ([`JournalState`]): the session's counters (entries, turns
//!   ended, compactions, edits); for each file read or edited, when it was
//!   last read and the SHA-256 of its last edit; when a command last
//!   succeeded; and for each failing command, by its SHA-256, how many times
//!   it failed since it last succeeded.
//! - `entries.jsonl` ([`JournalEntry`]): one line for each file read, edit and
//!   shell command, and for each turn's end and compaction. Once it has
//!   passed 2 MiB it is renamed `entries.1.jsonl`, replacing the one before,
//!   and a new one is started.
//! - `stop-results.jsonl`: what came of each hosted hook call at a turn's end
//!   ([`stop_result`]).
//! - `rules.json`: the workspace hook rules fetched for the session, which are
//!   kept here with the journal off as well ([`super::hook_rules`]).
//! - `state.lock` and `send.lock`: held by a hook that changes the state, and
//!   by the process that sends the entries ([`upload`]).
//!
//! Once nothing was written to a folder for 7 days, all it holds is removed
//! but the session's counters, which stay for 180 days more ([`sweep`]).
//!
//! The hooks record what they see: a file about to be read (`pre_tool_use`),
//! a successful edit (`post_tool_use`), a shell command that succeeded or
//! still runs in the background (`git_bash_observed`) or failed
//! (`post_tool_use_failure`), a compaction (`pre_compact`) and the turn's end,
//! once the Stop hook has answered (`stop`). A record waits at most 50 ms for
//! the state's lock and is skipped when another hook holds it longer. It
//! never fails a hook, and it changes nothing a hook prints.

mod show;
pub(crate) mod sweep;
pub(crate) mod upload;
pub use show::show_session_journal;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::durable_capture::{
    sha256_hex, state_dir, with_locked_json_then, with_locked_json_within,
};

/// Whether the hooks keep a session journal. This is the one place that
/// decides the default; `CONTEXTSTREAM_SESSION_JOURNAL` (`on` or `off`)
/// overrides it on a machine. Off as shipped.
pub(crate) const SESSION_JOURNAL_DEFAULT: bool = false;

/// Overrides [`SESSION_JOURNAL_DEFAULT`] on this machine.
const SESSION_JOURNAL_ENV: &str = "CONTEXTSTREAM_SESSION_JOURNAL";

/// The folder under `~/.contextstream` that holds one folder per session, and
/// the time the old ones were last looked for ([`sweep`]).
const JOURNAL_DIR: &str = "journal";
const STATE_FILE: &str = "state.json";
const ENTRIES_FILE: &str = "entries.jsonl";
/// Where `entries.jsonl` goes once it has passed [`MAX_ENTRIES_BYTES`].
const OLDER_ENTRIES_FILE: &str = "entries.1.jsonl";
/// What [`stop_result`] writes, and where that goes once it is full.
const STOP_RESULTS_FILE: &str = "stop-results.jsonl";
const OLDER_STOP_RESULTS_FILE: &str = "stop-results.1.jsonl";
/// `entries.jsonl` past this size is set aside and a new one started.
const MAX_ENTRIES_BYTES: u64 = 2 * 1024 * 1024;
/// An edited file larger than this is recorded without its SHA-256.
const MAX_HASHED_BYTES: u64 = 2 * 1024 * 1024;
/// How long a record waits for another hook's lock on the session's state
/// before it skips its entry.
const LOCK_WAIT: Duration = Duration::from_millis(50);
/// The format of `state.json`.
const JOURNAL_VERSION: u32 = 1;
/// The command class every shell command is in: also used alongside a more specific class.
const SHELL_CLASS: &str = "shell";
/// The most runs a request names, and the most that are remembered.
const MAX_RUNS: usize = 8;
/// The `tool` of the entries that mark a turn's end and a compaction, which
/// are no tool call of their own.
const TURN_ENDED: &str = "turn_ended";
const COMPACTED: &str = "compacted";

/// A session's journal state (`state.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct JournalState {
    /// The format this file was written in ([`JOURNAL_VERSION`]).
    pub version: u32,
    /// The `seq` of the last entry.
    pub seq: u64,
    /// Turns ended.
    pub turn: u32,
    /// Compactions.
    pub epoch: u32,
    /// Edits.
    pub write_seq: u32,
    /// Each file read or edited, by its full path.
    pub files: BTreeMap<String, FileSeen>,
    /// When a command of each class last succeeded, by class.
    pub last_ok: BTreeMap<String, OkAt>,
    /// How many times each command failed since it last succeeded, by the
    /// SHA-256 of the command.
    pub failures: BTreeMap<String, u32>,
    /// The last entry the upload endpoint has, or knows to be left out
    /// ([`Self::unsaved_seq`]), initially zero.
    pub sent_seq: u64,
    /// The last entry there was when an upload was due and the conversation
    /// was not saved, or when the person had it saved again. What waited then
    /// is never sent.
    #[serde(skip_serializing_if = "none_unsaved")]
    pub unsaved_seq: u64,
    /// Stop responses printed as blocks during the current turn.
    #[serde(skip_serializing_if = "no_blocks")]
    pub stop_blocks: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stop_pending: bool,
    /// Only the last printed block of this turn can shorten a retry's
    /// checkout read. Never reuse a previous checkout as evidence.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stop_tree_timed_out: bool,
    /// The runs the session reported with `progress`, by id, the one reported
    /// last at the end, at most [`MAX_RUNS`]. Kept where workspace hook rules
    /// are on ([`super::hook_rules::note_run`]). A run that has ended stays
    /// until newer ones take its place: the turn's last upload goes out after
    /// the report that ends it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<uuid::Uuid>,
    /// The account they were all reported under, as a digest
    /// ([`super::hook_rules::Cache::runs`]). A run reported under another one
    /// starts the list anew.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub runs_account: String,
}

impl JournalState {
    fn remember_run(&mut self, run: uuid::Uuid, account: String) {
        if self.runs_account != account {
            self.runs.clear();
            self.runs_account = account;
        }
        self.runs.retain(|known| *known != run);
        self.runs.push(run);
        let excess = self.runs.len().saturating_sub(MAX_RUNS);
        self.runs.drain(..excess);
    }

    /// The runs a request may name: the ones reported last.
    pub(super) fn newest_runs(&self) -> &[uuid::Uuid] {
        &self.runs[self.runs.len().saturating_sub(MAX_RUNS)..]
    }
}

fn no_blocks(n: &u32) -> bool {
    *n == 0
}

fn none_unsaved(seq: &u64) -> bool {
    *seq == 0
}

/// Put `run` on the session's list of the runs it reported under `account`
/// ([`super::hook_rules::note_run`]). Skipped when another hook holds the
/// session's state longer than 50 ms: the run's next report is remembered.
pub(super) fn remember_run(session_key: &str, run: uuid::Uuid, account: String) {
    if let Some(dir) = session_dir(session_key) {
        with_locked_json_within(
            &dir.join(STATE_FILE),
            LOCK_WAIT,
            |state: &mut JournalState| state.remember_run(run, account),
        );
    }
}

/// Reserve a slot before printing, then count it only if the hook prints.
/// A busy journal or a previous interrupted attempt lets the user stop.
/// No journal lock is held while the hook does its other work.
pub(super) fn block_record(
    dir: &Path,
    turn: u32,
    active: bool,
    limit: u32,
    tree_timed_out: bool,
) -> Option<super::answer::Record> {
    let path = dir.join(STATE_FILE);
    if path.try_exists().ok()? {
        upload::state(dir)?;
    }
    let reserved = with_locked_json_within(&path, Duration::ZERO, |s: &mut JournalState| {
        if s.turn != turn || (active && (s.stop_pending || s.stop_blocks >= limit)) {
            return false;
        }
        s.stop_pending = true;
        true
    })?;
    if !reserved {
        return None;
    }
    Some(std::sync::Arc::new(move || {
        with_locked_json_within(&path, LOCK_WAIT, |s: &mut JournalState| {
            if s.turn == turn && s.stop_pending {
                s.stop_pending = false;
                s.stop_tree_timed_out = tree_timed_out;
                s.stop_blocks = if active {
                    s.stop_blocks.saturating_add(1)
                } else {
                    1
                };
            }
        });
    }))
}

/// What the journal knows of a file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct FileSeen {
    /// The SHA-256 of the file after its last edit, when it was 2 MiB or
    /// smaller.
    pub sha256: Option<String>,
    /// The `seq` of its last read.
    pub read_seq: u64,
    /// The compactions before its last read.
    pub read_epoch: u32,
    /// The `write_seq` of its last edit.
    pub write_seq: u32,
}

/// When a command of a class last succeeded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct OkAt {
    /// The `seq` of its entry.
    pub seq: u64,
    /// The edits made before it.
    pub write_seq: u32,
}

/// What an entry is about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Read,
    Edit,
    Shell,
    #[default]
    Other,
}

/// One line of `entries.jsonl`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct JournalEntry {
    pub seq: u64,
    /// When it was recorded, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub turn: u32,
    pub epoch: u32,
    pub write_seq: u32,
    pub kind: Kind,
    /// The tool's name, as the client gave it.
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The SHA-256 of an edited file, when it was 2 MiB or smaller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// What a hook saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    /// A tool is about to read the file at `path`.
    Read { tool: String, path: String },
    /// A tool edited the file at `path`; `sha256` is the file's after it.
    Edit {
        tool: String,
        path: String,
        sha256: Option<String>,
    },
    /// A shell command ended, or its call returned while it still ran: then
    /// `ok`, `exit_code` and `duration_ms` are none, for it has no result yet.
    Shell {
        tool: String,
        command: String,
        ok: Option<bool>,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
    },
    /// The agent finished its turn.
    TurnEnded,
    /// The session's context was compacted.
    Compacted,
}

/// What `event` changes in `state`, and its entry. No I/O: the caller stamps
/// the entry's time ([`JournalEntry::at_ms`]). An entry carries the session's
/// counters as they are after its event.
pub(crate) fn apply(state: &mut JournalState, event: Event) -> JournalEntry {
    state.version = JOURNAL_VERSION;
    state.seq = state.seq.saturating_add(1);
    let seq = state.seq;
    let entry = match event {
        Event::Read { tool, path } => {
            let seen = state.files.entry(path.clone()).or_default();
            seen.read_seq = seq;
            seen.read_epoch = state.epoch;
            JournalEntry {
                kind: Kind::Read,
                tool,
                path: Some(path),
                ..JournalEntry::default()
            }
        }
        Event::Edit { tool, path, sha256 } => {
            state.write_seq = state.write_seq.saturating_add(1);
            let seen = state.files.entry(path.clone()).or_default();
            seen.sha256.clone_from(&sha256);
            seen.write_seq = state.write_seq;
            JournalEntry {
                kind: Kind::Edit,
                tool,
                path: Some(path),
                sha256,
                ..JournalEntry::default()
            }
        }
        Event::Shell {
            tool,
            command,
            ok,
            exit_code,
            duration_ms,
        } => {
            let command_sha256 = sha256_hex(command.as_bytes());
            match ok {
                Some(true) => {
                    state.failures.remove(&command_sha256);
                    state.last_ok.insert(
                        SHELL_CLASS.to_string(),
                        OkAt {
                            seq,
                            write_seq: state.write_seq,
                        },
                    );
                }
                Some(false) => {
                    let failed = state.failures.entry(command_sha256.clone()).or_default();
                    *failed = failed.saturating_add(1);
                }
                None => {}
            }
            JournalEntry {
                kind: Kind::Shell,
                tool,
                command: Some(command),
                command_sha256: Some(command_sha256),
                class: Some(SHELL_CLASS.to_string()),
                ok,
                exit_code,
                duration_ms,
                ..JournalEntry::default()
            }
        }
        Event::TurnEnded => {
            state.turn = state.turn.saturating_add(1);
            state.stop_blocks = 0;
            state.stop_pending = false;
            state.stop_tree_timed_out = false;
            JournalEntry {
                tool: TURN_ENDED.to_string(),
                ..JournalEntry::default()
            }
        }
        Event::Compacted => {
            state.epoch = state.epoch.saturating_add(1);
            JournalEntry {
                tool: COMPACTED.to_string(),
                ..JournalEntry::default()
            }
        }
    };
    JournalEntry {
        seq,
        turn: state.turn,
        epoch: state.epoch,
        write_seq: state.write_seq,
        ..entry
    }
}

/// Whether the journal is on for this machine.
pub(crate) fn enabled() -> bool {
    enabled_by(std::env::var(SESSION_JOURNAL_ENV).ok().as_deref())
}

/// Whether the journal is on, by what `CONTEXTSTREAM_SESSION_JOURNAL` says.
fn enabled_by(value: Option<&str>) -> bool {
    switch(value).unwrap_or(SESSION_JOURNAL_DEFAULT)
}

/// The on and off words live progress reads (`run_progress`).
pub(super) fn switch(value: Option<&str>) -> Option<bool> {
    match value?.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" | "disabled" => Some(false),
        "1" | "true" | "yes" | "on" | "enabled" => Some(true),
        _ => None,
    }
}

/// Record `event` in the journal of the session the client calls
/// `session_key`. Returns at once when the journal is off; skips the entry
/// when another hook holds the session's state longer than 50 ms. Never
/// fails: what it cannot write is not written.
pub(crate) fn record(session_key: &str, event: Event) {
    record_with_stdout(session_key, event, "");
}

pub(super) fn record_with_stdout(session_key: &str, event: Event, stdout: &str) {
    record_where(
        std::env::var(SESSION_JOURNAL_ENV).ok().as_deref(),
        state_dir,
        session_key,
        event,
        stdout,
    );
}

/// [`record`] with the switch's value and the folder that holds `journal/`
/// (`~/.contextstream`) given. Whether the entry was written.
fn record_where(
    switch_value: Option<&str>,
    root: impl FnOnce() -> Option<PathBuf>,
    session_key: &str,
    event: Event,
    stdout: &str,
) -> bool {
    if !enabled_by(switch_value) {
        return false;
    }
    let stopped = matches!(event, Event::TurnEnded);
    let post_tool = matches!(event, Event::Shell { .. } | Event::Edit { .. });
    let rules = post_tool
        .then(|| super::hook_rules::cached(session_key))
        .flatten();
    let class = match (&event, &rules) {
        (Event::Shell { command, ok, .. }, Some(rules))
            if !rules.classes.is_empty() || rules.numeric_output_class.is_some() =>
        {
            Some(
                rules
                    .class_with_stdout(command, if *ok == Some(true) { stdout } else { "" })
                    .map(str::to_owned),
            )
        }
        (Event::Edit { path, .. }, Some(rules)) => rules
            .class_of_an_edit(path)
            .map(|class| Some(class.to_owned())),
        _ => None,
    };
    let soon = rules
        .and_then(|rules| rules.calls.upload)
        .is_some_and(|upload| upload.every().is_some());
    let Some(unsent) = root()
        .and_then(|root| record_in(&session_dir_in(&root, session_key), event, LOCK_WAIT, class))
    else {
        return false;
    };
    if stopped || (post_tool && (soon || unsent >= 20)) {
        super::hook_rules::send_journal(session_key);
    }
    true
}

pub(super) fn session_dir(session_key: &str) -> Option<PathBuf> {
    Some(session_dir_in(&state_dir()?, session_key))
}

/// The session's folder under `root`.
fn session_dir_in(root: &Path, session_key: &str) -> PathBuf {
    root.join(JOURNAL_DIR).join(folder_name(session_key))
}

/// The name of the session's folder.
fn folder_name(session_key: &str) -> String {
    sha256_hex(format!("session:{session_key}").as_bytes())
}

/// Whether `name` can be the name of a session's folder ([`folder_name`]).
fn is_folder_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|c| c.is_ascii_hexdigit())
}

/// Apply `event` to the state in `dir` and add its entry, waiting at most
/// `wait` for the state's lock. The entry is added once the new state is in
/// place and while the lock is still held, so entries keep their order and
/// only one hook at a time sets the file aside. Return the number of
/// entries since the last successful delivery.
fn record_in(
    dir: &Path,
    event: Event,
    wait: Duration,
    class: Option<Option<String>>,
) -> Option<u64> {
    let entries = dir.join(ENTRIES_FILE);
    with_locked_json_then(
        &dir.join(STATE_FILE),
        Some(wait),
        |state: &mut JournalState| {
            let mut entry = apply(state, event);
            entry.at_ms = now_unix_ms();
            // No workspace classes leaves local behavior unchanged. A known
            // set with no match leaves the entry's class unset.
            if let Some(class) = class {
                if let Some(id) = class.as_ref().filter(|_| entry.ok == Some(true)) {
                    state.last_ok.insert(id.clone(), state.last_ok[SHELL_CLASS]);
                }
                entry.class = class;
            }
            (entry, state.seq.saturating_sub(state.sent_seq))
        },
        |(entry, _)| append(&entries, entry),
    )
    .map(|(_, unsent)| unsent)
}

/// Add `entry` to the entries file at `path`, first setting the file aside
/// as `entries.1.jsonl` when it has passed 2 MiB. A write that fails is lost.
fn append(path: &Path, entry: &JournalEntry) {
    let Ok(mut line) = serde_json::to_vec(entry) else {
        return;
    };
    line.push(b'\n');
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_ENTRIES_BYTES) {
        let _ = std::fs::rename(path, path.with_file_name(OLDER_ENTRIES_FILE));
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        let _ = file.write_all(&line);
    }
}

/// Local durations only. Never include the tree, destination or body.
#[derive(Clone, Copy, Serialize)]
pub(super) struct CallTimes {
    pub checkout_ms: u128,
    pub checkout_timeout: bool,
    pub request_ms: u128,
}

/// A small local-only log separate from the event stream. A missed write
/// never changes a turn or a reply. Keep at most one previous generation.
/// `request_id` is the server's own id for the call, when it answered with a
/// plain one: with it, what was printed here can be matched with what the
/// server decided.
pub(super) fn stop_result(
    dir: &Path,
    turn: u32,
    result: &'static str,
    wait: Duration,
    elapsed: Duration,
    call: Option<CallTimes>,
    request_id: Option<&str>,
) {
    if std::fs::create_dir_all(dir).is_err() || !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let path = dir.join(STOP_RESULTS_FILE);
    if let Ok(m) = path.symlink_metadata() {
        if !m.is_file() {
            return;
        }
        if m.len() >= 128 * 1024
            && std::fs::rename(&path, dir.join(OLDER_STOP_RESULTS_FILE)).is_err()
        {
            return;
        }
    }
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    if let Ok(mut file) = options.open(path) {
        let mut row = serde_json::json!({
            "at_ms": now_unix_ms(), "turn":turn,"result":result,
            "wait_ms":wait.as_millis(),"elapsed_ms":elapsed.as_millis(),"call":call
        });
        if let Some(id) = request_id {
            row["request_id"] = id.into();
        }
        let mut line = row.to_string();
        line.push('\n');
        let _ = file.write_all(line.as_bytes());
    }
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The SHA-256 of the file at `path`, when it is a file of 2 MiB or smaller.
pub(crate) fn file_sha256(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_HASHED_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_HASHED_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    // A file that grew past the limit since its size was read.
    (u64::try_from(bytes.len()).ok()? <= MAX_HASHED_BYTES).then(|| sha256_hex(&bytes))
}

/// `path` as the journal keys files: absolute, against the session's folder
/// `cwd` when it is relative.
pub(crate) fn full_path(cwd: &str, path: &str) -> String {
    if Path::new(path).is_absolute() {
        path.to_string()
    } else {
        Path::new(cwd).join(path).to_string_lossy().into_owned()
    }
}

/// How long the client says the tool call took (`duration_ms`, which Claude
/// Code sends after a tool call), when it says so.
pub(crate) fn duration_ms(input: &Value) -> Option<u64> {
    input.get("duration_ms").and_then(Value::as_u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const SESSION: &str = "journal-test-session";
    const LIB: &str = "/work/app/src/lib.rs";
    const README: &str = "/work/app/README.md";

    fn read(path: &str) -> Event {
        Event::Read {
            tool: "Read".to_string(),
            path: path.to_string(),
        }
    }

    fn edit(path: &str, sha256: Option<&str>) -> Event {
        Event::Edit {
            tool: "Edit".to_string(),
            path: path.to_string(),
            sha256: sha256.map(str::to_string),
        }
    }

    fn shell(command: &str, ok: bool, exit_code: Option<i32>) -> Event {
        Event::Shell {
            tool: "Bash".to_string(),
            command: command.to_string(),
            ok: Some(ok),
            exit_code,
            duration_ms: Some(7),
        }
    }

    /// The entries in `dir`'s `entries.jsonl`, oldest first.
    fn entries(dir: &Path) -> Vec<JournalEntry> {
        std::fs::read_to_string(dir.join(ENTRIES_FILE))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("an entry a line"))
            .collect()
    }

    fn state(dir: &Path) -> JournalState {
        serde_json::from_slice(&std::fs::read(dir.join(STATE_FILE)).expect("state.json"))
            .expect("the state")
    }

    #[test]
    fn an_edit_raises_the_write_count() {
        let mut state = JournalState::default();
        let first = apply(&mut state, edit(LIB, Some("aa")));
        assert_eq!(state.write_seq, 1);
        assert_eq!((first.seq, first.kind, first.write_seq), (1, Kind::Edit, 1));
        assert_eq!(first.tool, "Edit");
        assert_eq!(first.path.as_deref(), Some(LIB));
        assert_eq!(first.sha256.as_deref(), Some("aa"));
        assert_eq!(
            state.files[LIB],
            FileSeen {
                sha256: Some("aa".to_string()),
                write_seq: 1,
                ..FileSeen::default()
            }
        );

        let other = apply(&mut state, edit(README, None));
        assert_eq!((state.write_seq, other.seq, other.write_seq), (2, 2, 2));
        assert_eq!(
            state.files[LIB].write_seq, 1,
            "the other file keeps its own"
        );

        // The same file again: its new hash and the count of its edit.
        let again = apply(&mut state, edit(LIB, Some("bb")));
        assert_eq!((state.write_seq, again.write_seq), (3, 3));
        assert_eq!(state.files[LIB].sha256.as_deref(), Some("bb"));
        assert_eq!(state.files[LIB].write_seq, 3);
        assert_eq!(state.seq, 3);
        assert_eq!(state.version, JOURNAL_VERSION);
    }

    #[test]
    fn a_read_is_remembered_for_its_epoch() {
        let mut state = JournalState::default();
        let first = apply(&mut state, read(LIB));
        assert_eq!((first.seq, first.kind, first.epoch), (1, Kind::Read, 0));
        assert_eq!(first.path.as_deref(), Some(LIB));
        assert_eq!(
            (state.files[LIB].read_seq, state.files[LIB].read_epoch),
            (1, 0)
        );

        apply(&mut state, Event::Compacted);
        let again = apply(&mut state, read(LIB));
        assert_eq!((again.seq, again.epoch), (3, 1));
        assert_eq!(
            (state.files[LIB].read_seq, state.files[LIB].read_epoch),
            (3, 1)
        );
        // A read is no edit: no hash, no write count.
        assert_eq!(state.write_seq, 0);
        assert_eq!(state.files[LIB].sha256, None);
        assert_eq!(state.files[LIB].write_seq, 0);
    }

    #[test]
    fn a_failed_command_is_counted_and_a_success_clears_it() {
        let mut state = JournalState::default();
        let tests = sha256_hex(b"cargo test");
        let lint = sha256_hex(b"cargo clippy");

        let failed = apply(&mut state, shell("cargo test", false, Some(101)));
        assert_eq!(failed.kind, Kind::Shell);
        assert_eq!(failed.tool, "Bash");
        assert_eq!(failed.command.as_deref(), Some("cargo test"));
        assert_eq!(failed.command_sha256.as_deref(), Some(tests.as_str()));
        assert_eq!(failed.class.as_deref(), Some(SHELL_CLASS));
        assert_eq!((failed.ok, failed.exit_code), (Some(false), Some(101)));
        assert_eq!(failed.duration_ms, Some(7));
        assert_eq!(state.failures.get(&tests), Some(&1));

        apply(&mut state, shell("cargo test", false, Some(101)));
        apply(&mut state, shell("cargo clippy", false, None));
        assert_eq!(state.failures.get(&tests), Some(&2));
        assert_eq!(
            state.failures.get(&lint),
            Some(&1),
            "each command its own count"
        );
        assert!(state.last_ok.is_empty(), "nothing succeeded yet");

        apply(&mut state, edit(LIB, None));
        let passed = apply(&mut state, shell("cargo test", true, Some(0)));
        assert_eq!((passed.ok, passed.exit_code), (Some(true), Some(0)));
        assert_eq!(
            state.failures.get(&tests),
            None,
            "a success clears its count"
        );
        assert_eq!(
            state.failures.get(&lint),
            Some(&1),
            "and no other command's"
        );
        assert_eq!(
            state.last_ok.get(SHELL_CLASS),
            Some(&OkAt {
                seq: passed.seq,
                write_seq: 1
            })
        );
    }

    #[test]
    fn a_turn_end_raises_the_turn_and_a_compaction_raises_the_epoch() {
        let mut state = JournalState::default();
        let before = apply(&mut state, read(LIB));
        assert_eq!((before.turn, before.epoch), (0, 0));

        let ended = apply(&mut state, Event::TurnEnded);
        assert_eq!((state.turn, state.epoch), (1, 0));
        assert_eq!((ended.kind, ended.tool.as_str()), (Kind::Other, TURN_ENDED));
        assert_eq!((ended.seq, ended.turn), (2, 1));

        let compacted = apply(&mut state, Event::Compacted);
        assert_eq!((state.turn, state.epoch), (1, 1));
        assert_eq!(
            (compacted.kind, compacted.tool.as_str()),
            (Kind::Other, COMPACTED)
        );
        assert_eq!((compacted.seq, compacted.epoch), (3, 1));

        let after = apply(&mut state, read(LIB));
        assert_eq!((after.seq, after.turn, after.epoch), (4, 1, 1));
        assert_eq!(state.write_seq, 0);
    }

    #[test]
    fn the_runs_a_session_reported_are_few_and_outlive_its_turns() {
        let mut state = JournalState::default();
        let bare = serde_json::to_string(&state).expect("the state");
        assert!(!bare.contains("runs"), "{bare}");

        let run = |n: usize| uuid::Uuid::from_u128(n as u128 + 1);
        for n in 0..(MAX_RUNS + 2) {
            state.remember_run(run(n), "one".to_string());
        }
        // Reported again: once, and now the last.
        state.remember_run(run(4), "one".to_string());
        apply(&mut state, Event::TurnEnded);
        let kept: Vec<_> = [2, 3, 5, 6, 7, 8, 9, 4].into_iter().map(run).collect();
        assert_eq!(state.runs, kept);

        // A file with more than a request may name still gives a request few.
        state.runs.insert(0, run(20));
        assert_eq!(state.newest_runs(), kept);

        // One reported under another account does not join the others.
        state.remember_run(run(4), "two".to_string());
        assert_eq!(state.runs, [run(4)]);
        assert_eq!(state.runs_account, "two");
    }

    #[test]
    fn nothing_is_written_when_the_switch_is_off() {
        let home = tempfile::tempdir().expect("temp folder");
        let root = home.path().join(".contextstream");
        // As shipped, and with every word that is not "on".
        assert_eq!(enabled_by(None), SESSION_JOURNAL_DEFAULT);
        for value in [
            None,
            Some("off"),
            Some("0"),
            Some("false"),
            Some(" OFF "),
            Some("perhaps"),
        ] {
            assert!(!enabled_by(value), "{value:?}");
            let mut asked_where = false;
            let written = record_where(
                value,
                || {
                    asked_where = true;
                    Some(root.clone())
                },
                SESSION,
                read(LIB),
                "",
            );
            assert!(!written, "{value:?}");
            assert!(!asked_where, "{value:?}: the switch is read first");
            assert!(!root.exists(), "{value:?} made {}", root.display());
        }

        // Turned on, the same call writes, in the session's own folder.
        for value in ["on", "1", "true", "yes", " ON "] {
            assert!(enabled_by(Some(value)), "{value}");
        }
        assert!(record_where(
            Some("on"),
            || Some(root.clone()),
            SESSION,
            read(LIB),
            ""
        ));
        let dir = root
            .join(JOURNAL_DIR)
            .join(sha256_hex(format!("session:{SESSION}").as_bytes()));
        assert_eq!(session_dir_in(&root, SESSION), dir);
        assert_eq!(entries(&dir).len(), 1);
        assert_eq!(state(&dir).seq, 1);
    }

    #[test]
    fn a_busy_lock_skips_the_entry() {
        let temp = tempfile::tempdir().expect("temp folder");
        let dir = temp.path().join("session");
        std::fs::create_dir_all(&dir).expect("session folder");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(STATE_FILE).with_extension("lock"))
            .expect("lock file");
        fs2::FileExt::lock_exclusive(&held).expect("hold the lock");

        let started = Instant::now();
        assert!(record_in(&dir, read(LIB), LOCK_WAIT, None).is_none());
        // The lock is held until after the call, so its returning at all
        // shows it did not wait for the release. The bound catches a call
        // that waited many times its wait, not a busy machine.
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!dir.join(STATE_FILE).exists(), "the state was written");
        assert!(!dir.join(ENTRIES_FILE).exists(), "an entry was written");

        fs2::FileExt::unlock(&held).expect("let go of the lock");
        assert!(record_in(&dir, read(LIB), LOCK_WAIT, None).is_some());
        let written = entries(&dir);
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].seq, 1, "the skipped entry took no number");
        assert!(written[0].at_ms > 0, "the entry has its time");
    }

    #[test]
    fn entries_past_two_mib_are_set_aside_for_a_new_file() {
        let temp = tempfile::tempdir().expect("temp folder");
        let dir = temp.path().join("session");
        std::fs::create_dir_all(&dir).expect("session folder");
        std::fs::write(dir.join(OLDER_ENTRIES_FILE), "an older file\n").expect("older entries");
        let full = MAX_ENTRIES_BYTES as usize;
        std::fs::write(dir.join(ENTRIES_FILE), vec![b'x'; full]).expect("entries");

        // At 2 MiB the file has not passed it: the entry is added to it.
        assert!(record_in(&dir, read(LIB), LOCK_WAIT, None).is_some());
        let grown = std::fs::read(dir.join(ENTRIES_FILE)).expect("entries");
        assert!(grown.len() > full);
        assert!(grown.ends_with(b"\n"));
        assert_eq!(
            std::fs::read_to_string(dir.join(OLDER_ENTRIES_FILE)).expect("older entries"),
            "an older file\n"
        );

        // Past it: set aside, replacing the older file, and a new one begun.
        assert!(record_in(&dir, read(LIB), LOCK_WAIT, None).is_some());
        assert_eq!(
            std::fs::read(dir.join(OLDER_ENTRIES_FILE)).expect("older entries"),
            grown
        );
        let fresh = entries(&dir);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].seq, 2);
    }

    #[test]
    fn an_edited_file_is_hashed_when_it_is_two_mib_or_smaller() {
        let temp = tempfile::tempdir().expect("temp folder");
        let small = temp.path().join("small.rs");
        std::fs::write(&small, "fn main() {}\n").expect("small file");
        assert_eq!(file_sha256(&small), Some(sha256_hex(b"fn main() {}\n")));

        let mut bytes = vec![b'a'; MAX_HASHED_BYTES as usize];
        let at_limit = temp.path().join("at-limit.bin");
        std::fs::write(&at_limit, &bytes).expect("file at the limit");
        assert_eq!(file_sha256(&at_limit), Some(sha256_hex(&bytes)));

        bytes.push(b'a');
        let over = temp.path().join("over.bin");
        std::fs::write(&over, &bytes).expect("file over the limit");
        assert_eq!(file_sha256(&over), None);

        assert_eq!(file_sha256(&temp.path().join("gone.rs")), None);
        assert_eq!(file_sha256(temp.path()), None, "a folder");
    }

    #[test]
    fn a_relative_path_is_taken_from_the_sessions_folder() {
        let folder = std::env::temp_dir().join("app");
        let cwd = folder.to_string_lossy();
        let absolute = folder
            .join("src")
            .join("lib.rs")
            .to_string_lossy()
            .into_owned();
        assert_eq!(full_path("elsewhere", &absolute), absolute);
        assert_eq!(
            full_path(&cwd, "src/lib.rs"),
            folder.join("src/lib.rs").to_string_lossy()
        );
    }
}

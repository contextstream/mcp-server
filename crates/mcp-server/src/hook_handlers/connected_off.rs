//! Sessions whose ContextStream connection lists no tools while their folder
//! is on.
//!
//! Claude Code asks for the hosted server's headers when it connects (`hook
//! mcp-headers`), which answer for the folder its process started in
//! (`super::session_folder`), and again for that folder when the person
//! reconnects the server (`/mcp`, Reconnect). Where ContextStream is off
//! there, the gateway lists no tool, and the session keeps that list until it
//! connects again. Its hooks in a folder where ContextStream is on would then
//! deny calls until `init` ran and advise `mcp__contextstream__search`, tools
//! the session does not have. So while a session's connection lists none, its
//! hooks in an on folder stay as silent as in an off one
//! (`super::answer_for_a_session_without_tools`), and its next prompt says
//! once how to get the tools.
//!
//! **What the connection got.** Claude Code names the session's process to
//! the headers command and to every hook of that process alike, by its
//! messaging socket ([`SOCKET_ENV`]; seen with Claude Code 2.1.352: the same
//! socket in the headers command and in each hook of one process, another in
//! a second process in the same folder, the same after a reconnect, a
//! `/clear` and a `/resume`). The headers command keeps the answer it gave
//! the process ([`Answer`]: `off`, `on` or `default`, when, and the folder it
//! decided for) in `~/.contextstream/connection-answers/`, named by a hash of
//! what tells the process apart (`super::mcp_headers::process_anchor`), and
//! each hook reads its own process's. Only a process that connected without
//! tools is kept: an answer of `on` or `default` changes a kept one and makes
//! none, so a session that always had its tools leaves nothing. After a
//! reconnect that lists the tools, the hooks know it at once: they run as in
//! any on folder, and the session's next prompt opens with the start text,
//! whose sign the global rules wait for
//! (`super::session_start::reconnected_text`).
//!
//! **Which advice.** A reconnect asks for the headers again for the folder
//! the process started in. Where that folder is on now, a reconnect loads the
//! tools ([`RECONNECT`]); where it is still off, the session moved out of it
//! and a reconnect lists nothing again: only a session started where it is
//! now has them ([`moved_advice`]). Each is told once to a conversation in a
//! process, and the other once more when it becomes the one that applies.
//!
//! **The session's record** (`~/.contextstream/connected-off/`, named by a
//! hash of the session id). A session start or resume in an off folder makes
//! it (never a `/clear` or a compaction, which connect nothing): the folder
//! the session started in, the process it runs in (its answer's name and
//! Claude Code's id of it), the advice told, and the answer the start text
//! was given for. The last hook of a session is given no name of its process
//! (Claude Code 2.1.352 takes the socket away from it): the record names it.
//! Where Claude Code names no process at all (an older Claude Code), the
//! record alone says the session connected without tools, as before: it goes
//! when the session calls a ContextStream tool or starts or resumes in an on
//! folder.
//!
//! Both go when the process ends, not when a conversation of it is cleared
//! or another one resumed in it (the connection stays); a file nothing
//! touched for a week goes when another is made. No request is made.
//!
//! Only Claude Code's sessions are recorded: the header is Claude Code's, and
//! it is the client whose shell commands move the session's folder. Codex,
//! Cursor and the clients with hook names of their own are never recorded,
//! so nothing changes for them.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::durable_capture::{sha256_hex, state_dir};
use super::mcp_headers::{ActiveHeader, SOCKET_ENV};

/// Files nothing touched this long are dropped.
const STALE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How often a hook of a session that is still without its tools touches
/// its files, so that a session open for weeks keeps them.
const FRESHEN_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Claude Code's id of the session's process, given to hooks (also the last
/// one) but not to the headers command.
const PID_ENV: &str = "CLAUDE_PID";

/// The advice for a session whose connection was made from a folder that is
/// on now: a reconnect, which connects from there again, loads the tools.
/// `/mcp` preselects Authenticate on the server's page, so the item is named.
pub(crate) const RECONNECT: &str = "ContextStream is on here, but this session connected while it was off, so its ContextStream tools are not loaded. To load them, run `/mcp`, select `contextstream`, and choose Reconnect.";

/// The advice for a session that started in `start`, where ContextStream is
/// still off, and is now in `here`, where it is on: a reconnect connects
/// from `start` again, so only a session started in `here` has the tools.
pub(crate) fn moved_advice(start: &Path, here: Option<&Path>, session: &str) -> String {
    let here = here.map_or_else(
        || "this folder".to_string(),
        |here| here.display().to_string(),
    );
    format!(
        "ContextStream is on in this folder, but this session started in {}, where it is off, so it has no ContextStream tools, and reconnecting will not add them. To use them, exit and start Claude Code in {here}; `claude --resume {session}` there continues this conversation.",
        start.display()
    )
}

/// The answer the headers command gave one process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Answer {
    /// What the header said: `off`, `on` or `default`.
    active: String,
    /// When (RFC 3339): each answer of a process has its own.
    at: String,
    /// The folder the command decided for, the one the process connects
    /// from (`super::session_folder`). Empty where it was not found: that
    /// answer is never `off`.
    folder: PathBuf,
}

impl Answer {
    fn lists_no_tool(&self) -> bool {
        self.active == ActiveHeader::Off.as_str()
    }
}

/// What a session's record holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    /// The folder the session started in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder: Option<PathBuf>,
    /// The name of the answer of the process the session runs in, where
    /// Claude Code names the process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process: Option<String>,
    /// Claude Code's id of that process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    /// The advice told: [`Advice::key`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    told: Vec<String>,
    /// The answer (its `at`) the start text was given for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started: Option<String>,
    /// The answer (its `at`) during which the session called a ContextStream
    /// tool: it has them, whatever the header said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    called: Option<String>,
}

impl Record {
    /// The record as the hook of `me` keeps it. One that another process
    /// wrote (the same conversation resumed in a new process, which connected
    /// anew) tells this one nothing but where the session started.
    fn for_me(self, me: &Me) -> Self {
        let process = me.process_with(Some(&self));
        let another = matches!(
            (&process, &self.process),
            (Some(mine), Some(theirs)) if mine != theirs
        );
        if another {
            return Self {
                folder: self.folder,
                process,
                pid: me.pid,
                ..Self::default()
            };
        }
        Self {
            process: process.or(self.process),
            pid: me.pid.or(self.pid),
            ..self
        }
    }
}

/// Who a hook runs for: the process Claude Code names ([`this_process`]) and
/// its id of it ([`PID_ENV`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Me {
    process: Option<String>,
    pid: Option<u32>,
}

impl Me {
    fn now() -> Self {
        Self {
            process: this_process(),
            pid: std::env::var(PID_ENV)
                .ok()
                .and_then(|pid| pid.trim().parse().ok()),
        }
    }

    /// The process the hook runs in: the one Claude Code names, else (the
    /// last hook of a session) the one `record` names, unless the record was
    /// written by another process.
    fn process_with(&self, record: Option<&Record>) -> Option<String> {
        if let Some(process) = &self.process {
            return Some(process.clone());
        }
        let record = record?;
        match (record.pid, self.pid) {
            (Some(theirs), Some(mine)) if theirs != mine => None,
            _ => record.process.clone(),
        }
    }
}

/// The advice a session lacking its tools is given.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Advice {
    Reconnect,
    Moved { start: PathBuf },
}

impl Advice {
    fn key(&self) -> &'static str {
        match self {
            Self::Reconnect => "reconnect",
            Self::Moved { .. } => "moved",
        }
    }
}

/// What a hook in a folder where ContextStream is on knows of the session's
/// ContextStream tools.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Tools {
    /// Nothing says it lacks them: the hook runs as in any on folder.
    Listed,
    /// Its connection lists none.
    Missing(Missing),
    /// It has them again after its connection listed none, and was not given
    /// the start text since: the hook runs as in any on folder, and the next
    /// prompt gives it the start text ([`take_start`]).
    Back(Back),
}

/// A session whose connection lists no ContextStream tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Missing {
    /// The folder the connection was made from, where known.
    folder: Option<PathBuf>,
}

/// A session whose connection lists ContextStream's tools again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Back {
    /// The answer that lists them (its `at`).
    at: String,
}

fn answers_dir() -> Option<PathBuf> {
    Some(state_dir()?.join("connection-answers"))
}

fn records_dir() -> Option<PathBuf> {
    Some(state_dir()?.join("connected-off"))
}

/// The name a text is kept under: a hash, nothing of the text itself.
fn hashed(text: &str) -> String {
    sha256_hex(text.as_bytes())[..32].to_string()
}

/// The name of this process's answer, where Claude Code names the process
/// (on Unix; not an older Claude Code, and not in the last hook of a
/// session). Its session start's record of its folder has the same name
/// (`super::session_folder`).
pub(super) fn this_process() -> Option<String> {
    let socket = std::env::var_os(SOCKET_ENV).filter(|value| !value.is_empty())?;
    let anchor = super::mcp_headers::process_anchor(Path::new(&socket))?;
    Some(hashed(&anchor))
}

/// The session id of a Claude Code hook input. `None` for another client's.
pub(super) fn session_of(input: &Value) -> Option<&str> {
    if super::host::named().is_some()
        || super::input_is_codex(input)
        || super::input_is_cursor(input)
    {
        return None;
    }
    input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// What started the session (`source`, or `trigger`): `startup` when the
/// input does not say.
pub(super) fn source_of(input: &Value) -> &str {
    input
        .get("source")
        .or_else(|| input.get("trigger"))
        .and_then(Value::as_str)
        .unwrap_or("startup")
}

/// The folder a hook input is for.
pub(super) fn cwd_of(input: &Value) -> Option<PathBuf> {
    input
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from)
}

/// Write `value` whole (beside the file, then renamed over it), readable by
/// the person only.
pub(super) fn write_whole<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    use std::io::Write;
    let json = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("record");
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&json)?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn age_of(path: &Path) -> Option<Duration> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()?
        .elapsed()
        .ok()
}

/// Drop the files of `dir` nothing touched for a week.
pub(super) fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if age_of(&entry.path()).is_some_and(|age| age > STALE) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Touch a file of a session that is still without its tools, at most once
/// a day, so that pruning leaves it while the session lives.
pub(super) fn freshen(path: &Path) {
    if age_of(path).is_some_and(|age| age > FRESHEN_AFTER) {
        let _ = std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(std::time::SystemTime::now()));
    }
}

// ---------------------------------------------------------------------------
// The headers command's side.

/// The headers command answered `state` for this process, for `folder`
/// (`None` where it was not found): kept where the process connected
/// without tools, or did before. Local files only; nothing where Claude Code
/// does not name the process.
pub(crate) fn answered(state: ActiveHeader, folder: Option<&Path>) {
    if let (Some(dir), Some(process)) = (answers_dir(), this_process()) {
        answered_in(&dir, &process, state, folder.unwrap_or(Path::new("")));
    }
}

fn answered_in(dir: &Path, process: &str, state: ActiveHeader, folder: &Path) {
    let path = dir.join(process);
    if !state.is_off() && !path.exists() {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    prune(dir);
    let answer = Answer {
        active: state.as_str().to_string(),
        at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        folder: folder.to_path_buf(),
    };
    let _ = write_whole(&path, &answer);
}

fn answer_in(dir: &Path, process: &str) -> Option<Answer> {
    serde_json::from_str(&std::fs::read_to_string(dir.join(process)).ok()?).ok()
}

// ---------------------------------------------------------------------------
// The hooks' side.

fn record_path(dir: &Path, session: &str) -> PathBuf {
    dir.join(hashed(session))
}

fn read_record(path: &Path) -> Option<Record> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(match text.trim() {
        // Written before records held more than this.
        "" => Record::default(),
        "told" => Record {
            told: vec!["reconnect".to_string(), "moved".to_string()],
            ..Record::default()
        },
        text => serde_json::from_str(text).unwrap_or_default(),
    })
}

fn write_record(dir: &Path, path: &Path, record: &Record) -> bool {
    std::fs::create_dir_all(dir).is_ok() && write_whole(path, record).is_ok()
}

/// The session started or resumed in a folder where ContextStream is off:
/// Claude Code connects at a startup and at a resume, from that folder, and
/// the connection lists no tool. Remembered for when the session moves into
/// a folder where it is on, and so that its process's answer goes when it
/// ends. Not at a `/clear` or a compaction, which connect nothing.
pub(crate) fn started_off(input: &Value) {
    if !matches!(source_of(input), "startup" | "resume") {
        return;
    }
    let (Some(dir), Some(session)) = (records_dir(), session_of(input)) else {
        return;
    };
    started_off_in(&dir, session, cwd_of(input), &Me::now());
}

fn started_off_in(dir: &Path, session: &str, folder: Option<PathBuf>, me: &Me) {
    let path = record_path(dir, session);
    if let Some(record) = read_record(&path) {
        // This process's record of the session stays as it is (what it told
        // stays told), and so does any where no process is named.
        if me.process.is_none() || record.process == me.process {
            return;
        }
    }
    let record = Record {
        folder,
        process: me.process.clone(),
        pid: me.pid,
        ..Record::default()
    };
    if std::fs::create_dir_all(dir).is_ok() {
        prune(dir);
        let _ = write_whole(&path, &record);
    }
}

/// What a hook named `name` in a folder where ContextStream is on knows of
/// the session's tools. Local files only.
pub(crate) fn tools(name: &str, input: &Value) -> Tools {
    let (Some(session), Some(records), Some(answers)) =
        (session_of(input), records_dir(), answers_dir())
    else {
        return Tools::Listed;
    };
    tools_in(&records, &answers, session, &Me::now(), name, input)
}

fn tools_in(
    records: &Path,
    answers: &Path,
    session: &str,
    me: &Me,
    name: &str,
    input: &Value,
) -> Tools {
    let path = record_path(records, session);
    let record = read_record(&path);
    let process = me.process_with(record.as_ref());
    let answer = process
        .as_deref()
        .and_then(|process| answer_in(answers, process));
    let (Some(process), Some(answer)) = (process, answer) else {
        // No answer kept: the process connected with its tools. Only a record
        // that names no process (an older Claude Code) says otherwise.
        return match record {
            Some(record) if record.process.is_none() => legacy(name, input, &path, record),
            _ => Tools::Listed,
        };
    };
    let record = record.unwrap_or_default().for_me(&Me {
        process: Some(process.clone()),
        pid: me.pid,
    });
    let listed = !answer.lists_no_tool() || record.called.as_deref() == Some(answer.at.as_str());
    if !listed {
        // Only a session that has them can call one (a gateway that lists
        // them whatever the header says).
        if calls_a_contextstream_tool(name, input) {
            let record = Record {
                called: Some(answer.at.clone()),
                ..record
            };
            write_record(records, &path, &record);
            return Tools::Back(Back { at: answer.at });
        }
        freshen(&answers.join(&process));
        freshen(&path);
        return Tools::Missing(Missing {
            folder: Some(answer.folder),
        });
    }
    if record.started.as_deref() == Some(answer.at.as_str()) {
        return Tools::Listed;
    }
    Tools::Back(Back { at: answer.at })
}

/// Where Claude Code names no process: the record alone says the session
/// connected while it was off. It has its tools again when it calls one (it
/// reconnected), or starts or resumes here (a new process, which connects
/// from this folder); the record is dropped then.
fn legacy(name: &str, input: &Value, path: &Path, record: Record) -> Tools {
    let again = match name {
        "session-start" | "session-init" => matches!(source_of(input), "startup" | "resume"),
        _ => calls_a_contextstream_tool(name, input),
    };
    if again {
        let _ = std::fs::remove_file(path);
        return Tools::Listed;
    }
    Tools::Missing(Missing {
        folder: record.folder,
    })
}

fn calls_a_contextstream_tool(name: &str, input: &Value) -> bool {
    matches!(
        name,
        "pre-tool-use" | "post-tool-use" | "post-tool-use-failure"
    ) && super::pre_tool_use::calls_a_contextstream_tool(input)
}

/// The advice for a session lacking its tools, the first time it applies to
/// this conversation in this process; `None` after, and where it cannot be
/// recorded as told.
pub(crate) fn advice_once(input: &Value, missing: &Missing) -> Option<String> {
    let session = session_of(input)?;
    let dir = records_dir()?;
    let start_is_on = |folder: &Path| super::folder::decide_in_time(folder).map(|d| d.is_on());
    advice_once_in(
        &dir,
        session,
        &Me::now(),
        missing,
        cwd_of(input).as_deref(),
        start_is_on,
    )
}

fn advice_once_in(
    dir: &Path,
    session: &str,
    me: &Me,
    missing: &Missing,
    here: Option<&Path>,
    start_is_on: impl Fn(&Path) -> Option<bool>,
) -> Option<String> {
    let advice = match &missing.folder {
        Some(start) if start_is_on(start) == Some(false) => Advice::Moved {
            start: start.clone(),
        },
        // A folder that cannot be decided in time: the reconnect, the
        // cheaper thing to try.
        _ => Advice::Reconnect,
    };
    let path = record_path(dir, session);
    let mut record = read_record(&path).unwrap_or_default().for_me(me);
    if record.told.iter().any(|told| told == advice.key()) {
        return None;
    }
    record.told.push(advice.key().to_string());
    if !write_record(dir, &path, &record) {
        return None;
    }
    Some(match advice {
        Advice::Reconnect => RECONNECT.to_string(),
        Advice::Moved { start } => moved_advice(&start, here, session),
    })
}

/// Take the start text's turn for a session whose tools are back: true the
/// first time for this answer, false after (and where it cannot be kept).
pub(crate) fn take_start(input: &Value, back: &Back) -> bool {
    let (Some(dir), Some(session)) = (records_dir(), session_of(input)) else {
        return false;
    };
    take_start_in(&dir, session, &Me::now(), back)
}

fn take_start_in(dir: &Path, session: &str, me: &Me, back: &Back) -> bool {
    let path = record_path(dir, session);
    let record = read_record(&path).unwrap_or_default().for_me(me);
    if record.started.as_deref() == Some(back.at.as_str()) {
        return false;
    }
    let record = Record {
        started: Some(back.at.clone()),
        ..record
    };
    write_record(dir, &path, &record)
}

/// The session ended. Where its process ends with it, the process's answer
/// and the records of its conversations go (the record names the process:
/// Claude Code 2.1.352 gives that last hook no name of it). A conversation
/// that was cleared, or left for another one resumed in the same process,
/// keeps them: the connection stays.
pub(crate) fn ended(input: &Value) {
    let reason = input.get("reason").and_then(Value::as_str);
    if matches!(reason, Some("clear" | "resume")) {
        return;
    }
    let (Some(session), Some(records), Some(answers)) =
        (session_of(input), records_dir(), answers_dir())
    else {
        return;
    };
    ended_in(&records, &answers, session, &Me::now());
}

fn ended_in(records: &Path, answers: &Path, session: &str, me: &Me) {
    let path = record_path(records, session);
    let record = read_record(&path);
    let process = me.process_with(record.as_ref());
    // A record that names no process is this session's alone.
    if record.is_some_and(|record| record.process.is_none()) {
        let _ = std::fs::remove_file(&path);
    }
    let Some(process) = process else {
        return;
    };
    let _ = std::fs::remove_file(answers.join(&process));
    let Ok(entries) = std::fs::read_dir(records) else {
        return;
    };
    for entry in entries.flatten() {
        let theirs = read_record(&entry.path()).and_then(|record| record.process);
        if theirs.as_deref() == Some(process.as_str()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SESSION: &str = "11111111-2222-4333-8444-555555555555";

    struct Dirs {
        _temp: tempfile::TempDir,
        records: PathBuf,
        answers: PathBuf,
    }

    fn dirs() -> Dirs {
        let temp = tempfile::tempdir().unwrap();
        let records = temp.path().join("connected-off");
        let answers = temp.path().join("connection-answers");
        Dirs {
            _temp: temp,
            records,
            answers,
        }
    }

    fn me(process: &str, pid: u32) -> Me {
        Me {
            process: Some(process.to_string()),
            pid: Some(pid),
        }
    }

    /// The last hook of a session: Claude Code's id of the process, no name.
    fn last(pid: u32) -> Me {
        Me {
            process: None,
            pid: Some(pid),
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn named(dir: &Path, session: &str) -> String {
        record_path(dir, session)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn prompt() -> Value {
        json!({"session_id": SESSION, "hook_event_name": "UserPromptSubmit"})
    }

    fn call(tool: &str) -> Value {
        json!({"session_id": SESSION, "hook_event_name": "PreToolUse",
            "tool_name": tool, "tool_input": {}})
    }

    fn wait_a_tick() {
        // Each answer has its own time, to the microsecond.
        std::thread::sleep(Duration::from_millis(2));
    }

    #[test]
    fn only_a_claude_code_session_has_an_id_to_record() {
        assert_eq!(
            session_of(&json!({"session_id": "s-1", "hook_event_name": "SessionStart"})),
            Some("s-1")
        );
        // Codex and Cursor are not recorded, and neither is an input
        // without an id.
        assert_eq!(
            session_of(&json!({"session_id": "s-1", "turn_id": "t", "model": "gpt-6"})),
            None
        );
        assert_eq!(
            session_of(&json!({"session_id": "s-1", "hook_event_name": "sessionStart"})),
            None
        );
        assert_eq!(session_of(&json!({"session_id": "  "})), None);
        assert_eq!(session_of(&json!({})), None);
    }

    #[test]
    fn only_a_process_that_connected_without_tools_is_kept() {
        let d = dirs();
        let folder = Path::new("/work/app");
        // Connected with its tools: nothing is kept.
        answered_in(&d.answers, "p1", ActiveHeader::On, folder);
        answered_in(&d.answers, "p1", ActiveHeader::Default, folder);
        assert!(files(&d.answers).is_empty());
        // Without: kept, with the word, the time and the folder.
        answered_in(&d.answers, "p1", ActiveHeader::Off, folder);
        let off = answer_in(&d.answers, "p1").unwrap();
        assert_eq!((off.active.as_str(), off.folder.as_path()), ("off", folder));
        // A reconnect that lists them changes it.
        wait_a_tick();
        answered_in(&d.answers, "p1", ActiveHeader::On, folder);
        let on = answer_in(&d.answers, "p1").unwrap();
        assert_eq!(on.active, "on");
        assert_ne!(on.at, off.at);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(d.answers.join("p1"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Nothing left beside it.
        assert_eq!(files(&d.answers), vec!["p1".to_string()]);
    }

    #[test]
    fn the_advice_follows_the_folder_the_connection_was_made_from_and_is_told_once_each() {
        let d = dirs();
        let start = PathBuf::from("/work/scratch");
        let here = PathBuf::from("/work/app");
        let missing = Missing {
            folder: Some(start.clone()),
        };
        let advise = |who: &Me, start_on: bool| {
            advice_once_in(&d.records, SESSION, who, &missing, Some(&here), |_| {
                Some(start_on)
            })
        };
        let p1 = me("p1", 41);
        // The start folder is still off: the session moved.
        let moved = advise(&p1, false).expect("told");
        assert_eq!(moved, moved_advice(&start, Some(&here), SESSION));
        assert!(moved.contains("started in /work/scratch, where it is off"));
        assert!(moved.contains("start Claude Code in /work/app"));
        assert!(moved.contains(&format!("`claude --resume {SESSION}`")));
        assert!(
            !moved.contains("/mcp") && !moved.contains("mcp__"),
            "{moved}"
        );
        assert_eq!(advise(&p1, false), None, "once");
        // The start folder was turned on: the reconnect, once.
        assert_eq!(advise(&p1, true).as_deref(), Some(RECONNECT));
        assert_eq!(advise(&p1, true), None);
        assert_eq!(advise(&p1, false), None);
        // Neither carries the sign the global rules wait for.
        for text in [moved.as_str(), RECONNECT] {
            assert!(!text.starts_with("[CONTEXTSTREAM"), "{text}");
        }
        assert!(RECONNECT.contains("`/mcp`, select `contextstream`, and choose Reconnect"));
        // The same conversation resumed in another process: told anew.
        assert!(advise(&me("p2", 42), false).is_some());
    }

    #[test]
    fn a_reconnect_that_lists_the_tools_ends_the_silence_and_the_start_text_is_due_once() {
        let d = dirs();
        let start = PathBuf::from("/work/flip");
        let p1 = me("p1", 41);
        let tools =
            |who: &Me, name: &str| tools_in(&d.records, &d.answers, SESSION, who, name, &prompt());
        // Nothing kept: listed.
        assert_eq!(tools(&p1, "user-prompt-submit"), Tools::Listed);
        started_off_in(&d.records, SESSION, Some(start.clone()), &p1);
        answered_in(&d.answers, "p1", ActiveHeader::Off, &start);
        assert_eq!(
            tools(&p1, "stop"),
            Tools::Missing(Missing {
                folder: Some(start.clone())
            })
        );
        // Another process in the same folder that connected with its tools.
        assert_eq!(tools(&me("p2", 42), "stop"), Tools::Listed);
        // The reconnect.
        wait_a_tick();
        answered_in(&d.answers, "p1", ActiveHeader::On, &start);
        let Tools::Back(back) = tools(&p1, "user-prompt-submit") else {
            panic!("the tools are back");
        };
        assert!(take_start_in(&d.records, SESSION, &p1, &back));
        assert!(!take_start_in(&d.records, SESSION, &p1, &back));
        assert_eq!(tools(&p1, "user-prompt-submit"), Tools::Listed);
        // Off again, and on again: due again.
        wait_a_tick();
        answered_in(&d.answers, "p1", ActiveHeader::Off, &start);
        assert!(matches!(tools(&p1, "stop"), Tools::Missing(_)));
        wait_a_tick();
        answered_in(&d.answers, "p1", ActiveHeader::On, &start);
        assert!(matches!(tools(&p1, "stop"), Tools::Back(_)));
    }

    #[test]
    fn a_contextstream_call_shows_the_session_has_its_tools_whatever_the_header_said() {
        let d = dirs();
        let start = PathBuf::from("/work/scratch");
        let p1 = me("p1", 41);
        answered_in(&d.answers, "p1", ActiveHeader::Off, &start);
        let tools =
            |name: &str, input: &Value| tools_in(&d.records, &d.answers, SESSION, &p1, name, input);
        assert!(matches!(tools("stop", &prompt()), Tools::Missing(_)));
        assert!(matches!(
            tools("pre-tool-use", &call("Grep")),
            Tools::Missing(_)
        ));
        let Tools::Back(back) = tools("pre-tool-use", &call("mcp__contextstream__init")) else {
            panic!("it has them");
        };
        assert!(take_start_in(&d.records, SESSION, &p1, &back));
        assert_eq!(tools("stop", &prompt()), Tools::Listed);
        // A new answer of the process is decided anew.
        wait_a_tick();
        answered_in(&d.answers, "p1", ActiveHeader::Off, &start);
        assert!(matches!(tools("stop", &prompt()), Tools::Missing(_)));
    }

    #[test]
    fn a_cleared_conversation_is_known_by_its_process() {
        let d = dirs();
        let start = PathBuf::from("/work/scratch");
        let p1 = me("p1", 41);
        answered_in(&d.answers, "p1", ActiveHeader::Off, &start);
        // `/clear` gave the conversation a new id, and nothing is recorded
        // for it: its process still lacks the tools.
        assert_eq!(
            tools_in(
                &d.records,
                &d.answers,
                "after-clear",
                &p1,
                "stop",
                &prompt()
            ),
            Tools::Missing(Missing {
                folder: Some(start.clone())
            })
        );
    }

    #[test]
    fn without_a_name_for_the_process_the_record_decides_as_before() {
        let d = dirs();
        let start = PathBuf::from("/work/scratch");
        let older = Me::default();
        let tools = |name: &str, input: &Value| {
            tools_in(&d.records, &d.answers, SESSION, &older, name, input)
        };
        assert_eq!(tools("stop", &prompt()), Tools::Listed);
        started_off_in(&d.records, SESSION, Some(start.clone()), &older);
        assert_eq!(
            tools("stop", &prompt()),
            Tools::Missing(Missing {
                folder: Some(start.clone())
            })
        );
        // A session start here: a new process, which connects from here.
        let resumed = json!({"session_id": SESSION, "source": "resume"});
        assert_eq!(tools("session-start", &resumed), Tools::Listed);
        assert!(files(&d.records).is_empty());
        // A ContextStream call: it reconnected.
        started_off_in(&d.records, SESSION, Some(start), &older);
        assert_eq!(
            tools("pre-tool-use", &call("mcp__contextstream__search")),
            Tools::Listed
        );
        assert!(files(&d.records).is_empty());
        // A record written before records held more is read as before.
        let path = record_path(&d.records, SESSION);
        std::fs::create_dir_all(&d.records).unwrap();
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            tools("stop", &prompt()),
            Tools::Missing(Missing { folder: None })
        );
        std::fs::write(&path, "told").unwrap();
        let missing = Missing { folder: None };
        assert_eq!(
            advice_once_in(&d.records, SESSION, &older, &missing, None, |_| None),
            None
        );
    }

    #[test]
    fn a_record_names_nothing_of_the_session_and_an_old_one_is_dropped() {
        let d = dirs();
        let p1 = me("p1", 41);
        started_off_in(&d.records, SESSION, Some(PathBuf::from("/w")), &p1);
        let path = record_path(&d.records, SESSION);
        let name = named(&d.records, SESSION);
        assert_eq!(name.len(), 32);
        assert!(!name.contains("1111"), "{name}");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("1111"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Recording again in the same process leaves it as it is (a told one
        // stays told).
        let missing = Missing { folder: None };
        advice_once_in(&d.records, SESSION, &p1, &missing, None, |_| None).unwrap();
        let told = std::fs::read_to_string(&path).unwrap();
        started_off_in(&d.records, SESSION, Some(PathBuf::from("/w")), &p1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), told);
        // A week without a touch: gone when the next record is made.
        let long_ago = std::time::SystemTime::now() - STALE - Duration::from_secs(60);
        let age = |path: &Path| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        };
        age(&path);
        started_off_in(&d.records, "another-session", None, &me("p2", 42));
        assert!(!path.exists());
        assert!(record_path(&d.records, "another-session").exists());
        // So is an old answer.
        answered_in(&d.answers, "p1", ActiveHeader::Off, Path::new("/w"));
        age(&d.answers.join("p1"));
        answered_in(&d.answers, "p2", ActiveHeader::Off, Path::new("/w"));
        assert_eq!(files(&d.answers), vec!["p2".to_string()]);
        // While a session is without its tools, its hooks keep its files.
        age(&d.answers.join("p2"));
        tools_in(
            &d.records,
            &d.answers,
            "another-session",
            &me("p2", 42),
            "stop",
            &prompt(),
        );
        answered_in(&d.answers, "p3", ActiveHeader::Off, Path::new("/w"));
        assert_eq!(files(&d.answers), vec!["p2".to_string(), "p3".to_string()]);
    }

    #[test]
    fn the_end_of_the_process_takes_its_answer_and_records_and_nothing_else() {
        let d = dirs();
        let w = Path::new("/w");
        let (p1, p2) = (me("p1", 41), me("p2", 42));
        answered_in(&d.answers, "p1", ActiveHeader::Off, w);
        answered_in(&d.answers, "p2", ActiveHeader::Off, w);
        started_off_in(&d.records, "before-clear", Some(w.to_path_buf()), &p1);
        let missing = Missing { folder: None };
        advice_once_in(&d.records, "after-clear", &p1, &missing, None, |_| None).unwrap();
        started_off_in(&d.records, "other", Some(w.to_path_buf()), &p2);
        // The last hook of the conversation in another process that resumed
        // it meanwhile: not p1's end, and that process had its tools.
        let session_end = json!({"session_id": "after-clear", "reason": "prompt_input_exit"});
        let elsewhere = last(43);
        assert_eq!(
            tools_in(
                &d.records,
                &d.answers,
                "after-clear",
                &elsewhere,
                "session-end",
                &session_end
            ),
            Tools::Listed
        );
        ended_in(&d.records, &d.answers, "after-clear", &elsewhere);
        assert_eq!(files(&d.answers), vec!["p1".to_string(), "p2".to_string()]);
        // p1's own last hook: no name of the process, the record has it.
        assert!(matches!(
            tools_in(
                &d.records,
                &d.answers,
                "after-clear",
                &last(41),
                "session-end",
                &session_end
            ),
            Tools::Missing(_)
        ));
        ended_in(&d.records, &d.answers, "after-clear", &last(41));
        assert_eq!(files(&d.answers), vec!["p2".to_string()]);
        assert_eq!(files(&d.records), vec![named(&d.records, "other")]);
    }
}

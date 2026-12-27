//! Which of Claude Code's sessions a local server works for.
//!
//! Claude Code starts a local server with the id of its session in the
//! environment ([`SESSION_ENV`]) and names no session in a call. The server
//! lives on through a `/clear` and a `/resume`: the session is another one
//! then, and the environment still names the first (seen with Claude Code
//! 2.1.358). The hooks are told the session they run in. So the API heard of
//! one Claude Code under the id its hooks name and, from the local server,
//! under ids that nothing tied to it, and each stood on the Agent Hub as an
//! agent of its own.
//!
//! A session start and a prompt write their session down under the name of
//! the process they run in ([`heard`]), which Claude Code gives its hooks and
//! its servers alike (`super::connected_off::this_process`), and the server
//! reads it there ([`of_this_process`]). Before the first of them, and where
//! Claude Code names no process, the environment's id counts.
//!
//! The record is `~/.contextstream/process-sessions/<digest>`, readable by
//! the person alone: the session's id and nothing else. One that nothing
//! touched for a week goes when another is made. Nothing is sent anywhere.

use mcp_client::host_session::HostSession;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

use super::connected_off::{freshen, prune, session_of, this_process, write_whole};
use super::durable_capture::state_dir;

/// The folder of the records, in `~/.contextstream`.
const RECORDS: &str = "process-sessions";

/// Where Claude Code names the session that it starts a server for.
const SESSION_ENV: &str = "CLAUDE_CODE_SESSION_ID";

/// What a record holds.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    /// The session the process is in.
    session: String,
}

fn records_dir() -> Option<PathBuf> {
    Some(state_dir()?.join(RECORDS))
}

/// A hook of Claude Code runs in the session its `input` names: that one is
/// its process's now. A subagent's hooks name their parent's session and say
/// nothing new. Nothing for another client's hook, and none where Claude Code
/// names no process (Windows, an older Claude Code). Local files only.
pub(crate) fn heard(input: &Value) {
    if input.get("agent_id").is_some_and(|agent| !agent.is_null()) {
        return;
    }
    if let (Some(session), Some(dir), Some(process)) =
        (session_of(input), records_dir(), this_process())
    {
        heard_in(&dir, &process, session);
    }
}

fn heard_in(dir: &Path, process: &str, session: &str) {
    let path = dir.join(process);
    if recorded_in(dir, process).as_deref() == Some(session) {
        return freshen(&path);
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if !path.exists() {
        prune(dir);
    }
    let record = Record {
        session: session.to_string(),
    };
    let _ = write_whole(&path, &record);
}

fn recorded_in(dir: &Path, process: &str) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(process)).ok()?;
    serde_json::from_str::<Record>(&text)
        .ok()
        .map(|record| record.session)
}

/// The session of the Claude Code that started this server. Only for a call
/// of Claude Code: another client that was started from its shell finds the
/// same names in its environment.
pub(crate) fn of_this_process() -> Option<HostSession> {
    let recorded = records_dir()
        .zip(this_process())
        .and_then(|(dir, process)| recorded_in(&dir, &process));
    session_among(recorded, std::env::var(SESSION_ENV).ok())
}

/// The session the hooks wrote down, else the one the server was started for.
fn session_among(recorded: Option<String>, started_for: Option<String>) -> Option<HostSession> {
    [recorded, started_for]
        .into_iter()
        .flatten()
        .find_map(|id| HostSession::named(&id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "44444444-4444-4444-8444-444444444444";
    const NEXT: &str = "55555555-5555-4555-8555-555555555555";

    fn id(session: Option<HostSession>) -> Option<String> {
        session.map(|session| {
            assert_eq!(session.parent, None);
            session.id
        })
    }

    #[test]
    fn a_process_is_in_the_session_its_hooks_heard_last() {
        let dir = tempfile::tempdir().expect("a folder");
        let dir = dir.path().join(RECORDS);
        assert_eq!(recorded_in(&dir, "one"), None);
        heard_in(&dir, "one", FIRST);
        heard_in(&dir, "two", FIRST);
        heard_in(&dir, "one", NEXT);
        assert_eq!(recorded_in(&dir, "one").as_deref(), Some(NEXT));
        // Another process in the same folder is in a session of its own.
        assert_eq!(recorded_in(&dir, "two").as_deref(), Some(FIRST));
        // What cannot be read is as good as nothing, and is written anew.
        std::fs::write(dir.join("one"), "half a rec").expect("write");
        assert_eq!(recorded_in(&dir, "one"), None);
        heard_in(&dir, "one", NEXT);
        assert_eq!(recorded_in(&dir, "one").as_deref(), Some(NEXT));
    }

    #[test]
    fn a_record_that_says_the_same_is_not_written_again() {
        let dir = tempfile::tempdir().expect("a folder");
        let written = |process: &str| {
            std::fs::metadata(dir.path().join(process))
                .and_then(|meta| meta.modified())
                .expect("a record")
        };
        heard_in(dir.path(), "one", FIRST);
        let before = written("one");
        std::thread::sleep(std::time::Duration::from_millis(20));
        heard_in(dir.path(), "one", FIRST);
        assert_eq!(written("one"), before);
        heard_in(dir.path(), "one", NEXT);
        assert!(written("one") > before);
    }

    #[cfg(unix)]
    #[test]
    fn a_record_is_the_persons_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("a folder");
        heard_in(dir.path(), "one", FIRST);
        let mode = std::fs::metadata(dir.path().join("one"))
            .expect("a record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_environment_counts_until_a_hook_was_heard() {
        let said = |id: &str| Some(id.to_string());
        assert_eq!(id(session_among(None, None)), None);
        assert_eq!(id(session_among(None, said(FIRST))), said(FIRST));
        assert_eq!(id(session_among(said(NEXT), said(FIRST))), said(NEXT));
        assert_eq!(id(session_among(said(NEXT), None)), said(NEXT));
        // Only an id is an id.
        assert_eq!(
            id(session_among(said("two words"), said(FIRST))),
            said(FIRST)
        );
        assert_eq!(id(session_among(None, said(" "))), None);
    }
}

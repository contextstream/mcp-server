//! How long a check takes on this machine, measured around the `Bash` call
//! that ran it.
//!
//! A check the routing keeps here (`mcp_client::check_routing`) runs as
//! typed, so nothing of ours is in the command to time it. The hook before
//! the call leaves a stamp, and the hook after it (success or failure) turns
//! the stamp into a timing. Only a line with exactly one check is stamped:
//! the call's time is then that check's, give or take the `cd` or the edit
//! typed before it. A call sent to the background is not timed.
//!
//! The time includes any wait for the person's approval of the command, so
//! it can be too long, never too short. Too long sends the check to the
//! hosted runner next time, which is what happened to every check before.
//! A call that ended in a moment, with an exit that says the check did not
//! get to run, times nothing (`check_routing::tells_how_long`): that moment
//! is not the check's.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mcp_client::check_routing::{self, Outcome};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const STAMP_DIR: &str = "check-timing";
/// A stamp nothing settled (the session ended mid-command) is removed after this.
const STAMP_MAX_AGE: Duration = Duration::from_secs(6 * 3600);
const MAX_STAMPS: usize = 256;

fn stamp_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".contextstream").join(STAMP_DIR))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The call a hook payload is about: its tool-use id, else the session and the command.
fn call_key(input: &Value) -> Option<String> {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let identity = match text("tool_use_id") {
        Some(id) => id.to_string(),
        None => {
            let command = input
                .get("tool_input")
                .and_then(|tool_input| tool_input.get("command"))
                .and_then(Value::as_str)?;
            format!("{}\n{command}", text("session_id")?)
        }
    };
    Some(hex::encode(Sha256::digest(identity.as_bytes()))[..24].to_string())
}

/// Before the call: when the line keeps exactly one check here and sends
/// none, leave a stamp for it.
pub(crate) fn stamp(input: &Value, cwd: &str, rewrite: &super::command_rewrite::Rewrite) {
    if let Some(dir) = stamp_dir() {
        stamp_in(&dir, input, cwd, rewrite, now_ms());
    }
}

fn stamp_in(
    dir: &Path,
    input: &Value,
    cwd: &str,
    rewrite: &super::command_rewrite::Rewrite,
    now_ms: u64,
) {
    let [check] = rewrite.kept_here.as_slice() else {
        return;
    };
    let in_background = input
        .get("tool_input")
        .and_then(|tool_input| tool_input.get("run_in_background"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if rewrite.output.is_some() || in_background || cwd.trim().is_empty() {
        return;
    }
    let Some(key) = call_key(input) else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    prune(dir, now_ms);
    let stamp = json!({"command": check, "cwd": cwd, "started_ms": now_ms});
    let _ = std::fs::write(dir.join(format!("{key}.json")), stamp.to_string());
}

/// Remove stamps nothing settled, and the oldest when there are too many.
fn prune(dir: &Path, now_ms: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut stamps: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            let at = modified.duration_since(UNIX_EPOCH).ok()?.as_millis();
            Some((u64::try_from(at).unwrap_or(u64::MAX), entry.path()))
        })
        .collect();
    stamps.sort();
    let too_many = stamps.len().saturating_sub(MAX_STAMPS);
    for (index, (at, path)) in stamps.iter().enumerate() {
        let stale = now_ms.saturating_sub(*at) > STAMP_MAX_AGE.as_millis() as u64;
        if stale || index < too_many {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// After the call: the check a stamp was left for, and how long the call took,
/// where that tells how long the check takes.
fn settle_in(dir: &Path, input: &Value, now_ms: u64) -> Option<(String, String, Duration)> {
    let path = dir.join(format!("{}.json", call_key(input)?));
    let raw = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let stamp: Value = serde_json::from_slice(&raw).ok()?;
    let started = stamp.get("started_ms")?.as_u64()?;
    let took = Duration::from_millis(now_ms.checked_sub(started)?);
    let counts = check_routing::tells_how_long(named_exit(input), took);
    (took <= STAMP_MAX_AGE && counts).then_some(())?;
    Some((
        stamp.get("cwd")?.as_str()?.to_string(),
        stamp.get("command")?.as_str()?.to_string(),
        took,
    ))
}

/// The exit status a host names for a call: a field of its response, or the
/// first words of a failed call's error ("Exit code 78").
fn named_exit(input: &Value) -> Option<i32> {
    let response = input.get("tool_response");
    let field = ["exit_code", "exitCode"]
        .iter()
        .find_map(|key| response?.get(key)?.as_i64());
    let said = || {
        let error = input.get("error")?.as_str()?;
        let code = error.trim_start().strip_prefix("Exit code ")?;
        code.split_whitespace().next()?.parse().ok()
    };
    field
        .or_else(said)
        .and_then(|exit| i32::try_from(exit).ok())
}

/// After the call, whether it succeeded or failed: remember how long the
/// check it kept here took.
pub(crate) fn settle(input: &Value) {
    let Some(dir) = stamp_dir() else {
        return;
    };
    if let Some((cwd, command, took)) = settle_in(&dir, input, now_ms()) {
        check_routing::remember(Path::new(&cwd), &command, Outcome::RanHere(took));
    }
}

#[cfg(test)]
mod tests {
    use super::super::command_rewrite::Rewrite;
    use super::*;

    fn call(id: &str, command: &str) -> Value {
        json!({
            "session_id": "session-1",
            "tool_use_id": id,
            "tool_name": "Bash",
            "tool_input": {"command": command},
        })
    }

    fn kept(checks: &[&str]) -> Rewrite {
        Rewrite {
            output: None,
            kept_here: checks.iter().map(|check| check.to_string()).collect(),
        }
    }

    #[test]
    fn a_line_with_one_check_kept_here_is_timed_from_before_the_call_to_after_it() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("stamps");
        let line = "sed -i s/a/b/ models/git/a.go && go test ./models/git/";
        let input = call("toolu_1", line);

        stamp_in(
            &dir,
            &input,
            "/work/gitea",
            &kept(&["go test ./models/git/"]),
            1_000_000,
        );
        // The hook after the call names the same call; the stamp is used once.
        assert_eq!(
            settle_in(&dir, &input, 1_003_400),
            Some((
                "/work/gitea".to_string(),
                "go test ./models/git/".to_string(),
                Duration::from_millis(3_400)
            ))
        );
        assert_eq!(settle_in(&dir, &input, 1_003_500), None);
        // Another call has no stamp.
        assert_eq!(settle_in(&dir, &call("toolu_2", line), 1_003_400), None);

        // Without a tool-use id, the session and the command name the call.
        let mut anonymous = input.clone();
        anonymous.as_object_mut().unwrap().remove("tool_use_id");
        stamp_in(
            &dir,
            &anonymous,
            "/work/gitea",
            &kept(&["go test ./models/git/"]),
            2_000_000,
        );
        assert!(settle_in(&dir, &anonymous, 2_000_900).is_some());
    }

    #[test]
    fn nothing_is_timed_when_the_calls_time_is_not_one_checks_time() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("stamps");
        let input = call("toolu_1", "go build ./... && go test ./...");
        let none_left = |dir: &Path| {
            std::fs::read_dir(dir)
                .map(|entries| entries.count() == 0)
                .unwrap_or(true)
        };

        // Two checks on the line: the call's time is neither's.
        stamp_in(
            &dir,
            &input,
            "/work/gitea",
            &kept(&["go build ./...", "go test ./..."]),
            1_000,
        );
        assert!(none_left(&dir));
        // No check kept here.
        stamp_in(&dir, &input, "/work/gitea", &kept(&[]), 1_000);
        assert!(none_left(&dir));
        // A check of the line went to the hosted runner: `run` times that one.
        let sent = Rewrite {
            output: Some(json!({})),
            kept_here: vec!["go build ./...".to_string()],
        };
        stamp_in(&dir, &input, "/work/gitea", &sent, 1_000);
        assert!(none_left(&dir));
        // Sent to the background: the call returns before the check ends.
        let mut background = call("toolu_3", "go test ./...");
        background["tool_input"]["run_in_background"] = json!(true);
        stamp_in(
            &dir,
            &background,
            "/work/gitea",
            &kept(&["go test ./..."]),
            1_000,
        );
        assert!(none_left(&dir));
    }

    /// Claude Code tells a failed call's exit in the first words of its error;
    /// other hosts have a field for it. What the command printed is not read.
    #[test]
    fn the_exit_a_host_names_is_read_from_its_field_or_the_errors_first_words() {
        for (payload, exit) in [
            (json!({"error": "Exit code 78\nnot run: no room"}), Some(78)),
            (json!({"error": "Exit code 1"}), Some(1)),
            (json!({"error": "make: Exit code 78"}), None),
            (json!({"error": "Command timed out"}), None),
            (json!({"tool_response": {"exit_code": 127}}), Some(127)),
            (json!({"tool_response": {"exitCode": 0}}), Some(0)),
            (json!({"tool_response": {"stdout": "Exit code 78"}}), None),
            (json!({}), None),
        ] {
            assert_eq!(named_exit(&payload), exit, "{payload}");
        }
    }

    /// A check that was turned away, or whose program is not here, is over in a
    /// moment: timed, it would stay here for being fast. One that was at work for
    /// longer than a fast check is timed whatever its last step ended with.
    #[test]
    fn a_call_whose_check_did_not_get_to_run_times_nothing_unless_it_took_long() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("stamps");
        let missing = json!({"error": "Exit code 127\nbash: go: command not found"});
        for (ended, took_ms, timed) in [
            (&missing, 900, false),
            (&json!({"tool_response": {"exit_code": 78}}), 900, false),
            (&missing, 20_001, true),
            (&json!({"error": "Exit code 1\nFAIL"}), 900, true),
            (&json!({"tool_response": {"stdout": "ok"}}), 900, true),
        ] {
            let mut input = call("toolu_1", "go test ./a");
            input
                .as_object_mut()
                .unwrap()
                .extend(ended.as_object().unwrap().clone());
            stamp_in(
                &dir,
                &input,
                "/work/gitea",
                &kept(&["go test ./a"]),
                1_000_000,
            );
            let settled = settle_in(&dir, &input, 1_000_000 + took_ms);
            assert_eq!(
                settled.map(|(_, _, took)| took),
                timed.then_some(Duration::from_millis(took_ms)),
                "{ended} after {took_ms} ms"
            );
            // Its stamp is used up either way.
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "{ended}");
        }
    }

    #[test]
    fn a_stamp_nothing_settled_does_not_stay() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("stamps");
        let first = call("toolu_1", "go test ./a");
        let now = now_ms();
        stamp_in(&dir, &first, "/work/gitea", &kept(&["go test ./a"]), now);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // A day later another call is stamped: the old stamp goes.
        let later = now + 24 * 3600 * 1000;
        stamp_in(
            &dir,
            &call("toolu_2", "go test ./b"),
            "/work/gitea",
            &kept(&["go test ./b"]),
            later,
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(settle_in(&dir, &first, later), None);
        // And a stamp read far too late times nothing.
        let stale = call("toolu_9", "go test ./c");
        stamp_in(&dir, &stale, "/work/gitea", &kept(&["go test ./c"]), later);
        assert_eq!(settle_in(&dir, &stale, later + 7 * 3600 * 1000), None);
    }
}

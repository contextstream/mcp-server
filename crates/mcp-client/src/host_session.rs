//! The session a tool call comes from, as its client names it.
//!
//! ContextStream's hooks name the session their client runs them in. A tool
//! call that comes over MCP names its connection, and nothing in the protocol
//! says which session that is: the API heard of one session under two names,
//! and took it for two agents. Codex tells the two apart. The `_meta` of each
//! of its `tools/call` requests names the session, by the id its hooks name.
//! A subagent opens a connection of its own, and there the `_meta` names the
//! subagent's own thread too. Claude Code names no session in a call, only to
//! its hooks and to the local servers it starts, and such a server says it
//! for the call ([`HostSession::named`]).
//!
//! A transport runs a tool call inside [`run_with`]. The requests that tell
//! the API which agent is at work (`init`, `context`, a check-in, the poll for
//! messages) name the session with [`name_in`], in the fields the hooks use.
//!
//! It is the client's own word, like its name. The API files it under the
//! person whose credential the call carries; it decides nothing about what a
//! call may read or change.
//!
//! Codex also says which folder a call comes from ([`folder_of_call`]), to a
//! server that asks for it ([`CODEX_SANDBOX`]). [`folder`] is the folder of
//! the call in hand.

use serde_json::Value;
use std::path::PathBuf;

/// Where Codex describes the turn a tool call belongs to, in its `_meta`.
const CODEX_TURN: &str = "x-codex-turn-metadata";

/// Where Codex says beside a tool call what holds for the commands of the same
/// turn, the folder they run in with it. It says it to a server that names
/// this among its `experimental` capabilities.
pub const CODEX_SANDBOX: &str = "codex/sandbox-state-meta";

/// A session as its client names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSession {
    /// The client's id of the session; a subagent's own, for a subagent.
    pub id: String,
    /// The session a subagent works for.
    pub parent: Option<String>,
}

impl HostSession {
    /// The session `id`, for a call whose client names it beside the call.
    /// `None` when `id` is no plain token.
    pub fn named(id: &str) -> Option<Self> {
        plain_id(id).map(|id| Self { id, parent: None })
    }

    /// The session the params of a `tools/call` request come from, when the
    /// client says it in a form known here. A subagent whose own id is
    /// missing is not named: under its parent's, what it was told and does
    /// would count as the parent's.
    pub fn of_call(params: &Value) -> Option<Self> {
        let turn = params.get("_meta")?.get(CODEX_TURN)?;
        let id = |field: &str| turn.get(field).and_then(Value::as_str).and_then(plain_id);
        let session = id("session_id")?;
        if turn.get("thread_source").and_then(Value::as_str) != Some("subagent") {
            return Some(Self {
                id: session,
                parent: None,
            });
        }
        let own = id("thread_id").filter(|own| *own != session)?;
        Some(Self {
            id: own,
            parent: Some(session),
        })
    }
}

/// An id is sent on only as a plain token: letters, digits and `-_.:`, at
/// most 128 characters, the form the hooks send ids in.
fn plain_id(raw: &str) -> Option<String> {
    let raw = raw.trim();
    (!raw.is_empty()
        && raw.len() <= 128
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')))
    .then(|| raw.to_string())
}

tokio::task_local! {
    static HOST_SESSION: Option<HostSession>;
}

/// Runs a tool call that comes from `session`, as far as its client says.
pub async fn run_with<F: std::future::Future>(session: Option<HostSession>, call: F) -> F::Output {
    HOST_SESSION.scope(session, call).await
}

/// The session the call in hand comes from. `None` outside a tool call and
/// for a client that does not say.
pub fn current() -> Option<HostSession> {
    HOST_SESSION.try_with(Clone::clone).ok().flatten()
}

/// The folder the params of a `tools/call` request come from, when the client
/// says it: a path or a `file:` URI, and a whole one.
pub fn folder_of_call(params: &Value) -> Option<PathBuf> {
    let said = params.get("_meta")?.get(CODEX_SANDBOX)?.get("sandboxCwd")?;
    let said = said.as_str()?;
    crate::checkouts::folder_of_uri(said)
        .or_else(|| Some(PathBuf::from(said)))
        .filter(|folder| folder.is_absolute())
}

tokio::task_local! {
    static HOST_FOLDER: Option<PathBuf>;
}

/// Runs a tool call that comes from `folder`, as far as its client says.
pub async fn run_from<F: std::future::Future>(folder: Option<PathBuf>, call: F) -> F::Output {
    HOST_FOLDER.scope(folder, call).await
}

/// The folder the call in hand comes from. `None` outside a tool call and for a
/// client that does not say.
pub fn folder() -> Option<PathBuf> {
    HOST_FOLDER.try_with(Clone::clone).ok().flatten()
}

/// Names the session the call in hand comes from in the body of a request,
/// over whatever the body says of it. A body stays as it is when the client
/// does not say.
pub fn name_in(body: &mut Value) {
    let (Some(session), Some(body)) = (current(), body.as_object_mut()) else {
        return;
    };
    body.insert("host_session_id".into(), Value::String(session.id));
    if let Some(parent) = session.parent {
        body.insert("parent_session_id".into(), Value::String(parent));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SESSION: &str = "01900000-0000-7000-8000-000000000001";
    const SUBAGENT: &str = "01900000-0000-7000-8000-000000000002";

    /// The params of a call as Codex 0.180.0 sends them, with `turn` in what
    /// it says of the turn.
    fn from_codex(turn: Value) -> Value {
        let mut said = json!({
            "session_id": SESSION,
            "thread_id": SESSION,
            "model": "a-model",
            "turn_id": "01900000-0000-7000-8000-00000000000a",
            "thread_source": "user",
            "turn_trigger": "user",
            "sandbox": "seccomp",
            "codex_version": "0.180.0",
        });
        for (field, value) in turn.as_object().expect("an object") {
            said[field] = value.clone();
        }
        json!({
            "name": "search",
            "arguments": {"query": "x"},
            "_meta": {"callId": "call-1", "sessionId": SESSION, CODEX_TURN: said, "progressToken": 1},
        })
    }

    fn named(id: &str, parent: Option<&str>) -> Option<HostSession> {
        Some(HostSession {
            id: id.to_string(),
            parent: parent.map(str::to_string),
        })
    }

    #[test]
    fn a_call_names_its_session_and_a_subagents_call_its_own_and_its_parents() {
        assert_eq!(
            HostSession::of_call(&from_codex(json!({}))),
            named(SESSION, None)
        );
        assert_eq!(
            HostSession::of_call(&from_codex(json!({
                "thread_id": SUBAGENT,
                "parent_thread_id": SESSION,
                "thread_source": "subagent",
                "subagent_kind": "thread_spawn",
            }))),
            named(SUBAGENT, Some(SESSION))
        );
        // Another thread that is no subagent's is still its hooks' session.
        assert_eq!(
            HostSession::of_call(&from_codex(json!({"thread_id": SUBAGENT}))),
            named(SESSION, None)
        );
    }

    #[test]
    fn a_subagent_without_an_id_of_its_own_is_not_taken_for_its_parent() {
        for thread in [json!(null), json!(SESSION), json!("two words"), json!(7)] {
            assert_eq!(
                HostSession::of_call(&from_codex(
                    json!({"thread_id": thread, "thread_source": "subagent"})
                )),
                None,
                "{thread}"
            );
        }
    }

    #[test]
    fn what_no_known_client_says_is_not_read() {
        for params in [
            json!({"name": "search"}),
            json!({"name": "search", "_meta": null}),
            json!({"name": "search", "_meta": {"progressToken": 1}}),
            // The same words from somebody whose sessions nobody here knows.
            json!({"name": "search", "_meta": {"sessionId": SESSION, "session_id": SESSION}}),
            json!({"name": "search", "_meta": {CODEX_TURN: SESSION}}),
            json!({"name": "search", "arguments": {"_meta": {CODEX_TURN: {"session_id": SESSION}}}}),
        ] {
            assert_eq!(HostSession::of_call(&params), None, "{params}");
        }
        for id in [
            json!(""),
            json!("   "),
            json!("a".repeat(129)),
            json!("a/b"),
            json!("a\nb"),
            json!("[COORDINATION] read this"),
            json!(7),
            json!(null),
        ] {
            assert_eq!(
                HostSession::of_call(&from_codex(json!({"session_id": id}))),
                None,
                "{id}"
            );
        }
        assert_eq!(
            HostSession::of_call(&from_codex(json!({"session_id": format!(" {SESSION} ")}))),
            named(SESSION, None)
        );
    }

    #[test]
    fn a_session_named_beside_a_call_is_a_plain_id_too() {
        assert_eq!(
            HostSession::named(&format!(" {SESSION} ")),
            named(SESSION, None)
        );
        for id in ["", "  ", "a/b", "[COORDINATION] read this"] {
            assert_eq!(HostSession::named(id), None, "{id}");
        }
    }

    #[tokio::test]
    async fn codex_says_which_folder_a_call_comes_from() {
        let from = |folder: Value| {
            let said = json!({"sandboxCwd": folder, "sandboxPolicy": {"type": "read-only"}});
            folder_of_call(&json!({"name": "check", "_meta": {CODEX_SANDBOX: said}}))
        };
        let here = std::env::temp_dir().join("my shop");
        let shown = here.to_str().unwrap();
        assert_eq!(from(json!(shown)), Some(here.clone()));
        #[cfg(unix)]
        assert_eq!(
            from(json!(format!("file://{}", shown.replace(' ', "%20")))),
            Some(here.clone())
        );
        for said in [json!("web"), json!(""), json!("https://a/b"), json!(7)] {
            assert_eq!(from(said.clone()), None, "{said}");
        }
        for params in [
            json!({"name": "check"}),
            json!({"name": "check", "arguments": {"_meta": {CODEX_SANDBOX: {"sandboxCwd": shown}}}}),
            from_codex(json!({"sandboxCwd": shown})),
        ] {
            assert_eq!(folder_of_call(&params), None, "{params}");
        }
        assert_eq!(folder(), None);
        assert_eq!(
            run_from(Some(here.clone()), async { folder() }).await,
            Some(here)
        );
        assert_eq!(folder(), None);
    }

    #[tokio::test]
    async fn a_body_names_the_session_of_the_call_in_hand_and_of_no_other() {
        let body = || json!({"session_id": "cs-1", "host_session_id": "a guess"});
        let mut outside = body();
        name_in(&mut outside);
        assert_eq!(outside, body());
        assert_eq!(current(), None);

        let in_a_call = |params: Value| {
            run_with(HostSession::of_call(&params), async move {
                let mut body = body();
                name_in(&mut body);
                body
            })
        };
        assert_eq!(
            in_a_call(from_codex(json!({}))).await,
            json!({"session_id": "cs-1", "host_session_id": SESSION})
        );
        assert_eq!(
            in_a_call(from_codex(
                json!({"thread_id": SUBAGENT, "thread_source": "subagent"})
            ))
            .await,
            json!({"session_id": "cs-1", "host_session_id": SUBAGENT, "parent_session_id": SESSION})
        );
        assert_eq!(in_a_call(json!({"name": "search"})).await, body());
        assert_eq!(current(), None);
    }
}

//! The local check history shared by the shell runner, the editor and its edit hook.
//! The hosted machine alone decides whether a recording answers a call.

use std::path::{Path, PathBuf};

use mcp_client::checkout_snapshot::CheckoutSnapshot;
use mcp_client::{command_hints, ContextStreamClient};
use mcp_session::SessionManager;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{local_speculative_override, stream_usable, workspace_of, Read, StreamCall, KNOWN_TTL};

/// A host's conversation id survives separate invocations of the shell runner.
/// Never share a fallback history between unidentified sessions.
pub fn host_session() -> Option<String> {
    [
        "CODEX_THREAD_ID",
        "CLAUDE_CODE_SESSION_ID",
        "GEMINI_SESSION_ID",
        "CURSOR_CONVERSATION_ID",
    ]
    .into_iter()
    .filter_map(|name| std::env::var(name).ok())
    .map(|id| id.trim().to_owned())
    .find(|id| !id.is_empty())
}

/// Recheck permission after the debounce. A failed background refresh must
/// never mark the catalog unreachable for the next explicit check.
pub async fn current_hints(
    client: &ContextStreamClient,
    session: &SessionManager,
) -> Option<command_hints::Hints> {
    let choice = local_speculative_override();
    if command_hints::off_in_env() || choice == Some(false) {
        return None;
    }
    let config = client.config().await;
    let identity = command_hints::local_identity(config.api_key.as_deref()?);
    if let Some(cache) =
        command_hints::read(&identity, &config.api_url).filter(|c| c.is_fresh(KNOWN_TTL))
    {
        let check = cache.tool_named("check")?;
        return (check.transport == "stream"
            && choice.unwrap_or(cache.speculative_checks == Some(true)))
        .then(|| check.hints.clone());
    }
    let workspace = workspace_of(client, session).await;
    let Read::Known {
        tools,
        speculative_checks,
    } = Read::fetch(
        client,
        workspace.as_deref(),
        std::time::Duration::from_secs(2),
    )
    .await
    else {
        return None;
    };
    if !choice.unwrap_or(speculative_checks == Some(true)) {
        return None;
    }
    tools
        .iter()
        .find(|tool| tool.name == "check" && tool.transport == super::Transport::Stream)?
        .command_hints
        .clone()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Check {
    pub command: String,
    pub cwd: String,
}

const HISTORY_SECS: u64 = 3600;
const OFFER_SECS: u64 = 60;

impl Check {
    fn eligible(&self) -> bool {
        !self.command.trim().is_empty()
            && !command_hints::sensitive_command(&self.command)
            && !command_hints::sensitive_command(&self.cwd)
    }
}

#[derive(Serialize, Deserialize)]
struct Offer {
    tree: String,
    at: u64,
    edit_ns: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    checks: Vec<Check>,
    // One last use per distinct command and folder, in most recent order.
    used_at: Vec<u64>,
    offer: Option<Offer>,
}

impl State {
    fn expire(&mut self, now: u64) -> bool {
        let fresh = |at, ttl| now.checked_sub(at).is_some_and(|age| age < ttl);
        // Reject old formats, unexpected commands and partial records together.
        // Never fall back to an older command after skipping the latest one.
        if self.used_at.len() != self.checks.len() || !self.checks.iter().all(Check::eligible) {
            return false;
        }
        let keep = self
            .used_at
            .iter()
            .take_while(|&&at| fresh(at, HISTORY_SECS))
            .count();
        self.used_at.truncate(keep);
        self.checks.truncate(keep);
        if self
            .offer
            .as_ref()
            .is_some_and(|o| !fresh(o.at, OFFER_SECS))
        {
            self.offer = None;
        }
        keep > 0
    }
}

#[derive(Clone)]
pub struct History(pub PathBuf);

impl History {
    pub async fn for_checkout(
        client: &ContextStreamClient,
        session: &SessionManager,
        host_session: &str,
        root: &Path,
        origin: &str,
    ) -> Option<Self> {
        let config = client.config().await;
        if config.is_http_transport || host_session.trim().is_empty() {
            return None;
        }
        let identity = command_hints::local_identity(config.api_key.as_deref()?);
        let workspace = workspace_of(client, session).await.unwrap_or_default();
        command_hints::speculative_path(
            "checks",
            &[
                &identity,
                &config.api_url,
                &workspace,
                host_session,
                root.to_str()?,
                origin,
            ],
        )
        .map(Self)
    }

    fn update<T: Default>(&self, f: impl FnOnce(&mut Option<State>, u64) -> T) -> T {
        command_hints::try_update_history(&self.0, |state: &mut Option<State>| {
            let now = super::now_unix_secs();
            if state.as_mut().is_some_and(|s| !s.expire(now)) {
                *state = None;
            }
            f(state, now)
        })
        .unwrap_or_default()
    }

    pub fn latest(&self) -> Option<Check> {
        self.update(|state, _| state.as_ref()?.checks.first().cloned())
    }

    pub fn record(&self, check: Check, tree: &str) -> bool {
        self.update(|state, now| {
            if !check.eligible() {
                *state = None;
                return false;
            }
            let state = state.get_or_insert_default();
            if state.checks.first() != Some(&check)
                || state.offer.as_ref().is_some_and(|o| o.tree != tree)
            {
                state.offer = None;
            }
            if let Some(i) = state.checks.iter().position(|previous| previous == &check) {
                state.checks.remove(i);
                state.used_at.remove(i);
            }
            state.checks.insert(0, check);
            state.used_at.insert(0, now);
            state.checks.truncate(3);
            state.used_at.truncate(3);
            state.offer.is_some()
        })
    }

    /// Clear only this candidate's hint. A newer ask takes precedence.
    pub fn clear_offer(&self, check: &Check) -> bool {
        self.update(|state, _| {
            let Some(state) = state.as_mut().filter(|s| s.checks.first() == Some(check)) else {
                return false;
            };
            state.offer = None;
            true
        })
    }

    /// A newer ask may have arrived while the hook was uploading its tree.
    pub fn offer(&self, check: &Check, tree: &str, edit_ns: u64) -> bool {
        self.update(|state, now| {
            let Some(state) = state.as_mut().filter(|s| s.checks.first() == Some(check)) else {
                return false;
            };
            state.used_at[0] = now;
            state.offer = Some(Offer {
                tree: tree.to_owned(),
                at: now,
                edit_ns,
            });
            true
        })
    }

    /// A delayed failure must not withdraw the next edit's upload, even
    /// when it offered the same command and tree. Only the background hook
    /// retries a busy file, and only briefly.
    pub async fn withdraw_offer(&self, edit_ns: u64) {
        for delay_ms in [0, 5, 20, 75] {
            if delay_ms != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            if self.update(|state, _| {
                if let Some(state) = state {
                    if state.offer.as_ref().is_some_and(|o| o.edit_ns == edit_ns) {
                        state.offer = None;
                    }
                }
                true
            }) {
                return;
            }
        }
    }
}

impl super::HostedTool {
    pub(super) fn sensitive_arguments(&self, arguments: &Value) -> bool {
        let hints = self.command_hints.as_ref();
        let command = hints.map_or("command", |h| h.argument.as_str());
        let cwd = hints
            .and_then(|h| h.cwd_argument.as_deref())
            .unwrap_or("cwd");
        [command, cwd].into_iter().any(|key| {
            arguments[key]
                .as_str()
                .is_some_and(command_hints::sensitive_command)
        })
    }

    /// Resolve consent once for both the grant and any fallback call.
    pub async fn check_history(
        &self,
        client: &ContextStreamClient,
        session: &SessionManager,
        pending: Option<&super::PendingSnapshot>,
        arguments: &Value,
    ) -> Option<History> {
        if self.name != "check"
            || self.transport != super::Transport::Stream
            || self.command_hints.is_none()
            || command_hints::off_in_env()
            || !local_speculative_override().unwrap_or(self.speculative_checks == Some(true))
        {
            return None;
        }
        let pending = pending?;
        let history = History::for_checkout(
            client,
            session,
            &host_session()?,
            &pending.root,
            pending.identity["repo"]["origin_sha256"].as_str()?,
        )
        .await?;
        // Check the original arguments too. The API can decline the call or
        // normalize its command before the stream is opened.
        if self.sensitive_arguments(arguments) {
            history.update(|state, _| *state = None);
            return None;
        }
        Some(history)
    }
}

impl StreamCall<'_> {
    /// Remember only ordinary local checks, after routing and API validation.
    /// Keep neither the stream token nor any environment values.
    pub fn note_check(&mut self, history: Option<&History>, snapshot: &CheckoutSnapshot) {
        let Some(history) = history else { return };
        if stream_usable(self).is_err()
            || [
                "speculative",
                "prepare",
                "fresh",
                "collect",
                "e2e",
                "take",
                "contract_overlay",
                "source",
            ]
            .iter()
            .any(|key| !matches!(self.request[*key], Value::Null | Value::Bool(false)))
        {
            history.update(|state, _| *state = None);
            return;
        }
        self.defer_pack = history.record(
            Check {
                command: self.command.to_owned(),
                cwd: self.cwd.to_owned(),
            },
            &snapshot.target_tree,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_drops_unsafe_or_old_entries_and_expires_offers_separately() {
        let dir = tempfile::tempdir().unwrap();
        let history = History(dir.path().join("checks.json"));
        let check = Check {
            command: "pytest -q tests/test_validators.py".into(),
            cwd: "packages/integration-tests/validation_suite".into(),
        };
        let change = |f: fn(&mut State)| {
            let mut state: State =
                serde_json::from_slice(&std::fs::read(&history.0).unwrap()).unwrap();
            f(&mut state);
            std::fs::write(&history.0, serde_json::to_vec(&state).unwrap()).unwrap();
        };
        assert!(!history.record(check.clone(), "tree"));
        assert!(history.offer(&check, "tree", 1));
        change(|s| s.offer.as_mut().unwrap().at -= OFFER_SECS);
        assert!(history.latest().is_some());
        let saved: State = serde_json::from_slice(&std::fs::read(&history.0).unwrap()).unwrap();
        assert!(saved.offer.is_none());
        assert!(!history.record(check.clone(), "tree"));
        change(|s| s.used_at[0] -= HISTORY_SECS);
        assert!(history.latest().is_none());
        assert!(!history.0.exists());

        history.record(check.clone(), "tree");
        change(|s| s.checks[0].command = "cd app && MODE=test pytest".into());
        assert!(history.latest().is_none());
        assert!(!history.0.exists());
        history.record(check.clone(), "tree");
        history.record(
            Check {
                command: "pytest --password dummy".into(),
                cwd: String::new(),
            },
            "tree",
        );
        assert!(!history.0.exists());
        assert!(history.latest().is_none());
    }

    #[tokio::test]
    async fn an_earlier_failure_cannot_withdraw_a_new_upload_of_the_same_tree() {
        let dir = tempfile::tempdir().unwrap();
        let history = History(dir.path().join("checks.json"));
        let check = Check {
            command: "pytest -q".into(),
            cwd: String::new(),
        };
        assert!(!history.record(check.clone(), "tree"));
        assert!(history.offer(&check, "tree", 1));
        assert!(history.offer(&check, "tree", 2));
        history.withdraw_offer(1).await;
        assert!(history.record(check.clone(), "tree"));
        history.withdraw_offer(2).await;
        assert!(!history.record(check, "tree"));
    }
}

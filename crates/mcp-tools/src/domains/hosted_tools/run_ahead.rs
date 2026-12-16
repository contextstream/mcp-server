//! The local check history shared by the shell runner, the editor and its edit hook.
//! The hosted machine alone decides whether a recording answers a call.

use std::path::{Path, PathBuf};

use mcp_client::checkout_snapshot::CheckoutSnapshot;
use mcp_client::{command_hints, ContextStreamClient};
use mcp_session::SessionManager;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    local_speculative_override, speculative_opt_in, stream_usable, workspace_of, Read, StreamCall,
    KNOWN_TTL,
};

/// A host's conversation id survives separate invocations of the shell runner.
/// Never share a fallback history between unidentified sessions.
pub fn host_session() -> Option<String> {
    [
        "CODEX_THREAD_ID",
        "CLAUDE_CODE_SESSION_ID",
        "GEMINI_SESSION_ID",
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

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct Check {
    pub command: String,
    pub cwd: String,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    checks: Vec<Check>,
    // Only a transfer hint. If the machine lacks any object, it can still ask for it.
    offered_tree: Option<String>,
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

    pub fn latest(&self) -> Option<Check> {
        let state: State = serde_json::from_slice(&std::fs::read(&self.0).ok()?).ok()?;
        state.checks.into_iter().next()
    }

    pub fn record(&self, check: Check, tree: &str) -> bool {
        command_hints::update_speculative_state(&self.0, |state: &mut State| {
            state.checks.retain(|previous| previous != &check);
            state.checks.insert(0, check);
            state.checks.truncate(3);
            state.offered_tree.as_deref() == Some(tree)
        })
        .unwrap_or(false)
    }

    /// A newer ask may have arrived while the hook was taking its snapshot.
    pub fn offer(&self, check: &Check, tree: &str) -> bool {
        command_hints::update_speculative_state(&self.0, |state: &mut State| {
            if state.checks.first() != Some(check) {
                return false;
            }
            state.offered_tree = Some(tree.to_owned());
            true
        })
        .unwrap_or(false)
    }
}

impl StreamCall<'_> {
    /// Remember only ordinary local checks, after routing and API validation.
    /// Keep neither the stream token nor any environment values.
    pub async fn note_check(
        &mut self,
        name: &str,
        client: &ContextStreamClient,
        session: &SessionManager,
        snapshot: &CheckoutSnapshot,
    ) {
        if name != "check"
            || self.command.is_empty()
            || stream_usable(self).is_err()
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
            return;
        }
        let Some(host) = host_session() else { return };
        let config = client.config().await;
        let Some(key) = config.api_key.as_deref() else {
            return;
        };
        if config.is_http_transport
            || !speculative_opt_in(&command_hints::local_identity(key), &config.api_url)
        {
            return;
        }
        if let Some(history) = History::for_checkout(
            client,
            session,
            &host,
            &snapshot.root,
            &snapshot.origin_sha256,
        )
        .await
        {
            self.defer_pack = history.record(
                Check {
                    command: self.command.to_owned(),
                    cwd: self.cwd.to_owned(),
                },
                &snapshot.target_tree,
            );
        }
    }
}

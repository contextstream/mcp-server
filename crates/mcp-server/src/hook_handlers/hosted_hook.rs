//! Optional calls to the endpoint named in a session's workspace hook rules.
use super::journal::upload::UploadEntry;
use mcp_client::hook_rules::{Client, HookRules, MAX_BYTES};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize)]
pub(crate) struct StopBody<'a> {
    // Keep the validated scope together with the request. Only the HTTP
    // headers use it, and no later config read can change the destination.
    #[serde(skip)]
    pub(super) client: Client<'a>,
    pub(super) session_key: &'a str,
    pub(super) turn: u32,
    pub(super) message: &'a str,
    pub(super) stop_hook_active: bool,
    pub(super) tree: Option<String>,
    pub(super) repo_key: Option<String>,
    pub(super) entries: Vec<UploadEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StopAnswer {
    pub(super) decision: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) system_message: Option<String>,
}

pub(crate) async fn stop_call(
    rules: &HookRules,
    mut body: StopBody<'_>,
    wait: Duration,
) -> Option<StopAnswer> {
    let url = &rules.calls.stop.as_ref()?.url;
    if wait.is_zero() {
        return None;
    }
    body.client.timeout = wait;
    let mut response = body.client.post(url, &body).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().checked_add(chunk.len())? > MAX_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

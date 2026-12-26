//! The HTTP server has no checkout. Keep only the definitions it can run,
//! separately from stdio, where a failed refresh keeps the last good list.

use super::{
    off_by, parse_catalog_where, HostedTool, Transport, ENV_SWITCH, KNOWN_TTL, LISTING_BUDGET,
    MAX_ENTRIES, UNREACHABLE_RETRY,
};
use crate::domains::progress::credential_digest;
use mcp_client::{ContextStreamClient, SentCredential};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::OnceCell;
use tokio::time::{Duration, Instant};

/// Leave time for the cell to remember a timeout before the waiter gives up.
const READ_BUDGET: Duration = LISTING_BUDGET.saturating_sub(Duration::from_millis(100));

/// Check the original attachments. The stdio parser drops ones it does not know.
fn runs_over_http(item: &Value, transport: Transport) -> bool {
    transport == Transport::Api
        && item.get("transport").is_none_or(|t| t["kind"].is_string())
        && item
            .get("attachments")
            .is_none_or(|a| a.as_array().is_some_and(Vec::is_empty))
}

/// Concurrent requests with the same credential wait for one read. A 401
/// removes the cell itself, so an outstanding read cannot put it back.
struct Listing {
    started: Instant,
    tools: OnceCell<Option<Arc<Vec<HostedTool>>>>,
}

impl Listing {
    fn fresh(&self) -> bool {
        let ttl = match self.tools.get() {
            Some(None) => UNREACHABLE_RETRY,
            _ => KNOWN_TTL,
        };
        self.started.elapsed() < ttl
    }
}

static LISTS: LazyLock<Mutex<HashMap<String, Arc<Listing>>>> = LazyLock::new(Default::default);

pub(crate) fn forget(credential: SentCredential<'_>) {
    LISTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&credential_digest(credential));
}

fn listing(key: &str) -> Arc<Listing> {
    let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = lists.get(key).filter(|entry| entry.fresh()) {
        return entry.clone();
    }
    if lists.len() >= MAX_ENTRIES {
        if let Some(oldest) = lists
            .iter()
            .min_by_key(|(_, v)| v.started)
            .map(|(k, _)| k.clone())
        {
            lists.remove(&oldest);
        }
    }
    let entry = Arc::new(Listing {
        started: Instant::now(),
        tools: OnceCell::new(),
    });
    lists.insert(key.to_owned(), entry.clone());
    entry
}

/// Definitions for this HTTP request, keyed by precisely the credential
/// sent to the API, independent of the session and the registry.
pub async fn tools(client: &ContextStreamClient) -> Arc<Vec<HostedTool>> {
    if off_by(std::env::var(ENV_SWITCH).ok().as_deref()) {
        return Arc::default();
    }
    let Some(key) = mcp_client::get_task_auth_override()
        .as_ref()
        .and_then(mcp_client::sent_credential)
        .map(credential_digest)
    else {
        return Arc::default();
    };
    let entry = listing(&key);
    let read = entry.tools.get_or_init(|| async {
        // A workspace can have an empty list of its own. This answer must
        // hold for every session using the credential.
        let answer = client.hosted_tools_catalog(None, READ_BUDGET).await.ok()?;
        match answer.status {
            200..=299 => Some(Arc::new(parse_catalog_where(&answer.data, runs_over_http))),
            403 | 404 => Some(Arc::default()),
            _ => None,
        }
    });
    let Ok(Some(tools)) = tokio::time::timeout(LISTING_BUDGET, read).await else {
        return Arc::default();
    };
    let lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
    if lists
        .get(&key)
        .is_some_and(|current| Arc::ptr_eq(current, &entry) && current.fresh())
    {
        tools.clone()
    } else {
        Arc::default()
    }
}

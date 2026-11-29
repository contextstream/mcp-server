use super::{ContextStreamClient, HashManifestData, HashManifestScope};
use mcp_types::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const FIRST_RETRY_SECS: u64 = 15;
const MAX_RETRY_SECS: u64 = 5 * 60;
const RETRY_HISTORY_MS: u64 = 30 * 60 * 1000;

#[derive(Serialize, Deserialize)]
struct Retry {
    delay_secs: u64,
    deadline_ms: u64,
}

impl Retry {
    fn next(previous: Option<&Self>, now: u64) -> Self {
        let delay_secs = previous.map_or(FIRST_RETRY_SECS, |retry| {
            retry.delay_secs.saturating_mul(2).min(MAX_RETRY_SECS)
        });
        Self {
            delay_secs,
            deadline_ms: now.saturating_add(delay_secs * 1000),
        }
    }

    fn held(&self, now: u64) -> bool {
        self.deadline_ms > now && self.deadline_ms - now <= MAX_RETRY_SECS * 1000
    }

    fn recent(&self, now: u64) -> bool {
        self.deadline_ms <= now.saturating_add(MAX_RETRY_SECS * 1000)
            && now.saturating_sub(self.deadline_ms) < RETRY_HISTORY_MS
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct CheckoutIngestState {
    divergence: HashMap<String, (String, Retry)>,
    deletions: HashMap<String, Retry>,
    /// Journaled before a POST and removed only after a definitive result.
    /// There is no expiry: elapsed time alone cannot resolve an ambiguous write.
    pub(super) uncertain: HashSet<String>,
}

impl CheckoutIngestState {
    pub(super) fn deletion_held(&self, path: &str) -> bool {
        self.deletions
            .get(path)
            .is_some_and(|retry| retry.held(now_ms()))
    }
}

#[cfg(test)]
tokio::task_local! {
    static TEST_CLOCK: std::cell::Cell<(Instant, u64)>;
}

pub(super) fn clock_instant() -> Instant {
    #[cfg(test)]
    if let Ok((instant, _)) = TEST_CLOCK.try_with(std::cell::Cell::get) {
        return instant;
    }
    Instant::now()
}

fn now_ms() -> u64 {
    #[cfg(test)]
    if let Ok((_, millis)) = TEST_CLOCK.try_with(std::cell::Cell::get) {
        return millis;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(super) async fn sleep(duration: Duration) {
    #[cfg(test)]
    if TEST_CLOCK.try_with(|_| ()).is_ok() {
        advance_test_clock(duration);
        return;
    }
    tokio::time::sleep(duration).await;
}

#[cfg(test)]
pub(super) async fn with_test_clock<T>(future: impl std::future::Future<Output = T>) -> T {
    TEST_CLOCK
        .scope(std::cell::Cell::new((Instant::now(), now_ms())), future)
        .await
}

#[cfg(test)]
pub(super) fn advance_test_clock(elapsed: Duration) {
    TEST_CLOCK.with(|time| {
        let (instant, millis) = time.get();
        time.set((instant + elapsed, millis + elapsed.as_millis() as u64));
    });
}

/// Use the lock for the checkout's hash manifest, even though the journal has
/// its own file. A restart can recover the journal without rewriting hashes.
fn access<T>(
    scope: &HashManifestScope,
    update: impl FnOnce(&mut CheckoutIngestState) -> (T, bool),
) -> Result<T> {
    let unavailable = || Error::Validation("Could not lock local ingest state".into());
    let manifest = ContextStreamClient::hash_manifest_path(scope).ok_or_else(unavailable)?;
    let journal = manifest.with_extension("ingest-state.json");
    ContextStreamClient::with_local_state_lock(&manifest, || {
        let invalid = |error: &dyn std::fmt::Display| {
            Error::Validation(format!("Could not update local ingest state: {error}"))
        };
        let mut state = match std::fs::read(&journal) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| invalid(&error))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                CheckoutIngestState::default()
            }
            Err(error) => return Err(invalid(&error)),
        };
        let (value, changed) = update(&mut state);
        if changed {
            let bytes = serde_json::to_vec(&state).map_err(|error| invalid(&error))?;
            ContextStreamClient::write_local_state_atomic(&journal, &bytes)
                .map_err(|error| invalid(&error))?;
        }
        Ok(value)
    })
    .ok_or_else(unavailable)?
}

pub(super) fn read(scope: &HashManifestScope) -> Result<CheckoutIngestState> {
    access(scope, |state| (std::mem::take(state), false))
}

pub(super) fn read_with_manifest(
    scope: &HashManifestScope,
) -> Result<(HashManifestData, CheckoutIngestState)> {
    let manifest = ContextStreamClient::hash_manifest_path(scope)
        .ok_or_else(|| Error::Validation("Could not locate local ingest state".into()))?;
    access(scope, |state| {
        let data = ContextStreamClient::read_hash_manifest_data_unlocked(&manifest, scope);
        ((data, std::mem::take(state)), false)
    })
}

pub(super) fn should_probe(state: &CheckoutIngestState, hashes: &HashMap<String, String>) -> bool {
    let now = now_ms();
    hashes.is_empty()
        || hashes.iter().any(|(path, hash)| {
            state
                .divergence
                .get(path)
                .is_none_or(|(held_hash, retry)| held_hash != hash || !retry.held(now))
        })
}

pub(super) fn record_probe(
    scope: &HashManifestScope,
    hashes: &HashMap<String, String>,
    verified: bool,
) -> Result<()> {
    access(scope, |state| {
        if verified {
            let changed = !state.divergence.is_empty();
            state.divergence.clear();
            return ((), changed);
        }
        let now = now_ms();
        state
            .divergence
            .retain(|path, (_, retry)| hashes.contains_key(path) && retry.recent(now));
        if state.divergence.is_empty() && !hashes.is_empty() {
            tracing::warn!(
                path_count = hashes.len(),
                "Automatic ingest is backing off verification of locally acknowledged files because the server's generation no longer verifies this checkout"
            );
        }
        for (path, hash) in hashes {
            let previous = state.divergence.get(path).filter(|(held, _)| held == hash);
            if previous.is_none_or(|(_, retry)| !retry.held(now)) {
                let retry = Retry::next(previous.map(|(_, retry)| retry), now);
                state.divergence.insert(path.clone(), (hash.clone(), retry));
            }
        }
        ((), true)
    })
}

pub(super) fn claim_deletions(
    scope: &HashManifestScope,
    deletes: &mut Vec<String>,
    present_paths: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Vec<String>> {
    access(scope, |state| {
        let now = now_ms();
        let before = state.deletions.len();
        state.deletions.retain(|_, retry| retry.recent(now));
        for path in present_paths {
            state.deletions.remove(path.as_ref());
        }
        let mut changed = before != state.deletions.len();
        let mut deferred = Vec::new();
        deletes.retain(|path| {
            let previous = state.deletions.get(path);
            if previous.is_some_and(|retry| retry.held(now)) {
                deferred.push(path.clone());
                return false;
            }
            state
                .deletions
                .insert(path.clone(), Retry::next(previous, now));
            changed = true;
            true
        });
        (deferred, changed)
    })
}

pub(super) fn begin_post<'a>(
    scope: &HashManifestScope,
    paths: impl Iterator<Item = &'a String>,
) -> Result<Vec<String>> {
    access(scope, |state| {
        let added: Vec<_> = paths
            .filter(|path| state.uncertain.insert((*path).clone()))
            .cloned()
            .collect();
        let changed = !added.is_empty();
        (added, changed)
    })
}

pub(super) fn reject_post(scope: &HashManifestScope, newly_uncertain: &[String]) -> Result<()> {
    access(scope, |state| {
        let mut changed = false;
        for path in newly_uncertain {
            changed |= state.uncertain.remove(path);
        }
        ((), changed)
    })
}

pub(super) fn acknowledge<'a>(
    scope: &HashManifestScope,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    access(scope, |state| {
        let mut changed = false;
        for path in paths {
            changed |= state.uncertain.remove(path);
            changed |= state.deletions.remove(path).is_some();
        }
        ((), changed)
    })
}

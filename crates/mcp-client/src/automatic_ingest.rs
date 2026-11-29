use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::time::Instant;

// A short first retry absorbs back-to-back watcher/daemon passes. The ceiling
// bounds the time to notice recovery and matches the watcher's transport hold.
const FIRST_RETRY: Duration = Duration::from_secs(15);
const MAX_RETRY: Duration = Duration::from_secs(5 * 60);

struct Retry {
    delay: Duration,
    until: Instant,
}

impl Retry {
    fn next(previous: Option<&Self>, now: Instant) -> Self {
        let delay = previous.map_or(FIRST_RETRY, |retry| (retry.delay * 2).min(MAX_RETRY));
        Self {
            delay,
            until: now + delay,
        }
    }
}

#[derive(Default)]
struct CheckoutBackoff {
    // A project-level count cannot identify which path diverged. Track each
    // candidate's local hash so a new edit never inherits an old cooldown.
    divergence: HashMap<String, (String, Retry)>,
    deletions: HashMap<String, Retry>,
}

#[derive(Default)]
struct Backoffs {
    checkouts: HashMap<String, CheckoutBackoff>,
    next_cleanup: Option<Instant>,
}

fn with_checkout<T>(scope: &str, update: impl FnOnce(&mut CheckoutBackoff, Instant) -> T) -> T {
    static BACKOFFS: OnceLock<Mutex<Backoffs>> = OnceLock::new();
    let mut backoffs = BACKOFFS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let now = Instant::now();
    if backoffs.next_cleanup.is_none_or(|due| due <= now) {
        // Keep history across sparse daemon passes, and forget abandoned
        // checkouts without walking every blocked path on every edit.
        backoffs.next_cleanup = Some(now + MAX_RETRY);
        backoffs.checkouts.retain(|_, state| {
            let recent = |retry: &Retry| now.saturating_duration_since(retry.until) < MAX_RETRY * 6;
            state.divergence.retain(|_, (_, retry)| recent(retry));
            state.deletions.retain(|_, retry| recent(retry));
            !state.divergence.is_empty() || !state.deletions.is_empty()
        });
    }
    let result = update(backoffs.checkouts.entry(scope.to_owned()).or_default(), now);
    if backoffs
        .checkouts
        .get(scope)
        .is_some_and(|state| state.divergence.is_empty() && state.deletions.is_empty())
    {
        backoffs.checkouts.remove(scope);
    }
    result
}

pub(super) fn should_probe(scope: &str, hashes: &HashMap<String, String>) -> bool {
    hashes.is_empty()
        || with_checkout(scope, |state, now| {
            hashes.iter().any(|(path, hash)| {
                state
                    .divergence
                    .get(path)
                    .is_none_or(|(held_hash, retry)| held_hash != hash || retry.until <= now)
            })
        })
}

pub(super) fn record_probe(scope: &str, hashes: &HashMap<String, String>, serving: bool) {
    with_checkout(scope, |state, now| {
        if serving {
            state.divergence.clear();
            return;
        }
        if state.divergence.is_empty() && !hashes.is_empty() {
            tracing::warn!(
                path_count = hashes.len(),
                "Automatic ingest is backing off verification of locally acknowledged files because the server reports incomplete coverage"
            );
        }
        state.divergence.retain(|path, _| hashes.contains_key(path));
        for (path, hash) in hashes {
            let previous = state.divergence.get(path).filter(|(held, _)| held == hash);
            if previous.is_none_or(|(_, retry)| retry.until <= now) {
                let retry = Retry::next(previous.map(|(_, retry)| retry), now);
                state.divergence.insert(path.clone(), (hash.clone(), retry));
            }
        }
    });
}

pub(super) fn claim_deletions(
    scope: &str,
    deletes: &mut Vec<String>,
    present_paths: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<String> {
    with_checkout(scope, |state, now| {
        for path in present_paths {
            state.deletions.remove(path.as_ref());
        }
        let mut deferred = Vec::new();
        deletes.retain(|path| {
            let previous = state.deletions.get(path);
            if previous.is_some_and(|retry| retry.until > now) {
                deferred.push(path.clone());
                return false;
            }
            let retry = Retry::next(previous, now);
            state.deletions.insert(path.clone(), retry);
            true
        });
        deferred
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn deletion_attempts_double_up_to_the_cap_and_a_reappearance_resets_them() {
        let scope = "deletion-retry-fixture";
        for delay in [15, 30, 60, 120, 240, 300, 300] {
            let mut first = vec!["gone.rs".to_owned()];
            assert!(claim_deletions(scope, &mut first, [] as [&str; 0]).is_empty());
            assert_eq!(first, ["gone.rs"]);

            tokio::time::advance(Duration::from_secs(delay - 1)).await;
            let mut again = vec!["gone.rs".to_owned()];
            assert_eq!(
                claim_deletions(scope, &mut again, [] as [&str; 0]),
                ["gone.rs"]
            );
            assert!(again.is_empty());
            tokio::time::advance(Duration::from_secs(1)).await;
        }

        let mut deletes = vec!["gone.rs".to_owned()];
        assert!(claim_deletions(scope, &mut deletes, [] as [&str; 0]).is_empty());
        claim_deletions(scope, &mut Vec::new(), ["gone.rs"]);
        assert!(claim_deletions(scope, &mut deletes, [] as [&str; 0]).is_empty());
    }
}

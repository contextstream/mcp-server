use super::{ContextStreamClient, HashManifestData, HashManifestScope};
use mcp_types::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const FIRST_RETRY_SECS: u64 = 15;
const MAX_RETRY_SECS: u64 = 5 * 60;
const RETRY_HISTORY_MS: u64 = 30 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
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
        self.deadline_ms > now
    }

    fn recent(&self, now: u64) -> bool {
        now.saturating_sub(self.deadline_ms) < RETRY_HISTORY_MS
    }

    fn rebase(&mut self, now: u64) -> bool {
        let delay = self.delay_secs.clamp(FIRST_RETRY_SECS, MAX_RETRY_SECS);
        let deadline = self.deadline_ms.min(now.saturating_add(delay * 1000));
        let changed = delay != self.delay_secs || deadline != self.deadline_ms;
        self.deadline_ms = deadline;
        self.delay_secs = delay;
        changed
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct CheckoutIngestState {
    divergence: HashMap<String, (String, Retry)>,
    deletions: HashMap<String, Retry>,
    /// Journaled before a POST and removed only after a definitive result.
    /// There is no expiry: elapsed time alone cannot resolve an ambiguous write.
    pub(super) uncertain: HashSet<String>,
    // Recognize blocked state written by older clients.
    #[serde(default)]
    reconciliation_required: bool,
    #[serde(default)]
    pub(super) rebuilding_baseline: bool,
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
    // Keep elapsed time monotonic within each sender. Across restarts, the
    // on-disk deadline is bounded by its recorded retry delay.
    static CLOCK: std::sync::OnceLock<(std::time::Instant, u64)> = std::sync::OnceLock::new();
    let (started, epoch_ms) = CLOCK.get_or_init(|| {
        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        (std::time::Instant::now(), epoch_ms)
    });
    epoch_ms.saturating_add(started.elapsed().as_millis() as u64)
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

pub(super) async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    #[cfg(test)]
    let clock = TEST_CLOCK.try_with(std::cell::Cell::get).ok();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(clock) = clock {
            return TEST_CLOCK.sync_scope(std::cell::Cell::new(clock), operation);
        }
        operation()
    })
    .await
    .map_err(|error| Error::Validation(format!("Local ingest state task failed: {error}")))?
}

fn state_error(message: &str) -> Error {
    Error::Validation(format!(
        "Local ingest journal unavailable: {message}. Check that the ContextStream state directory is writable and supports shared file locks."
    ))
}

pub(super) enum StateCopies<T> {
    Primary(T),
    Replica(T),
    Missing,
    Unreadable(io::Error),
}

pub(super) fn read_state_copies<T: serde::de::DeserializeOwned>(path: &Path) -> StateCopies<T> {
    fn read<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
        let bytes = std::fs::read(path)?;
        serde_json::from_slice(&bytes).map_err(|error| {
            // A serde diagnostic can include literal values from local state.
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid JSON at line {}, column {}",
                    error.line(),
                    error.column()
                ),
            )
        })
    }
    match read(path) {
        Ok(state) => StateCopies::Primary(state),
        Err(primary) => match read(&path.with_extension("backup.json")) {
            Ok(state) => StateCopies::Replica(state),
            Err(backup)
                if primary.kind() == io::ErrorKind::NotFound
                    && backup.kind() == io::ErrorKind::NotFound =>
            {
                StateCopies::Missing
            }
            Err(backup) => StateCopies::Unreadable(if primary.kind() == io::ErrorKind::NotFound {
                backup
            } else {
                primary
            }),
        },
    }
}

pub(super) fn archive_state_copies(path: &Path, reset: uuid::Uuid) -> io::Result<Vec<PathBuf>> {
    let mut archived = Vec::new();
    for source in [path.to_owned(), path.with_extension("backup.json")] {
        let target = source.with_extension(format!("damaged-{reset}"));
        if !target.try_exists()? {
            match std::fs::symlink_metadata(&source) {
                Ok(metadata) if metadata.is_dir() => {
                    return Err(io::Error::other("expected an ingest state file"));
                }
                Ok(_) => std::fs::rename(source, &target)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        archived.push(target);
    }
    Ok(archived)
}

fn checkout_state_paths(scope: &HashManifestScope) -> Result<(PathBuf, PathBuf)> {
    let manifest = ContextStreamClient::hash_manifest_path(scope)
        .ok_or_else(|| state_error("no state path"))?;
    let journal = manifest.with_extension("ingest-state.json");
    Ok((manifest, journal))
}

pub(super) fn journal_baseline_status(scope: &HashManifestScope) -> Result<(bool, Option<String>)> {
    let (manifest, journal) = checkout_state_paths(scope)?;
    ContextStreamClient::with_local_state_lock(&manifest, || {
        match read_state_copies::<CheckoutIngestState>(&journal) {
            StateCopies::Primary(state) | StateCopies::Replica(state) => {
                let reason = state
                    .reconciliation_required
                    .then(|| "previous repair did not establish an acknowledged baseline".into());
                (state.rebuilding_baseline, reason)
            }
            StateCopies::Unreadable(error) => (false, Some(error.to_string())),
            StateCopies::Missing => (false, None),
        }
    })
    .ok_or_else(|| state_error("could not acquire the checkout state lock"))
}

pub(super) fn reset_baseline(scope: &HashManifestScope, reset: uuid::Uuid) -> Result<Vec<PathBuf>> {
    let (manifest, journal) = checkout_state_paths(scope)?;
    ContextStreamClient::with_local_state_lock(&manifest, || {
        let archived = archive_state_copies(&journal, reset)
            .map_err(|error| state_error(&error.to_string()))?;
        ContextStreamClient::write_hash_manifest_data_unlocked_checked(
            &manifest,
            scope,
            &HashManifestData::default(),
        )
        .map_err(|error| state_error(&error.to_string()))?;
        save_journal(
            &journal,
            &CheckoutIngestState {
                rebuilding_baseline: true,
                ..Default::default()
            },
        )?;
        Ok(archived)
    })
    .ok_or_else(|| state_error("could not acquire the checkout state lock"))?
}

pub(super) fn complete_baseline(
    scope: &HashManifestScope,
    inventory: Option<&HashManifestData>,
) -> Result<()> {
    let (manifest, _) = checkout_state_paths(scope)?;
    access(scope, |state| {
        if !state.rebuilding_baseline {
            return (Ok(()), false);
        }
        if let Some(data) = inventory {
            if let Err(error) = ContextStreamClient::write_hash_manifest_data_unlocked_checked(
                &manifest, scope, data,
            ) {
                return (Err(state_error(&error.to_string())), false);
            }
        }
        state.rebuilding_baseline = false;
        (Ok(()), true)
    })?
}

fn save_journal(path: &std::path::Path, state: &CheckoutIngestState) -> Result<()> {
    let bytes = serde_json::to_vec(state).map_err(|error| state_error(&error.to_string()))?;
    // The replica must cover every mutation we could have sent. Write it
    // before the primary and only proceed once both copies reach disk.
    ContextStreamClient::write_local_state_atomic(&path.with_extension("backup.json"), &bytes)
        .and_then(|()| ContextStreamClient::write_local_state_atomic(path, &bytes))
        .map_err(|error| state_error(&error.to_string()))
}

/// Use the lock for the checkout's hash manifest, even though the journal has
/// its own file. A restart can recover the journal without rewriting hashes.
fn access<T>(
    scope: &HashManifestScope,
    update: impl FnOnce(&mut CheckoutIngestState) -> (T, bool),
) -> Result<T> {
    let (manifest, journal) = checkout_state_paths(scope)?;
    ContextStreamClient::with_local_state_lock(&manifest, || {
        let (mut state, recovered) = match read_state_copies::<CheckoutIngestState>(&journal) {
            StateCopies::Primary(state) => (state, false),
            StateCopies::Replica(state) => (state, true),
            StateCopies::Missing => (CheckoutIngestState::default(), false),
            StateCopies::Unreadable(error) => return Err(state_error(&error.to_string())),
        };
        if state.reconciliation_required {
            return Err(state_error(
                "previous repair did not establish an acknowledged baseline",
            ));
        }
        let mut rebased = false;
        let now = now_ms();
        for retry in state
            .deletions
            .values_mut()
            .chain(state.divergence.values_mut().map(|(_, retry)| retry))
        {
            rebased |= retry.rebase(now);
        }
        // Read-only closures may move the loaded state to their result.
        if recovered || rebased {
            save_journal(&journal, &state)?;
        }
        let (value, changed) = update(&mut state);
        if changed {
            save_journal(&journal, &state)?;
        }
        Ok(value)
    })
    .ok_or_else(|| state_error("could not acquire the checkout state lock"))?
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

pub(super) fn filter_deletions(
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
        let changed = before != state.deletions.len();
        let mut deferred = Vec::new();
        deletes.retain(|path| {
            let previous = state.deletions.get(path);
            if previous.is_some_and(|retry| retry.held(now)) {
                deferred.push(path.clone());
                return false;
            }
            true
        });
        (deferred, changed)
    })
}

#[cfg(test)]
pub(super) fn claim_deletions(
    scope: &HashManifestScope,
    deletes: &mut Vec<String>,
    present_paths: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Vec<String>> {
    let deferred = filter_deletions(scope, deletes, present_paths)?;
    begin_mutation(scope, std::iter::empty(), deletes)?;
    Ok(deferred)
}

#[cfg(test)]
pub(super) fn begin_post<'a>(
    scope: &HashManifestScope,
    paths: impl Iterator<Item = &'a String>,
) -> Result<Vec<String>> {
    begin_mutation(scope, paths, &[]).map(|attempt| attempt.newly_uncertain)
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum JournalCheckpoint {
    Written,
    Refusal,
}

#[cfg(test)]
type JournalCheckpoints =
    std::sync::Mutex<HashMap<(uuid::Uuid, JournalCheckpoint), Box<dyn FnOnce() + Send>>>;

#[cfg(test)]
fn journal_checkpoints() -> &'static JournalCheckpoints {
    static CHECKPOINTS: std::sync::OnceLock<JournalCheckpoints> = std::sync::OnceLock::new();
    CHECKPOINTS.get_or_init(Default::default)
}

#[cfg(test)]
pub(super) fn pause_journal_at(
    scope: &HashManifestScope,
    checkpoint: JournalCheckpoint,
    pause: impl FnOnce() + Send + 'static,
) {
    journal_checkpoints()
        .lock()
        .unwrap()
        .insert((scope.project_id, checkpoint), Box::new(pause));
}

#[cfg(test)]
fn journal_checkpoint(scope: &HashManifestScope, checkpoint: JournalCheckpoint) {
    let pause = journal_checkpoints()
        .lock()
        .unwrap()
        .remove(&(scope.project_id, checkpoint));
    if let Some(pause) = pause {
        pause();
    }
}

#[derive(Default)]
pub(super) struct MutationAttempt {
    pub(super) newly_uncertain: Vec<String>,
    previous_deletions: HashMap<String, Option<Retry>>,
}

impl MutationAttempt {
    pub(super) fn withdraw_unsent_deletions(
        &mut self,
        scope: &HashManifestScope,
        withdrawn: &HashSet<String>,
    ) -> Result<()> {
        access(scope, |state| {
            self.newly_uncertain.retain(|path| {
                if withdrawn.contains(path) {
                    state.uncertain.remove(path);
                    false
                } else {
                    true
                }
            });
            for path in withdrawn {
                match self.previous_deletions.remove(path).flatten() {
                    Some(previous) => {
                        state.deletions.insert(path.clone(), previous);
                    }
                    None => {
                        state.deletions.remove(path);
                    }
                }
            }
            ((), true)
        })
    }
}

pub(super) fn begin_mutation<'a>(
    scope: &HashManifestScope,
    files: impl Iterator<Item = &'a String>,
    deletions: &'a [String],
) -> Result<MutationAttempt> {
    let mutation = access(scope, |state| {
        let newly_uncertain: Vec<_> = files
            .chain(deletions)
            .filter(|path| state.uncertain.insert((*path).clone()))
            .cloned()
            .collect();
        let now = now_ms();
        let mut previous_deletions = HashMap::new();
        for path in deletions {
            let previous = state.deletions.get(path);
            previous_deletions.insert(path.clone(), previous.cloned());
            // A physical retry caused by an adaptive payload split belongs to
            // the same attempt window and should not grow the delay again.
            if previous.is_none_or(|retry| !retry.held(now)) {
                state
                    .deletions
                    .insert(path.clone(), Retry::next(previous, now));
            }
        }
        let changed = !newly_uncertain.is_empty() || !previous_deletions.is_empty();
        (
            MutationAttempt {
                newly_uncertain,
                previous_deletions,
            },
            changed,
        )
    })?;
    #[cfg(test)]
    journal_checkpoint(scope, JournalCheckpoint::Written);
    Ok(mutation)
}

pub(super) fn reject_post(scope: &HashManifestScope, newly_uncertain: &[String]) -> Result<()> {
    #[cfg(test)]
    journal_checkpoint(scope, JournalCheckpoint::Refusal);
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

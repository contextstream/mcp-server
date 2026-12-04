use super::{ContextStreamClient, HashManifestData, HashManifestScope};
use mcp_types::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const FIRST_RETRY_SECS: u64 = 15;
const MAX_RETRY_SECS: u64 = 5 * 60;
const MAX_DELETION_RETRIES: usize = 4096;
const RETRY_HISTORY_MS: u64 = 30 * 60 * 1000;
/// Refused uploads remembered per checkout. Past this, the oldest refusals
/// are forgotten (never one just recorded); a forgotten file is sent once more
/// and, refused again, remembered again.
pub(super) const MAX_REJECTED_UPLOADS: usize = 4096;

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
    #[serde(default, rename = "divergence")]
    legacy_divergence: HashMap<String, (String, Retry)>,
    #[serde(default)]
    probe_retry: Option<Retry>,
    deletions: HashMap<String, Retry>,
    /// Journaled before a POST and removed only after a definitive result.
    /// There is no expiry: elapsed time alone cannot resolve an ambiguous write.
    pub(super) uncertain: HashSet<String>,
    /// Content the server completed an upload without because its database
    /// refused it, by path. Such a path never enters the hash manifest (the
    /// server does not hold that content), and the same content is not sent
    /// again: only a change to the file, or a forced refresh, sends it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) rejected: BTreeMap<String, RejectedUpload>,
}

/// One refused upload: the SHA-256 of the content the server refused, in the
/// form the hash manifest stores, the reason in plain words, and when it was
/// recorded (milliseconds since the epoch; the oldest go first past the cap).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RejectedUpload {
    pub(super) hash: String,
    pub(super) reason: String,
    #[serde(default)]
    pub(super) recorded_ms: u64,
}

impl CheckoutIngestState {
    /// Whether this exact content of `path` was refused before, so sending it
    /// again would only be refused again.
    pub(super) fn rejected_unchanged(&self, path: &str, hash: &str) -> bool {
        self.rejected
            .get(path)
            .is_some_and(|rejected| rejected.hash == hash)
    }

    /// The refused files, in path order, with their reasons.
    pub(super) fn rejected_files(&self) -> Vec<crate::rejected_files::RejectedFile> {
        self.rejected
            .iter()
            .map(|(path, rejected)| crate::rejected_files::RejectedFile {
                path: path.clone(),
                reason: rejected.reason.clone(),
            })
            .collect()
    }

    pub(super) fn deletion_held(&self, path: &str) -> bool {
        self.deletions
            .get(path)
            .is_some_and(|retry| retry.held(now_ms()))
    }

    pub(super) fn should_probe(&self) -> bool {
        self.probe_retry
            .as_ref()
            .is_none_or(|retry| !retry.held(now_ms()))
    }

    fn sweep_retries(&mut self, now: u64) -> bool {
        let mut changed = !self.legacy_divergence.is_empty();
        self.legacy_divergence.clear();
        let before = self.deletions.len();
        self.deletions.retain(|_, retry| {
            changed |= retry.rebase(now);
            retry.recent(now)
        });
        if let Some(retry) = &mut self.probe_retry {
            changed |= retry.rebase(now);
            if !retry.recent(now) {
                self.probe_retry = None;
                changed = true;
            }
        }
        if self.deletions.len() > MAX_DELETION_RETRIES {
            let mut entries: Vec<_> = std::mem::take(&mut self.deletions).into_iter().collect();
            entries.sort_unstable_by(|(left_path, left), (right_path, right)| {
                right
                    .deadline_ms
                    .cmp(&left.deadline_ms)
                    .then_with(|| left_path.cmp(right_path))
            });
            entries.truncate(MAX_DELETION_RETRIES);
            self.deletions.extend(entries);
        }
        changed || before != self.deletions.len()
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

// Fixed synthetic epoch for `with_test_clock` so tests under it cannot pass by
// accident while mixing `SystemTime::now()` with the frozen task-local clock.
#[cfg(test)]
const TEST_CLOCK_EPOCH_MS: u64 = 1_700_000_000_000;

#[cfg(test)]
pub(super) async fn with_test_clock<T>(future: impl std::future::Future<Output = T>) -> T {
    let millis = TEST_CLOCK
        .try_with(|time| time.get().1)
        .unwrap_or(TEST_CLOCK_EPOCH_MS);
    TEST_CLOCK
        .scope(std::cell::Cell::new((Instant::now(), millis)), future)
        .await
}

#[cfg(test)]
pub(super) fn test_clock_now_ms() -> u64 {
    TEST_CLOCK.with(|time| time.get().1)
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
    // The caller's deadline, if it has one, holds on the blocking thread too.
    crate::wait_deadline::spawn_blocking(move || {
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
}

pub(super) fn read_state_copy<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let read_error = |error: io::Error| io::Error::new(error.kind(), "could not read state file");
    if !std::fs::metadata(path).map_err(read_error)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "state entry is not a regular file",
        ));
    }
    let bytes = std::fs::read(path).map_err(read_error)?;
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

/// Read the pair under its existing state lock. A damaged copy never changes
/// the manifest. Rename the entry itself so even a directory is preserved
/// without reading or removing anything within it.
pub(super) fn read_state_copies<T: serde::de::DeserializeOwned>(
    path: &Path,
    state: &'static str,
) -> io::Result<StateCopies<T>> {
    let backup_path = path.with_extension("backup.json");
    let primary = read_state_copy(path);
    let backup = read_state_copy(&backup_path);
    let mut archived = Vec::new();

    for (source, result) in [(path, &primary), (backup_path.as_path(), &backup)] {
        let Err(error) = result else { continue };
        if error.kind() == io::ErrorKind::NotFound {
            continue;
        }
        let archive = source.with_extension(format!("damaged-{}", uuid::Uuid::new_v4()));
        match std::fs::rename(source, &archive) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let relative = dirs::home_dir().and_then(|home| {
            archive
                .strip_prefix(home)
                .ok()
                .map(|path| format!("~/{}", path.display()))
        });
        archived.push((relative, error.to_string()));
    }
    if !archived.is_empty() {
        tracing::warn!(
            state,
            ?archived,
            usable_copy = primary.is_ok() || backup.is_ok(),
            "Archived unreadable local ingest state"
        );
    }

    Ok(match (primary, backup) {
        (Ok(state), _) => StateCopies::Primary(state),
        (Err(_), Ok(state)) => StateCopies::Replica(state),
        (Err(_), Err(_)) => StateCopies::Missing,
    })
}

fn checkout_state_paths(scope: &HashManifestScope) -> Result<(PathBuf, PathBuf)> {
    let manifest = ContextStreamClient::hash_manifest_path(scope)
        .ok_or_else(|| state_error("no state path"))?;
    let journal = manifest.with_extension("ingest-state.json");
    Ok((manifest, journal))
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
        let (mut state, recovered) =
            match read_state_copies::<CheckoutIngestState>(&journal, "journal").map_err(
                |error| state_error(&format!("could not archive damaged state: {error}")),
            )? {
                StateCopies::Primary(state) => (state, false),
                StateCopies::Replica(state) => (state, true),
                StateCopies::Missing => (CheckoutIngestState::default(), false),
            };
        let swept = state.sweep_retries(now_ms());
        // Read-only closures may move the loaded state to their result.
        if recovered || swept {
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

pub(super) fn prune_retired_journal(manifest: &Path) -> bool {
    let journal = manifest.with_extension("ingest-state.json");
    let copies = [journal.with_extension("backup.json"), journal];
    if !copies
        .iter()
        .all(|path| match read_state_copy::<CheckoutIngestState>(path) {
            // Remembered refusals only save a resend; they never hold back
            // removing a retired checkout's state.
            Ok(state) => state.uncertain.is_empty(),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        })
    {
        return false;
    }
    copies.iter().all(|path| match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    })
}

pub(super) fn sweep_existing(scope: &HashManifestScope) -> Result<()> {
    let (_, path) = checkout_state_paths(scope)?;
    if path.exists() || path.with_extension("backup.json").exists() {
        access(scope, |_| ((), false))?;
    }
    Ok(())
}

pub(super) fn read(scope: &HashManifestScope) -> Result<CheckoutIngestState> {
    access(scope, |state| (std::mem::take(state), false))
}

/// The checkout's journal when it has one; a checkout never ingested here has
/// none, and reading it creates nothing.
pub(super) fn read_existing(scope: &HashManifestScope) -> Result<Option<CheckoutIngestState>> {
    let (_, path) = checkout_state_paths(scope)?;
    if !path.exists() && !path.with_extension("backup.json").exists() {
        return Ok(None);
    }
    read(scope).map(Some)
}

pub(super) fn read_with_manifest(
    scope: &HashManifestScope,
) -> Result<(HashManifestData, CheckoutIngestState)> {
    let manifest = ContextStreamClient::hash_manifest_path(scope)
        .ok_or_else(|| Error::Validation("Could not locate local ingest state".into()))?;
    // A manifest that could not be read puts the caller off; read as empty, it
    // would make every file of the checkout look new.
    access(scope, |state| {
        let read = ContextStreamClient::try_read_hash_manifest_data_unlocked(&manifest, scope)
            .map(|data| (data, std::mem::take(state)));
        (read, false)
    })?
    .map_err(|error| state_error(&format!("could not read the hash manifest: {error}")))
}

pub(super) fn record_probe(scope: &HashManifestScope, verified: bool) -> Result<()> {
    access(scope, |state| {
        if verified {
            return ((), state.probe_retry.take().is_some());
        }
        state.probe_retry = Some(Retry::next(state.probe_retry.as_ref(), now_ms()));
        ((), true)
    })
}

pub(super) fn filter_deletions(
    scope: &HashManifestScope,
    deletes: &mut Vec<String>,
    present_paths: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Vec<String>> {
    access(scope, |state| {
        let before = state.deletions.len();
        for path in present_paths {
            state.deletions.remove(path.as_ref());
        }
        let changed = before != state.deletions.len();
        let mut deferred = Vec::new();
        deletes.retain(|path| {
            if state.deletion_held(path) {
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
    RequestPrepared,
    SenderReady,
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
pub(super) fn journal_checkpoint(scope: &HashManifestScope, checkpoint: JournalCheckpoint) {
    let pause = journal_checkpoints()
        .lock()
        .unwrap()
        .remove(&(scope.project_id, checkpoint));
    if let Some(pause) = pause {
        pause();
    }
}

#[cfg(test)]
pub(super) fn request_prepared(path: &str) {
    if let Some(project) = path
        .strip_prefix("/projects/")
        .and_then(|path| path.strip_suffix("/files/ingest"))
        .and_then(|project| uuid::Uuid::parse_str(project).ok())
    {
        let pause = journal_checkpoints()
            .lock()
            .unwrap()
            .remove(&(project, JournalCheckpoint::RequestPrepared));
        if let Some(pause) = pause {
            pause();
        }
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
                match self.previous_deletions.remove(path) {
                    Some(Some(previous)) => {
                        state.deletions.insert(path.clone(), previous);
                    }
                    Some(None) => {
                        state.deletions.remove(path);
                    }
                    None => {}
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
        let mut expired =
            if state.deletions.len().saturating_add(deletions.len()) > MAX_DELETION_RETRIES {
                let attempted: HashSet<&String> = deletions.iter().collect();
                state
                    .deletions
                    .iter()
                    .filter(|(path, retry)| !retry.held(now) && !attempted.contains(path))
                    .map(|(path, _)| path.clone())
                    .collect()
            } else {
                Vec::new()
            };
        for path in deletions {
            let previous = state.deletions.get(path).cloned();
            if previous.is_none() && state.deletions.len() == MAX_DELETION_RETRIES {
                let Some(reusable) = expired.pop() else {
                    // The timer budget bounds metadata. This deletion remains eligible.
                    continue;
                };
                state.deletions.remove(&reusable);
            }
            // A physical retry caused by an adaptive payload split belongs to
            // the same attempt window and should not grow the delay again.
            if previous.as_ref().is_none_or(|retry| !retry.held(now)) {
                state
                    .deletions
                    .insert(path.clone(), Retry::next(previous.as_ref(), now));
            }
            previous_deletions.entry(path.clone()).or_insert(previous);
        }
        let changed = !newly_uncertain.is_empty() || !deletions.is_empty();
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

/// Settle what the server answered for uploads: `accepted` paths hold their
/// new content (or are gone), so an earlier refusal of them no longer stands;
/// `rejected` content was refused and is remembered so the same content is not
/// sent again.
pub(super) fn settle_rejections(
    scope: &HashManifestScope,
    accepted: &[String],
    rejected: Vec<(String, RejectedUpload)>,
) -> Result<()> {
    if accepted.is_empty() && rejected.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    access(scope, |state| {
        let before = state.rejected.clone();
        for path in accepted {
            state.rejected.remove(path);
        }
        let recorded: HashSet<String> = rejected.iter().map(|(path, _)| path.clone()).collect();
        state
            .rejected
            .extend(rejected.into_iter().map(|(path, mut upload)| {
                upload.recorded_ms = now;
                (path, upload)
            }));
        if state.rejected.len() > MAX_REJECTED_UPLOADS {
            // Forget the oldest refusals first, and one just recorded only
            // when this answer alone holds more than the cap.
            let mut candidates: Vec<(bool, u64, String)> = state
                .rejected
                .iter()
                .map(|(path, upload)| (recorded.contains(path), upload.recorded_ms, path.clone()))
                .collect();
            candidates.sort_unstable();
            let excess = state.rejected.len() - MAX_REJECTED_UPLOADS;
            for (_, _, path) in candidates.into_iter().take(excess) {
                state.rejected.remove(&path);
            }
        }
        let changed = before != state.rejected;
        ((), changed)
    })
}

/// Forget remembered refusals that no longer describe the checkout (the file
/// changed or is gone). `keep` sees each path and its refused content.
pub(super) fn retain_rejections(
    scope: &HashManifestScope,
    keep: impl Fn(&str, &RejectedUpload) -> bool,
) -> Result<()> {
    access(scope, |state| {
        let before = state.rejected.len();
        state.rejected.retain(|path, rejected| keep(path, rejected));
        ((), before != state.rejected.len())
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

//! Evidence from successful reports and validated claims. Only identifiers,
//! digests, claim counts, timestamps and whether a claim's frame was shown
//! reach disk; never credentials, tokens or messages.
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub(super) struct OwnerKey {
    pub namespace: String, // API and credential digest; shared quota across sessions and workspaces
    pub digest: String,    // unchanged on-disk owner identity
}

#[cfg(test)]
impl From<&str> for OwnerKey {
    fn from(s: &str) -> Self {
        Self {
            namespace: "test".into(),
            digest: s.into(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Owner {
    pub key: OwnerKey,
    pub workspace: Uuid,
    pub store: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Binding {
    owner: String,
    run: Uuid,
    delivery: Option<Uuid>,
    at: i64,
    pub generation: usize,
    #[serde(default)]
    attempt: Option<Uuid>,
    /// The claim's frame has not been shown yet. The response that clears
    /// this shows it ([`Owner::consume_unshown`]), so a frame is shown once by
    /// every process that shares the book. A record written before this field
    /// existed reads as shown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unshown: bool,
}

/// The claims of one owner for one run whose frames no response showed:
/// delivery id → the claim count and the attempt it was claimed with.
pub(super) type Unshown = HashMap<Uuid, (usize, Uuid)>;

/// The book's lock, held while it is read and rewritten.
pub(super) struct BookLock {
    _held: FileLock,
}

pub(super) const CLAIM_SECONDS: i64 = 3600;

/// Release the lock when its owner finishes, even if a fork still holds
/// another descriptor for the same open file description.
pub(super) struct FileLock(fs::File, PathBuf);

impl FileLock {
    /// Wait at most 200 ms for the lock, then make one last try: a busy host
    /// can stop this thread between a failed try and its look at the clock,
    /// for longer than the whole wait, while the holder lets go. A try made
    /// before the holder let go must not decide that the lock is unavailable.
    fn acquire(path: PathBuf) -> io::Result<Self> {
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            match Self::try_acquire(&path) {
                Err(e) if Self::taken(&e) => {}
                result => return result,
            }
            #[cfg(test)]
            lock_seam::found_taken(&path);
            if Instant::now() >= deadline {
                return Self::try_acquire(&path);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether a try failed only because another holder has the lock (or let
    /// go of it, removing the file, between this try's open and its lock).
    fn taken(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
        )
    }

    fn try_acquire(path: &std::path::Path) -> io::Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        file.try_lock()?;
        // A previous holder may have unlinked this inode between open and
        // try_lock. Only the holder of the currently named file may proceed.
        if same_file::Handle::from_file(file.try_clone()?)? != same_file::Handle::from_path(path)? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(Self(file, path.to_owned()))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.1);
        let _ = self.0.unlock();
    }
}

impl Owner {
    // Readers see either complete revision of the atomically replaced book.
    // In particular a lookup of unknown evidence never creates a directory.
    fn entries(&self) -> io::Result<Vec<Binding>> {
        let mut entries: Vec<Binding> = match fs::read(&self.store) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let now = chrono::Utc::now().timestamp();
        entries.retain(|e| {
            let age = now.saturating_sub(e.at);
            (0..if e.delivery.is_some() {
                CLAIM_SECONDS
            } else {
                7 * 86400
            })
                .contains(&age)
        });
        Ok(entries)
    }

    fn book<T>(&self, f: impl FnOnce(&mut Vec<Binding>) -> (T, bool)) -> io::Result<T> {
        let lock = self.lock_book()?;
        self.rewrite(&lock, f)
    }

    /// The book's lock, after making its directory. Blocks for at most the
    /// lock's wait; [`Self::lock`] waits off the async runtime.
    fn lock_book(&self) -> io::Result<BookLock> {
        let dir = self.store.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
        Ok(BookLock {
            _held: FileLock::acquire(self.store.with_extension("lock"))?,
        })
    }

    /// Wait for the book's lock off the async runtime. Dropping the future
    /// releases a lock acquired after it was dropped.
    pub async fn lock(&self) -> io::Result<BookLock> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || owner.lock_book()).await?
    }

    /// Read the book, let `f` change it, and replace it atomically when `f`
    /// says it changed. `_lock` is this book's lock, held by the caller.
    fn rewrite<T>(
        &self,
        _lock: &BookLock,
        f: impl FnOnce(&mut Vec<Binding>) -> (T, bool),
    ) -> io::Result<T> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut entries = self.entries()?;
        let (answer, changed) = f(&mut entries);
        if changed {
            if entries.len() > 1024 {
                entries.drain(..entries.len() - 1024);
            }
            let tmp = self.store.with_extension("tmp");
            serde_json::to_writer(options.open(&tmp)?, &entries)?;
            fs::rename(tmp, &self.store)?;
        }
        Ok(answer)
    }

    /// The lock file of the reservation bucket `id` falls in.
    fn reservation_path(&self, id: Uuid) -> PathBuf {
        self.store
            .with_extension(format!("claim-{:02x}.lock", id.as_bytes()[0]))
    }

    /// The 256 reservation buckets are shared by all writers to this book.
    /// Wait off the async runtime; dropping the guard removes the lock file.
    pub async fn reserve(&self, id: Uuid) -> io::Result<FileLock> {
        if !self.store.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let path = self.reservation_path(id);
        tokio::task::spawn_blocking(move || FileLock::acquire(path)).await?
    }

    /// Whether one of `held` is the reservation of `id`'s bucket. A holder
    /// does not reserve that bucket again: the lock would wait for itself.
    pub fn covers(&self, held: &[FileLock], id: Uuid) -> bool {
        let path = self.reservation_path(id);
        held.iter().any(|lock| lock.1 == path)
    }

    pub async fn bind(
        &self,
        run: Uuid,
        delivery: Option<Uuid>,
        generation: usize,
        attempt: Option<Uuid>,
    ) -> bool {
        self.write_binding(run, delivery, generation, attempt, false)
            .await
    }

    /// Record a claim whose frame no response has shown yet: an owner that
    /// loses the frame can claim it again under `attempt` and show it once.
    pub async fn bind_unshown(
        &self,
        run: Uuid,
        id: Uuid,
        generation: usize,
        attempt: Uuid,
    ) -> bool {
        self.write_binding(run, Some(id), generation, Some(attempt), true)
            .await
    }

    async fn write_binding(
        &self,
        run: Uuid,
        delivery: Option<Uuid>,
        generation: usize,
        attempt: Option<Uuid>,
        unshown: bool,
    ) -> bool {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            owner.record(run, delivery, generation, attempt, unshown)
        })
        .await
        .unwrap_or(false)
    }

    #[cfg(test)]
    fn bind_blocking(
        &self,
        run: Uuid,
        delivery: Option<Uuid>,
        generation: usize,
        attempt: Option<Uuid>,
    ) -> bool {
        self.record(run, delivery, generation, attempt, false)
    }

    fn record(
        &self,
        run: Uuid,
        delivery: Option<Uuid>,
        generation: usize,
        attempt: Option<Uuid>,
        unshown: bool,
    ) -> bool {
        self.book(|entries| {
            entries.retain(|e| {
                !(e.delivery == delivery
                    && (delivery.is_some() || (e.run == run && e.owner == self.key.digest)))
            });
            entries.push(Binding {
                owner: self.key.digest.clone(),
                run,
                delivery,
                generation,
                attempt,
                unshown,
                at: chrono::Utc::now().timestamp(),
            });
            ((), true)
        })
        .is_ok()
    }

    /// This owner's claims for `run` whose frames no response has shown.
    pub fn unshown(&self, run: Uuid) -> Unshown {
        self.entries()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.unshown && e.run == run && e.owner == self.key.digest)
            .filter_map(|e| Some((e.delivery?, (e.generation, e.attempt?))))
            .collect()
    }

    /// Clear the unshown mark of each of `frames` (delivery id → the claim
    /// count and attempt of the frame in hand) that this owner recorded for
    /// `run`, under the book's lock: the ids cleared are the frames this
    /// response shows. A mark another response cleared first stays cleared,
    /// and its frame is shown there only. A frame claimed again after a lapse
    /// carries the higher count, which the record takes.
    pub fn consume_unshown(
        &self,
        lock: &BookLock,
        run: Uuid,
        frames: &Unshown,
    ) -> io::Result<HashSet<Uuid>> {
        self.rewrite(lock, |entries| {
            let mut cleared = HashSet::new();
            for e in entries.iter_mut() {
                if !e.unshown || e.run != run || e.owner != self.key.digest {
                    continue;
                }
                let Some(id) = e.delivery else { continue };
                let Some(&(generation, attempt)) = frames.get(&id) else {
                    continue;
                };
                if e.attempt == Some(attempt) && e.generation <= generation {
                    e.unshown = false;
                    e.generation = generation;
                    cleared.insert(id);
                }
            }
            let changed = !cleared.is_empty();
            (cleared, changed)
        })
    }

    pub fn reported(&self, run: Uuid) -> bool {
        self.entries().is_ok_and(|entries| {
            entries
                .iter()
                .any(|e| e.run == run && e.delivery.is_none() && e.owner == self.key.digest)
        })
    }

    pub fn already_claimed(&self, id: Uuid, generation: usize) -> bool {
        self.entries()
            .map(|entries| {
                entries
                    .iter()
                    .any(|e| e.delivery == Some(id) && e.generation >= generation)
            })
            .unwrap_or(true)
    }

    pub fn claim(&self, id: Uuid) -> Option<(Uuid, usize, Uuid)> {
        self.entries()
            .ok()?
            .into_iter()
            .rev()
            .find(|e| e.delivery == Some(id) && e.owner == self.key.digest)
            .and_then(|e| Some((e.run, e.generation, e.attempt?)))
    }
}

#[cfg(not(test))]
pub(super) fn default_root() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|p| p.join("contextstream/deliveries"))
}
#[cfg(test)]
pub(super) fn default_root() -> Option<PathBuf> {
    static ROOT: std::sync::LazyLock<tempfile::TempDir> =
        std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
    Some(ROOT.path().to_path_buf())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A writer waits 200 ms of real time for the book's lock
    /// ([`FileLock::acquire`]). On a busy host the test's release, due 20 ms
    /// in, can come after that, and the writer then gives up although it
    /// waited as it should. Such a try tells nothing, so another is made. A
    /// writer that gives up sooner did not wait and fails at once; one that
    /// waits but never takes the released lock fails every try.
    #[test]
    fn round2_contended_binding_waits_for_its_turn() {
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let owner = Owner {
                key: "owner".into(),
                workspace: Uuid::new_v4(),
                store: dir.path().join("book"),
            };
            let lock = FileLock::acquire(owner.store.with_extension("lock")).unwrap();
            let (started, ready) = std::sync::mpsc::sync_channel(0);
            let writer = std::thread::spawn(move || {
                started.send(()).unwrap();
                let asked = Instant::now();
                let bound = owner.bind_blocking(Uuid::new_v4(), None, 0, None);
                (bound, asked.elapsed())
            });
            ready.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            drop(lock);
            let (bound, waited) = writer.join().unwrap();
            if bound {
                return;
            }
            assert!(
                waited >= Duration::from_millis(200),
                "the writer gave up after {waited:?}, before its turn could come"
            );
        }
        panic!("a concurrent writer should only delay the bind");
    }

    #[tokio::test]
    async fn review7_an_inherited_descriptor_does_not_extend_a_finished_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Owner {
            key: "test owner".into(),
            workspace: Uuid::new_v4(),
            store: dir.path().join("bindings"),
        };
        let id = Uuid::new_v4();
        assert!(owner.bind(Uuid::new_v4(), None, 0, None).await);
        let held = owner.reserve(id).await.unwrap();
        // A duplicate references the same open file description, just as a
        // concurrent child between fork and exec does.
        let inherited = held.0.try_clone().unwrap();
        assert!(owner.reserve(id).await.is_err(), "still held by the worker");
        drop(held);
        assert!(owner.reserve(id).await.is_ok(), "the worker has finished");
        drop(inherited);
    }

    /// A bind that blocked the runtime would keep the timer that releases
    /// the lock from running until the writer's 200 ms wait ran out, so it
    /// fails every try. On a busy host the timer's task can also be run
    /// later than that although the runtime is free; such a try tells
    /// nothing, so another is made, as in the test above.
    #[tokio::test(flavor = "current_thread")]
    async fn round3_contended_binding_does_not_block_the_runtime() {
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let owner = Owner {
                key: "test".into(),
                workspace: Uuid::new_v4(),
                store: dir.path().join("book"),
            };
            let held = FileLock::acquire(owner.store.with_extension("lock")).unwrap();
            let release = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                drop(held);
            });
            let asked = Instant::now();
            let bound = owner.bind(Uuid::new_v4(), None, 0, None).await;
            let waited = asked.elapsed();
            release.await.unwrap();
            if bound {
                return;
            }
            assert!(
                waited >= Duration::from_millis(200),
                "the writer gave up after {waited:?}, before its turn could come"
            );
        }
        panic!("timer must release the lock before the writer times out");
    }
}

/// Test seam: what happens to a writer's thread right after a try at a lock
/// found it taken, by the lock's path.
#[cfg(test)]
mod lock_seam {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    type Hooks = Mutex<HashMap<PathBuf, Box<dyn FnOnce() + Send>>>;

    static HOOKS: LazyLock<Hooks> = LazyLock::new(Default::default);

    /// Run `hook` once, right after the next try at `path` that finds it taken.
    pub(super) fn after_next_taken_try(path: PathBuf, hook: impl FnOnce() + Send + 'static) {
        HOOKS.lock().unwrap().insert(path, Box::new(hook));
    }

    pub(super) fn found_taken(path: &Path) {
        let hook = HOOKS.lock().unwrap().remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(all(test, unix))]
mod last_try_tests {
    use super::*;

    /// A writer's try finds the book's lock taken, its holder lets go just
    /// after, and the writer's thread is then not run for longer than its
    /// whole wait, as a busy host can do. The lock is free when the writer
    /// looks at the clock again: it must take it, not give up on a try made
    /// before the holder let go.
    #[test]
    fn a_writer_whose_wait_ran_out_while_its_thread_stalled_tries_once_more() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.lock");
        let held = FileLock::acquire(path.clone()).unwrap();
        lock_seam::after_next_taken_try(path.clone(), move || {
            drop(held);
            // Longer than the writer's 200 ms wait, however fast the host.
            std::thread::sleep(Duration::from_millis(300));
        });
        let taken = FileLock::acquire(path.clone()).map(|_| ());
        assert!(
            taken.is_ok(),
            "the writer gave up on a lock that was free when it did: {taken:?}"
        );
    }
}

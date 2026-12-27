//! Which folders the watcher registers with the system where each folder needs
//! a registration of its own: Linux.
//!
//! inotify watches one folder, not a tree. Asked for a tree, `notify` registers
//! every folder below it, also those the index never reads (`node_modules`,
//! `target`, `.git`, nested checkouts). On a machine with a few large checkouts
//! that came to nearly every watch the system allows one user, and then editors
//! and dev servers of the same user got none.
//!
//! So the watcher registers each folder itself, one by one:
//! - Only folders the full scan reads
//!   ([`ContextStreamClient::ingest_folders`]), each of them for the closest
//!   checkout above it, and at most [`folder_watch_limit`] of them.
//! - A folder that appears is registered, and then the files already in it are
//!   reported: they may be older than the registration.
//! - A checkout with more folders than there is room for is scanned in full from
//!   time to time ([`SCAN_INTERVAL`]). Unchanged files are not sent again.
//! - Every checkout is looked at again from time to time ([`LOOK_INTERVAL`]):
//!   what decides about a folder can change where the watcher sees nothing
//!   (`.git/info/exclude`, a file added to Git by force).
//!
//! The walks are done in a thread of their own, so neither notify's callback nor
//! the watcher's loop waits for them.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mcp_client::ContextStreamClient;

use super::{path_has_ignored_component, CHANGES_GATHERED_MAX, WATCH_TARGETED_MAX};

/// The limit where the system's own cannot be read: that of older kernels.
const SYSTEM_WATCHES_FALLBACK: usize = 8_192;
/// The watcher takes one part in so many of what the system allows one user.
/// The rest is for the person's editors, dev servers and other tools, which
/// often watch the same folders. A quarter of the smallest limit in use (8,192)
/// still covers a project of 2,048 folders.
const SYSTEM_WATCHES_SHARE: usize = 4;
/// Never more than this, however much the system allows: enough for dozens of
/// large checkouts. A registration costs about 1 KB in the kernel and as much
/// again here, so this bounds both at about 64 MB.
const FOLDER_WATCHES_MAX: usize = 65_536;

/// How often a checkout with unwatched folders is scanned in full: as often as
/// one whose file events are lost all the time ([`super::FULL_SCAN_REST_MAX`]).
const SCAN_INTERVAL: Duration = super::FULL_SCAN_REST_MAX;
/// The least time between two such scans of different checkouts, so that they do
/// not all start together.
const SCAN_SPACING: Duration = Duration::from_secs(60);

/// How often each checkout is looked at again without a reason to.
const LOOK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// The least time between two looks at one checkout.
const LOOK_REST_MIN: Duration = Duration::from_secs(2);
/// After a look at a checkout, no other starts for so many times what it took.
const LOOK_REST_PER_LOOK: u32 = 10;

/// How long news of folders are gathered before the thread acts on them: a
/// checkout or an unpacked archive brings many at once.
const NEWS_GATHER: Duration = Duration::from_millis(100);
/// How often the walk of a new folder is repeated while it still finds more.
const SETTLE_ROUNDS: usize = 8;

/// How many folders one watcher registers at most.
pub(super) fn folder_watch_limit() -> usize {
    limit_for(
        std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
            .ok()
            .and_then(|value| value.trim().parse().ok()),
    )
}

fn limit_for(system: Option<usize>) -> usize {
    (system.unwrap_or(SYSTEM_WATCHES_FALLBACK) / SYSTEM_WATCHES_SHARE).min(FOLDER_WATCHES_MAX)
}

/// What registers single folders. Every [`notify::Watcher`] does.
pub(super) trait FolderWatcher {
    fn watch_folder(&mut self, folder: &Path) -> notify::Result<()>;
    fn unwatch_folder(&mut self, folder: &Path);
}

impl<W: notify::Watcher> FolderWatcher for W {
    fn watch_folder(&mut self, folder: &Path) -> notify::Result<()> {
        self.watch(folder, notify::RecursiveMode::NonRecursive)
    }

    fn unwatch_folder(&mut self, folder: &Path) {
        // A folder that is gone has lost its registration already.
        let _ = self.unwatch(folder);
    }
}

/// What notify's callback saw happen to folders, until the thread takes it.
#[derive(Default)]
pub(super) struct FolderNews {
    /// New or renamed to this name. May be a file.
    appeared: BTreeSet<PathBuf>,
    /// Removed or renamed to another name. May be a file.
    gone: BTreeSet<PathBuf>,
    /// Ignore files that changed.
    rules: BTreeSet<PathBuf>,
    /// Events were lost: nothing is known for sure.
    lost: bool,
}

impl FolderNews {
    /// Note what `event` says of folders. Returns whether it is the first news
    /// since they were taken.
    pub(super) fn note(&mut self, event: &notify::Event) -> bool {
        use notify::event::{
            AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode,
        };
        use notify::EventKind;
        let nothing_before = self.is_empty();
        if event.need_rescan() {
            self.lost = true;
        }
        let may_be_rules = |path: &&PathBuf| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(ContextStreamClient::is_ingest_ignore_file_name)
        };
        let (appeared, gone, rules) = match event.kind {
            EventKind::Create(CreateKind::File) | EventKind::Remove(RemoveKind::File) => {
                (false, false, true)
            }
            EventKind::Create(_) => (true, false, false),
            EventKind::Remove(_) => (false, true, false),
            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => (false, true, true),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)) => (true, false, true),
            EventKind::Modify(ModifyKind::Data(_))
            | EventKind::Access(AccessKind::Close(AccessMode::Write)) => (false, false, true),
            _ => return nothing_before && !self.is_empty(),
        };
        if rules {
            for path in event.paths.iter().filter(may_be_rules) {
                self.rules.insert(path.clone());
            }
        }
        if appeared || gone {
            for path in &event.paths {
                if path_has_ignored_component(path) {
                    continue;
                }
                if gone {
                    self.gone.insert(path.clone());
                }
                if appeared {
                    self.appeared.insert(path.clone());
                }
            }
        }
        if self.appeared.len() + self.gone.len() > CHANGES_GATHERED_MAX {
            // Too much to go through one by one: every checkout is looked at.
            self.appeared.clear();
            self.gone.clear();
            self.lost = true;
        }
        nothing_before && !self.is_empty()
    }

    fn is_empty(&self) -> bool {
        self.appeared.is_empty() && self.gone.is_empty() && self.rules.is_empty() && !self.lost
    }
}

/// What the loop has to do about what the thread found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct FolderReport {
    /// Checkouts that are watched from now on.
    pub(super) started: Vec<String>,
    /// Files found in folders that were not watched before.
    pub(super) files: Vec<PathBuf>,
    /// Checkouts to scan in full.
    pub(super) scan: BTreeSet<String>,
}

impl FolderReport {
    pub(super) fn add(&mut self, newer: FolderReport) {
        self.started.extend(newer.started);
        self.files.extend(newer.files);
        self.scan.extend(newer.scan);
    }
}

struct Checkout {
    /// The checkout as the registry names it.
    folder: String,
    /// Checkouts of their own inside this one.
    inside: BTreeSet<PathBuf>,
    /// The registered folders.
    folders: BTreeSet<PathBuf>,
    /// When it is looked at next, and when it was last.
    look_at: Instant,
    looked: Instant,
    /// Some of its folders are not registered: when it is scanned in full next.
    scan_at: Option<Instant>,
}

/// The folders registered for each checkout.
pub(super) struct FolderWatches<W> {
    watcher: W,
    limit: usize,
    /// The checkouts asked for last.
    wanted: Vec<String>,
    checkouts: BTreeMap<PathBuf, Checkout>,
    registered: usize,
    /// No look without a reason, and no scan, before these.
    next_look: Instant,
    next_scan: Instant,
    limit_told: bool,
}

impl<W: FolderWatcher> FolderWatches<W> {
    pub(super) fn new(watcher: W, limit: usize) -> Self {
        let now = Instant::now();
        Self {
            watcher,
            limit,
            wanted: Vec::new(),
            checkouts: BTreeMap::new(),
            registered: 0,
            next_look: now,
            next_scan: now,
            limit_told: false,
        }
    }

    /// Watch exactly these checkouts.
    pub(super) fn apply(&mut self, wanted: Vec<String>) -> FolderReport {
        let mut report = FolderReport::default();
        self.wanted = wanted;
        // A folder that is not there now, or below which no event counts
        // (`path_has_ignored_component`), needs no registration.
        let roots: BTreeMap<PathBuf, String> = self
            .wanted
            .iter()
            .map(|folder| (PathBuf::from(folder), folder.clone()))
            .filter(|(root, _)| !path_has_ignored_component(root) && root.is_dir())
            .collect();

        let stale: Vec<PathBuf> = self
            .checkouts
            .keys()
            .filter(|root| !roots.contains_key(*root))
            .cloned()
            .collect();
        for root in stale {
            self.forget(&root);
        }

        let inside = |root: &Path| -> BTreeSet<PathBuf> {
            roots
                .keys()
                .filter(|other| other.as_path() != root && other.starts_with(root))
                .cloned()
                .collect()
        };
        // Those already watched first: one may have to let go of folders that
        // belong to a new checkout inside it.
        let known: Vec<PathBuf> = self.checkouts.keys().cloned().collect();
        for root in known {
            let inside = inside(&root);
            let Some(checkout) = self.checkouts.get_mut(&root) else {
                continue;
            };
            if checkout.inside != inside {
                checkout.inside = inside;
                self.look(&root, &mut report);
            }
        }

        // A checkout that takes no more than its even share is registered at
        // once. The larger ones come after all others, the smallest first, so
        // that one huge checkout does not keep the others from being watched.
        let share = self.limit / roots.len().max(1);
        let mut large = Vec::new();
        for (root, folder) in &roots {
            if self.checkouts.contains_key(root) {
                continue;
            }
            let now = Instant::now();
            let checkout = Checkout {
                folder: folder.clone(),
                inside: inside(root),
                folders: BTreeSet::new(),
                look_at: now + LOOK_INTERVAL,
                looked: now,
                scan_at: None,
            };
            let found =
                ContextStreamClient::ingest_folders(root, None, &checkout.inside, self.limit);
            self.checkouts.insert(root.clone(), checkout);
            report.started.push(folder.clone());
            if found.complete && found.folders.len() <= share {
                self.register(root, &found.folders);
            } else {
                large.push((root.clone(), found));
            }
        }
        large.sort_by_key(|(_, found)| (!found.complete, found.folders.len()));
        for (root, found) in large {
            self.register(&root, &found.folders);
            if !found.complete {
                self.is_partly_watched(&root);
            }
        }
        report
    }

    /// Act on what happened to folders.
    pub(super) fn take_news(&mut self, news: FolderNews) -> FolderReport {
        let mut report = FolderReport::default();
        let mut root_gone = false;
        for path in &news.gone {
            let roots: Vec<PathBuf> = below(&self.checkouts, path);
            root_gone |= !roots.is_empty();
            for root in roots {
                self.forget(&root);
            }
            self.let_go(path);
        }
        if root_gone {
            // One may be there again already, such as a checkout cloned anew.
            report = self.apply(self.wanted.clone());
        }

        let mut appeared: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
        for path in news.appeared {
            let is_folder = std::fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_dir());
            let Some(root) = self.checkout_of(&path).filter(|_| is_folder) else {
                continue;
            };
            if !self.checkouts[&root].folders.contains(&path) {
                appeared.entry(root).or_default().insert(path);
            }
        }
        for (root, paths) in appeared {
            self.settle(&root, paths, &mut report);
        }

        let to_look: BTreeSet<PathBuf> = if news.lost {
            self.checkouts.keys().cloned().collect()
        } else {
            news.rules
                .iter()
                .filter_map(|path| self.checkout_of(path))
                .collect()
        };
        for root in to_look {
            if let Some(checkout) = self.checkouts.get_mut(&root) {
                checkout.look_at = checkout.look_at.min(checkout.looked + LOOK_REST_MIN);
            }
        }
        report
    }

    /// Do what is due at `now`: one look, one scan.
    pub(super) fn poll(&mut self, now: Instant) -> FolderReport {
        let mut report = FolderReport::default();
        let due = self
            .checkouts
            .iter()
            .filter(|(_, checkout)| checkout.look_at <= now && self.next_look <= now)
            .min_by_key(|(_, checkout)| checkout.look_at)
            .map(|(root, _)| root.clone());
        if let Some(root) = due {
            let started = Instant::now();
            self.look(&root, &mut report);
            self.next_look = Instant::now() + started.elapsed() * LOOK_REST_PER_LOOK;
        }
        if self.next_scan <= now {
            let due = self
                .checkouts
                .values_mut()
                .filter(|checkout| checkout.scan_at.is_some_and(|at| at <= now))
                .min_by_key(|checkout| checkout.scan_at);
            if let Some(checkout) = due {
                checkout.scan_at = Some(now + SCAN_INTERVAL);
                report.scan.insert(checkout.folder.clone());
                self.next_scan = now + SCAN_SPACING;
            }
        }
        report
    }

    /// When [`Self::poll`] has something to do next.
    fn next_due(&self) -> Option<Instant> {
        let look = self
            .checkouts
            .values()
            .map(|checkout| checkout.look_at.max(self.next_look))
            .min();
        let scan = self
            .checkouts
            .values()
            .filter_map(|checkout| Some(checkout.scan_at?.max(self.next_scan)))
            .min();
        look.into_iter().chain(scan).min()
    }

    /// Say once that not every folder is watched. No names in the log.
    fn tell_limit(&mut self) {
        let partly = self
            .checkouts
            .values()
            .filter(|checkout| checkout.scan_at.is_some())
            .count();
        if partly == 0 || std::mem::replace(&mut self.limit_told, true) {
            return;
        }
        tracing::warn!(
            checkouts = partly,
            registered = self.registered,
            limit = self.limit,
            every_seconds = SCAN_INTERVAL.as_secs(),
            "watch: some checkouts have more folders than the watcher may register with the system; full scans cover the rest"
        );
    }

    /// The closest checkout at or above `path`.
    fn checkout_of(&self, path: &Path) -> Option<PathBuf> {
        path.ancestors()
            .find(|above| self.checkouts.contains_key(*above))
            .map(Path::to_path_buf)
    }

    /// Compare a checkout's registered folders with what the scan reads now.
    fn look(&mut self, root: &Path, report: &mut FolderReport) {
        let Some(checkout) = self.checkouts.get(root) else {
            return;
        };
        let found = ContextStreamClient::ingest_folders(root, None, &checkout.inside, self.limit);
        if !found.folders.contains(root) {
            // Gone, or not readable now. The next `apply` tries again.
            self.forget(root);
            return;
        }
        let Some(checkout) = self.checkouts.get_mut(root) else {
            return;
        };
        let scan_at = checkout.scan_at.take();
        // What a list cut off at the limit does not name may still be right.
        let stale: Vec<PathBuf> = checkout
            .folders
            .iter()
            .filter(|folder| !found.folders.contains(*folder))
            .filter(|folder| found.complete || !folder.is_dir())
            .cloned()
            .collect();
        for folder in stale {
            self.unregister(root, &folder);
        }
        // The same request again keeps a registration, unless a new folder has
        // taken the place of the one it was for.
        let known: Vec<PathBuf> = self.checkouts[root].folders.iter().cloned().collect();
        for folder in known {
            if self.watcher.watch_folder(&folder).is_err() {
                self.unregister(root, &folder);
            }
        }
        let added = self.register(root, &found.folders);
        if !found.complete {
            self.is_partly_watched(root);
        }
        if !added.is_empty() {
            self.settle(root, added, report);
        }
        if let Some(checkout) = self.checkouts.get_mut(root) {
            // Still not every folder is registered: the next scan stays due
            // when it was.
            checkout.scan_at = checkout.scan_at.map(|now| scan_at.unwrap_or(now));
            checkout.looked = Instant::now();
            checkout.look_at = checkout.looked + LOOK_INTERVAL;
        }
    }

    /// Register what is in the new folders `paths` of a checkout, and report
    /// the files there.
    ///
    /// A folder made before its parent was registered brings no event, and
    /// neither does a file. So the walk is repeated until it finds no folder
    /// that is not registered: its files are then all there are, and later ones
    /// bring an event.
    fn settle(&mut self, root: &Path, paths: BTreeSet<PathBuf>, report: &mut FolderReport) {
        for _ in 0..SETTLE_ROUNDS {
            let Some(checkout) = self.checkouts.get(root) else {
                return;
            };
            let found = ContextStreamClient::ingest_folders(
                root,
                Some(&paths),
                &checkout.inside,
                self.limit,
            );
            let folder = checkout.folder.clone();
            if !self.register(root, &found.folders).is_empty() {
                continue;
            }
            if !found.complete {
                self.is_partly_watched(root);
            }
            if found.files.len() > WATCH_TARGETED_MAX || !found.complete {
                // So many are sent by a scan anyway.
                report.scan.insert(folder);
            } else {
                report.files.extend(found.files);
            }
            return;
        }
        // It grows faster than it can be walked. A scan finds what was missed.
        if let Some(checkout) = self.checkouts.get(root) {
            report.scan.insert(checkout.folder.clone());
        }
    }

    /// Register those of `folders` that are not yet, as far as there is room.
    /// Returns the new ones.
    fn register(&mut self, root: &Path, folders: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
        let mut added = BTreeSet::new();
        let Some(checkout) = self.checkouts.get_mut(root) else {
            return added;
        };
        let mut no_room = false;
        for folder in folders {
            if checkout.folders.contains(folder) {
                continue;
            }
            if self.registered >= self.limit {
                no_room = true;
                break;
            }
            match self.watcher.watch_folder(folder) {
                Ok(()) => {
                    checkout.folders.insert(folder.clone());
                    self.registered += 1;
                    added.insert(folder.clone());
                }
                // The system has none left for this user, whoever took them.
                Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
                    no_room = true;
                    break;
                }
                // Gone again, or not readable: the scan cannot read it either.
                Err(error) => tracing::debug!("watch: a folder could not be watched: {error}"),
            }
        }
        if no_room {
            self.is_partly_watched(root);
        }
        added
    }

    fn is_partly_watched(&mut self, root: &Path) {
        if let Some(checkout) = self.checkouts.get_mut(root) {
            checkout.scan_at.get_or_insert_with(Instant::now);
        }
    }

    fn unregister(&mut self, root: &Path, folder: &Path) {
        let Some(checkout) = self.checkouts.get_mut(root) else {
            return;
        };
        if checkout.folders.remove(folder) {
            self.registered -= 1;
            self.watcher.unwatch_folder(folder);
        }
    }

    /// Let go of `path` and every folder below it.
    fn let_go(&mut self, path: &Path) {
        let Some(root) = self.checkout_of(path) else {
            return;
        };
        let folders: Vec<PathBuf> = self.checkouts[&root]
            .folders
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .take_while(|folder| folder.starts_with(path))
            .cloned()
            .collect();
        for folder in folders {
            self.unregister(&root, &folder);
        }
    }

    fn forget(&mut self, root: &Path) {
        let Some(checkout) = self.checkouts.remove(root) else {
            return;
        };
        self.registered -= checkout.folders.len();
        for folder in &checkout.folders {
            self.watcher.unwatch_folder(folder);
        }
    }
}

/// The checkouts at or below `path`.
fn below(checkouts: &BTreeMap<PathBuf, Checkout>, path: &Path) -> Vec<PathBuf> {
    checkouts
        .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
        .take_while(|(root, _)| root.starts_with(path))
        .map(|(root, _)| root.clone())
        .collect()
}

pub(super) enum Order {
    /// Watch exactly these checkouts.
    Watch(Vec<String>),
    /// There is news in [`FolderNews`].
    News,
    Stop,
}

/// Work off `orders`, and what is due by time, until told to stop. The first
/// checkouts are those the watcher starts with, not ones that came up later:
/// they are not reported as started.
pub(super) fn run<W: FolderWatcher>(
    mut watches: FolderWatches<W>,
    orders: Receiver<Order>,
    news: Arc<Mutex<FolderNews>>,
    report: impl Fn(FolderReport),
) {
    let mut starting = true;
    loop {
        let order = match watches.next_due() {
            Some(due) => orders.recv_timeout(due.saturating_duration_since(Instant::now())),
            None => orders.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let mut found = match order {
            Ok(Order::Watch(wanted)) => {
                let mut found = watches.apply(wanted);
                if std::mem::take(&mut starting) {
                    found.started.clear();
                    tracing::info!(
                        checkouts = watches.checkouts.len(),
                        folders = watches.registered,
                        limit = watches.limit,
                        "watch: registered the folders of the checkouts with the system"
                    );
                }
                found
            }
            Ok(Order::News) => {
                std::thread::sleep(NEWS_GATHER);
                let news =
                    std::mem::take(&mut *news.lock().unwrap_or_else(|error| error.into_inner()));
                watches.take_news(news)
            }
            Err(RecvTimeoutError::Timeout) => FolderReport::default(),
            Ok(Order::Stop) | Err(RecvTimeoutError::Disconnected) => return,
        };
        found.add(watches.poll(Instant::now()));
        watches.tell_limit();
        if found != FolderReport::default() {
            report(found);
        }
    }
}

/// The thread that registers folders, as the watcher's loop sees it.
pub(super) struct FolderThread {
    orders: Sender<Order>,
    found: Arc<Mutex<FolderReport>>,
}

impl FolderThread {
    /// `files` takes the files found in new folders, as if an event had named
    /// each. The rest waits for [`Self::take_report`].
    pub(super) fn start<W: FolderWatcher + Send + 'static>(
        watcher: W,
        (orders, inbox): (Sender<Order>, Receiver<Order>),
        news: Arc<Mutex<FolderNews>>,
        files: tokio::sync::mpsc::Sender<PathBuf>,
    ) -> std::io::Result<Self> {
        let found = Arc::new(Mutex::new(FolderReport::default()));
        let reports = found.clone();
        std::thread::Builder::new()
            .name("watch-folders".to_string())
            .spawn(move || {
                let watches = FolderWatches::new(watcher, folder_watch_limit());
                run(watches, inbox, news, |mut report| {
                    for file in report.files.drain(..) {
                        // The loop has ended when this fails.
                        let _ = files.blocking_send(file);
                    }
                    reports
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .add(report);
                });
            })?;
        Ok(Self { orders, found })
    }

    pub(super) fn watch(&self, folders: Vec<String>) {
        let _ = self.orders.send(Order::Watch(folders));
    }

    /// What was found since the last call.
    pub(super) fn take_report(&self) -> FolderReport {
        std::mem::take(&mut *self.found.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

impl Drop for FolderThread {
    fn drop(&mut self) {
        let _ = self.orders.send(Order::Stop);
    }
}

#[cfg(test)]
mod tests;

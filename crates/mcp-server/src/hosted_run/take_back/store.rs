//! Where the executables a call takes back are kept, `<checkout>/target/take-back/`, and how one
//! comes in.
//!
//! The folder is its user's alone. It is made with mode 0700, and it is used only when it is a
//! folder itself and no link to one, this user's own, and one that neither its group nor anyone
//! else can write to: an executable is run after its sha256 was checked, and nobody else may put
//! another file in its place in between. A `target` that is a link (to a larger disk, say) is
//! followed, as cargo follows it, and the same is asked of the folder it leads to.
//!
//! Once opened, the folder is held open, and every file in it is reached through that handle and
//! by its own name: no link is followed to write, replace or remove a file, and nothing done to
//! the folder's path afterwards leads elsewhere. The executables themselves are run by that path,
//! which is resolved again when each one starts: the folders it passes through, `target` and
//! the checkout above it, are not asked who may change them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::SystemTime;

use mcp_client::check_routing::EVIDENCE_MAX_AGE;
use sha2::{Digest, Sha256};

use super::decode::Decoder;

/// The folder, under the checkout's root.
pub(super) const FOLDER: &str = "target/take-back";
/// The sha256 of each file in the folder, kept by its size and modification time: `{name: [size,
/// mtime_ns, sha256]}`, the file and form the service's own command-line client keeps too.
const HASHES: &str = ".sums.json";
/// The path the service built the tests at the last time, as the executables carry it.
const BUILT_AT: &str = ".built-at";
/// Held while a run uses the folder.
const LOCK: &str = ".lock";
/// Tells git that nothing in the folder is the person's work.
const IGNORE: &str = ".gitignore";
/// What [`IGNORE`] holds: every file of the folder, itself too.
const IGNORED: &str = "# Test executables `contextstream-mcp run --tests-here` took back.\n*\n";
/// What the name of a file on its way in ends with.
const PART: &str = ".part";
/// The most files the hello names as here already, and the most the folder keeps besides those the
/// last call named.
pub(super) const HAVE_MAX: usize = 64;
/// The most bytes the folder keeps; what the last call named stays whatever its size.
const KEPT_MAX: u64 = 2 << 30;
/// How many pieces of a stream wait for its decoder at most: beyond that the stream waits.
const WAITING: usize = 8;
/// How much is read or written at once.
const CHUNK: usize = 1 << 20;

/// What [`HASHES`] keeps of each file: its size, its modification time in nanoseconds, its sha256.
type Kept = BTreeMap<String, (u64, i64, String)>;

/// Why a file did not come in whole.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// What came is not the file the service named (cut short, not zstd, another sha256): the
    /// call made again may bring it whole.
    Stream(String),
    /// This machine could not write it: the call made again would not help.
    Disk(String),
}

/// The folder of one checkout, held for one run: another run in the same checkout waits for it.
pub(super) struct Store {
    dir: PathBuf,
    held: PathBuf,
    _folder: File,
    _lock: File,
}

impl Store {
    /// Open the folder of the checkout at `root`, made when missing, once no other run uses it,
    /// and remove the `.part` files a cut stream left in it. Why not, when it is no folder
    /// take-back keeps executables in.
    pub fn open(root: &Path) -> Result<Self, String> {
        let dir = root.join(FOLDER);
        let folder = own_folder(&dir)?;
        let held = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()));
        let lock = in_folder()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(held.join(LOCK))
            .map_err(|error| format!("{} could not be opened ({error})", dir.display()))?;
        // A file system that cannot lock files: the run goes on without.
        if let Err(std::fs::TryLockError::WouldBlock) = lock.try_lock() {
            super::super::write_stderr_line(
                "contextstream: waiting for another `run --tests-here` in this checkout to end",
            );
            let _ = lock.lock();
        }
        for entry in std::fs::read_dir(&held).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().ends_with(PART) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        // Where nothing ignores `target`, git would list the executables, and a snapshot of the
        // checkout would carry them. One that could not be written is written next time.
        if read_in(&held, IGNORE).as_deref() != Some(IGNORED.as_bytes()) {
            let _ = replace(&held, IGNORE, IGNORED.as_bytes());
        }
        Ok(Self {
            dir,
            held,
            _folder: folder,
            _lock: lock,
        })
    }

    /// The folder's path: where its executables are run from.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The folder as it is held open, for reading and writing its files: a path that leads to
    /// the folder that was opened whatever becomes of [`Store::dir`], and only while this store
    /// lives.
    pub fn held(&self) -> &Path {
        &self.held
    }

    /// The executables here, newest first and at most [`HAVE_MAX`], each with its sha256. A
    /// sha256 kept for a file whose size and modification time are unchanged is not read again:
    /// a file of a gigabyte is read once.
    pub fn have(&self) -> BTreeMap<String, String> {
        let kept = read_kept(&self.held);
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&self.held)
            .into_iter()
            .flatten()
            .flatten()
        {
            let Some(name) = entry
                .file_name()
                .to_str()
                .filter(|name| plain_name(name))
                .map(str::to_string)
            else {
                continue;
            };
            // Of the entry itself: a link is not one of the files.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let (size, mtime) = stamp(&meta);
            let sha256 = match kept.get(&name) {
                Some((was, then, sha256))
                    if (*was, *then) == (size, mtime) && is_sha256(sha256) =>
                {
                    sha256.clone()
                }
                _ => match hash_file(&entry.path()) {
                    Ok(sha256) => sha256,
                    Err(_) => continue,
                },
            };
            found.push((name, (size, mtime, sha256)));
        }
        found.sort_by(|(one, (_, first, _)), (other, (_, second, _))| {
            second.cmp(first).then_with(|| one.cmp(other))
        });
        found.truncate(HAVE_MAX);
        let kept: Kept = found.into_iter().collect();
        write_kept(&self.held, &kept);
        kept.into_iter()
            .map(|(name, (_, _, sha256))| (name, sha256))
            .collect()
    }

    /// The path the service built this checkout's tests at the last time, when it is known from
    /// the last days. It stays the same from one build to the next; one that is older is asked
    /// for again, by a build.
    pub fn built_at(&self) -> Option<PathBuf> {
        let kept = std::fs::symlink_metadata(self.held.join(BUILT_AT)).ok()?;
        let age = kept.modified().ok()?.elapsed().unwrap_or_default();
        if age > EVIDENCE_MAX_AGE {
            return None;
        }
        let path = PathBuf::from(OsString::from_vec(read_in(&self.held, BUILT_AT)?));
        path.is_absolute().then_some(path)
    }

    /// The file [`Store::built_at`] is read from: removed, the next build tells the path again.
    pub fn built_at_file(&self) -> PathBuf {
        self.dir.join(BUILT_AT)
    }

    /// Keep the path the service built the tests at, for [`Store::built_at`].
    pub fn keep_built_at(&self, at: &Path) {
        let _ = replace(&self.held, BUILT_AT, at.as_os_str().as_bytes());
    }

    /// Keep the files a call `named`, and besides them the ones the calls before it named, so that
    /// the tests of several packages can take turns: as many as fit in [`KEPT_MAX`], the last named
    /// first, and none that no call named for a week. A file's time says when a call last named it.
    pub fn keep(&self, named: &BTreeSet<&str>) {
        self.keep_within(named, KEPT_MAX);
    }

    fn keep_within(&self, named: &BTreeSet<&str>, most: u64) {
        let now = SystemTime::now();
        let mut kept = read_kept(&self.held);
        let mut bytes = 0;
        let mut others = Vec::new();
        for entry in std::fs::read_dir(&self.held)
            .into_iter()
            .flatten()
            .flatten()
        {
            let Some(name) = entry
                .file_name()
                .to_str()
                .filter(|name| plain_name(name))
                .map(str::to_string)
            else {
                continue;
            };
            let Some(meta) = entry.metadata().ok().filter(|meta| meta.is_file()) else {
                continue;
            };
            if named.contains(name.as_str()) {
                bytes += meta.len();
                named_now(&entry.path(), &meta, now, kept.get_mut(&name));
            } else {
                let named_at = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                others.push((named_at, name, meta.len()));
            }
        }
        others.sort_by(|(one, first, _), (other, second, _)| {
            other.cmp(one).then_with(|| first.cmp(second))
        });
        let mut besides = 0;
        for (named_at, name, size) in others {
            // A time to come is a clock that was set back: as good as now.
            let age = now.duration_since(named_at).unwrap_or_default();
            if besides < HAVE_MAX && age <= EVIDENCE_MAX_AGE && bytes + size <= most {
                besides += 1;
                bytes += size;
            } else {
                let _ = std::fs::remove_file(self.held.join(&name));
            }
        }
        kept.retain(|name, _| is_here(&self.held, name));
        write_kept(&self.held, &kept);
    }
}

/// Set the time of the file at `path`, whose `meta` was just read, to `now`, and with it the one its
/// sha256 is `kept` by: the file is the same, and is not read again for it.
fn named_now(
    path: &Path,
    meta: &std::fs::Metadata,
    now: SystemTime,
    kept: Option<&mut (u64, i64, String)>,
) {
    let was = stamp(meta);
    let Ok(file) = in_folder().read(true).open(path) else {
        return;
    };
    if file.set_modified(now).is_err() {
        return;
    }
    if let (Some(kept), Ok(meta)) = (kept, file.metadata()) {
        if (kept.0, kept.1) == was {
            (kept.0, kept.1) = stamp(&meta);
        }
    }
}

/// Open the folder `dir`, made when missing for its user alone, when it is one take-back keeps
/// executables in: a folder itself, this user's own, and written to by nobody else. The checks
/// are made of the folder as it was opened, so they are of the folder that is used.
fn own_folder(dir: &Path) -> Result<File, String> {
    let made = |error: std::io::Error| format!("{} could not be made ({error})", dir.display());
    // `target` is cargo's, made as cargo makes it; a link there is followed.
    if let Some(target) = dir.parent() {
        std::fs::create_dir_all(target).map_err(made)?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(made(error)),
    }
    let opened = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir);
    let folder = match opened {
        Ok(folder) => folder,
        Err(_) if std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_symlink()) => {
            return Err(format!(
                "{} is a link, and take-back keeps its files only in a folder of its own; \
                 remove the link",
                dir.display()
            ));
        }
        Err(error) => return Err(format!("{} could not be opened ({error})", dir.display())),
    };
    let meta = folder
        .metadata()
        .map_err(|error| format!("{} could not be read ({error})", dir.display()))?;
    // SAFETY: geteuid takes nothing and only reads this process's own user id.
    let user = unsafe { libc::geteuid() };
    if meta.uid() != user {
        return Err(format!(
            "{} is another user's (uid {}), and take-back keeps its files only in a folder of \
             this user's own",
            dir.display(),
            meta.uid()
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o022 != 0 {
        // Taking their write bit away would leave what others put there while they had it.
        return Err(format!(
            "{} can be written by other users (mode {mode:o}), and take-back keeps its files \
             only where this user alone can write; remove it (rm -r {}) and the next run makes \
             it again for this user alone",
            dir.display(),
            super::bound::quoted(dir)
        ));
    }
    Ok(folder)
}

/// How a file of the folder is opened: itself, never what a link with its name leads to.
fn in_folder() -> OpenOptions {
    let mut options = File::options();
    options.custom_flags(libc::O_NOFOLLOW);
    options
}

/// Begin the file at `path` anew, for its user alone: whatever had its name, a link too, is
/// removed first and not written through.
fn begin_new(path: &Path) -> std::io::Result<File> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    in_folder()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Put `bytes` in the folder `dir` as its file `name`, in place of whatever has that name.
fn replace(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let part = dir.join(format!("{name}{PART}"));
    let done = begin_new(&part)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| std::fs::rename(&part, dir.join(name)));
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// What the file `name` of the folder `dir` holds; none when it is missing or not a file.
fn read_in(dir: &Path, name: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    in_folder()
        .read(true)
        .open(dir.join(name))
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .ok()?;
    Some(bytes)
}

/// Whether `name` is a file of the folder `dir`: a file itself, not a link to one.
pub(super) fn is_here(dir: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_file())
}

/// Keep the sha256 of a file just put in place, by its size and modification time.
pub(super) fn remember(dir: &Path, name: &str, sha256: &str) {
    let Some(meta) = std::fs::symlink_metadata(dir.join(name))
        .ok()
        .filter(|meta| meta.is_file())
    else {
        return;
    };
    let (size, mtime) = stamp(&meta);
    let mut kept = read_kept(dir);
    kept.insert(name.to_string(), (size, mtime, sha256.to_string()));
    write_kept(dir, &kept);
}

/// Remove the file `name` of the folder `dir`, and the sha256 kept for it: it is not a file a
/// run may use.
pub(super) fn forget(dir: &Path, name: &str) {
    let _ = std::fs::remove_file(dir.join(name));
    let mut kept = read_kept(dir);
    if kept.remove(name).is_some() {
        write_kept(dir, &kept);
    }
}

/// Whether `name` is a file name an executable may have here: letters, digits and `._+-`, not
/// first a dot or a dash, at most 255 bytes, and not a file on its way in.
pub(super) fn plain_name(name: &str) -> bool {
    name.len() <= 255
        && name
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric() || first == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
        && !name.ends_with(PART)
}

/// Whether `text` is a sha256 in the form the service compares: 64 hex digits, lower case.
pub(super) fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A file's size and its modification time in nanoseconds.
fn stamp(meta: &std::fs::Metadata) -> (u64, i64) {
    let mtime = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    (meta.len(), mtime)
}

/// The kept sha256s; none when the file is missing or not one.
fn read_kept(dir: &Path) -> Kept {
    read_in(dir, HASHES)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Replace the kept sha256s. One that could not be written is read again next time.
fn write_kept(dir: &Path, kept: &Kept) {
    if let Ok(bytes) = serde_json::to_vec(kept) {
        let _ = replace(dir, HASHES, &bytes);
    }
}

fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = in_folder().read(true).open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; CHUNK];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(hex::encode(hasher.finalize())),
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Told how many bytes of a file's stream have left its queue so far, each time more have.
pub(super) type Told = Arc<dyn Fn(u64) + Send + Sync>;

/// How much of a file's stream has left its queue: its decoder has the bytes, or nothing takes
/// them any more and they were let go. What still waits is not counted, whether here or behind
/// a decoder that is behind: this is what the service is told the client has taken, and a
/// decoder or a disk that is behind must hold the service back.
struct Left {
    bytes: AtomicU64,
    tell: Told,
}

impl Left {
    /// `bytes` more of the stream have left the queue.
    fn more(&self, bytes: usize) {
        let more = bytes as u64;
        let so_far = self.bytes.fetch_add(more, Ordering::SeqCst) + more;
        (self.tell)(so_far);
    }
}

/// A file on its way in. Its zstd stream is decoded in a process of its own ([`Decoder`]); a
/// thread here writes what that decodes to into `<name>.part` and hashes it, so the file is never
/// held in memory. The pieces of the stream wait for the decoder in a short queue, and the stream
/// waits for them when it is full.
pub(super) struct Incoming {
    name: String,
    part: PathBuf,
    bytes: u64,
    sha256: String,
    pieces: Option<SyncSender<Vec<u8>>>,
    writer: Option<JoinHandle<Result<Written, Failure>>>,
    left: Arc<Left>,
}

/// What a writer made of its stream.
struct Written {
    bytes: u64,
    sha256: String,
    /// The file itself, still open: it is made executable by this handle once it verifies.
    file: File,
}

impl Incoming {
    /// Begin `<name>.part` in `dir`, for a file of `bytes` bytes with this `sha256`. `told`
    /// hears how much of its stream has left the queue, as it does ([`Left`]).
    pub fn begin(
        dir: &Path,
        name: &str,
        bytes: u64,
        sha256: &str,
        told: Told,
    ) -> Result<Self, Failure> {
        let part = dir.join(format!("{name}{PART}"));
        let file = begin_new(&part).map_err(|error| {
            Failure::Disk(format!(
                "{name} could not be written to the take-back folder ({error})"
            ))
        })?;
        let (pieces, waiting) = sync_channel(WAITING);
        let named = name.to_string();
        let left = Arc::new(Left {
            bytes: AtomicU64::new(0),
            tell: told,
        });
        let taken = left.clone();
        let writer = std::thread::Builder::new()
            .name("contextstream-take-back".to_string())
            .spawn(move || write_decoded(&named, file, waiting, bytes, taken));
        let writer = match writer {
            Ok(writer) => writer,
            Err(error) => {
                let _ = std::fs::remove_file(&part);
                return Err(Failure::Disk(format!(
                    "{name} could not be written: no thread to write it ({error})"
                )));
            }
        };
        Ok(Self {
            name: name.to_string(),
            part,
            bytes,
            sha256: sha256.to_string(),
            pieces: Some(pieces),
            writer: Some(writer),
            left,
        })
    }

    /// One piece of the zstd stream. It waits while the decoder is behind; once the decoder has
    /// ended the rest is let go, and [`Incoming::finish`] says why. A piece nothing takes off
    /// the queue any more is let go here, and counted as one that left it.
    pub fn push(&mut self, piece: Vec<u8>) {
        let bytes = piece.len();
        let queued = self
            .pieces
            .as_ref()
            .is_some_and(|pieces| pieces.send(piece).is_ok());
        if !queued {
            self.pieces = None;
            self.left.more(bytes);
        }
    }

    /// The stream is over: the file is put in place, `<name>` with mode 0755, when it is the one
    /// the service named; else it is removed.
    pub fn finish(mut self) -> Result<PathBuf, Failure> {
        let done = self
            .close()
            .and_then(|written| self.check(written))
            .and_then(|file| self.put_in_place(&file));
        if done.is_err() {
            let _ = std::fs::remove_file(&self.part);
        }
        done
    }

    /// End the stream and wait for the writer.
    fn close(&mut self) -> Result<Written, Failure> {
        self.pieces = None;
        match self.writer.take().map(JoinHandle::join) {
            Some(Ok(written)) => written,
            _ => Err(Failure::Stream(format!(
                "the writer of {} stopped on what came",
                self.name
            ))),
        }
    }

    /// The file a writer made, when it is the one the service named.
    fn check(&self, written: Written) -> Result<File, Failure> {
        if written.bytes == self.bytes && written.sha256 == self.sha256 {
            return Ok(written.file);
        }
        Err(Failure::Stream(format!(
            "{} came as {} bytes with sha256 {}, not the {} bytes with sha256 {} the service named",
            self.name, written.bytes, written.sha256, self.bytes, self.sha256
        )))
    }

    /// Make the verified `file` executable, by its own handle, and give it its name: whatever
    /// had the name is replaced, a link too, and not written through.
    fn put_in_place(&self, file: &File) -> Result<PathBuf, Failure> {
        let path = self.part.with_file_name(&self.name);
        file.set_permissions(Permissions::from_mode(0o755))
            .and_then(|()| std::fs::rename(&self.part, &path))
            .map_err(|error| {
                Failure::Disk(format!("{} could not be put in place ({error})", self.name))
            })?;
        Ok(path)
    }
}

impl Drop for Incoming {
    /// Let go of before its end (the stream ended, or what came is not used): nothing of it is left.
    fn drop(&mut self) {
        if self.writer.is_some() {
            let _ = self.close();
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// The writer's side: have the stream that comes in `waiting` decoded, and write what it decodes
/// to into `file`, hashing what is written. It stops once that is more than the `most` bytes the
/// service named, and the decoder with it.
fn write_decoded(
    name: &str,
    file: File,
    waiting: Receiver<Vec<u8>>,
    most: u64,
    left: Arc<Left>,
) -> Result<Written, Failure> {
    let Decoder {
        packed,
        file: mut decoded,
        ending,
    } = match Decoder::start() {
        Ok(decoder) => decoder,
        Err(error) => {
            // No decoder takes the stream: it is let go as it comes, to its end.
            for piece in waiting {
                left.more(piece.len());
            }
            return Err(Failure::Disk(format!(
                "{name} could not be decoded: its decoder could not be started ({error})"
            )));
        }
    };
    // The stream goes in on a thread of its own, so that it is not waited for here while what
    // it decodes to waits to be read.
    let feeder = std::thread::Builder::new()
        .name("contextstream-take-back-stream".to_string())
        .spawn(move || feed(waiting, packed, &left));
    if let Err(error) = feeder {
        drop(decoded);
        let _ = ending.wait(true);
        return Err(Failure::Disk(format!(
            "{name} could not be decoded: no thread to pass its stream on ({error})"
        )));
    }
    let mut out = Hashing {
        file: BufWriter::with_capacity(CHUNK, file),
        hasher: Sha256::new(),
        bytes: 0,
        most,
    };
    let mut buffer = vec![0; CHUNK];
    let copied = loop {
        match decoded.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(read) => {
                if let Err(failure) = out.write(name, &buffer[..read]) {
                    break Err(failure);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                break Err(Failure::Stream(format!(
                    "what the zstd stream of {name} decodes to could not be read ({error})"
                )));
            }
        }
    };
    // The decoder's end is waited for whatever became of its file; one still at work on a file
    // that is not used is stopped.
    drop(decoded);
    let ended = ending.wait(copied.is_err());
    copied?;
    ended.map_err(|why| {
        Failure::Stream(format!("the zstd stream of {name} was not decoded: {why}"))
    })?;
    out.finish(name)
}

/// The stream's side of a decoder: each piece is passed on as it comes, and the stream's end
/// is the decoder's. A piece has left the queue (`left`) once the decoder took all of it: while
/// the decoder is behind, or the disk its file is written to, the piece waits here, the queue
/// behind it fills, and nothing more is counted. A decoder that takes no more has ended, which
/// its writer says: the rest of the stream is let go as it comes, and counted as it is, since
/// nothing will ever take it and the service is not to wait for it.
fn feed(waiting: Receiver<Vec<u8>>, mut packed: Box<dyn Write + Send>, left: &Left) {
    let mut decoding = true;
    for piece in waiting {
        if decoding && packed.write_all(&piece).is_err() {
            decoding = false;
        }
        left.more(piece.len());
    }
    if decoding {
        let _ = packed.flush();
    }
}

/// The file being written, and the sha256 and size of what was written to it.
struct Hashing {
    file: BufWriter<File>,
    hasher: Sha256,
    bytes: u64,
    /// The size the service named: nothing beyond it is written.
    most: u64,
}

impl Hashing {
    fn write(&mut self, name: &str, data: &[u8]) -> Result<(), Failure> {
        if self.bytes.saturating_add(data.len() as u64) > self.most {
            return Err(Failure::Stream(format!(
                "{name} came as more than the {} bytes the service named",
                self.most
            )));
        }
        self.file
            .write_all(data)
            .map_err(|error| Failure::Disk(format!("{name} could not be written ({error})")))?;
        self.hasher.update(data);
        self.bytes += data.len() as u64;
        Ok(())
    }

    fn finish(self, name: &str) -> Result<Written, Failure> {
        let file = self.file.into_inner().map_err(|error| {
            Failure::Disk(format!("{name} could not be written ({})", error.error()))
        })?;
        Ok(Written {
            bytes: self.bytes,
            sha256: hex::encode(self.hasher.finalize()),
            file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn packed(bytes: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
    }

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    /// A file of a mebibyte and more, which no one piece holds.
    fn big_file() -> Vec<u8> {
        (0..300_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect()
    }

    /// Nobody is told how much of a stream has left its queue.
    fn nobody() -> Told {
        Arc::new(|_: u64| {})
    }

    /// Whoever is told, and each count it was told, in order.
    fn listener() -> (Told, Arc<std::sync::Mutex<Vec<u64>>>) {
        let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
        let told = heard.clone();
        (
            Arc::new(move |so_far: u64| told.lock().unwrap().push(so_far)),
            heard,
        )
    }

    /// The count of a file's stream grows by each piece once the decoder took it, and at the
    /// stream's end it is all of the stream: every piece once, whatever became of the file.
    #[test]
    fn each_piece_of_a_stream_is_counted_once_as_its_decoder_takes_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = big_file();
        let stream = packed(&file);
        let size = file.len() as u64;
        let (told, heard) = listener();
        let mut incoming = Incoming::begin(dir.path(), "api-1", size, &sha(&file), told).unwrap();
        let mut so_far = 0;
        let mut expected = Vec::new();
        for piece in stream.chunks(7_001) {
            so_far += piece.len() as u64;
            expected.push(so_far);
            incoming.push(piece.to_vec());
        }
        incoming.finish().unwrap();
        assert_eq!(*heard.lock().unwrap(), expected);
        assert_eq!(so_far, stream.len() as u64);

        // A stream that is no zstd: its decoder ends on the first piece, and the rest is let
        // go. All of it is counted all the same, each piece once, so that the service is not
        // left waiting for a word on bytes nothing will ever take.
        let (told, heard) = listener();
        let mut incoming = Incoming::begin(dir.path(), "api-2", size, &sha(&file), told).unwrap();
        let junk = vec![7_u8; 100_000];
        for piece in junk.chunks(10_000) {
            incoming.push(piece.to_vec());
        }
        assert!(matches!(incoming.finish(), Err(Failure::Stream(_))));
        // What the queue still held at the end is let go on its own thread, a moment later.
        let waited = std::time::Instant::now();
        while heard.lock().unwrap().len() < 10 && waited.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let expected: Vec<u64> = (1..=10).map(|piece| piece * 10_000).collect();
        assert_eq!(*heard.lock().unwrap(), expected);
    }

    /// A piece that waits behind a decoder that is behind is not counted: the count is of what
    /// the decoder has, not of what came. Here the decoder is a pipe nobody reads, which holds
    /// less than one piece.
    #[test]
    fn a_piece_its_decoder_has_not_taken_is_not_counted() {
        let (mut behind, decoder) = std::io::pipe().unwrap();
        let (told, heard) = listener();
        let left = Left {
            bytes: AtomicU64::new(0),
            tell: told,
        };
        let (pieces, waiting) = sync_channel::<Vec<u8>>(WAITING);
        let piece = vec![0_u8; 1 << 20];
        std::thread::scope(|scope| {
            scope.spawn(|| feed(waiting, Box::new(decoder), &left));
            for _ in 0..3 {
                pieces.send(piece.clone()).unwrap();
            }
            // The decoder has part of the first piece, and takes no more until it is read.
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(*heard.lock().unwrap(), [0_u64; 0]);
            // It reads one piece: that one is counted, and no other.
            let mut read = vec![0_u8; 1 << 20];
            behind.read_exact(&mut read).unwrap();
            let waited = std::time::Instant::now();
            while heard.lock().unwrap().is_empty() && waited.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(*heard.lock().unwrap(), [1_u64 << 20]);
            // It reads the rest, and the stream ends: all three are counted.
            drop(pieces);
            let mut rest = Vec::new();
            behind.read_to_end(&mut rest).unwrap();
            assert_eq!(rest.len(), 2 << 20);
        });
        assert_eq!(*heard.lock().unwrap(), [1_u64 << 20, 2 << 20, 3 << 20]);
    }

    #[test]
    fn a_file_that_verifies_is_put_in_place_executable_and_one_that_does_not_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let file = big_file();
        let stream = packed(&file);
        let size = file.len() as u64;
        let mut incoming =
            Incoming::begin(dir.path(), "api-1", size, &sha(&file), nobody()).unwrap();
        for piece in stream.chunks(7_001) {
            incoming.push(piece.to_vec());
        }
        let path = incoming.finish().unwrap();
        assert_eq!(path, dir.path().join("api-1"));
        assert_eq!(std::fs::read(&path).unwrap(), file);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(!dir.path().join("api-1.part").exists());

        // Another sha256 than the service named: removed, and asking again may help.
        let mut incoming =
            Incoming::begin(dir.path(), "api-2", size, &sha(b"other"), nobody()).unwrap();
        for piece in stream.chunks(65_536) {
            incoming.push(piece.to_vec());
        }
        assert!(matches!(incoming.finish(), Err(Failure::Stream(_))));
        assert!(!dir.path().join("api-2").exists());
        assert!(!dir.path().join("api-2.part").exists());

        // A stream cut short, or no zstd at all.
        for broken in [
            stream[..stream.len() / 2].to_vec(),
            b"no zstd at all".to_vec(),
        ] {
            let mut incoming =
                Incoming::begin(dir.path(), "api-3", size, &sha(&file), nobody()).unwrap();
            incoming.push(broken);
            assert!(matches!(incoming.finish(), Err(Failure::Stream(_))));
            assert!(!dir.path().join("api-3").exists());
            assert!(!dir.path().join("api-3.part").exists());
        }

        // Let go of half-way, as when the stream ends: nothing is left of it.
        let mut incoming =
            Incoming::begin(dir.path(), "api-4", size, &sha(&file), nobody()).unwrap();
        incoming.push(stream[..100].to_vec());
        drop(incoming);
        assert!(!dir.path().join("api-4.part").exists());
        assert!(!dir.path().join("api-4").exists());
    }

    /// A stream that decodes to more than the service named (a few bytes of zstd can stand for
    /// gigabytes) stops being written once it passes that size: it does not fill the disk before
    /// its sha256 is found wrong at its end.
    #[test]
    fn a_stream_that_decodes_to_more_than_the_service_named_is_written_no_further() {
        let dir = tempfile::tempdir().unwrap();
        let named = 1000_usize;
        let file = vec![0_u8; 8 << 20];
        let stream = packed(&file);
        assert!(stream.len() < 64 << 10, "{} bytes", stream.len());
        let told = nobody();
        let mut incoming =
            Incoming::begin(dir.path(), "api", named as u64, &sha(&file[..named]), told).unwrap();
        incoming.push(stream);
        // The stream has not ended: only the size it passed can stop its writer.
        let writer = incoming.writer.as_ref().unwrap();
        let waited = std::time::Instant::now();
        while !writer.is_finished() && waited.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let on_disk = std::fs::metadata(dir.path().join("api.part")).map_or(0, |meta| meta.len());
        assert!(
            writer.is_finished(),
            "the writer goes on past the {named} bytes named ({on_disk} bytes on disk)"
        );
        assert!(on_disk <= named as u64, "{on_disk} bytes on disk");
        assert!(matches!(incoming.finish(), Err(Failure::Stream(_))));
        assert!(!dir.path().join("api.part").exists());
        assert!(!dir.path().join("api").exists());
    }

    #[test]
    fn a_stream_of_several_frames_and_a_frame_to_skip_is_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (b"first half ".repeat(1000), b"second half".repeat(1000));
        let mut stream = packed(&one);
        // A skippable frame: its magic number, its length (3) and three bytes.
        stream.extend_from_slice(&[0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3]);
        stream.extend(packed(&two));
        let whole = [one, two].concat();
        let size = whole.len() as u64;
        let mut incoming =
            Incoming::begin(dir.path(), "api", size, &sha(&whole), nobody()).unwrap();
        for piece in stream.chunks(3) {
            incoming.push(piece.to_vec());
        }
        assert_eq!(std::fs::read(incoming.finish().unwrap()).unwrap(), whole);
    }

    /// The path of the last build is taken for as long as the times of a check are, then a build is asked for it
    /// again. A file that holds no absolute path tells none.
    #[test]
    fn the_path_of_the_last_build_is_taken_for_a_week_and_only_as_an_absolute_path() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        assert_eq!(store.built_at(), None);
        let at = Path::new("/srv/at/family/tree");
        store.keep_built_at(at);
        assert_eq!(store.built_at().as_deref(), Some(at));
        let minute = Duration::from_secs(60);
        for (age, taken) in [
            (EVIDENCE_MAX_AGE - minute, true),
            (EVIDENCE_MAX_AGE + minute, false),
        ] {
            File::open(store.built_at_file())
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
            assert_eq!(store.built_at().is_some(), taken, "{age:?}");
        }
        for damaged in ["", "srv/at/family/tree", "\n/srv/at/family/tree"] {
            std::fs::write(store.built_at_file(), damaged).unwrap();
            assert_eq!(store.built_at(), None, "{damaged:?}");
        }
    }

    #[test]
    fn opening_the_folder_makes_it_and_removes_what_a_cut_stream_left() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(FOLDER);
        std::fs::create_dir_all(&dir).unwrap();
        // As an earlier run made it: under a umask that leaves the group its write bit, a
        // folder made here would be one others can write to, which is not used.
        std::fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        std::fs::write(dir.join("api-1.part"), b"cut").unwrap();
        std::fs::write(dir.join("api-1"), b"kept").unwrap();
        let store = Store::open(root.path()).unwrap();
        assert_eq!(store.dir(), dir);
        assert!(!dir.join("api-1.part").exists());
        assert!(dir.join("api-1").exists());
        drop(store);
        let fresh = tempfile::tempdir().unwrap();
        assert!(Store::open(fresh.path()).unwrap().dir().is_dir());
    }

    /// The folder is its user's alone from the start: no other user can put a file in it.
    #[test]
    fn the_folder_is_made_for_its_user_alone() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let mode = std::fs::metadata(store.dir()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{:o}", mode & 0o777);
    }

    /// The files are reached through the folder as it was opened: what becomes of its path
    /// afterwards does not lead them elsewhere.
    #[test]
    fn the_folder_that_was_opened_is_the_one_used_whatever_becomes_of_its_path() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        std::fs::write(store.held().join("api-1"), b"one").unwrap();
        let moved = root.path().join("target/moved");
        std::fs::rename(store.dir(), &moved).unwrap();
        std::fs::create_dir(store.dir()).unwrap();
        std::fs::write(store.dir().join("api-9"), b"another folder's").unwrap();
        assert_eq!(
            store.have(),
            BTreeMap::from([("api-1".to_string(), sha(b"one"))])
        );
        store.keep_within(&BTreeSet::new(), 0);
        assert!(!moved.join("api-1").exists());
        assert!(store.dir().join("api-9").exists());
    }

    /// A `take-back` that is a link leads to a folder that is not take-back's: it is not used,
    /// and no file where it leads is removed.
    #[test]
    fn a_folder_that_is_a_link_is_refused_and_nothing_it_leads_to_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("notes"), b"not take-back's").unwrap();
        std::fs::write(other.path().join("draft.part"), b"nor this").unwrap();
        std::fs::create_dir_all(root.path().join("target")).unwrap();
        std::os::unix::fs::symlink(other.path(), root.path().join(FOLDER)).unwrap();
        let opened = Store::open(root.path());
        if let Ok(store) = &opened {
            // What a run does once the executables it named are here.
            store.keep_within(&BTreeSet::new(), 0);
        }
        for name in ["notes", "draft.part"] {
            assert!(
                other.path().join(name).exists(),
                "{name}, a file where the link leads, was removed"
            );
        }
        let why = opened.err().expect("a folder that is a link is not used");
        assert!(why.contains("is a link"), "{why}");
    }

    /// A folder another user can write to may hold a file that user put there after its sha256
    /// was checked: it is not used. Nor is a folder that is another user's.
    #[test]
    fn a_folder_others_can_write_or_another_users_is_refused() {
        let with_mode = |mode: u32| {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join(FOLDER);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(&dir, Permissions::from_mode(mode)).unwrap();
            (root, dir)
        };
        for mode in [0o770, 0o720, 0o707, 0o702, 0o777] {
            let (root, _) = with_mode(mode);
            let why = Store::open(root.path())
                .err()
                .unwrap_or_else(|| panic!("a folder of mode {mode:o} is used"));
            assert!(why.contains("can be written by"), "{mode:o}: {why}");
        }
        // Who may read it is no concern.
        for mode in [0o700, 0o750, 0o755] {
            let (root, _) = with_mode(mode);
            assert!(Store::open(root.path()).is_ok(), "{mode:o}");
        }
        // Another user's folder: only root can make one, so only root tries this.
        let (root, dir) = with_mode(0o700);
        if std::os::unix::fs::chown(&dir, Some(65_534), None).is_ok() {
            let why = Store::open(root.path())
                .err()
                .expect("another user's folder is not used");
            assert!(why.contains("another user"), "{why}");
        }
    }

    /// A folder others could write to may hold what they put there while they could: their own
    /// files, which they can still change, and a `.sums.json` that names one of them with the
    /// sha256 of the file the service built, so that the service answers that it is here
    /// already. Taking their write bit away leaves all of that; what is said is to remove the
    /// folder, which the next run makes again for this user alone.
    #[test]
    fn a_folder_others_could_write_to_is_to_be_removed_not_only_closed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(FOLDER);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o775)).unwrap();
        let why = Store::open(root.path())
            .err()
            .expect("a folder of mode 775");
        assert!(why.contains("can be written by"), "{why}");
        assert!(!why.contains("chmod"), "{why}");
        assert!(why.contains(&format!("rm -r {}", dir.display())), "{why}");
    }

    /// Another user's folder, tried by a user who is not root: the root folder is root's.
    #[test]
    fn a_folder_of_another_user_is_refused_whoever_runs_this() {
        // SAFETY: geteuid takes nothing and only reads this process's own user id.
        if unsafe { libc::geteuid() } == 0 {
            // Root owns the root folder; the test above tries another user's as root.
            eprintln!("skipped: run as root, which owns the root folder");
            return;
        }
        let why = own_folder(Path::new("/")).expect_err("the root folder is root's");
        assert!(why.contains("is another user's (uid 0)"), "{why}");
    }

    /// A `target` that is a link (to a larger disk, say) is followed, as cargo follows it: the
    /// folder is made where it leads.
    #[test]
    fn a_target_that_is_a_link_is_followed_to_a_folder_of_the_users_own() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("target")).unwrap();
        let store = Store::open(root.path()).unwrap();
        assert_eq!(store.dir(), root.path().join(FOLDER));
        assert!(elsewhere.path().join("take-back").is_dir());
        std::fs::write(store.dir().join("api-1"), b"one").unwrap();
        assert_eq!(
            store.have(),
            BTreeMap::from([("api-1".to_string(), sha(b"one"))])
        );
    }

    /// A link in the folder is never written through, and is not one of the files here.
    #[test]
    fn a_link_in_the_folder_is_never_written_through_or_taken_for_a_file() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mine = outside.path().join("mine");
        std::fs::write(&mine, b"mine").unwrap();
        let store = Store::open(root.path()).unwrap();
        let dir = store.dir().to_path_buf();
        // Where a file on its way in goes.
        std::os::unix::fs::symlink(&mine, dir.join("api-1.part")).unwrap();
        let file = big_file();
        let size = file.len() as u64;
        let mut incoming = Incoming::begin(&dir, "api-1", size, &sha(&file), nobody()).unwrap();
        incoming.push(packed(&file));
        let path = incoming.finish().unwrap();
        let untouched = || std::fs::read(&mine).unwrap() == b"mine";
        assert!(untouched(), "the file the link leads to was written");
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert!(std::fs::read(&path).unwrap() == file);
        // Under an executable's name.
        std::os::unix::fs::symlink(&mine, dir.join("api-2")).unwrap();
        assert!(!store.have().contains_key("api-2"));
        store.keep_within(&BTreeSet::from(["api-1"]), 0);
        assert!(untouched(), "the file the link leads to was removed");
        assert!(dir.join("api-1").exists());
    }

    /// Where nothing ignores `target` (and nothing was built here, so it holds no
    /// `CACHEDIR.TAG`), git lists what is in it: the folder ignores itself.
    #[test]
    fn git_lists_nothing_of_the_folder_where_target_is_not_ignored() {
        let root = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        git(&["init", "-q"]);
        let store = Store::open(root.path()).unwrap();
        std::fs::write(store.dir().join("api-1"), b"one").unwrap();
        store.have();
        assert_eq!(git(&["status", "--porcelain", "--untracked-files=all"]), "");
    }

    #[test]
    fn what_is_here_is_hashed_once_and_again_only_when_its_size_or_time_changed() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let dir = store.dir().to_path_buf();
        std::fs::write(dir.join("api-1"), b"one").unwrap();
        std::fs::write(dir.join(".hidden"), b"no executable").unwrap();
        std::fs::create_dir(dir.join("api-folder")).unwrap();
        let have = store.have();
        assert_eq!(have, BTreeMap::from([("api-1".to_string(), sha(b"one"))]));
        // The kept sha256 stands while the size and time are the ones it was kept with: the file
        // is not read again.
        let hashes = dir.join(HASHES);
        let kept = std::fs::read_to_string(&hashes).unwrap();
        assert!(kept.contains(&sha(b"one")), "{kept}");
        std::fs::write(&hashes, kept.replace(&sha(b"one"), &"0".repeat(64))).unwrap();
        assert_eq!(store.have()["api-1"], "0".repeat(64));
        // Its time changed: it is read again.
        let file = File::options().write(true).open(dir.join("api-1")).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        assert_eq!(store.have()["api-1"], sha(b"one"));
        // A kept value that is no sha256 the service would take is read again too.
        let kept = std::fs::read_to_string(&hashes).unwrap();
        std::fs::write(&hashes, kept.replace(&sha(b"one"), &"A".repeat(64))).unwrap();
        assert_eq!(store.have()["api-1"], sha(b"one"));
        // A file of hashes that is not one is none.
        std::fs::write(&hashes, b"{not json").unwrap();
        assert_eq!(store.have()["api-1"], sha(b"one"));
        // A file just put in place is kept with the sha256 it came with.
        std::fs::write(dir.join("api-2"), b"two").unwrap();
        remember(&dir, "api-2", &"2".repeat(64));
        assert_eq!(store.have()["api-2"], "2".repeat(64));
    }

    /// The files in the folder, its own dot-files aside.
    fn files(store: &Store) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(store.dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn at_most_the_newest_are_named_and_kept_besides_those_a_call_named() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let start = SystemTime::now() - Duration::from_secs(1000);
        for index in 0..HAVE_MAX + 6 {
            let path = store.dir().join(format!("api-{index:02}"));
            std::fs::write(&path, index.to_string()).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(start + Duration::from_secs(index as u64))
                .unwrap();
        }
        let have = store.have();
        assert_eq!(have.len(), HAVE_MAX);
        assert!(!have.contains_key("api-05") && have.contains_key("api-06"));
        // The two a call named, and the newest of the others besides.
        store.keep(&BTreeSet::from(["api-00", "api-01"]));
        let left = files(&store);
        assert_eq!(left.len(), HAVE_MAX + 2);
        assert!(!left.iter().any(|name| name == "api-05"), "{left:?}");
        for name in ["api-00", "api-01", "api-06", "api-69"] {
            assert!(left.iter().any(|kept| kept == name), "{name}: {left:?}");
        }
        // Those named are the newest now, whenever they came.
        let have = store.have();
        assert_eq!(have.len(), HAVE_MAX);
        assert!(have.contains_key("api-00") && have.contains_key("api-01"));
        assert!(!have.contains_key("api-06") && !have.contains_key("api-07"));
    }

    /// Two packages' tests take turns in one checkout: neither call removes what the other brought.
    /// What is here of others goes by when a call last named it, by the room, and after a week.
    #[test]
    fn a_call_keeps_what_the_calls_before_it_named_within_the_room_and_a_week() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let dir = store.dir().to_path_buf();
        let put = |name: &str, bytes: usize, age: Duration| {
            std::fs::write(dir.join(name), vec![b'x'; bytes]).unwrap();
            let file = File::options().write(true).open(dir.join(name)).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        };
        let minutes = |count: u64| Duration::from_secs(60 * count);
        put("api-1", 40, minutes(30));
        put("cli-1", 30, minutes(20));
        put("web-1", 20, minutes(10));
        put("old-1", 1, EVIDENCE_MAX_AGE + minutes(1));
        std::fs::write(dir.join("api-2.part"), b"on its way").unwrap();
        // There is room for all: only the one that no call named for a week goes.
        store.keep_within(&BTreeSet::from(["api-1"]), 1000);
        assert_eq!(files(&store), ["api-1", "api-2.part", "cli-1", "web-1"]);
        // Room for exactly these three.
        store.keep_within(&BTreeSet::from(["api-1"]), 90);
        assert_eq!(files(&store), ["api-1", "api-2.part", "cli-1", "web-1"]);
        // With less room the one named longest ago goes first: not the one that came first, which
        // the call before this one named.
        store.keep_within(&BTreeSet::from(["web-1"]), 89);
        assert_eq!(files(&store), ["api-1", "api-2.part", "web-1"]);
        // What a call named stays, however little room there is; the rest makes way.
        store.keep_within(&BTreeSet::from(["api-1"]), 39);
        assert_eq!(files(&store), ["api-1", "api-2.part"]);
        // One that does not fit does not take the room of a smaller one named before it.
        put("cli-1", 30, minutes(2));
        put("web-1", 20, minutes(3));
        store.keep_within(&BTreeSet::from(["api-1"]), 65);
        assert_eq!(files(&store), ["api-1", "api-2.part", "web-1"]);
        // A clock that was set back since: still here.
        let file = File::options().write(true).open(dir.join("web-1")).unwrap();
        file.set_modified(SystemTime::now() + minutes(60)).unwrap();
        store.keep(&BTreeSet::from(["api-1"]));
        assert_eq!(files(&store), ["api-1", "api-2.part", "web-1"]);
    }

    /// A file a call names again gets a new time, and with it the sha256 kept for it: a gigabyte is
    /// not read again for having been used. One changed behind the client's back is read.
    #[test]
    fn a_file_named_again_is_not_read_again() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let dir = store.dir().to_path_buf();
        let past = SystemTime::now() - Duration::from_secs(1000);
        for name in ["api-1", "api-2"] {
            std::fs::write(dir.join(name), name).unwrap();
            let file = File::options().write(true).open(dir.join(name)).unwrap();
            file.set_modified(past).unwrap();
            remember(&dir, name, &"1".repeat(64));
        }
        std::fs::write(dir.join("api-2"), b"another").unwrap();
        store.keep(&BTreeSet::from(["api-1", "api-2"]));
        let touched = std::fs::metadata(dir.join("api-1")).unwrap();
        assert!(touched.modified().unwrap() > past + Duration::from_secs(900));
        assert_eq!(
            store.have(),
            BTreeMap::from([
                ("api-1".to_string(), "1".repeat(64)),
                ("api-2".to_string(), sha(b"another")),
            ])
        );
    }

    #[test]
    fn only_plain_file_names_are_taken() {
        for name in ["api-0123456789abcdef", "my_crate-1", "a.b", "c++-1", "_x"] {
            assert!(plain_name(name), "{name}");
        }
        assert!(plain_name(&"a".repeat(255)));
        let long = "a".repeat(256);
        for name in ["", ".hidden", "a/b", "..", "a b", "x.part", "a\0b", &long] {
            assert!(!plain_name(name), "{name:?}");
        }
    }
}

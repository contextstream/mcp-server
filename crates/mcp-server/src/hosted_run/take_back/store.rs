//! Where the executables a call takes back are kept, `<checkout>/target/take-back/`, and how one
//! comes in.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};

/// The folder, under the checkout's root.
pub(super) const FOLDER: &str = "target/take-back";
/// The sha256 of each file in the folder, kept by its size and modification time: `{name: [size,
/// mtime_ns, sha256]}`, the file and form the service's own command-line client keeps too.
const HASHES: &str = ".sums.json";
/// The most files the hello names as here already.
pub(super) const HAVE_MAX: usize = 64;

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
    _lock: File,
}

impl Store {
    /// Open the folder of the checkout at `root`, made when missing, once no other run uses it,
    /// and remove the `.part` files a cut stream left in it.
    pub fn open(root: &Path) -> Result<Self, String> {
        let _ = root;
        Err("not open yet".to_string())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The executables here, newest first and at most [`HAVE_MAX`], each with its sha256.
    pub fn have(&self) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// Keep only the files a call named: one checkout keeps its newest set.
    pub fn keep_only(&self, names: &BTreeSet<&str>) {
        let _ = names;
    }
}

/// Keep the sha256 of a file just put in place, by its size and modification time.
pub(super) fn remember(dir: &Path, name: &str, sha256: &str) {
    let _ = (dir, name, sha256);
}

/// Whether `name` is a file name an executable may have here.
pub(super) fn plain_name(name: &str) -> bool {
    let _ = name;
    false
}

/// A file on its way in.
pub(super) struct Incoming {
    name: String,
}

impl Incoming {
    /// Begin `<name>.part` in `dir`, for a file of `bytes` bytes with this `sha256`.
    pub fn begin(dir: &Path, name: &str, bytes: u64, sha256: &str) -> Result<Self, Failure> {
        let _ = (dir, bytes, sha256);
        Err(Failure::Disk(format!("{name} is not received yet")))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// One piece of the zstd stream.
    pub fn push(&mut self, piece: Vec<u8>) {
        let _ = piece;
    }

    /// The stream is over: the file is put in place when it is the one the service named.
    pub fn finish(self) -> Result<PathBuf, Failure> {
        Err(Failure::Disk(format!("{} is not received yet", self.name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    fn packed(bytes: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
    }

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    /// A file of a mebibyte and more, which no one piece holds.
    fn big_file() -> Vec<u8> {
        (0..300_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect()
    }

    #[test]
    fn a_file_that_verifies_is_put_in_place_executable_and_one_that_does_not_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let file = big_file();
        let stream = packed(&file);
        let size = file.len() as u64;
        let mut incoming = Incoming::begin(dir.path(), "api-1", size, &sha(&file)).unwrap();
        assert_eq!(incoming.name(), "api-1");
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
        let mut incoming = Incoming::begin(dir.path(), "api-2", size, &sha(b"other")).unwrap();
        for piece in stream.chunks(65_536) {
            incoming.push(piece.to_vec());
        }
        assert!(matches!(incoming.finish(), Err(Failure::Stream(_))));
        assert!(!dir.path().join("api-2").exists());
        assert!(!dir.path().join("api-2.part").exists());

        // A stream cut short, or no zstd at all.
        for broken in [stream[..stream.len() / 2].to_vec(), b"no zstd at all".to_vec()] {
            let mut incoming = Incoming::begin(dir.path(), "api-3", size, &sha(&file)).unwrap();
            incoming.push(broken);
            assert!(matches!(incoming.finish(), Err(Failure::Stream(_))));
            assert!(!dir.path().join("api-3").exists());
            assert!(!dir.path().join("api-3.part").exists());
        }

        // Let go of half-way, as when the stream ends: nothing is left of it.
        let mut incoming = Incoming::begin(dir.path(), "api-4", size, &sha(&file)).unwrap();
        incoming.push(stream[..100].to_vec());
        drop(incoming);
        assert!(!dir.path().join("api-4.part").exists());
        assert!(!dir.path().join("api-4").exists());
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
        let mut incoming =
            Incoming::begin(dir.path(), "api", whole.len() as u64, &sha(&whole)).unwrap();
        for piece in stream.chunks(3) {
            incoming.push(piece.to_vec());
        }
        assert_eq!(std::fs::read(incoming.finish().unwrap()).unwrap(), whole);
    }

    #[test]
    fn opening_the_folder_makes_it_and_removes_what_a_cut_stream_left() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(FOLDER);
        std::fs::create_dir_all(&dir).unwrap();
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

    #[test]
    fn at_most_the_newest_are_named_and_a_run_keeps_only_the_files_it_named() {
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
        store.keep_only(&BTreeSet::from(["api-69", "api-68"]));
        let mut left: Vec<String> = std::fs::read_dir(store.dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with('.'))
            .collect();
        left.sort();
        assert_eq!(left, ["api-68", "api-69"]);
        assert_eq!(store.have().len(), 2);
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

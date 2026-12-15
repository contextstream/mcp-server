//! What is kept on disk of a session grant ([`crate::grant_session`]), so
//! that a process which makes one call and ends (`contextstream-mcp run`)
//! finds what the one before it learned.
//!
//! Three things, each in a file of its own under
//! `~/.contextstream/session-grants/`, named by the SHA-256 of what it is for:
//! - a workspace's grant, until it ends;
//! - the note that the API has no grant for a workspace's caller, for ten
//!   minutes, so that no process asks again meanwhile;
//! - what the API made of a call (its `request`), for fifteen minutes.
//!
//! The folder is the user's alone (0700) and so is every file in it (0600). A
//! file is written beside its place and renamed into it, so a reader finds
//! the old one or the new one whole, however many processes write. A file
//! that is missing, too large, no JSON this client wrote, or in a folder
//! others can reach is a miss: the caller goes on as if nothing were kept.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::grant_session::Grant;

/// How long the note that there is no grant is kept.
pub const OFF_FOR_S: u64 = 600;
/// How long what the API made of a call is kept.
pub const REQUEST_FOR_S: u64 = 15 * 60;
/// The most a file here is read.
const FILE_MAX: u64 = 64 << 10;
/// A file nothing has written for this long is cleared when another is written.
const CLEAR_AFTER: Duration = Duration::from_secs(3600);

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// What is kept for a workspace's grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    /// A grant, which may have ended: the reader looks at its `exp`.
    Grant(Grant),
    /// The API has no grant for this caller, said less than ten minutes ago.
    Off,
}

#[derive(Serialize, Deserialize, Default)]
struct GrantFile {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    exp: Option<u64>,
    #[serde(default)]
    url: Option<String>,
    /// When the API said it has no grant, in Unix seconds.
    #[serde(default)]
    off_at: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct RequestFile {
    /// When the API made it, in Unix seconds.
    at: u64,
    request: Value,
}

/// The folder the files are kept in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    folder: PathBuf,
}

impl Store {
    /// The user's: `~/.contextstream/session-grants`. `None` where no home
    /// folder is known.
    pub fn user() -> Option<Self> {
        dirs::home_dir().map(|home| Self::at(home.join(".contextstream").join("session-grants")))
    }

    /// A store in `folder`.
    pub fn at(folder: PathBuf) -> Self {
        Self { folder }
    }

    fn path(&self, kind: &str, key: &str) -> PathBuf {
        let name = hex::encode(Sha256::digest(key.as_bytes()));
        self.folder.join(format!("{kind}-{name}.json"))
    }

    /// Whether the folder is there and the user's alone. One that is a
    /// link, or that its group or others can reach, is not read.
    fn private(&self) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(&self.folder) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0
        }
        #[cfg(not(unix))]
        {
            meta.is_dir()
        }
    }

    /// Make the folder, the user's alone, when it is not there; one that is
    /// there with wider permissions is narrowed. Whether it can be used.
    fn ready(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.folder);
            let Ok(meta) = std::fs::symlink_metadata(&self.folder) else {
                return false;
            };
            if !meta.is_dir() {
                return false;
            }
            if meta.permissions().mode() & 0o777 != 0o700 {
                let mine = std::fs::Permissions::from_mode(0o700);
                if std::fs::set_permissions(&self.folder, mine).is_err() {
                    return false;
                }
            }
            true
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(&self.folder).is_ok()
        }
    }

    fn read<T: DeserializeOwned>(&self, kind: &str, key: &str) -> Option<T> {
        if !self.private() {
            return None;
        }
        let path = self.path(kind, key);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > FILE_MAX {
            return None;
        }
        serde_json::from_slice(&std::fs::read(&path).ok()?).ok()
    }

    /// Write a file whole: beside its place (a new file is the user's alone,
    /// 0600) and renamed into it.
    fn write<T: Serialize>(&self, kind: &str, key: &str, value: &T) -> bool {
        if !self.ready() {
            return false;
        }
        self.clear_old();
        let Ok(mut file) = tempfile::NamedTempFile::new_in(&self.folder) else {
            return false;
        };
        serde_json::to_writer(file.as_file_mut(), value).is_ok()
            && file.persist(self.path(kind, key)).is_ok()
    }

    /// Clear what nothing has written for an hour: every file here is of use
    /// for a quarter of an hour at most.
    fn clear_old(&self) {
        let Ok(entries) = std::fs::read_dir(&self.folder) else {
            return;
        };
        for entry in entries.flatten().take(4096) {
            let old = entry
                .metadata()
                .ok()
                .filter(|meta| meta.is_file())
                .and_then(|meta| meta.modified().ok())
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age > CLEAR_AFTER);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// What is kept for the grant of `key`.
    pub fn grant(&self, key: &str) -> Option<Kept> {
        let file: GrantFile = self.read("grant", key)?;
        let now = unix_now();
        if file
            .off_at
            .is_some_and(|at| at <= now && now - at < OFF_FOR_S)
        {
            return Some(Kept::Off);
        }
        let grant = Grant {
            token: file.token?,
            exp: file.exp?,
            url: file.url?,
        };
        grant.usable().then_some(Kept::Grant(grant))
    }

    /// Keep `grant` for `key`.
    pub fn keep_grant(&self, key: &str, grant: &Grant) -> bool {
        let file = GrantFile {
            token: Some(grant.token.clone()),
            exp: Some(grant.exp),
            url: Some(grant.url.clone()),
            off_at: None,
        };
        self.write("grant", key, &file)
    }

    /// Note that the API has no grant for `key` now.
    pub fn keep_off(&self, key: &str) -> bool {
        let file = GrantFile {
            off_at: Some(unix_now()),
            ..Default::default()
        };
        self.write("grant", key, &file)
    }

    /// Drop the grant kept for `key` when it is `token`. One another process
    /// has put in its place meanwhile is left.
    pub fn forget_grant(&self, key: &str, token: &str) {
        if matches!(self.grant(key), Some(Kept::Grant(kept)) if kept.token == token) {
            let _ = std::fs::remove_file(self.path("grant", key));
        }
    }

    /// What the API made of the call `key` names, when that was less than a
    /// quarter of an hour ago.
    pub fn request(&self, key: &str) -> Option<Value> {
        let file: RequestFile = self.read("request", key)?;
        let now = unix_now();
        (file.at <= now && now - file.at < REQUEST_FOR_S && file.request.is_object())
            .then_some(file.request)
    }

    /// Keep what the API made of the call `key` names, as of now.
    pub fn keep_request(&self, key: &str, request: &Value) -> bool {
        let file = RequestFile {
            at: unix_now(),
            request: request.clone(),
        };
        self.write("request", key, &file)
    }

    /// The file a grant or a request is kept in, for a test that damages it.
    #[doc(hidden)]
    pub fn file_of(&self, kind: &str, key: &str) -> PathBuf {
        self.path(kind, key)
    }

    /// The folder.
    pub fn folder(&self) -> &Path {
        &self.folder
    }
}

#[cfg(test)]
#[path = "grant_store_tests.rs"]
mod tests;

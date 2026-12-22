//! Clearing the folders of sessions that are no longer used.
//!
//! Once nothing was written to a session's folder for 7 days, all it holds is
//! removed but the session's [`Numbers`], and those go 180 days later. That
//! does not depend on the journal's switch: the folders are still there once
//! it is off, and workspace hook rules keep files in them without it.
//!
//! The hook of a session start or a prompt has the folders looked at, at most
//! once a day, by a process it does not wait for ([`start_if_due`], [`run`]).
//! The folder of its own session stays as it is, however old, for a session
//! can be resumed. Nothing in a folder tells another session that is open and
//! idle from one that has ended, so a session can go on after its folder was
//! cleared. It goes on from its numbers then, and it can as well from what a
//! removal that was cut short leaves ([`Place`]).

use super::{
    folder_name, is_folder_name,
    show::{journal_folder, plain_metadata},
    state_dir,
    upload::{self, SEND_LOCK},
    JournalState, ENTRIES_FILE, OLDER_ENTRIES_FILE, OLDER_STOP_RESULTS_FILE, STATE_FILE,
    STOP_RESULTS_FILE,
};
use crate::helper_update::{read_stamp, stale, write_stamp};
use crate::hook_handlers::{
    common, durable_capture::write_state_atomically, hook_rules::RULES_FILE, read_stdin_json,
    spawn_detached_job,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, Metadata, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The hook's name for the process that looks at the folders.
pub(crate) const SWEEP_HOOK: &str = "journal-sweep";

/// How long a folder is kept as it is after the last write to it.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long a session's [`Numbers`] are kept once they are all that is left.
const KEEP_NUMBERS: Duration = Duration::from_secs(180 * 24 * 60 * 60);
/// How often the folders are looked at, for the whole machine.
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// When a look was last begun (seconds since the epoch), beside them.
const SWEPT_FILE: &str = "swept";

/// The field of the process's job with the name of the folder that stays. The
/// session's own id would make the process one of the session's hooks.
const OWN_JOURNAL: &str = "own_journal";

/// From the hook of a session start or a prompt that was given `input`, once
/// it has answered: start the process that looks at the folders, when it is
/// time to. The hook waits for nothing. It pays for reading one small file,
/// and once a day for starting a process. Never in a unit test.
pub(crate) fn start_if_due(input: &Value) {
    if !cfg!(test) && state_dir().is_some_and(|root| claim(&root, SystemTime::now())) {
        spawn_detached_job(SWEEP_HOOK, &job(input));
    }
}

/// Whether a look at the folders under `root` begins now: there are some, and
/// the last one began [`EVERY`] ago. The time is written first, so hooks that
/// come together do not all begin one, and none repeats at once what could not
/// start or was cut short.
fn claim(root: &Path, now: SystemTime) -> bool {
    let Some(swept) = journal_folder(root).map(|journal| journal.join(SWEPT_FILE)) else {
        return false;
    };
    let now = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    // A plain file only: a pipe would be waited on.
    let last = plain_metadata(&swept)
        .filter(Metadata::is_file)
        .and_then(|_| read_stamp(&swept));
    stale(last, now, EVERY) && write_stamp(&swept, now).is_ok()
}

fn job(input: &Value) -> Value {
    json!({
        "cwd": common::extract_cwd(input),
        OWN_JOURNAL: common::host_session_key(input).map(|key| folder_name(&key)),
    })
}

/// The process itself. A job that did not reach it whole names no folder that
/// stays, and nothing is removed then.
pub(crate) fn run() -> anyhow::Result<()> {
    let job = read_stdin_json()?;
    if let (Some(own), Some(root)) = (job.get(OWN_JOURNAL), state_dir()) {
        sweep(&root, own.as_str(), SystemTime::now());
    }
    Ok(())
}

fn sweep(root: &Path, own: Option<&str>, now: SystemTime) {
    let Some(entries) = journal_folder(root).and_then(|journal| fs::read_dir(journal).ok()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| is_folder_name(name) && own != Some(name))
        {
            // One that cannot be removed stays, and stops no other.
            remove(&entry.path(), now);
        }
    }
}

/// Remove what the session's folder `dir` holds when it is no longer used, and
/// the folder with it when no numbers stay there. `None` when more is left.
fn remove(dir: &Path, now: SystemTime) -> Option<()> {
    unused(dir, now)?;
    let locks = hold_locks(dir)?;
    // Once more, for what was written until the locks were held.
    let mut files = unused(dir, now)?;
    files.sort();
    files.sort_by_key(|file| Place::of(file));
    if keep_numbers(dir, now)? {
        // With the locks: a hook that waits for one of them then holds the
        // same one as the next hook.
        files.retain(|file| !matches!(Place::of(file), Place::State | Place::Lock));
        return files.iter().try_for_each(|file| fs::remove_file(file).ok());
    }
    files
        .iter()
        .try_for_each(|file| fs::remove_file(file).ok())?;
    // A removed file can keep its folder while it is open, so the locks are
    // let go of first. A folder a hook has just written to again is not empty,
    // and stays.
    drop(locks);
    fs::remove_dir(dir).ok()
}

/// What stays of a session's [`JournalState`]: how far it has counted, and
/// nothing of what it did. The server knows the session's turns and entries by
/// their numbers, so a session that goes on must use none of them again.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Numbers {
    version: u32,
    seq: u64,
    sent_seq: u64,
    turn: u32,
    epoch: u32,
    write_seq: u32,
}

impl Numbers {
    /// What a session in `state` goes on from once its entries are gone. None
    /// waits to be sent. The turn is counted on by one: the entry that ended
    /// the turn before has the present number already, and the call at a turn's
    /// end is to name every entry that was sent under its number.
    fn after(state: &JournalState) -> Self {
        Self {
            version: state.version,
            seq: state.seq,
            sent_seq: state.seq,
            turn: state.turn.saturating_add(1),
            epoch: state.epoch,
            write_seq: state.write_seq,
        }
    }
}

/// Have the session's state say no more than its [`Numbers`]. Where an earlier
/// look left them, neither they nor their time move on. Whether they stay: not
/// where the session counted nothing, nor once they are [`KEEP_NUMBERS`] old.
/// `None` when they cannot be written, and then nothing is to be removed.
fn keep_numbers(dir: &Path, now: SystemTime) -> Option<bool> {
    let Some(state) = upload::state(dir).filter(|state| state.seq > 0) else {
        return Some(false);
    };
    let file = dir.join(STATE_FILE);
    if upload::read_state::<Numbers>(dir).is_some() {
        return Some(!is_old(&plain_metadata(&file)?, KEEP_NUMBERS, now));
    }
    write_state_atomically(&file, &Numbers::after(&state)).ok()?;
    Some(true)
}

/// Whether what `meta` is of was last written at least `time` ago. A time that
/// is still to come is no old one.
fn is_old(meta: &Metadata, time: Duration, now: SystemTime) -> bool {
    meta.modified()
        .ok()
        .and_then(|written| now.duration_since(written).ok())
        .is_some_and(|age| age >= time)
}

/// What the session's folder `dir` holds, when nothing was written there for
/// [`KEEP`]. A file that is made or replaced sets the folder's time, and a
/// line that is added sets the file's alone, so all of them count. The
/// folder's is read first: that of a session at work is recent, and its folder
/// is then not opened.
fn unused(dir: &Path, now: SystemTime) -> Option<Vec<PathBuf>> {
    let folder = plain_metadata(dir).filter(Metadata::is_dir)?;
    if !is_old(&folder, KEEP, now) {
        return None;
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        // The client makes no link there. One is removed like a file, and
        // neither its time nor what it points to is looked at.
        if plain_metadata(&path).is_some_and(|meta| !is_old(&meta, KEEP, now)) {
            return None;
        }
        found.push(path);
    }
    Some(found)
}

/// Hold the session's locks. A hook takes the one beside the state to add an
/// entry. The sender holds its own until it has written into the state how far
/// it came. `None` when another process holds one of them. A lock that is not
/// there is not made: that would set the folder's time to now.
fn hold_locks(dir: &Path) -> Option<Vec<File>> {
    let mut held = Vec::new();
    for path in [
        dir.join(STATE_FILE).with_extension("lock"),
        dir.join(SEND_LOCK),
    ] {
        if plain_metadata(&path).is_some_and(|meta| meta.is_file()) {
            let lock = OpenOptions::new().write(true).open(path).ok()?;
            fs2::FileExt::try_lock_exclusive(&lock).ok()?;
            held.push(lock);
        }
    }
    Some(held)
}

/// The order in which the files of a session's folder are removed. The removal
/// can end after any of them, and the session can still go on:
/// - Its numbers are written before the first file goes ([`keep_numbers`]).
/// - Without a state it counts from one again. The rules say after which entry
///   sending starts, so under old rules the new entries would not be sent, and
///   old entries would be taken for them. So both go before the state.
/// - The locks go last: until then they keep a hook and the sender out.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Rules,
    Entries,
    StopResults,
    State,
    /// Of the state or the rules, never put in its place.
    Copy,
    Lock,
}

impl Place {
    fn of(file: &Path) -> Self {
        let name = file.file_name().and_then(|name| name.to_str());
        match name.unwrap_or_default() {
            RULES_FILE => Self::Rules,
            OLDER_ENTRIES_FILE | ENTRIES_FILE => Self::Entries,
            OLDER_STOP_RESULTS_FILE | STOP_RESULTS_FILE => Self::StopResults,
            STATE_FILE => Self::State,
            name if name.ends_with(".lock") => Self::Lock,
            _ => Self::Copy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{session_dir_in, JOURNAL_DIR};
    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    #[test]
    fn a_folder_is_cleared_after_seven_days_and_the_numbers_go_after_another_180() {
        let home = tempfile::tempdir().expect("temp folder");
        let root = home.path().join(".contextstream");
        // Without locks: a process that another test starts can hold a copy
        // of a lock's file until it runs its program.
        let written = |session: &str| {
            let dir = session_dir_in(&root, session);
            fs::create_dir_all(&dir).expect("a folder");
            fs::write(dir.join(STATE_FILE), r#"{"seq":1,"files":{}}"#).expect("a state");
            fs::write(dir.join(ENTRIES_FILE), "{}\n").expect("an entry");
            dir
        };
        let (ended, own) = (written("ended"), written("own"));
        let now = SystemTime::now();
        let look = |at| sweep(&root, Some(&folder_name("own")), at);

        look(now + KEEP - HOUR);
        assert!(ended.join(ENTRIES_FILE).exists(), "an hour early");
        look(now + KEEP + HOUR);
        assert!(!ended.join(ENTRIES_FILE).exists());
        // The numbers have the time they were written at, which is now.
        look(now + 179 * DAY);
        assert!(ended.join(STATE_FILE).exists());
        look(now + 181 * DAY);
        assert!(!ended.exists());
        assert!(own.join(ENTRIES_FILE).exists());
    }

    #[test]
    fn a_look_begins_once_a_day_and_only_where_there_are_folders() {
        let home = tempfile::tempdir().expect("temp folder");
        let root = home.path().join(".contextstream");
        let now = SystemTime::now();
        assert!(!claim(&root, now));
        assert!(!root.exists());

        fs::create_dir_all(root.join(JOURNAL_DIR)).expect("a journal");
        assert!(claim(&root, now));
        for later in [Duration::ZERO, HOUR, DAY - HOUR] {
            assert!(!claim(&root, now + later), "{later:?} after the last one");
        }
        assert!(claim(&root, now + DAY));
        assert!(!claim(&root, now + DAY));
    }

    /// A field the dispatcher takes for a session's id would make the process
    /// one of that session's hooks.
    #[test]
    fn the_job_names_the_sessions_folder_and_no_session() {
        let named = job(&json!({"session_id": "host-session", "cwd": "/work/app"}));
        assert_eq!(named["cwd"], "/work/app");
        assert_eq!(named[OWN_JOURNAL], folder_name("host-session"));
        assert_eq!(common::host_session_key(&named), None, "{named}");
        // A client that names no session: there is no folder to leave alone.
        assert!(job(&json!({}))[OWN_JOURNAL].is_null());
    }
}

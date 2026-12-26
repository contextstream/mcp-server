//! Optional delivery. Only these fields can leave the journal.
use super::{
    show::open_entries, JournalEntry, JournalState, Kind, ENTRIES_FILE, LOCK_WAIT,
    OLDER_ENTRIES_FILE, STATE_FILE,
};
use crate::hook_handlers::{
    common,
    durable_capture::with_locked_json_within,
    hook_rules::{self, Saving},
    read_stdin_json,
};
use mcp_client::hook_rules::{Client, HookRules, Lines, Part};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader},
    path::Path,
    time::Duration,
};

pub(crate) const SEND_HOOK: &str = "journal-send";
/// The file the session's one sender holds, in the session's folder.
pub(super) const SEND_LOCK: &str = "send.lock";
pub(crate) const BATCH: usize = 200;
/// How often what the server did not take is sent, at the pace it asked for.
const TRIES: u32 = 6;
/// Nobody waits for a sender.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize)]
pub(crate) struct UploadEntry {
    event_id: uuid::Uuid,
    seq: u64,
    turn: u32,
    epoch: u32,
    write_seq: u32,
    kind: &'static str,
    class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parts: Option<Vec<Part>>,
    ok: Option<bool>,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    command_sha256: Option<String>,
    at: String,
}

impl UploadEntry {
    /// `lines` reads what a command line ran, where the server takes that.
    fn new(key: &str, e: &JournalEntry, lines: &mut Option<Lines>) -> Option<Self> {
        // With its time: a journal that starts again counts from one again.
        let hash = Sha256::digest(format!("{key}:{}:{}", e.seq, e.at_ms));
        let event_id = uuid::Builder::from_custom_bytes(hash[..16].try_into().ok()?).into_uuid();
        let kind = match e.kind {
            Kind::Read => "read",
            Kind::Edit => "edit",
            Kind::Shell => "command",
            Kind::Other => "tool",
        };
        Some(Self {
            event_id,
            seq: e.seq,
            turn: e.turn,
            epoch: e.epoch,
            write_seq: e.write_seq,
            kind,
            class: e.class.clone(),
            parts: lines
                .as_mut()
                .zip(e.command.as_deref())
                .and_then(|(lines, line)| lines.parts(line, e.class.as_deref(), e.ok)),
            ok: e.ok,
            exit_code: e.exit_code,
            duration_ms: e.duration_ms,
            command_sha256: e.command_sha256.clone(),
            at: chrono::DateTime::from_timestamp_millis(e.at_ms.try_into().ok()?)?.to_rfc3339(),
        })
    }

    /// Whether this was done while the conversation was not saved. The end of
    /// the turn before has this turn's number, and is nothing that was done.
    fn was_unsaved(&self, state: &JournalState) -> bool {
        self.kind != "tool" && self.seq <= state.unsaved_seq
    }
}

/// Whether any part of the turn in hand was not saved. `entries` are its
/// newest ([`turn_entries`]): of a longer turn, what was left out last is
/// looked up.
pub(crate) fn turn_was_unsaved(dir: &Path, entries: &[UploadEntry], now: &JournalState) -> bool {
    entries.iter().any(|entry| entry.was_unsaved(now))
        || (now.unsaved_seq > 0
            && entries.len() == BATCH
            && first_entry_from(dir, now.unsaved_seq)
                .is_some_and(|left| left.turn == now.turn && left.tool != super::TURN_ENDED))
}

/// The first entry from `seq` on that the journal still holds.
fn first_entry_from(dir: &Path, seq: u64) -> Option<JournalEntry> {
    [OLDER_ENTRIES_FILE, ENTRIES_FILE].iter().find_map(|name| {
        let file = open_entries(&dir.join(name)).ok()??;
        BufReader::new(file)
            .split(b'\n')
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_slice::<JournalEntry>(&line).ok())
            .find(|entry| entry.seq >= seq)
    })
}

/// What an upload says beside its entries.
#[derive(Serialize)]
struct About<'a> {
    session_key: &'a str,
    repo_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    runs: Vec<uuid::Uuid>,
    #[serde(flatten)]
    saving: Option<Saving>,
}

pub(crate) fn state(dir: &Path) -> Option<JournalState> {
    read_state(dir)
}

/// The session's state in `dir`, when it is a file and a `T`.
pub(super) fn read_state<T: DeserializeOwned>(dir: &Path) -> Option<T> {
    serde_json::from_reader(BufReader::new(open_entries(&dir.join(STATE_FILE)).ok()??)).ok()
}

pub(crate) fn entries(
    dir: &Path,
    key: &str,
    after: u64,
    through: u64,
    rules: &HookRules,
) -> Option<Vec<UploadEntry>> {
    let mut lines = rules.lines();
    let mut result = Vec::new();
    let mut last = after;
    for name in [OLDER_ENTRIES_FILE, ENTRIES_FILE] {
        let Some(file) = open_entries(&dir.join(name)).ok()? else {
            continue;
        };
        for line in BufReader::new(file).split(b'\n') {
            // Half a line, from a disk that was full, hides no other.
            let Ok(entry) = serde_json::from_slice::<JournalEntry>(&line.ok()?) else {
                continue;
            };
            if entry.seq > through {
                return Some(result);
            }
            if entry.seq > last {
                result.push(UploadEntry::new(key, &entry, &mut lines)?);
                last = entry.seq;
                if last == through {
                    return Some(result);
                }
            }
        }
    }
    Some(result)
}

/// Read just the newest entries from this turn, including ones already sent.
/// Work backwards to avoid decoding earlier turns on the Stop path.
pub(crate) fn turn_entries(
    dir: &Path,
    key: &str,
    after: u64,
    current: &JournalState,
    rules: &HookRules,
) -> Option<Vec<UploadEntry>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut lines = rules.lines();
    let mut result = Vec::new();
    let mut through = current.seq;
    'files: for name in [ENTRIES_FILE, OLDER_ENTRIES_FILE] {
        if through <= after {
            break;
        }
        let Some(mut file) = open_entries(&dir.join(name)).ok()? else {
            continue;
        };
        let len = file.metadata().ok()?.len();
        let start = len.saturating_sub(super::MAX_ENTRIES_BYTES);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        file.take(len - start).read_to_end(&mut bytes).ok()?;
        for line in bytes.rsplit(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(entry) = serde_json::from_slice::<JournalEntry>(line) else {
                continue;
            };
            if entry.seq > through {
                continue;
            }
            if entry.turn != current.turn || entry.seq <= after {
                break 'files;
            }
            result.push(UploadEntry::new(key, &entry, &mut lines)?);
            if result.len() == BATCH {
                break 'files;
            }
            through = entry.seq.saturating_sub(1);
        }
    }
    result.reverse();
    Some(result)
}

pub(crate) async fn run() -> anyhow::Result<()> {
    if super::enabled() {
        let input = read_stdin_json().unwrap_or_default();
        if let Some(key) = common::host_session_key(&input) {
            let _ = send(&key, &input).await;
        }
    }
    Ok(())
}

/// The session's one sender holds this. A slow request holds nothing else:
/// writers use the state's lock.
fn send_lock(dir: &Path) -> Option<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(SEND_LOCK))
        .ok()?;
    fs2::FileExt::try_lock_exclusive(&lock).ok()?;
    Some(lock)
}

/// Whether the session has a sender at work. It looks once more after it has
/// let go of the lock, so an entry recorded before this was asked is sent.
pub(crate) fn sending(key: &str) -> bool {
    super::session_dir(key).is_some_and(|dir| dir.is_dir() && send_lock(&dir).is_none())
}

async fn send(key: &str, input: &Value) -> Option<()> {
    let dir = super::session_dir(key)?;
    loop {
        let lock = send_lock(&dir)?;
        let seen = send_all(key, &dir, input).await?;
        drop(lock);
        if state(&dir)?.seq <= seen {
            return Some(());
        }
    }
}

/// Send what waits, and what came while it was sent. Where the server says
/// how long an entry may wait, stay for that long after each request and look
/// again, so that one process sends for a session at work, and no more often.
/// It then also tries again what the server did not take. The last entry there
/// was when nothing more waited.
///
/// A server that takes the word (`saving`) gets no entry that waits while the
/// conversation is not saved, then or later. One upload without entries says
/// that it is not.
async fn send_all(key: &str, dir: &Path, input: &Value) -> Option<u64> {
    let mut tries = 0;
    loop {
        let (cache, cfg) = hook_rules::load(key)?;
        let call = cache.rules.calls.upload.as_ref()?;
        let mut current = state(dir)?;
        let after = current.sent_seq.max(cache.after_seq);
        if after >= current.seq {
            return Some(current.seq);
        }
        // Asked once the entries are counted: what comes later is not sent
        // on the answer they get.
        let mut saving = cache.saving(key, input);
        let mut said = false;
        if let Some(saving) = &mut saving {
            if saving.transcripts_off {
                // No entry was sent since an upload said so: that holds on.
                said = current.unsaved_seq == after && after > cache.after_seq;
                current = leave_out(dir)?;
            } else {
                // It may be saved again only since the entries were counted.
                current.unsaved_seq = state(dir)?.unsaved_seq;
            }
            saving.transcripts_off = current.unsaved_seq > after;
        }
        let left_out = saving.as_ref().is_some_and(|saving| saving.transcripts_off);
        let about = About {
            session_key: key,
            repo_key: cache.repo_key.as_deref(),
            runs: cache.runs(key, &cfg, &current),
            saving,
        };
        let mut body = serde_json::to_value(about).ok()?;
        let client = Client {
            timeout: SEND_TIMEOUT,
            ..hook_rules::client(&cfg)
        };
        let sent = if left_out {
            body["entries"] = serde_json::json!([]);
            if said || client.post(&call.url, &body).await.is_some() {
                taken(dir, current.unsaved_seq)
            } else {
                None
            }
        } else {
            let after = after.max(current.unsaved_seq);
            let pending = entries(dir, key, after, current.seq, &cache.rules)?;
            if pending.is_empty() {
                return None;
            }
            send_batches(&client, &call.url, body, &pending, dir).await
        };
        tries = if sent.is_some() { 0 } else { tries + 1 };
        match call.every() {
            Some(time) if tries < TRIES => tokio::time::sleep(time).await,
            _ => sent?,
        }
    }
}

/// The conversation is not saved: no upload holds what was recorded up to now.
fn leave_out(dir: &Path) -> Option<JournalState> {
    with_locked_json_within(&dir.join(STATE_FILE), LOCK_WAIT, |s: &mut JournalState| {
        s.unsaved_seq = s.seq;
        s.clone()
    })
}

/// The session is about to be saved again: what it recorded until now is left
/// out ([`leave_out`]). The server hears of it with the next upload, unless one
/// said so already and no entry was sent since. `rules_after` is where the
/// session's rules begin, when they are known.
pub(crate) fn leave_out_until_now(key: &str, rules_after: Option<u64>) {
    let Some(dir) = super::session_dir(key).filter(|dir| state(dir).is_some()) else {
        return;
    };
    // Said once in a long while, and it has to hold: wait for other hooks.
    let wait = Duration::from_secs(2);
    with_locked_json_within(&dir.join(STATE_FILE), wait, |s: &mut JournalState| {
        let said = s.unsaved_seq == s.sent_seq && rules_after.is_some_and(|from| s.sent_seq > from);
        s.unsaved_seq = s.seq;
        if said {
            s.sent_seq = s.seq;
        }
    });
}

/// The entries up to `seq` wait no longer.
fn taken(dir: &Path, seq: u64) -> Option<()> {
    with_locked_json_within(&dir.join(STATE_FILE), LOCK_WAIT, |s: &mut JournalState| {
        s.sent_seq = s.sent_seq.max(seq);
    })
}

async fn send_batches(
    client: &Client<'_>,
    url: &str,
    mut body: Value,
    pending: &[UploadEntry],
    dir: &Path,
) -> Option<()> {
    for batch in pending.chunks(BATCH) {
        body["entries"] = serde_json::json!(batch);
        client.post(url, &body).await?;
        taken(dir, batch.last()?.seq)?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::super::TURN_ENDED;
    use super::*;
    use serde_json::json;
    #[test]
    fn the_upload_shape_holds_no_path_and_no_command() {
        let local: JournalEntry =
            serde_json::from_value(json!({"seq":1, "kind":"shell","tool":"private",
            "command":"private","path":"private","sha256":"private","ok":true,"at_ms":123}))
            .unwrap();
        let mapped =
            |key| serde_json::to_value(UploadEntry::new(key, &local, &mut None).unwrap()).unwrap();
        let value = mapped("s");
        assert_eq!(value["kind"], "command");
        assert_eq!(value.as_object().unwrap().len(), 12);
        for k in ["path", "command", "sha256", "tool"] {
            assert!(value.get(k).is_none());
        }
        assert!(!value.to_string().contains("private"));
        assert_eq!(value, mapped("s"));
        assert_ne!(value["event_id"], mapped("another")["event_id"]);
        let mut again = local.clone();
        again.at_ms += 1;
        let again = UploadEntry::new("s", &again, &mut None).unwrap();
        assert_ne!(value["event_id"], json!(again.event_id));
        assert!(uuid::Uuid::parse_str(value["event_id"].as_str().unwrap()).is_ok());
    }

    #[test]
    fn half_a_line_hides_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let line = |seq: u64| json!({"seq":seq,"turn":1,"kind":"edit"}).to_string();
        let torn = format!("{}\n{}\n{}\n", line(1), &line(2)[..9], line(3));
        std::fs::write(dir.path().join(ENTRIES_FILE), torn).unwrap();
        let rules = HookRules::default();
        let seqs = |found: Option<Vec<UploadEntry>>| -> Vec<u64> {
            found.unwrap().iter().map(|entry| entry.seq).collect()
        };
        assert_eq!(seqs(entries(dir.path(), "s", 0, 3, &rules)), [1, 3]);
        let now = JournalState {
            seq: 3,
            turn: 1,
            ..JournalState::default()
        };
        assert_eq!(seqs(turn_entries(dir.path(), "s", 0, &now, &rules)), [1, 3]);
    }

    /// A turn can have more entries than a call holds.
    #[test]
    fn a_long_turn_is_called_unsaved_for_its_first_part() {
        let dir = tempfile::tempdir().unwrap();
        let rules = HookRules::default();
        // The turn before ended with the second entry, which has this turn's
        // number.
        let line = |seq: u64| {
            let (turn, tool) = match seq {
                1 => (0, "Bash"),
                2 => (1, TURN_ENDED),
                _ => (1, "Bash"),
            };
            let kind = if seq == 2 { "other" } else { "shell" };
            json!({"seq":seq,"turn":turn,"kind":kind,"tool":tool}).to_string() + "\n"
        };
        let last = 3 + BATCH as u64;
        std::fs::write(
            dir.path().join(ENTRIES_FILE),
            (1..=last).map(line).collect::<String>(),
        )
        .unwrap();
        for (unsaved_seq, unsaved) in [(0, false), (1, false), (2, false), (3, true), (4, true)] {
            let now = JournalState {
                seq: last,
                turn: 1,
                unsaved_seq,
                ..JournalState::default()
            };
            let entries = turn_entries(dir.path(), "s", 0, &now, &rules).unwrap();
            assert_eq!((entries.len(), entries[0].seq), (BATCH, 4));
            assert_eq!(
                turn_was_unsaved(dir.path(), &entries, &now),
                unsaved,
                "{unsaved_seq}"
            );
        }
    }
}

//! Optional delivery. Only these fields can leave the journal.
use super::{
    show::open_entries, JournalEntry, JournalState, Kind, ENTRIES_FILE, LOCK_WAIT,
    OLDER_ENTRIES_FILE, STATE_FILE,
};
use crate::hook_handlers::{
    common, durable_capture::with_locked_json_within, hook_rules, read_stdin_json,
};
use mcp_client::hook_rules::{Continuations, HookRules, Then};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader},
    path::Path,
};

pub(crate) const SEND_HOOK: &str = "journal-send";
pub(crate) const BATCH: usize = 200;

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
    then: Option<Then>,
    ok: Option<bool>,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    command_sha256: Option<String>,
    at: String,
}

impl UploadEntry {
    /// `lines` says how a command goes on, where the server takes that.
    fn new(key: &str, e: &JournalEntry, lines: &mut Option<Continuations>) -> Option<Self> {
        let hash = Sha256::digest(format!("{key}:{}", e.seq));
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
            then: lines
                .as_mut()
                .zip(e.class.as_deref().zip(e.command.as_deref()))
                .and_then(|(lines, (class, command))| lines.after(class, command)),
            ok: e.ok,
            exit_code: e.exit_code,
            duration_ms: e.duration_ms,
            command_sha256: e.command_sha256.clone(),
            at: chrono::DateTime::from_timestamp_millis(e.at_ms.try_into().ok()?)?.to_rfc3339(),
        })
    }
}

pub(crate) fn state(dir: &Path) -> Option<JournalState> {
    serde_json::from_reader(BufReader::new(open_entries(&dir.join(STATE_FILE)).ok()??)).ok()
}

pub(crate) fn entries(
    dir: &Path,
    key: &str,
    after: u64,
    through: u64,
    rules: &HookRules,
) -> Option<Vec<UploadEntry>> {
    let mut lines = rules.continuations();
    let mut result = Vec::new();
    let mut last = after;
    for name in [OLDER_ENTRIES_FILE, ENTRIES_FILE] {
        let Some(file) = open_entries(&dir.join(name)).ok()? else {
            continue;
        };
        for line in BufReader::new(file).split(b'\n') {
            let entry: JournalEntry = serde_json::from_slice(&line.ok()?).ok()?;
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
    let mut lines = rules.continuations();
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
            let entry: JournalEntry = serde_json::from_slice(line).ok()?;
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
        if let Some(key) = read_stdin_json()
            .ok()
            .and_then(|input| common::host_session_key(&input))
        {
            let _ = send(&key).await;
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
        .open(dir.join("send.lock"))
        .ok()?;
    fs2::FileExt::try_lock_exclusive(&lock).ok()?;
    Some(lock)
}

/// Whether the session has a sender at work. It looks once more after it has
/// let go of the lock, so an entry recorded before this was asked is sent.
pub(crate) fn sending(key: &str) -> bool {
    super::session_dir(key).is_some_and(|dir| dir.is_dir() && send_lock(&dir).is_none())
}

async fn send(key: &str) -> Option<()> {
    let dir = super::session_dir(key)?;
    loop {
        let lock = send_lock(&dir)?;
        let seen = send_all(key, &dir).await?;
        drop(lock);
        if state(&dir)?.seq <= seen {
            return Some(());
        }
    }
}

/// Send what waits, and what came while it was sent. Where the server says
/// how long an entry may wait, stay for that long after each request and look
/// again, so that one process sends for a session at work, and no more often.
/// The last entry there was when nothing more waited.
async fn send_all(key: &str, dir: &Path) -> Option<u64> {
    loop {
        let (cache, cfg) = hook_rules::load(key)?;
        let call = cache.rules.calls.upload.as_ref()?;
        let current = state(dir)?;
        let after = current.sent_seq.max(cache.after_seq);
        if after >= current.seq {
            return Some(current.seq);
        }
        let pending = entries(dir, key, after, current.seq, &cache.rules)?;
        if pending.is_empty() {
            return None;
        }
        let runs = cache.runs(key, &cfg, &current);
        for batch in pending.chunks(BATCH) {
            let mut body =
                serde_json::json!({"session_key":key,"repo_key":cache.repo_key,"entries":batch});
            if !runs.is_empty() {
                body["runs"] = serde_json::json!(runs);
            }
            hook_rules::client(&cfg).post(&call.url, &body).await?;
            let seq = batch.last()?.seq;
            with_locked_json_within(&dir.join(STATE_FILE), LOCK_WAIT, |s: &mut JournalState| {
                s.sent_seq = s.sent_seq.max(seq);
            })?;
        }
        if let Some(time) = call.every() {
            tokio::time::sleep(time).await;
        }
    }
}

#[cfg(test)]
mod tests {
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
        assert!(uuid::Uuid::parse_str(value["event_id"].as_str().unwrap()).is_ok());
    }
}

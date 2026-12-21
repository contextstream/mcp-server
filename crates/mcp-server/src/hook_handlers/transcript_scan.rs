//! Reads of a host's session file (`transcript_path`) that stay cheap as a
//! session grows. The prompt and Stop hooks run on every turn, and a long
//! session's file reaches hundreds of megabytes: reading and parsing all of
//! it there made each turn wait seconds before the model started and after
//! it ended.
//!
//! - [`has_account_setup`] reads only the bytes added since its last answer
//!   for the same file.
//! - [`read_from_end`] reads back from the file's end only as far as its
//!   caller needs.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::common::line_has_account_setup;
use super::durable_capture::{sha256_hex, state_dir, write_state_atomically};

/// Where [`has_account_setup`] keeps its verdicts: one small file per session
/// file, named by a digest of its path. A verdict holds no path and no text.
const VERDICTS_DIR: &str = "transcript-setup-scan";
/// Bytes read at a time.
const CHUNK_BYTES: usize = 1 << 20;
/// How many of a file's first bytes, and of the bytes just before where a
/// scan stopped, a verdict keeps digests of.
const FINGERPRINT_BYTES: u64 = 4096;
/// A verdict nothing touched for a week is of a session that ended.
const STALE_VERDICT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// What [`has_account_setup`] knows of one session file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Verdict {
    /// The file's device and inode, where the platform has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<(u64, u64)>,
    /// How far the file was read: the end of its last whole line.
    #[serde(default)]
    offset: u64,
    /// Whether the lines before `offset` hold an account tool call.
    #[serde(default)]
    found: bool,
    /// Digests of the file's first bytes and of the bytes just before
    /// `offset`: a file rewritten, rather than added to, no longer matches.
    #[serde(default)]
    head: String,
    #[serde(default)]
    tail: String,
}

/// Whether the session file at `path` holds an account tool call: the answer
/// [`super::common::transcript_has_account_setup`] gives for its text. Only
/// the lines added since the last answer for the same file are read; a file
/// that was replaced, cut short or rewritten is read again from its start.
/// Once a call is found the answer stays yes for that file. A line that is
/// not UTF-8 is read with its bad bytes replaced (reading the whole file as
/// text used to fail on it and find nothing). `false` when the file cannot
/// be read.
pub(crate) fn has_account_setup(path: &Path) -> bool {
    scan(path, verdicts_dir().as_deref(), CHUNK_BYTES).found
}

fn verdicts_dir() -> Option<PathBuf> {
    // Unit tests keep no verdicts in the home folder: they give `scan` a
    // folder of their own.
    if cfg!(test) {
        return None;
    }
    state_dir().map(|dir| dir.join(VERDICTS_DIR))
}

/// What one [`scan`] found, and how many bytes of the file it read for it
/// (not counting the digests that check a verdict still holds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Scanned {
    found: bool,
    read: u64,
}

/// [`has_account_setup`], keeping verdicts in `verdicts` (none: the whole
/// file is read) and reading `chunk` bytes at a time.
fn scan(path: &Path, verdicts: Option<&Path>, chunk: usize) -> Scanned {
    let nothing = Scanned {
        found: false,
        read: 0,
    };
    let Ok(mut file) = File::open(path) else {
        return nothing;
    };
    let Ok(meta) = file.metadata() else {
        return nothing;
    };
    let id = file_id(&meta);
    let len = meta.len();
    let verdict_path = verdicts.map(|dir| {
        dir.join(format!(
            "{}.json",
            sha256_hex(path.to_string_lossy().as_bytes())
        ))
    });
    let known = verdict_path
        .as_deref()
        .and_then(read_verdict)
        .filter(|verdict| {
            verdict.file == id
                && verdict.offset <= len
                && fingerprints(&mut file, verdict.offset)
                    .is_some_and(|(head, tail)| head == verdict.head && tail == verdict.tail)
        })
        .unwrap_or_default();
    if known.found {
        return Scanned {
            found: true,
            read: 0,
        };
    }
    if file.seek(SeekFrom::Start(known.offset)).is_err() {
        return nothing;
    }

    // `offset` is where `line` starts: the end of the last whole line read.
    let mut offset = known.offset;
    let mut line: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; chunk.max(1)];
    let mut read = 0u64;
    let mut found = false;
    while !found {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        read += n as u64;
        let fresh = &buf[..n];
        let Some(last_newline) = fresh.iter().rposition(|&byte| byte == b'\n') else {
            line.extend_from_slice(fresh);
            continue;
        };
        line.extend_from_slice(&fresh[..=last_newline]);
        found = lines_have_account_setup(&line);
        offset += line.len() as u64;
        line.clear();
        line.extend_from_slice(&fresh[last_newline + 1..]);
    }
    // A last line without its newline yet counts now, and is read again
    // once it has one.
    let in_last_line = !found && !line.is_empty() && lines_have_account_setup(&line);

    if let Some(verdict_path) = verdict_path.as_deref() {
        if offset != known.offset || found {
            if let Some((head, tail)) = fingerprints(&mut file, offset) {
                let verdict = Verdict {
                    file: id,
                    offset,
                    found,
                    head,
                    tail,
                };
                keep(verdict_path, &verdict, known.offset == 0);
            }
        }
    }
    Scanned {
        found: found || in_last_line,
        read,
    }
}

/// Whether a line of `bytes` holds an account tool call.
fn lines_have_account_setup(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.lines().any(line_has_account_setup),
        Err(_) => bytes
            .split(|&byte| byte == b'\n')
            .any(|line| line_has_account_setup(&String::from_utf8_lossy(line))),
    }
}

/// Digests of the file's first bytes and of the bytes just before `offset`.
fn fingerprints(file: &mut File, offset: u64) -> Option<(String, String)> {
    let head = read_range(file, 0, offset.min(FINGERPRINT_BYTES))?;
    let tail_start = offset.saturating_sub(FINGERPRINT_BYTES);
    let tail = read_range(file, tail_start, offset - tail_start)?;
    Some((sha256_hex(&head), sha256_hex(&tail)))
}

/// The `len` bytes of `file` from `start`; `None` unless all of them are there.
fn read_range(file: &mut File, start: u64, len: u64) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity(usize::try_from(len).ok()?);
    file.by_ref().take(len).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == len).then_some(bytes)
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn read_verdict(path: &Path) -> Option<Verdict> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Write `verdict` whole; with a session file's first verdict, drop the
/// verdicts of sessions that ended.
fn keep(path: &Path, verdict: &Verdict, first: bool) {
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if first {
        prune(dir);
    }
    let _ = write_state_atomically(path, verdict);
}

/// Remove the files of `dir` nothing touched for [`STALE_VERDICT`]: verdicts
/// of sessions that ended, and copies a writer left behind.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE_VERDICT);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Read the session file at `path` back from its end, only as far as `read`
/// needs. `read` gets the whole lines of the file's last `window` bytes, and
/// whether they are the whole file, and answers `Some` when they were
/// enough; the window grows fourfold until they are. A line that is not
/// UTF-8 is given with its bad bytes replaced. `None` when the file cannot
/// be read, or `read` answers nothing for the whole file.
pub(crate) fn read_from_end<T>(
    path: &Path,
    window: u64,
    mut read: impl FnMut(&str, bool) -> Option<T>,
) -> Option<T> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut window = window.max(1);
    loop {
        let start = len.saturating_sub(window);
        let bytes = read_range(&mut file, start, len - start)?;
        let text = String::from_utf8_lossy(&bytes);
        let whole_file = start == 0;
        // A window that starts inside a line begins at the next one.
        let lines = if whole_file {
            &text[..]
        } else {
            text.split_once('\n').map_or("", |(_, rest)| rest)
        };
        if let Some(answer) = read(lines, whole_file) {
            return Some(answer);
        }
        if whole_file {
            return None;
        }
        window = window.saturating_mul(4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn words(text: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "user", "message": {"content": text}})
        )
    }

    fn call(name: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": name, "input": {}}
            ]}})
        )
    }

    /// A line naming `name` that is exactly `len` bytes long, newline included.
    fn padded(name: &str, len: usize) -> String {
        let bare = serde_json::json!({"name": name, "pad": ""}).to_string();
        let pad = len - bare.len() - 1;
        format!(
            "{}\n",
            serde_json::json!({"name": name, "pad": "x".repeat(pad)})
        )
    }

    fn append(path: &Path, bytes: &[u8]) {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn scanned(found: bool, read: usize) -> Scanned {
        Scanned {
            found,
            read: read as u64,
        }
    }

    #[test]
    fn a_later_answer_reads_only_the_lines_added_since_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let (file, verdicts) = (dir.path().join("s.jsonl"), dir.path().join("v"));
        let early = words("my account page").repeat(500) + &call("Read");
        append(&file, early.as_bytes());
        assert_eq!(
            scan(&file, Some(&verdicts), 4096),
            scanned(false, early.len())
        );
        let later = words("more") + &call("Edit");
        append(&file, later.as_bytes());
        assert_eq!(
            scan(&file, Some(&verdicts), 4096),
            scanned(false, later.len())
        );
        assert_eq!(scan(&file, Some(&verdicts), 4096), scanned(false, 0));

        let setup = call("mcp__contextstream__account");
        append(&file, setup.as_bytes());
        assert_eq!(
            scan(&file, Some(&verdicts), 4096),
            scanned(true, setup.len())
        );
        // Once found, the file is not read again.
        append(&file, words("after").as_bytes());
        assert_eq!(scan(&file, Some(&verdicts), 4096), scanned(true, 0));
    }

    #[test]
    fn a_last_line_without_its_newline_counts_and_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let (file, verdicts) = (dir.path().join("s.jsonl"), dir.path().join("v"));
        let first = words("hi");
        let setup = call("account");
        append(&file, first.as_bytes());
        append(&file, setup.trim_end().as_bytes());
        assert_eq!(
            scan(&file, Some(&verdicts), 7),
            scanned(true, first.len() + setup.len() - 1)
        );
        append(&file, b"\n");
        assert_eq!(scan(&file, Some(&verdicts), 7), scanned(true, setup.len()));
        assert_eq!(scan(&file, Some(&verdicts), 7), scanned(true, 0));
    }

    #[test]
    fn a_file_rewritten_or_cut_short_is_read_from_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let verdicts = dir.path().join("v");

        let rewritten = dir.path().join("rewritten.jsonl");
        append(&rewritten, (words("one") + &words("two")).as_bytes());
        assert!(!scan(&rewritten, Some(&verdicts), 64).found);
        // The same file, written over from its start: its first bytes changed.
        let text = call("account") + &words("one") + &words("two");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&rewritten)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        assert!(scan(&rewritten, Some(&verdicts), 64).found);

        let cut = dir.path().join("cut.jsonl");
        append(
            &cut,
            (words("one") + &call("Read") + &words("three")).as_bytes(),
        );
        assert!(!scan(&cut, Some(&verdicts), 64).found);
        std::fs::write(&cut, words("one")).unwrap();
        assert_eq!(
            scan(&cut, Some(&verdicts), 64),
            scanned(false, words("one").len())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_replaced_by_another_is_read_from_its_start() {
        // Both files share their first bytes and the bytes before where the
        // first scan stopped: only the file's identity tells them apart.
        let dir = tempfile::tempdir().unwrap();
        let (file, verdicts) = (dir.path().join("s.jsonl"), dir.path().join("v"));
        let head = words("start").repeat(100);
        let tail = words("end").repeat(300);
        append(
            &file,
            (head.clone() + &padded("Read", 64) + &tail).as_bytes(),
        );
        assert!(!scan(&file, Some(&verdicts), 4096).found);

        let other = dir.path().join("other.jsonl");
        append(&other, (head + &padded("account", 64) + &tail).as_bytes());
        std::fs::rename(&other, &file).unwrap();
        assert!(scan(&file, Some(&verdicts), 4096).found);
    }

    #[test]
    fn a_verdict_holds_no_path_and_no_text() {
        let dir = tempfile::tempdir().unwrap();
        let (file, verdicts) = (dir.path().join("secret-name.jsonl"), dir.path().join("v"));
        append(&file, words("private words").as_bytes());
        scan(&file, Some(&verdicts), 4096);
        let kept: Vec<_> = std::fs::read_dir(&verdicts).unwrap().flatten().collect();
        assert_eq!(kept.len(), 1);
        let raw = std::fs::read_to_string(kept[0].path()).unwrap();
        assert!(
            !raw.contains("secret-name") && !raw.contains("private"),
            "{raw}"
        );
        let verdict: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let mut keys: Vec<_> = verdict.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        let expected = if cfg!(unix) {
            vec!["file", "found", "head", "offset", "tail"]
        } else {
            vec!["found", "head", "offset", "tail"]
        };
        assert_eq!(keys, expected);
    }

    #[test]
    fn answers_match_reading_the_whole_file_as_it_grows() {
        let pieces = [
            words("plain"),
            words("an account page"),
            words("café ☕ account"),
            call("Read"),
            call("mcp__contextstream__account"),
            call("x__accounts"),
            "not json\n".to_string(),
            "\n".to_string(),
            "{\"name\":\"\\u0061cc\\u006Funt\"}\n".to_string(),
            "{\"tool_name\":\" account \"}\r\n".to_string(),
            "{\"toolName\":\"y__account\",\"n\":[1,{\"a\":2}]}\n".to_string(),
        ];
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..48 {
            let chunk = [1, 2, 3, 7, 64, 4096][round % 6];
            let dir = tempfile::tempdir().unwrap();
            let (file, verdicts) = (dir.path().join("s.jsonl"), dir.path().join("v"));
            let mut bytes = Vec::new();
            for _ in 0..(next() % 24) {
                // Calls are rare, so most files are read to their end.
                let pick = (next() % (pieces.len() as u64 * 3)) as usize;
                let piece = pieces.get(pick).unwrap_or(&pieces[pick % 3]);
                bytes.extend_from_slice(piece.as_bytes());
            }
            let mut written = 0;
            while written < bytes.len() {
                let step = 1 + (next() as usize % 97);
                let until = (written + step).min(bytes.len());
                append(&file, &bytes[written..until]);
                written = until;
                let whole = String::from_utf8_lossy(&bytes[..written]);
                assert_eq!(
                    scan(&file, Some(&verdicts), chunk).found,
                    super::super::common::transcript_has_account_setup(&whole),
                    "round {round}, {written} bytes"
                );
            }
        }
    }

    #[test]
    fn the_end_is_read_only_as_far_as_needed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        let text = (0..100).map(|n| format!("line {n}\n")).collect::<String>();
        append(&file, text.as_bytes());
        let mut windows = Vec::new();
        let last_two = read_from_end(&file, 8, |lines, whole_file| {
            windows.push((lines.to_string(), whole_file));
            let lines: Vec<_> = lines.lines().collect();
            (lines.len() >= 2).then(|| lines[lines.len() - 2..].join("|"))
        });
        assert_eq!(last_two.as_deref(), Some("line 98|line 99"));
        // A window's first line may be cut, so it is left out: the last 8
        // bytes give no line, the last 32 give three.
        assert_eq!(
            windows,
            vec![
                (String::new(), false),
                ("line 97\nline 98\nline 99\n".to_string(), false)
            ]
        );
        assert_eq!(
            read_from_end(&file, 8, |lines, whole_file| whole_file
                .then_some(lines.len())),
            Some(text.len())
        );
        assert_eq!(
            read_from_end(&dir.path().join("none"), 8, |_, _| Some(())),
            None
        );
    }
}

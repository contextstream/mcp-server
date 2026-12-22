//! Read a local session journal without taking a writer's lock or creating files.
use super::{
    is_folder_name, session_dir_in, state_dir, JournalEntry, Kind, ENTRIES_FILE, JOURNAL_DIR,
    OLDER_ENTRIES_FILE,
};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const FILES: [&str; 2] = [OLDER_ENTRIES_FILE, ENTRIES_FILE];
const NO_JOURNAL: &str = "No session journal found. The hooks keep one while \
     CONTEXTSTREAM_SESSION_JOURNAL=on, and a session's journal is removed after 7 days without a write.";

/// Read either the requested session or the last one the hooks wrote to.
pub fn show_session_journal(
    session: Option<&str>,
    json: bool,
    last: Option<usize>,
) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let Some(dir) = state_dir().and_then(|root| select_session(&root, session)) else {
        return writeln!(out, "{NO_JOURNAL}");
    };

    let mut tail = VecDeque::new();
    for name in FILES {
        let Some(file) = open_entries(&dir.join(name))? else {
            continue;
        };
        for line in BufReader::new(file).split(b'\n') {
            let Ok(line) = String::from_utf8(line?) else {
                continue;
            };
            // A hook may still be appending the last line. Keep complete entries
            // in their original spelling, including any fields we don't know.
            let Ok(entry) = serde_json::from_str::<JournalEntry>(&line) else {
                continue;
            };
            let output = if json { line } else { format_entry(&entry) };
            if let Some(limit) = last {
                tail.push_back(output);
                if tail.len() > limit {
                    tail.pop_front();
                }
            } else {
                writeln!(out, "{output}")?;
            }
        }
    }
    for output in tail {
        writeln!(out, "{output}")?;
    }
    Ok(())
}

/// What is at `path`, unless it is a link.
pub(super) fn plain_metadata(path: &Path) -> Option<fs::Metadata> {
    let meta = path.symlink_metadata().ok()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    (!meta.is_symlink()).then_some(meta)
}

fn updated(dir: &Path) -> Option<SystemTime> {
    if !plain_metadata(dir)?.is_dir() {
        return None;
    }
    FILES
        .iter()
        .filter_map(|name| {
            plain_metadata(&dir.join(name))
                .filter(fs::Metadata::is_file)?
                .modified()
                .ok()
        })
        .max()
}

/// The folder under `root` that holds the sessions' folders, when neither of
/// the two is a link.
pub(super) fn journal_folder(root: &Path) -> Option<PathBuf> {
    let journal = root.join(JOURNAL_DIR);
    (plain_metadata(root)?.is_dir() && plain_metadata(&journal)?.is_dir()).then_some(journal)
}

fn select_session(root: &Path, session: Option<&str>) -> Option<PathBuf> {
    let journal = journal_folder(root)?;
    if let Some(key) = session {
        let dir = session_dir_in(root, key);
        return updated(&dir).map(|_| dir);
    }
    fs::read_dir(journal)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|item| {
            if !is_folder_name(item.file_name().to_str()?) {
                return None;
            }
            let dir = item.path();
            Some((updated(&dir)?, dir))
        })
        .max()
        .map(|(_, dir)| dir)
}

pub(super) fn open_entries(path: &Path) -> io::Result<Option<File>> {
    if !plain_metadata(path).is_some_and(|meta| meta.is_file()) {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    match options.read(true).open(path) {
        Ok(file) => Ok(file.metadata()?.is_file().then_some(file)),
        // The active file can move while a journal rotates.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn format_entry(entry: &JournalEntry) -> String {
    let time = i64::try_from(entry.at_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.format("%Y-%m-%d %H:%M:%SZ").to_string())
        .unwrap_or_else(|| "?".to_owned());
    let clean = |c: char| if c.is_control() { ' ' } else { c };
    let head = format!("{time} turn {}", entry.turn);
    match entry.kind {
        Kind::Shell => {
            let command: String = entry
                .command
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(80)
                .map(clean)
                .collect();
            let status = match (entry.ok, entry.exit_code) {
                (Some(true), _) | (None, Some(0)) => "ok".to_owned(),
                (_, Some(code)) => format!("exit {code}"),
                (Some(false), None) => "exit ?".to_owned(),
                (None, None) => "no result yet".to_owned(),
            };
            format!("{head} shell {command} {status}")
        }
        Kind::Read | Kind::Edit => {
            let kind = if entry.kind == Kind::Read {
                "read"
            } else {
                "edit"
            };
            let path: String = entry
                .path
                .as_deref()
                .unwrap_or_default()
                .chars()
                .map(clean)
                .collect();
            format!("{head} {kind} {path}")
        }
        Kind::Other => format!(
            "{head} other {}",
            entry.tool.chars().map(clean).collect::<String>()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_entry_shows_its_exit_status() {
        let mut entry = JournalEntry {
            kind: Kind::Shell,
            command: Some("cargo test".into()),
            ok: Some(false),
            exit_code: Some(101),
            ..JournalEntry::default()
        };
        assert!(format_entry(&entry).ends_with("shell cargo test exit 101"));
        entry.exit_code = None;
        assert!(format_entry(&entry).ends_with("shell cargo test exit ?"));
        entry.ok = None;
        assert!(format_entry(&entry).ends_with("shell cargo test no result yet"));
        entry.ok = Some(true);
        entry.exit_code = Some(0);
        assert!(format_entry(&entry).ends_with("shell cargo test ok"));
    }

    #[test]
    fn a_long_command_is_cut_at_eighty_characters() {
        let prefix = "界".repeat(80);
        let entry = JournalEntry {
            kind: Kind::Shell,
            command: Some(format!("{prefix}extra")),
            ok: Some(true),
            ..JournalEntry::default()
        };
        assert!(format_entry(&entry).ends_with(&format!("shell {prefix} ok")));
    }

    #[test]
    fn a_path_prints_on_one_line_without_terminal_controls() {
        let entry = JournalEntry {
            kind: Kind::Read,
            path: Some("dir\r\n\u{1b}[31mname\u{7}".into()),
            ..JournalEntry::default()
        };
        let line = format_entry(&entry);
        assert_eq!(line.lines().count(), 1);
        assert!(!line.chars().any(char::is_control));
        assert!(line.contains("name"));
    }
}

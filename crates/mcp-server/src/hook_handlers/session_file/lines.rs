//! The lines of a session file, each cut down to a size that does not depend on the file's: a
//! tool's output or a picture can be one string of hundreds of megabytes.

use std::io::{BufRead, ErrorKind, Seek, SeekFrom};
use std::time::{Duration, Instant};

/// The most kept of one string, as it is written in the file. Of a message 16 KiB are sent.
pub(super) const MAX_STRING_BYTES: usize = 256 * 1024;
/// Ends a string that was cut. Unicode gives this character to no text.
pub(super) const CUT: char = '\u{FDD0}';
/// The name of a picture's bytes in the content of a message. Nothing of them is kept, so that the
/// words of a prompt with many pictures are.
const PICTURE: &[u8] = br#""data""#;
/// A line longer than this with its strings cut, or with more values than that, is passed over.
/// A small value takes many times its own length in memory once it is parsed. A value has two
/// bytes at least with its comma, so no line as short as one kept string has too many.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINE_VALUES: usize = MAX_STRING_BYTES / 2;
/// How much of the file's end is read once the time is up, and how much when the time for that is
/// up too. The newest messages are there.
const ENDS_BYTES: &[u64] = &[64 * 1024 * 1024, 4 * 1024 * 1024];
/// How long each of them is read at most.
const END_TIME: Duration = Duration::from_secs(1);
/// Longer than any words [`Lines::line_holds`] is asked for.
const OVERLAP_BYTES: usize = 64;

pub(super) enum Line<'a> {
    Json(&'a [u8]),
    PassedOver,
    /// Lines were left out here: the time was up, or the file could not be read on.
    Skipped,
}

pub(super) struct Lines<R> {
    file: R,
    line: Shortened,
    /// Where the current line begins, and how far the file is read.
    line_at: u64,
    at: u64,
    len: u64,
    /// When to go on with the next of `ends`, or to stop where none is left.
    read_until: Instant,
    ends: &'static [u64],
    /// Something of the current line stayed unknown; the next says so.
    is_gap: bool,
    is_over: bool,
}

impl<R: BufRead + Seek> Lines<R> {
    pub(super) fn new(file: R, len: u64, read_until: Instant) -> Self {
        Self {
            file,
            line: Shortened::default(),
            line_at: 0,
            at: 0,
            len,
            read_until,
            ends: ENDS_BYTES,
            is_gap: false,
            is_over: false,
        }
    }

    /// The next line; `None` at the end of the file, and after the last it could read.
    pub(super) fn next(&mut self) -> Option<Line<'_>> {
        self.line.clear();
        self.line_at = self.at;
        if std::mem::take(&mut self.is_gap) {
            return Some(Line::Skipped);
        }
        let mut is_begun = false;
        while !self.is_over {
            if Instant::now() >= self.read_until && self.at < self.len {
                let Some((end, ends)) = self.ends.split_first() else {
                    self.is_over = true;
                    return Some(Line::Skipped);
                };
                self.ends = ends;
                self.read_until = Instant::now() + END_TIME;
                let end = self.len.saturating_sub(*end);
                if self.at < end {
                    self.is_over = self.file.seek(SeekFrom::Start(end)).is_err();
                    self.at = end;
                    return Some(Line::Skipped);
                }
            }
            let bytes = match self.file.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.is_over = true;
                    return Some(Line::Skipped);
                }
            };
            if bytes.is_empty() && !is_begun {
                self.is_over = true;
                // The file was made shorter while it was read.
                return (self.at < self.len).then_some(Line::Skipped);
            }
            // JSON writes no line break inside a string, so each one ends a line.
            let line_end = bytes.iter().position(|byte| *byte == b'\n');
            let part = &bytes[..line_end.unwrap_or(bytes.len())];
            if line_end.is_some() && !is_begun && part.len() <= MAX_STRING_BYTES {
                // Most lines: nothing in them can be too long, and looking takes most of the time.
                self.line.bytes.extend_from_slice(part);
            } else {
                self.line.add(part);
            }
            let is_over = line_end.is_some() || bytes.is_empty();
            let used = line_end.map_or(bytes.len(), |end| end + 1);
            self.file.consume(used);
            self.at += used as u64;
            is_begun = true;
            if is_over {
                return Some(if self.line.is_too_large() {
                    Line::PassedOver
                } else {
                    Line::Json(&self.line.bytes)
                });
            }
        }
        None
    }

    /// Whether the current line, with what was cut of it, holds what `is_found` looks for. It is
    /// read once more for that. Yes where it cannot be read to its end; then lines count as skipped.
    pub(super) fn line_holds(&mut self, is_found: impl Fn(&str) -> bool) -> bool {
        let end = self.at;
        let mut at = self.line_at;
        let mut part = Vec::new();
        self.is_gap = self.file.seek(SeekFrom::Start(at)).is_err();
        let mut is_held = self.is_gap;
        while !is_held && at < end {
            let bytes = match self.file.fill_buf() {
                Ok(bytes) if !bytes.is_empty() && Instant::now() < self.read_until => bytes,
                _ => {
                    self.is_gap = true;
                    is_held = true;
                    break;
                }
            };
            let used = bytes.len().min((end - at) as usize);
            part.extend_from_slice(&bytes[..used]);
            self.file.consume(used);
            at += used as u64;
            is_held = is_found(&String::from_utf8_lossy(&part));
            part.drain(..part.len().saturating_sub(OVERLAP_BYTES));
        }
        if self.file.seek(SeekFrom::Start(end)).is_err() {
            self.is_gap = true;
            self.is_over = true;
        }
        is_held
    }
}

#[derive(Default)]
enum Place {
    #[default]
    Outside,
    String,
    /// After a backslash.
    Escape,
    /// In the digits of `\u0000`, with so many to come.
    Hex(u8),
}

/// A line of JSON with the ends of its long strings left out, and [`CUT`] in their place. It stays
/// valid JSON.
#[derive(Default)]
struct Shortened {
    bytes: Vec<u8>,
    place: Place,
    /// How long the current string is so far and may become, and whether the rest is left out.
    string_len: usize,
    max_string_len: usize,
    is_cut: bool,
    values: usize,
}

impl Shortened {
    fn clear(&mut self) {
        self.bytes.clear();
        self.place = Place::Outside;
        self.values = 0;
    }

    fn is_too_large(&self) -> bool {
        self.bytes.len() > MAX_LINE_BYTES || self.values > MAX_LINE_VALUES
    }

    fn add(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() && !self.is_too_large() {
            match self.place {
                Place::Outside => {
                    let quote = bytes.iter().position(|byte| *byte == b'"');
                    let used = quote.map_or(bytes.len(), |at| at + 1);
                    self.bytes.extend_from_slice(&bytes[..used]);
                    self.values += bytes[..used]
                        .iter()
                        .filter(|byte| matches!(byte, b',' | b'[' | b'{'))
                        .count();
                    if quote.is_some() {
                        self.place = Place::String;
                        self.string_len = 0;
                        self.max_string_len = if begins_picture(&self.bytes) {
                            0
                        } else {
                            MAX_STRING_BYTES
                        };
                        self.is_cut = false;
                    }
                    bytes = &bytes[used..];
                }
                Place::String => {
                    let end = bytes
                        .iter()
                        .position(|byte| matches!(byte, b'"' | b'\\'))
                        .unwrap_or(bytes.len());
                    self.add_text(&bytes[..end]);
                    match bytes.get(end) {
                        Some(b'"') => {
                            if self.is_cut {
                                self.bytes
                                    .extend_from_slice(CUT.encode_utf8(&mut [0; 4]).as_bytes());
                            }
                            self.bytes.push(b'"');
                            self.place = Place::Outside;
                        }
                        Some(_) => self.add_escape(b'\\', Place::Escape),
                        None => return,
                    }
                    bytes = &bytes[end + 1..];
                }
                Place::Escape => {
                    let next = match bytes[0] {
                        b'u' => Place::Hex(4),
                        _ => Place::String,
                    };
                    self.add_escape(bytes[0], next);
                    bytes = &bytes[1..];
                }
                Place::Hex(left) => {
                    let next = match left {
                        1 => Place::String,
                        _ => Place::Hex(left - 1),
                    };
                    self.add_escape(bytes[0], next);
                    bytes = &bytes[1..];
                }
            }
        }
    }

    /// Text of a string without escapes, cut where a character begins.
    fn add_text(&mut self, text: &[u8]) {
        if self.is_cut {
            return;
        }
        let room = self.max_string_len.saturating_sub(self.string_len);
        let cut = (room..text.len()).find(|at| text[*at] & 0b1100_0000 != 0b1000_0000);
        self.is_cut = cut.is_some();
        let text = &text[..cut.unwrap_or(text.len())];
        self.string_len += text.len();
        self.bytes.extend_from_slice(text);
    }

    /// One byte of an escape, which is never cut in two.
    fn add_escape(&mut self, byte: u8, next: Place) {
        if !self.is_cut {
            self.bytes.push(byte);
            self.string_len += 1;
            self.is_cut = matches!(next, Place::String)
                && self.string_len >= self.max_string_len
                && !self.ends_in_half_a_pair();
        }
        self.place = next;
    }

    /// Whether the escape just added is the first of two that write one character: without the
    /// second the line is no JSON.
    fn ends_in_half_a_pair(&self) -> bool {
        matches!(
            self.bytes.last_chunk::<6>(),
            Some([
                b'\\',
                b'u',
                b'd' | b'D',
                b'8' | b'9' | b'a' | b'b' | b'A' | b'B',
                _,
                _
            ])
        )
    }
}

/// Whether the string that begins at the end of `line` is a picture: `"data": "`.
fn begins_picture(line: &[u8]) -> bool {
    line.strip_suffix(b"\"")
        .and_then(|line| line.trim_ascii_end().strip_suffix(b":"))
        .is_some_and(|line| line.trim_ascii_end().ends_with(PICTURE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::io::{BufReader, Cursor};
    use std::time::Duration;

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    /// The values of the lines of `text`, read `chunk` bytes at a time; `None` for one passed over.
    fn read(text: &str, chunk: usize) -> Vec<Option<Value>> {
        let file = BufReader::with_capacity(chunk, Cursor::new(text.as_bytes()));
        let mut lines = Lines::new(file, text.len() as u64, far());
        let mut values = Vec::new();
        while let Some(line) = lines.next() {
            values.push(match line {
                Line::Json(bytes) => {
                    Some(serde_json::from_slice(bytes).unwrap_or_else(|error| panic!("{error}")))
                }
                _ => None,
            });
        }
        values
    }

    #[test]
    fn lines_with_short_strings_are_left_as_they_are() {
        let values = [
            json!({"a": "x \" \\ \n \u{1F600} é", "b": [1, {"c": null}]}),
            json!("\\"),
            json!({"": ""}),
        ];
        let text = values.each_ref().map(Value::to_string).join("\n");
        for chunk in [1, 2, 3, 7, 4096] {
            assert_eq!(
                read(&text, chunk),
                values.each_ref().map(|v| Some(v.clone()))
            );
        }
    }

    #[test]
    fn a_long_string_is_cut_between_two_characters_and_what_follows_is_kept() {
        for (written, character) in [
            ("x", "x"),
            ("é", "é"),
            ("世", "世"),
            ("\u{1F600}", "\u{1F600}"),
            ("\\n", "\n"),
            ("\\\"", "\""),
            ("\\\\", "\\"),
            ("\\u4e16", "世"),
            ("\\ud83d\\ude00", "\u{1F600}"),
        ] {
            // Each place in a character the limit can fall on.
            for before in 0..written.len() {
                let long = written.repeat(MAX_STRING_BYTES / written.len() + 9);
                let line = format!(r#"{{"a":"{}{long}","b":"after"}}"#, "-".repeat(before));
                let value = read(&line, 1000).remove(0).unwrap();
                let kept = value["a"].as_str().unwrap().trim_start_matches('-');
                let kept = kept.strip_suffix(CUT).expect("a mark where it was cut");
                assert!(kept.len() > MAX_STRING_BYTES / 7, "{written}");
                assert_eq!(kept.replace(character, ""), "", "{written}");
                let as_written = kept.len() / character.len() * written.len() + before;
                assert!(
                    as_written < MAX_STRING_BYTES + 12,
                    "{written}: {as_written}"
                );
                assert_eq!(value["b"], "after");
            }
        }
    }

    #[test]
    fn a_line_of_too_many_values_or_strings_is_passed_over_and_not_held() {
        let many = format!("[{}0]", "0,".repeat(MAX_LINE_VALUES));
        let string = json!("x".repeat(MAX_STRING_BYTES)).to_string();
        let large = format!("[{}0]", format!("{string},").repeat(50));
        let text = format!("1\n{many}\n2\n{large}\n3");
        assert_eq!(
            read(&text, 64 * 1024),
            [Some(json!(1)), None, Some(json!(2)), None, Some(json!(3))]
        );

        let mut line = Shortened::default();
        for _ in 0..20 {
            line.add(large.as_bytes());
        }
        assert!(line.bytes.len() <= MAX_LINE_BYTES + MAX_STRING_BYTES);
    }

    #[test]
    fn once_the_time_is_up_the_end_of_the_file_is_read() {
        let line = format!("{}\n", json!("x".repeat(1024 * 1024)));
        let mut text = line.repeat(80);
        text.push_str("\"last\"\n");
        let mut lines = Lines::new(
            Cursor::new(text.as_bytes()),
            text.len() as u64,
            Instant::now(),
        );
        assert!(matches!(lines.next(), Some(Line::Skipped)));
        let (mut count, mut last) = (0, Vec::new());
        while let Some(line) = lines.next() {
            // A busy machine may skip once more.
            if let Line::Json(bytes) = line {
                count += 1;
                last = bytes.to_vec();
            }
        }
        assert_eq!(last, b"\"last\"");
        assert!(count < 70, "{count}");

        // A file no longer than that end is read whole.
        let mut lines = Lines::new(Cursor::new(b"1\n2"), 3, Instant::now());
        assert!(matches!(lines.next(), Some(Line::Json(b"1"))));
        assert!(matches!(lines.next(), Some(Line::Json(b"2"))));
        assert!(lines.next().is_none());
    }

    /// A file that gives a piece at a time after `pause`, and an error from `broken_at` on.
    struct Disk {
        file: Cursor<Vec<u8>>,
        pause: Duration,
        broken_at: u64,
    }

    impl std::io::Read for Disk {
        fn read(&mut self, piece: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.pause);
            let left = self.broken_at.saturating_sub(self.file.position());
            if left == 0 {
                return Err(std::io::Error::other("the disk is broken"));
            }
            let most = piece.len().min(left as usize);
            self.file.read(&mut piece[..most])
        }
    }

    impl Seek for Disk {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.file.seek(to)
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_on_says_that_lines_are_missing() {
        let text = b"1\n2\n3\n".to_vec();
        let len = text.len() as u64;
        let disk = Disk {
            file: Cursor::new(text),
            pause: Duration::ZERO,
            broken_at: 4,
        };
        let mut lines = Lines::new(BufReader::new(disk), len, far());
        assert!(matches!(lines.next(), Some(Line::Json(b"1"))));
        assert!(matches!(lines.next(), Some(Line::Json(b"2"))));
        assert!(matches!(lines.next(), Some(Line::Skipped)));
        assert!(lines.next().is_none());
    }

    #[test]
    fn a_file_made_shorter_while_it_is_read_says_that_lines_are_missing() {
        // With the last line whole, and cut in two.
        for (text, read) in [("1\n2\n", 2), ("1\n2\n\"hal", 3)] {
            let mut lines = Lines::new(Cursor::new(text.as_bytes()), 100, far());
            for _ in 0..read {
                assert!(matches!(lines.next(), Some(Line::Json(_))), "{text}");
            }
            assert!(matches!(lines.next(), Some(Line::Skipped)), "{text}");
            assert!(lines.next().is_none(), "{text}");
        }
    }

    #[test]
    fn a_last_line_that_could_not_be_looked_through_says_that_lines_are_missing() {
        let text = b"1\n2";
        let mut lines = Lines::new(Cursor::new(text), text.len() as u64, far());
        assert!(matches!(lines.next(), Some(Line::Json(b"1"))));
        assert!(matches!(lines.next(), Some(Line::Json(b"2"))));
        lines.read_until = Instant::now();
        assert!(lines.line_holds(|_| false));
        assert!(matches!(lines.next(), Some(Line::Skipped)));
        assert!(lines.next().is_none());
    }

    #[test]
    fn a_slow_disk_gives_the_newest_lines_or_none_but_never_holds_the_hook_up() {
        for (pause_ms, is_last_read) in [(40, true), (400, false)] {
            let mut text = format!("{}\n", json!("x".repeat(1024 * 1024))).repeat(70);
            text.push_str("\"last\"\n");
            let len = text.len() as u64;
            let disk = Disk {
                file: Cursor::new(text.into_bytes()),
                pause: Duration::from_millis(pause_ms),
                broken_at: u64::MAX,
            };
            let file = BufReader::with_capacity(1024 * 1024, disk);
            let mut lines = Lines::new(file, len, Instant::now());
            let (mut skipped, mut read, mut last) = (0, 0, Vec::new());
            while let Some(line) = lines.next() {
                match line {
                    Line::Json(bytes) => {
                        read += 1;
                        last = bytes.to_vec();
                    }
                    _ => skipped += 1,
                }
            }
            assert!(read < 40, "{pause_ms} ms: {read} read");
            assert!(skipped >= 2, "{pause_ms} ms: {skipped} skipped");
            assert_eq!(last == b"\"last\"", is_last_read, "{pause_ms} ms");
        }
    }

    #[test]
    fn what_was_cut_of_a_line_is_found_wherever_a_read_ends() {
        let line = |end: &str| json!("x".repeat(MAX_STRING_BYTES + 50) + end).to_string();
        let text = format!("{}\n{}\n3", line("<tag>"), line("<other>"));
        for chunk in 90..100 {
            let file = BufReader::with_capacity(chunk, Cursor::new(text.as_bytes()));
            let mut lines = Lines::new(file, text.len() as u64, far());
            assert!(matches!(lines.next(), Some(Line::Json(_))));
            assert!(lines.line_holds(|text| text.contains("<tag>")));
            assert!(matches!(lines.next(), Some(Line::Json(_))));
            assert!(!lines.line_holds(|text| text.contains("<tag>")));
            assert!(matches!(lines.next(), Some(Line::Json(b"3"))));
            assert!(lines.next().is_none());
        }
    }
}

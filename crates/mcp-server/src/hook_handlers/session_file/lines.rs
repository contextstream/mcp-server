//! The lines of a session file, each cut down to a size that does not depend on the file's: a
//! tool's output or a picture can be one string of hundreds of megabytes.

use std::io::{BufRead, ErrorKind, Seek, SeekFrom};
use std::time::Instant;

/// The most kept of one string, as it is written in the file. Of a message 16 KiB are sent.
pub(super) const MAX_STRING_BYTES: usize = 256 * 1024;
/// A line longer than this with its strings cut, or with more values than that, is passed over.
/// A small value takes many times its own length in memory once it is parsed. A value has two
/// bytes at least with its comma, so no line as short as one kept string has too many.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINE_VALUES: usize = MAX_STRING_BYTES / 2;
/// How much of the file's end is read once the time is up. The newest messages are there.
pub(super) const END_BYTES: u64 = 64 * 1024 * 1024;

pub(super) enum Line<'a> {
    Json(&'a [u8]),
    PassedOver,
    /// The time was up: the next line is one of the file's last [`END_BYTES`].
    Skipped,
}

pub(super) struct Lines<R> {
    file: R,
    line: Shortened,
    at: u64,
    len: u64,
    /// When to go to the file's end; `None` once that is decided.
    read_until: Option<Instant>,
}

impl<R: BufRead + Seek> Lines<R> {
    pub(super) fn new(file: R, len: u64, read_until: Instant) -> Self {
        Self {
            file,
            line: Shortened::default(),
            at: 0,
            len,
            read_until: Some(read_until),
        }
    }

    /// The next line; `None` at the end of the file, and where it cannot be read on.
    pub(super) fn next(&mut self) -> Option<Line<'_>> {
        self.line.clear();
        let mut is_begun = false;
        loop {
            if self.read_until.is_some_and(|until| Instant::now() >= until) {
                self.read_until = None;
                let end = self.len.saturating_sub(END_BYTES);
                if self.at < end {
                    self.at = self.file.seek(SeekFrom::Start(end)).ok()?;
                    return Some(Line::Skipped);
                }
            }
            let bytes = match self.file.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            };
            if bytes.is_empty() && !is_begun {
                return None;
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

/// A line of JSON with the ends of its long strings left out. It stays valid JSON.
#[derive(Default)]
struct Shortened {
    bytes: Vec<u8>,
    place: Place,
    /// How long the current string is so far, and whether the rest of it is left out.
    string_len: usize,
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
        let room = MAX_STRING_BYTES.saturating_sub(self.string_len);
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
                && self.string_len >= MAX_STRING_BYTES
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
            let Line::Json(bytes) = line else {
                panic!("skipped again");
            };
            count += 1;
            last = bytes.to_vec();
        }
        assert_eq!(last, b"\"last\"");
        assert!((60..70).contains(&count), "{count}");

        // A file no longer than that end is read whole.
        let mut lines = Lines::new(Cursor::new(b"1\n2"), 3, Instant::now());
        assert!(matches!(lines.next(), Some(Line::Json(b"1"))));
        assert!(matches!(lines.next(), Some(Line::Json(b"2"))));
        assert!(lines.next().is_none());
    }
}

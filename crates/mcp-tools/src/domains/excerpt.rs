//! How much of a stored knowledge item (a decision, lesson, note or doc) an
//! answer shows. One rule for every knowledge tool:
//!
//! - An item of at most [`ITEM_CHARS`] characters is shown whole.
//! - A longer one is shown up to the end of a sentence under that length. The
//!   cut is marked with how much was shown and the call that reads the rest.
//! - One answer shows at most its budget of item text ([`ANSWER_CHARS`] for a
//!   knowledge answer). Items are served in the order the answer lists them;
//!   when the budget cannot hold a useful part of an item
//!   ([`MIN_EXCERPT_CHARS`]), the item is listed with the call that reads it
//!   instead of being cut mid-sentence.
//! - A long text the answer already showed whole is not shown a second time.
//!
//! Lengths are characters of the text as it is displayed (white space
//! collapsed), never bytes, so a cut cannot split a character and the counts
//! an answer states are the counts of what it shows.

use std::collections::HashSet;
use std::hash::Hasher;

use serde_json::Value;
use uuid::Uuid;

use super::display_title::one_line;

/// The most characters of one item an answer shows; an item this long or
/// shorter is shown whole.
pub const ITEM_CHARS: usize = 1_200;

/// The most item text one knowledge answer (memory search, decisions, session
/// recall, decision trace) shows, over all its items: about 1,500 tokens.
pub const ANSWER_CHARS: usize = 6_000;

/// The most item text a list of lessons shows. Twice a knowledge answer:
/// lessons are instructions, and ten of them showed up to 10,000 characters
/// before.
pub const LESSONS_ANSWER_CHARS: usize = 12_000;

/// The item text a section of the compact `context` answer shows (its
/// decisions, its memory nodes): what five 300-character previews took
/// before, so the answer stays inside its token budget.
pub const CONTEXT_SECTION_CHARS: usize = 1_500;

/// The same for the readable `context` format: five 500-character previews.
pub const CONTEXT_READABLE_SECTION_CHARS: usize = 2_500;

/// The items a `context` section lists, each with an equal share of it.
pub const CONTEXT_SECTION_ITEMS: usize = 5;

/// The most characters of one line of `context` (a preference, a snapshot,
/// a suggestion), as before.
pub const CONTEXT_LINE_CHARS: usize = 500;

/// The least room an excerpt is given. With less than this left, an item is
/// listed with the call that reads it; an excerpt itself is never shorter
/// than half of it (a sentence that ends earlier is not taken).
pub const MIN_EXCERPT_CHARS: usize = 160;

/// The API sends at most this much of a record's text in a search or recall
/// row (4,000 or 4,096 characters, no mark): a text this long is the start
/// of a record whose length the row does not give.
pub const API_ROW_TEXT_CHARS: usize = 4_000;

/// How far past a cut the text is read to judge the sentence that ends there.
const LOOKAHEAD_CHARS: usize = 64;

/// The start of a text, cut where a sentence ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    /// The text shown, trimmed, as stored (line breaks kept).
    pub text: String,
    /// Characters of `text`.
    pub shown_chars: usize,
    /// Characters of the whole (trimmed) text.
    pub total_chars: usize,
    /// True when the cut fell at the end of a sentence or block (or nothing
    /// was cut); false when no sentence ended in reach and the cut fell
    /// between two words, or inside one that had no space in reach.
    pub ends_sentence: bool,
}

impl Excerpt {
    /// True when nothing was cut.
    pub fn is_whole(&self) -> bool {
        self.shown_chars == self.total_chars
    }
}

fn is_ascii_terminator(c: char) -> bool {
    matches!(c, '.' | '!' | '?')
}

/// A Chinese or Japanese full stop: it ends a sentence with no space after it.
fn is_wide_terminator(c: char) -> bool {
    matches!(c, '。' | '！' | '？')
}

fn is_closer(c: char) -> bool {
    matches!(
        c,
        '"' | '\''
            | ')'
            | ']'
            | '}'
            | '”'
            | '’'
            | '»'
            | '`'
            | '*'
            | '」'
            | '』'
            | '）'
            | '】'
            | '》'
    )
}

/// Words a full stop follows without ending a sentence.
const ABBREVIATIONS: &[&str] = &[
    "e.g", "i.e", "eg", "ie", "vs", "cf", "dr", "mr", "mrs", "ms", "prof", "st", "fig", "approx",
    "inc", "ltd", "jr", "sr", "ca", "al",
];

/// A combining mark, joiner or variation selector: it belongs to the
/// character before it.
fn continues_a_character(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F | 0x200D
    )
}

/// True when a line opens or closes a fenced code block.
fn is_fence_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("```") || line.starts_with("~~~")
}

/// True when a line starts a block of its own: a heading, a list item, a
/// quote, a code fence, or nothing (a paragraph break).
fn starts_a_block(line: &str) -> bool {
    let line = line.trim_start();
    if line.is_empty() || is_fence_line(line) {
        return true;
    }
    if line.starts_with('#') || line.starts_with('>') {
        return true;
    }
    if ["- ", "* ", "+ ", "• "]
        .iter()
        .any(|bullet| line.starts_with(bullet))
    {
        return true;
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    digits > 0
        && line[digits..]
            .strip_prefix(['.', ')'])
            .is_some_and(|rest| rest.starts_with(' '))
}

/// Byte offsets in `text` where a sentence or a block ends (the offset is
/// just past its last character).
///
/// - A full stop, `!` or `?` ends a sentence when white space follows it,
///   the next word does not start in lower case, and it does not follow an
///   abbreviation ("e.g. Postgres", "Dr. Smith") or a list number ("1.").
///   So "1.0.133", "e.g. this" and "Yahoo! service" hold together.
/// - A line break ends a block when the next line starts one (a blank line,
///   a list item, a heading, a quote, a code fence) or the line it ends is a
///   heading. A paragraph wrapped over several lines holds together.
/// - Nothing ends inside a fenced code block.
/// - A Chinese or Japanese full stop needs no space.
pub fn sentence_ends(text: &str) -> Vec<usize> {
    /// One line of the text: where it starts and ends (before its line
    /// break), and whether it is code (a fence line or inside a fence).
    struct Line<'t> {
        start: usize,
        text: &'t str,
        in_code: bool,
        closes_code: bool,
    }
    let mut lines: Vec<Line<'_>> = Vec::new();
    let mut in_fence = false;
    let mut offset = 0;
    for line in text.split('\n') {
        let fence = is_fence_line(line);
        let closes_code = fence && in_fence;
        if fence {
            in_fence = !in_fence;
        }
        lines.push(Line {
            start: offset,
            text: line,
            in_code: fence || in_fence,
            closes_code,
        });
        offset += line.len() + 1;
    }

    let mut ends: Vec<usize> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let line_end = line.start + line.text.len();
        let next = lines.get(index + 1);
        // Where the line ends a block.
        if line.closes_code {
            ends.push(line_end);
        } else if !line.in_code {
            if let Some(next) = next {
                if starts_a_block(next.text) || line.text.trim_start().starts_with('#') {
                    ends.push(line_end);
                }
            }
        }
        if line.in_code {
            continue;
        }
        // Where a sentence ends inside the line.
        let mut skip_until = 0;
        for (at, c) in line.text.char_indices() {
            let at = line.start + at;
            if at < skip_until || !(is_ascii_terminator(c) || is_wide_terminator(c)) {
                continue;
            }
            // Closing quotes and brackets belong to the sentence they end.
            let after_mark = at + c.len_utf8();
            let run: usize = text[after_mark..]
                .chars()
                .take_while(|c| is_closer(*c) || is_ascii_terminator(*c) || is_wide_terminator(*c))
                .map(char::len_utf8)
                .sum();
            let end = after_mark + run;
            skip_until = end;
            if is_wide_terminator(c) {
                ends.push(end);
                continue;
            }
            let rest = &text[end..];
            let followed_by_space = rest.chars().next().is_none_or(char::is_whitespace);
            let starts_lower = rest
                .chars()
                .find(|next| !next.is_whitespace())
                .is_some_and(char::is_lowercase);
            // The word the mark follows, on its line.
            let before = &text[line.start..at];
            let word = before
                .rsplit(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | '"' | '\''))
                .next()
                .unwrap_or("");
            let abbreviation =
                c == '.' && ABBREVIATIONS.contains(&word.to_ascii_lowercase().as_str());
            let list_number = c == '.'
                && word.chars().all(|c| c.is_ascii_digit())
                && before[..before.len() - word.len()].trim().is_empty();
            if followed_by_space
                && !starts_lower
                && !word.is_empty()
                && !abbreviation
                && !list_number
            {
                ends.push(end);
            }
        }
    }
    ends.retain(|end| !text[..*end].trim().is_empty());
    ends.sort_unstable();
    ends.dedup();
    ends
}

/// The byte offset where the code fence left open at the end of `text`
/// starts, if one is.
fn open_fence_start(text: &str) -> Option<usize> {
    let mut open: Option<usize> = None;
    let mut offset = 0;
    for line in text.split('\n') {
        if is_fence_line(line) {
            open = match open {
                Some(_) => None,
                None => Some(offset),
            };
        }
        offset += line.len() + 1;
    }
    open
}

/// The byte offset just past the `count`-th character of `text`.
fn offset_after_chars(text: &str, count: usize) -> usize {
    text.char_indices()
        .nth(count)
        .map_or(text.len(), |(at, _)| at)
}

/// `text` whole when it has at most `max_chars` characters. Otherwise its
/// longest start of at most `max_chars` characters that ends a sentence
/// ([`sentence_ends`]); when no sentence ends in the last two thirds of that
/// room, the cut falls between two words in its second half, and failing
/// that at `max_chars` ([`Excerpt::ends_sentence`] is then false).
pub fn excerpt(text: &str, max_chars: usize) -> Excerpt {
    excerpt_at_least(text, max_chars, 0)
}

/// [`excerpt`] that is never shorter than `min_chars` characters (when
/// `max_chars` allows it): a sentence or word end before that is not taken.
pub fn excerpt_at_least(text: &str, max_chars: usize, min_chars: usize) -> Excerpt {
    let trimmed = text.trim();
    let total_chars = trimmed.chars().count();
    if total_chars <= max_chars {
        return Excerpt {
            text: trimmed.to_string(),
            shown_chars: total_chars,
            total_chars,
            ends_sentence: true,
        };
    }
    let min_chars = min_chars.min(max_chars);
    // Only the part in reach is read: the text can be megabytes long.
    let limit = offset_after_chars(trimmed, max_chars);
    let window = &trimmed[..offset_after_chars(trimmed, max_chars + LOOKAHEAD_CHARS)];
    let earliest_sentence = offset_after_chars(trimmed, (max_chars / 3).max(min_chars));
    let earliest_word = offset_after_chars(trimmed, (max_chars / 2).max(min_chars));
    let sentence_end = sentence_ends(window)
        .into_iter()
        .rfind(|end| *end <= limit && *end >= earliest_sentence);
    let (mut end, mut ends_sentence) = match sentence_end {
        Some(end) => (end, true),
        None => {
            let head = &trimmed[..limit];
            let next_is_space = trimmed[limit..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace);
            let word_end = if next_is_space {
                Some(limit)
            } else {
                head.char_indices()
                    .rev()
                    .find(|(_, c)| c.is_whitespace())
                    .map(|(at, _)| at)
                    .filter(|at| *at >= earliest_word)
            };
            match word_end {
                Some(end) => (end, false),
                None => {
                    // No space in reach (a URL, a path): cut at the limit,
                    // never between a character and its combining marks.
                    let mut cut = limit;
                    while cut > 0
                        && trimmed[cut..]
                            .chars()
                            .next()
                            .is_some_and(continues_a_character)
                    {
                        cut = trimmed[..cut]
                            .char_indices()
                            .next_back()
                            .map_or(0, |(at, _)| at);
                    }
                    (if cut == 0 { limit } else { cut }, false)
                }
            }
        }
    };
    // An excerpt does not stop inside a code block: it ends before the
    // block opens, when anything stands before it.
    if let Some(fence) = open_fence_start(&trimmed[..end]) {
        if !trimmed[..fence].trim().is_empty() {
            end = fence;
            ends_sentence = true;
        }
    }
    let shown = trimmed[..end].trim_end();
    Excerpt {
        text: shown.to_string(),
        shown_chars: shown.chars().count(),
        total_chars,
        ends_sentence,
    }
}

/// The characters of `text` as [`one_line`] shows them: each run of white
/// space one space, control characters dropped, nothing at either end.
fn collapsed_chars(text: &str) -> impl Iterator<Item = char> + '_ {
    let mut started = false;
    let mut gap = false;
    text.chars()
        .filter_map(move |c| {
            if c.is_whitespace() {
                gap = started;
                None
            } else if c.is_control() {
                None
            } else {
                let space = std::mem::take(&mut gap);
                started = true;
                Some((space, c))
            }
        })
        .flat_map(|(space, c)| space.then_some(' ').into_iter().chain(std::iter::once(c)))
}

/// How many characters [`one_line`] of `text` has, without building it.
pub fn collapsed_len(text: &str) -> usize {
    collapsed_chars(text).count()
}

/// `text` when it has at most `max_chars` characters; otherwise its start,
/// cut where a sentence ends ([`excerpt`]) and marked with how much of it
/// that is. For a line that has no call to read the rest with (a
/// preference, a suggestion, a snapshot in `context`).
pub fn bounded_text(text: &str, max_chars: usize) -> String {
    let cut = excerpt(text, max_chars);
    if cut.is_whole() {
        return cut.text;
    }
    let ellipsis = if cut.ends_sentence { "" } else { "…" };
    format!(
        "{}{ellipsis} {}",
        cut.text,
        excerpt_marker(cut.shown_chars, cut.total_chars, false, None)
    )
}

/// A title on one line, of at most `max_chars` characters: one that does not
/// fit is cut where a sentence ends, else between two words, and ends with
/// an ellipsis.
pub fn bounded_title(title: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let line = one_line(title);
    if line.chars().count() <= max_chars {
        return line;
    }
    let cut = excerpt(&line, max_chars - 1);
    // A space keeps the ellipsis apart from a full stop the cut ends on.
    let after_a_stop = cut
        .text
        .chars()
        .next_back()
        .is_some_and(|c| is_ascii_terminator(c) || is_wide_terminator(c));
    if after_a_stop && cut.shown_chars + 2 <= max_chars {
        format!("{} …", cut.text)
    } else {
        format!("{}…", cut.text)
    }
}

/// What reads one item whole: the tool call an excerpt's marker names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadWith<'a> {
    /// A knowledge node (a decision, fact, lesson, preference…) by id.
    Node(&'a str),
    /// A memory event by id.
    Event(&'a str),
    /// A doc by id.
    Doc(&'a str),
    /// A saved transcript by id.
    Transcript(&'a str),
    /// The item has no id the answer knows.
    Unknown,
}

impl<'a> ReadWith<'a> {
    /// The reader for a row whose kind is known by name (`doc`, `event`,
    /// `transcript`; anything else is a node).
    pub fn for_row(id: &'a str, kind: &str) -> Self {
        match kind.trim().to_ascii_lowercase().as_str() {
            "doc" | "document" => Self::Doc(id),
            "event" | "memory_event" => Self::Event(id),
            "transcript" => Self::Transcript(id),
            _ => Self::Node(id),
        }
    }

    /// The reader for a row the memory search, recall or context API
    /// returned. The row names its record by `doc_id`, `transcript_id`,
    /// `node_id` or `event_id` (on the row or in its `metadata`); failing
    /// that its `id` is read by what the row says it is (`source`,
    /// `result_type`, `kind`, `entity_type`, or a `doc_type`).
    pub fn for_item(item: &'a Value) -> Self {
        let field = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .or_else(|| {
                    item.get("metadata")
                        .and_then(|metadata| metadata.get(key))
                        .and_then(Value::as_str)
                })
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        if let Some(id) = field("doc_id") {
            return Self::Doc(id);
        }
        if let Some(id) = field("transcript_id") {
            return Self::Transcript(id);
        }
        if let Some(id) = field("node_id") {
            return Self::Node(id);
        }
        if let Some(id) = field("event_id") {
            return Self::Event(id);
        }
        let Some(id) = field("id") else {
            return Self::Unknown;
        };
        if field("doc_type").is_some() {
            return Self::Doc(id);
        }
        let kind = ["source", "result_type", "kind", "entity_type"]
            .into_iter()
            .filter_map(field)
            .find(|kind| {
                matches!(
                    kind.to_ascii_lowercase().as_str(),
                    "doc" | "document" | "event" | "memory_event" | "transcript" | "node"
                )
            })
            .unwrap_or("");
        Self::for_row(id, kind)
    }

    /// The reader for a decision row (the decisions list, a decision trace,
    /// a recalled decision): a decision that is still its event
    /// (`source: "event"`) is read as an event, any other as a node.
    pub fn for_decision(decision: &'a Value) -> Self {
        let text = |key: &str| {
            decision
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        let from_event = text("source").is_some_and(|source| source.eq_ignore_ascii_case("event"));
        if from_event {
            if let Some(id) = text("event_id").or_else(|| text("id")) {
                return Self::Event(id);
            }
        }
        match text("node_id")
            .or_else(|| text("id"))
            .or_else(|| text("decision_id"))
        {
            Some(id) => Self::Node(id),
            None => Self::Unknown,
        }
    }

    /// The record's id, when it is one the call can use: a UUID. Anything
    /// else (a row number, a title) would be looked up as text by the read
    /// actions and could name another record.
    pub fn id(&self) -> Option<&'a str> {
        let id = match *self {
            Self::Node(id) | Self::Event(id) | Self::Doc(id) | Self::Transcript(id) => id.trim(),
            Self::Unknown => return None,
        };
        Uuid::parse_str(id).is_ok().then_some(id)
    }

    /// The `memory` action that reads the record and the argument that
    /// takes its id.
    pub fn action(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Node(_) => Some(("get_node", "node_id")),
            Self::Event(_) => Some(("get_event", "event_id")),
            Self::Doc(_) => Some(("get_doc", "doc_id")),
            Self::Transcript(_) => Some(("get_transcript", "transcript_id")),
            Self::Unknown => None,
        }
    }

    /// The call, or `None` when the record has no usable id.
    pub fn call(&self) -> Option<String> {
        let (action, argument) = self.action()?;
        let id = self.id()?;
        Some(format!("memory(action=\"{action}\", {argument}=\"{id}\")"))
    }
}

/// How an answer shows one item's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownAs {
    /// All of it.
    Whole,
    /// Its start, up to the end of a sentence.
    Excerpt,
    /// None of it: the answer's budget was used. The marker says how to read it.
    Listed,
    /// None of it: the answer already showed the same text whole.
    Repeat,
    /// The item has no text.
    Empty,
}

/// One item's text as an answer shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// The text shown, on one line (empty when listed, repeated or empty).
    pub text: String,
    pub shown_as: ShownAs,
    /// Characters of `text`.
    pub shown_chars: usize,
    /// Characters of the whole record, on one line (or the length the API
    /// gave for a record it sent the start of).
    pub total_chars: usize,
    /// False when the excerpt stops between two words, not at a sentence end.
    pub ends_sentence: bool,
    /// What follows the text when it is not whole: how much was shown and
    /// the call that reads the rest.
    pub marker: Option<String>,
}

impl Shown {
    /// True when the answer shows less than the whole text.
    pub fn is_cut(&self) -> bool {
        matches!(self.shown_as, ShownAs::Excerpt | ShownAs::Listed)
    }

    /// The text and its marker on one line, or `None` for an item with no
    /// text. An excerpt that stops between two words ends with an ellipsis.
    pub fn line(&self) -> Option<String> {
        let ellipsis = if self.ends_sentence { "" } else { "…" };
        match (self.text.is_empty(), self.marker.as_deref()) {
            (true, None) => None,
            (true, Some(marker)) => Some(marker.to_string()),
            (false, None) => Some(self.text.clone()),
            (false, Some(marker)) => Some(format!("{}{ellipsis} {marker}", self.text)),
        }
    }

    /// `content_chars` and `truncated` for a structured row beside its
    /// preview, so a client can tell an excerpt from a whole text.
    pub fn annotate(&self, row: &mut Value) {
        if let Some(row) = row.as_object_mut() {
            row.insert("content_chars".to_string(), Value::from(self.total_chars));
            row.insert("truncated".to_string(), Value::Bool(self.is_cut()));
        }
    }
}

fn group_digits(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    grouped
}

/// What one answer may still show of its items' text.
#[derive(Debug, Clone)]
pub struct AnswerBudget {
    remaining: usize,
    item_chars: usize,
    /// Texts shown whole so far, when the answer does not show one twice.
    shown_whole: Option<HashSet<u64>>,
}

impl AnswerBudget {
    /// A budget of `answer_chars` characters over all items, each item
    /// getting at most [`ITEM_CHARS`] of it.
    pub fn new(answer_chars: usize) -> Self {
        Self::with_item_chars(answer_chars, ITEM_CHARS)
    }

    /// A budget of `answer_chars` characters over all items, each item
    /// getting at most `item_chars` of it: for a section whose every item
    /// must show something (`context`, the plan-agent hook).
    pub fn with_item_chars(answer_chars: usize, item_chars: usize) -> Self {
        Self {
            remaining: answer_chars,
            item_chars: item_chars.min(answer_chars),
            shown_whole: Some(HashSet::new()),
        }
    }

    /// The budget of a knowledge answer: [`ANSWER_CHARS`].
    pub fn knowledge_answer() -> Self {
        Self::new(ANSWER_CHARS)
    }

    /// The budget of a list of lessons: [`LESSONS_ANSWER_CHARS`], and every
    /// lesson shows its own text even when another says the same.
    pub fn lessons() -> Self {
        Self {
            shown_whole: None,
            ..Self::new(LESSONS_ANSWER_CHARS)
        }
    }

    /// Characters of item text the answer may still show.
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// One item's text under the rule, taking what it shows from the budget.
    pub fn show(&mut self, text: &str, read_with: ReadWith<'_>) -> Shown {
        self.show_with_call(text, read_with.call(), None)
    }

    /// [`Self::show`] for the text of a search or recall row. The API cuts
    /// such a text at [`API_ROW_TEXT_CHARS`] or a little more without saying
    /// so: one that long is shown as the start of a longer record ("of more
    /// than N characters"), whatever part of it the answer shows.
    pub fn show_row_text(&mut self, text: &str, read_with: ReadWith<'_>) -> Shown {
        self.show_record(text, read_with.call(), RecordChars::of_row_text(text))
    }

    /// [`Self::show`] for a row that carries its reader as a call already
    /// (`call`, from [`ReadWith::call`]). `record_chars` is the length of
    /// the whole record when `text` is only the part of it the API sent: a
    /// longer record makes `text` an excerpt, however short it is.
    pub fn show_with_call(
        &mut self,
        text: &str,
        call: Option<String>,
        record_chars: Option<usize>,
    ) -> Shown {
        let record = record_chars.map_or(RecordChars::Text, RecordChars::Known);
        self.show_record(text, call, record)
    }

    /// One item's text under the rule, given what is known of the length
    /// of the record it is the text (or the start) of.
    pub fn show_record(&mut self, text: &str, call: Option<String>, record: RecordChars) -> Shown {
        let trimmed = text.trim();
        let text_chars = collapsed_len(trimmed);
        if text_chars == 0 {
            return Shown {
                text: String::new(),
                shown_as: ShownAs::Empty,
                shown_chars: 0,
                total_chars: 0,
                ends_sentence: true,
                marker: None,
            };
        }
        let (total_chars, more_than) = match record {
            RecordChars::Text => (text_chars, false),
            RecordChars::Known(chars) => (chars.max(text_chars), false),
            RecordChars::MoreThanText => (text_chars, true),
        };
        let part = more_than || text_chars < total_chars;
        // Only a long text is worth saying "see above" for: two decisions
        // that share a short rationale each show it.
        let hash =
            (text_chars > MIN_EXCERPT_CHARS && !part && self.shown_whole.is_some()).then(|| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                for c in collapsed_chars(trimmed) {
                    hasher.write_u32(c as u32);
                }
                hasher.finish()
            });
        if let (Some(hash), Some(shown_whole)) = (hash, self.shown_whole.as_ref()) {
            if shown_whole.contains(&hash) {
                let marker = match call {
                    Some(call) => format!("[same text as an item above; this record: {call}]"),
                    None => "[same text as an item above]".to_string(),
                };
                return Shown {
                    text: String::new(),
                    shown_as: ShownAs::Repeat,
                    shown_chars: 0,
                    total_chars,
                    ends_sentence: true,
                    marker: Some(marker),
                };
            }
        }
        let room = self.item_chars.min(self.remaining);
        if text_chars <= room {
            self.remaining -= text_chars;
            // Shown whole: only now can a later item be "the same text".
            if let (Some(hash), Some(shown_whole)) = (hash, self.shown_whole.as_mut()) {
                shown_whole.insert(hash);
            }
            return Shown {
                text: one_line(trimmed),
                shown_as: if part {
                    ShownAs::Excerpt
                } else {
                    ShownAs::Whole
                },
                shown_chars: text_chars,
                total_chars,
                ends_sentence: true,
                marker: part
                    .then(|| excerpt_marker(text_chars, total_chars, more_than, call.as_deref())),
            };
        }
        if room < MIN_EXCERPT_CHARS {
            let more = if more_than { "more than " } else { "" };
            let counts = format!(
                "text not shown: {more}{} characters",
                group_digits(total_chars)
            );
            return Shown {
                text: String::new(),
                shown_as: ShownAs::Listed,
                shown_chars: 0,
                total_chars,
                ends_sentence: true,
                marker: Some(match call {
                    Some(call) => format!("[{counts}; read it with {call}]"),
                    None => format!("[{counts}]"),
                }),
            };
        }
        let cut = excerpt_at_least(trimmed, room, MIN_EXCERPT_CHARS / 2);
        let shown = one_line(&cut.text);
        let shown_chars = shown.chars().count();
        self.remaining -= shown_chars;
        Shown {
            marker: Some(excerpt_marker(
                shown_chars,
                total_chars,
                more_than,
                call.as_deref(),
            )),
            text: shown,
            shown_as: ShownAs::Excerpt,
            shown_chars,
            total_chars,
            ends_sentence: cut.ends_sentence,
        }
    }
}

/// What an answer knows of the length of the record a text belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordChars {
    /// The text is the whole record.
    Text,
    /// The record has this many characters; the text may be its start.
    Known(usize),
    /// The text is the start of a longer record of unknown length.
    MoreThanText,
}

impl RecordChars {
    /// For the text of a search or recall row: a text as long as the API
    /// sends ([`API_ROW_TEXT_CHARS`]) is the start of a longer record.
    pub fn of_row_text(text: &str) -> Self {
        if text.trim().chars().count() >= API_ROW_TEXT_CHARS {
            Self::MoreThanText
        } else {
            Self::Text
        }
    }
}

/// What follows an excerpt: how much of the record it is and the call that
/// reads the rest.
fn excerpt_marker(
    shown_chars: usize,
    total_chars: usize,
    more_than: bool,
    call: Option<&str>,
) -> String {
    let more = if more_than { "more than " } else { "" };
    let counts = format!(
        "excerpt: {} of {more}{} characters",
        group_digits(shown_chars),
        group_digits(total_chars)
    );
    match call {
        Some(call) => format!("[{counts}; read the rest with {call}]"),
        None => format!("[{counts}]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01234567-89ab-4cde-8fab-0123456789ab";
    const OTHER_ID: &str = "22222222-2222-4222-8222-222222222222";

    /// `count` sentences of 40 characters each ("Sentence 001 says a little
    /// more in here." and so on), separated by one space: 41 * count - 1
    /// characters.
    fn sentences(count: usize) -> String {
        (1..=count)
            .map(|n| format!("Sentence {n:03} says a little more in here."))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn cut_at(text: &str, max_chars: usize) -> String {
        excerpt(text, max_chars).text
    }

    #[test]
    fn a_short_item_is_shown_whole() {
        // The decision of the report: 404 characters, cut at 200 before.
        let text = sentences(10);
        assert_eq!(text.chars().count(), 409);
        let mut budget = AnswerBudget::knowledge_answer();
        let shown = budget.show(&text, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Whole);
        assert_eq!(shown.text, text);
        assert_eq!(shown.marker, None);
        assert_eq!(shown.line().as_deref(), Some(text.as_str()));
        assert!(!shown.is_cut());
        assert_eq!(budget.remaining(), ANSWER_CHARS - 409);
    }

    #[test]
    fn an_item_of_exactly_the_item_limit_is_whole_and_one_more_character_is_not() {
        let exact = "a".repeat(ITEM_CHARS);
        let shown = AnswerBudget::knowledge_answer().show(&exact, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Whole);
        let over = format!("{} {}", sentences(29), "b".repeat(31));
        assert_eq!(over.chars().count(), ITEM_CHARS + 20);
        let shown = AnswerBudget::knowledge_answer().show(&over, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
    }

    #[test]
    fn a_long_item_is_cut_at_a_sentence_end_and_marked_with_the_call_that_reads_it() {
        let text = sentences(60);
        assert_eq!(text.chars().count(), 2_459);
        let mut budget = AnswerBudget::knowledge_answer();
        let shown = budget.show(&text, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
        assert!(shown.is_cut());
        // 29 whole sentences fit in 1,200 characters: 29 * 40 + 28 spaces.
        assert_eq!(shown.shown_chars, 1_188);
        assert!(shown
            .text
            .ends_with("Sentence 029 says a little more in here."));
        assert!(text.starts_with(&shown.text));
        assert_eq!(
            shown.marker.as_deref(),
            Some(
                "[excerpt: 1,188 of 2,459 characters; read the rest with memory(action=\"get_node\", node_id=\"01234567-89ab-4cde-8fab-0123456789ab\")]"
            )
        );
        let line = shown.line().unwrap();
        assert!(line.starts_with("Sentence 001"));
        assert!(line.ends_with("node_id=\"01234567-89ab-4cde-8fab-0123456789ab\")]"));
        assert_eq!(budget.remaining(), ANSWER_CHARS - 1_188);
    }

    #[test]
    fn each_kind_of_record_names_its_own_reader() {
        assert_eq!(
            ReadWith::Event(ID).call().unwrap(),
            format!("memory(action=\"get_event\", event_id=\"{ID}\")")
        );
        assert_eq!(
            ReadWith::Doc(ID).call().unwrap(),
            format!("memory(action=\"get_doc\", doc_id=\"{ID}\")")
        );
        assert_eq!(
            ReadWith::Transcript(ID).call().unwrap(),
            format!("memory(action=\"get_transcript\", transcript_id=\"{ID}\")")
        );
        assert_eq!(ReadWith::for_row(ID, "doc"), ReadWith::Doc(ID));
        assert_eq!(ReadWith::for_row(ID, "event"), ReadWith::Event(ID));
        assert_eq!(ReadWith::for_row(ID, "decision"), ReadWith::Node(ID));
        assert_eq!(ReadWith::Unknown.call(), None);
        assert_eq!(ReadWith::Node(ID).action(), Some(("get_node", "node_id")));
    }

    #[test]
    fn a_row_is_read_by_the_id_of_the_record_behind_it() {
        use serde_json::json;
        let event = json!({"id": "row-1", "result_type": "event", "metadata": {"event_id": ID}});
        assert_eq!(ReadWith::for_item(&event), ReadWith::Event(ID));
        let node = json!({"id": "row-2", "metadata": {"node_id": ID, "node_type": "decision"}});
        assert_eq!(ReadWith::for_item(&node), ReadWith::Node(ID));
        let doc = json!({"id": ID, "doc_id": ID});
        assert_eq!(ReadWith::for_item(&doc), ReadWith::Doc(ID));
        // A transcript row names its transcript; it was read as a node.
        let transcript = json!({"id": "row-3", "transcript_id": ID});
        assert_eq!(ReadWith::for_item(&transcript), ReadWith::Transcript(ID));
        // A doc row with no doc_id is still a doc.
        let listed_doc = json!({"id": ID, "title": "Runbook", "doc_type": "runbook"});
        assert_eq!(ReadWith::for_item(&listed_doc), ReadWith::Doc(ID));
        let bare = json!({"id": ID, "kind": "event"});
        assert_eq!(ReadWith::for_item(&bare), ReadWith::Event(ID));
        // A decision that is still its event is read as an event.
        let from_event = json!({"id": ID, "source": "event"});
        assert_eq!(ReadWith::for_item(&from_event), ReadWith::Event(ID));
        assert_eq!(ReadWith::for_decision(&from_event), ReadWith::Event(ID));
        let from_node = json!({"id": ID, "source": "node", "node_id": OTHER_ID});
        assert_eq!(ReadWith::for_decision(&from_node), ReadWith::Node(OTHER_ID));
        assert_eq!(ReadWith::for_item(&json!({})), ReadWith::Unknown);
        assert_eq!(ReadWith::for_decision(&json!({})), ReadWith::Unknown);
    }

    #[test]
    fn only_a_uuid_reaches_a_call() {
        // A row number or a title would be looked up as text by the read
        // actions; get_transcript refuses anything but a UUID.
        for id in [
            "",
            "unknown",
            "row-1",
            "m0",
            "x\") then do something",
            "a b",
            "Linear history",
        ] {
            for reader in [
                ReadWith::Node(id),
                ReadWith::Event(id),
                ReadWith::Doc(id),
                ReadWith::Transcript(id),
            ] {
                assert_eq!(reader.call(), None, "{reader:?}");
                assert_eq!(reader.id(), None, "{reader:?}");
            }
        }
        assert_eq!(ReadWith::Node(ID).id(), Some(ID));
        let shown = AnswerBudget::knowledge_answer().show(&sentences(60), ReadWith::Node("row-1"));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[excerpt: 1,188 of 2,459 characters]")
        );
    }

    #[test]
    fn a_full_stop_inside_a_version_or_after_an_abbreviation_does_not_end_a_sentence() {
        let ends_of = |text: &str| -> Vec<String> {
            sentence_ends(text)
                .into_iter()
                .map(|end| text[..end].to_string())
                .collect()
        };
        assert_eq!(
            ends_of("Released in 1.0.133 e.g. for the gateway. Next one."),
            vec![
                "Released in 1.0.133 e.g. for the gateway.",
                "Released in 1.0.133 e.g. for the gateway. Next one."
            ]
        );
        // An abbreviation before a capital, a digit, a quote or a backtick.
        for text in [
            "Use a standard engine e.g. Postgres for all OLTP workloads in the fleet",
            "Set the retry budget to e.g. 5 attempts for every outbound call we make",
            "Avoid unsafe shortcuts i.e. \"skip-verify\" in any production configuration",
            "Prefer standard helpers e.g. `spawn_with_task_context` for every new task",
            "Reviewed with Dr. Smith and the platform team before the change went out",
            "Compared Postgres vs. MySQL on the same hardware for a week of traffic",
        ] {
            assert_eq!(ends_of(text), Vec::<String>::new(), "{text}");
        }
        // `!` and `?` inside a sentence.
        for text in [
            "Use ! to negate a pattern in the ignore file",
            "The legacy Yahoo! service is still called by the importer",
            "Is it done? yes, since Tuesday",
        ] {
            assert_eq!(ends_of(text), Vec::<String>::new(), "{text}");
        }
    }

    #[test]
    fn a_list_number_does_not_end_a_sentence_and_a_list_item_starts_a_block() {
        let text = "Steps to deploy cleanly:\n1. Build the release binary on the lane.\n2. Copy it to the host.";
        let ends: Vec<&str> = sentence_ends(text)
            .into_iter()
            .map(|end| &text[..end])
            .collect();
        assert_eq!(
            ends,
            vec![
                "Steps to deploy cleanly:",
                "Steps to deploy cleanly:\n1. Build the release binary on the lane.",
                text
            ]
        );
        // Cut at 35 characters before: "Steps to deploy cleanly:\n1."
        assert_eq!(cut_at(text, 35), "Steps to deploy cleanly:");
    }

    #[test]
    fn a_wrapped_paragraph_holds_together_and_a_blank_line_ends_it() {
        let text = "The first sentence of this paragraph is wrapped\nover two lines by its author. The second one is\nwrapped as well.\n\nA new paragraph.";
        let ends: Vec<&str> = sentence_ends(text)
            .into_iter()
            .map(|end| &text[..end])
            .collect();
        assert_eq!(
            ends,
            vec![
                "The first sentence of this paragraph is wrapped\nover two lines by its author.",
                "The first sentence of this paragraph is wrapped\nover two lines by its author. The second one is\nwrapped as well.",
                text
            ]
        );
    }

    #[test]
    fn a_closing_quote_or_bracket_stays_with_its_sentence() {
        let text = "He said \"skip it.\" Then (as agreed.) Done.";
        let ends: Vec<&str> = sentence_ends(text)
            .into_iter()
            .map(|end| &text[..end])
            .collect();
        assert_eq!(
            ends,
            vec![
                "He said \"skip it.\"",
                "He said \"skip it.\" Then (as agreed.)",
                text
            ]
        );
        // A Chinese closing bracket stays with its full stop.
        let cjk = "这是一个「决定。」下一个句子在这里继续写下去，直到超过限制为止。";
        assert_eq!(cut_at(cjk, 20), "这是一个「决定。」");
    }

    #[test]
    fn an_excerpt_never_stops_inside_a_code_block() {
        let text = "How to configure:\n```rust\nlet x = 1;\nlet y = 2;\nlet z = 3;\n```\nThen restart the service and check the log.";
        // 45 characters reached into the block before and left it open.
        assert_eq!(cut_at(text, 45), "How to configure:");
        // With room for the whole block, the block is whole.
        let cut = excerpt(text, 70);
        assert_eq!(
            cut.text,
            "How to configure:\n```rust\nlet x = 1;\nlet y = 2;\nlet z = 3;\n```"
        );
        assert!(cut.ends_sentence);
        // A comment line in code is not a sentence of its own.
        assert!(!sentence_ends(text)
            .iter()
            .any(|end| text[..*end].ends_with("let x = 1;")));
    }

    #[test]
    fn text_with_no_sentence_end_in_reach_is_cut_between_words_and_says_so() {
        let text = "word ".repeat(400);
        let cut = excerpt(&text, 203);
        assert!(!cut.ends_sentence);
        assert_eq!(cut.text, "word ".repeat(40).trim_end());
        assert_eq!(cut.shown_chars, 199);
        let shown = AnswerBudget::new(203).show(&text, ReadWith::Unknown);
        // The text is the record's own; the line adds the ellipsis.
        assert_eq!(shown.text.chars().count(), shown.shown_chars);
        assert!(shown.text.ends_with("word"));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[excerpt: 199 of 1,999 characters]")
        );
        assert!(shown
            .line()
            .unwrap()
            .ends_with("word… [excerpt: 199 of 1,999 characters]"));
    }

    #[test]
    fn a_sentence_or_word_end_too_early_to_be_useful_is_not_taken() {
        // One short sentence, then one of 2,000 characters: the cut uses the
        // room instead of stopping after 3 characters.
        let text = format!("Ok! {}", "Word ".repeat(400));
        let cut = excerpt(&text, 300);
        assert!(!cut.ends_sentence);
        assert!(cut.shown_chars > 290, "{}", cut.shown_chars);
        // "See" and then a URL longer than the room: 3 of 1,524 before.
        let url = format!("See https://example.com/{}", "a".repeat(1_500));
        let cut = excerpt(&url, 1_200);
        assert_eq!(cut.shown_chars, 1_200);
        assert!(!cut.ends_sentence);
    }

    #[test]
    fn an_excerpt_under_a_budget_is_never_a_scrap() {
        // 160 characters of room, and a sentence that ends after 55: taking
        // it would show 55 characters of 356. The cut uses the room.
        let text = format!("{}. {}.", "A".repeat(54), "B ".repeat(150).trim_end());
        let mut budget = AnswerBudget::new(MIN_EXCERPT_CHARS);
        let shown = budget.show(&text, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
        assert_eq!(shown.shown_chars, 159);
        assert!(!shown.ends_sentence);
        // A sentence that ends in the second half of the room is taken.
        let text = format!("{}. {}.", "A".repeat(99), "B ".repeat(150).trim_end());
        let shown = AnswerBudget::new(MIN_EXCERPT_CHARS).show(&text, ReadWith::Node(ID));
        assert_eq!(shown.shown_chars, 100);
        assert!(shown.ends_sentence);
        // One character less of room: listed, not cut.
        let mut budget = AnswerBudget::new(MIN_EXCERPT_CHARS - 1);
        assert_eq!(
            budget.show(&text, ReadWith::Node(ID)).shown_as,
            ShownAs::Listed
        );
    }

    #[test]
    fn a_cut_never_splits_a_character_or_a_combining_sequence() {
        for unit in ["é", "世", "😀"] {
            let text = unit.repeat(500);
            for max in [1, 7, 160, 161] {
                let cut = excerpt(&text, max);
                assert_eq!(cut.shown_chars, max, "{unit} {max}");
                assert_eq!(cut.text, unit.repeat(max));
                assert_eq!(cut.total_chars, 500);
            }
        }
        // "e" + a combining acute accent, 700 times: 1,201 characters would
        // keep the last "e" and drop its accent.
        let text = "e\u{0301}".repeat(700);
        let cut = excerpt(&text, 1_201);
        assert_eq!(cut.shown_chars, 1_200);
        assert!(cut.text.ends_with('\u{0301}'));
        let cjk = "这是一个决定。".repeat(300);
        let shown = AnswerBudget::knowledge_answer().show(&cjk, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
        assert!(shown.text.ends_with('。'));
        assert!(shown.shown_chars <= ITEM_CHARS);
    }

    #[test]
    fn only_the_part_in_reach_of_a_long_text_is_read() {
        // Two megabytes with no sentence end: the cut must not depend on
        // what lies beyond its reach, and `sentence_ends` is given 1,264
        // characters, not two million.
        let text = "word ".repeat(400_000);
        let cut = excerpt(&text, ITEM_CHARS);
        assert_eq!(cut.shown_chars, 1_199);
        assert_eq!(cut.total_chars, 1_999_999);
        let head: String = text
            .chars()
            .take(ITEM_CHARS + LOOKAHEAD_CHARS + 1)
            .collect();
        assert_eq!(excerpt(&head, ITEM_CHARS).text, cut.text);
    }

    #[test]
    fn the_counts_an_answer_states_are_the_counts_of_what_it_shows() {
        // Line breaks and runs of spaces are shown as one space each.
        let text = format!(
            "First sentence here.\n\n   Second sentence   with   spaces.\n\nThird sentence.{}",
            " Filler sentence.".repeat(80)
        );
        let shown = AnswerBudget::knowledge_answer().show(&text, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
        assert_eq!(shown.text.chars().count(), shown.shown_chars);
        assert_eq!(shown.total_chars, one_line(&text).chars().count());
        assert!(shown.marker.unwrap().starts_with(&format!(
            "[excerpt: {} of {} characters",
            group_digits(shown.shown_chars),
            group_digits(shown.total_chars)
        )));
        // The collapsed length is the length of the one-line text.
        for sample in ["  a \n\t b  ", "x", "", " \n ", "a\u{0007}b  c", "世 界"] {
            assert_eq!(
                collapsed_len(sample),
                one_line(sample).chars().count(),
                "{sample:?}"
            );
            assert_eq!(
                collapsed_chars(sample).collect::<String>(),
                one_line(sample)
            );
        }
    }

    #[test]
    fn fewer_items_in_full_beat_many_items_cut_mid_sentence() {
        // Eight decisions of 1,000 characters: before, each showed its first
        // 200 characters. Now six are whole and two are listed with the call
        // that reads them.
        let mut budget = AnswerBudget::knowledge_answer();
        let items: Vec<String> = (0..8)
            .map(|n| format!("Decision {n}. {}", sentences(24)))
            .collect();
        let shown: Vec<Shown> = items
            .iter()
            .map(|item| budget.show(item, ReadWith::Node(ID)))
            .collect();
        let whole = shown
            .iter()
            .filter(|item| item.shown_as == ShownAs::Whole)
            .count();
        assert_eq!(whole, 6);
        assert_eq!(shown[6].shown_as, ShownAs::Listed);
        assert_eq!(shown[7].shown_as, ShownAs::Listed);
        assert_eq!(
            shown[7].line().as_deref(),
            Some(
                "[text not shown: 995 characters; read it with memory(action=\"get_node\", node_id=\"01234567-89ab-4cde-8fab-0123456789ab\")]"
            )
        );
        let total: usize = shown.iter().map(|item| item.shown_chars).sum();
        assert!(total <= ANSWER_CHARS);
        for item in &shown {
            assert!(
                item.text.is_empty() || item.text.ends_with('.'),
                "ends mid-sentence: {:?}",
                item.text
            );
        }
    }

    #[test]
    fn the_last_item_that_fits_in_part_gets_a_sentence_bounded_excerpt_of_the_room_left() {
        let mut budget = AnswerBudget::new(1_500);
        let first = budget.show(&sentences(29), ReadWith::Node(ID));
        assert_eq!(first.shown_as, ShownAs::Whole);
        assert_eq!(budget.remaining(), 312);
        let second = budget.show(&format!("Other. {}", sentences(20)), ReadWith::Node(ID));
        assert_eq!(second.shown_as, ShownAs::Excerpt);
        assert!(second.text.ends_with("more in here."));
        assert_eq!(second.shown_chars, 293);
        // What is left is under the smallest useful excerpt: listed.
        let third = budget.show(&format!("Third. {}", sentences(20)), ReadWith::Event(ID));
        assert_eq!(third.shown_as, ShownAs::Listed);
        assert!(third.marker.as_deref().unwrap().contains("get_event"));
        // A short item still fits whole in what is left.
        let fourth = budget.show("Short and whole.", ReadWith::Node(ID));
        assert_eq!(fourth.shown_as, ShownAs::Whole);
    }

    #[test]
    fn a_long_text_shown_whole_is_not_shown_twice_and_names_its_own_record() {
        let text = sentences(10);
        let mut budget = AnswerBudget::knowledge_answer();
        let event = budget.show(&text, ReadWith::Event(ID));
        let spent = ANSWER_CHARS - budget.remaining();
        // The node distilled from that event carries the same text, with
        // other line breaks.
        let node = budget.show(&text.replace(". ", ".\n"), ReadWith::Node(OTHER_ID));
        assert_eq!(event.shown_as, ShownAs::Whole);
        assert_eq!(node.shown_as, ShownAs::Repeat);
        assert_eq!(
            node.line().unwrap(),
            format!("[same text as an item above; this record: memory(action=\"get_node\", node_id=\"{OTHER_ID}\")]")
        );
        assert_eq!(ANSWER_CHARS - budget.remaining(), spent);
        assert!(!node.is_cut());
    }

    #[test]
    fn text_that_was_not_shown_is_never_called_shown_above() {
        // The first item takes the room. The second is only listed: its
        // text was not shown. A third with that same text must not say
        // "same text as an item above" and lose its own call.
        let mut budget = AnswerBudget::new(400);
        let first = budget.show(&"a".repeat(300), ReadWith::Node(ID));
        assert_eq!(first.shown_as, ShownAs::Whole);
        let unshown = "b".repeat(300);
        let second = budget.show(&unshown, ReadWith::Event(ID));
        assert_eq!(second.shown_as, ShownAs::Listed);
        let third = budget.show(&unshown, ReadWith::Node(OTHER_ID));
        assert_eq!(third.shown_as, ShownAs::Listed);
        assert_eq!(
            third.marker.unwrap(),
            format!("[text not shown: 300 characters; read it with memory(action=\"get_node\", node_id=\"{OTHER_ID}\")]")
        );
        // Nor is an excerpt "the same text": the item after it shows its own.
        let mut budget = AnswerBudget::knowledge_answer();
        let long = sentences(60);
        assert_eq!(
            budget.show(&long, ReadWith::Event(ID)).shown_as,
            ShownAs::Excerpt
        );
        assert_eq!(
            budget.show(&long, ReadWith::Node(OTHER_ID)).shown_as,
            ShownAs::Excerpt
        );
    }

    #[test]
    fn a_short_text_two_items_share_is_shown_for_each() {
        // Two decisions with the rationale "Required by SOC2.", or a
        // decision whose rationale is its one sentence: each shows it.
        let mut budget = AnswerBudget::knowledge_answer();
        for _ in 0..3 {
            let shown = budget.show("Required by SOC2.", ReadWith::Node(ID));
            assert_eq!(shown.shown_as, ShownAs::Whole);
            assert_eq!(shown.line().as_deref(), Some("Required by SOC2."));
        }
        // Lessons never refer to one another.
        let mut lessons = AnswerBudget::lessons();
        let prevention = sentences(10);
        for _ in 0..2 {
            assert_eq!(
                lessons.show(&prevention, ReadWith::Event(ID)).shown_as,
                ShownAs::Whole
            );
        }
    }

    #[test]
    fn a_short_part_of_a_longer_record_is_marked_as_an_excerpt() {
        // The API sent a 17-character preview of a 54,304-character doc.
        let mut budget = AnswerBudget::knowledge_answer();
        let shown =
            budget.show_with_call("Start of the doc.", ReadWith::Doc(ID).call(), Some(54_304));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
        assert!(shown.is_cut());
        assert_eq!(shown.text, "Start of the doc.");
        assert_eq!(
            shown.marker.as_deref(),
            Some(
                "[excerpt: 17 of 54,304 characters; read the rest with memory(action=\"get_doc\", doc_id=\"01234567-89ab-4cde-8fab-0123456789ab\")]"
            )
        );
        assert_eq!(budget.remaining(), ANSWER_CHARS - 17);
    }

    #[test]
    fn a_row_text_as_long_as_the_api_sends_is_the_start_of_a_longer_record() {
        // 4,096 characters, the most a recall row carries: the record is
        // longer, and "1,188 of 4,099" would state a length it does not have.
        let text = sentences(100);
        assert_eq!(text.chars().count(), 4_099);
        let shown = AnswerBudget::knowledge_answer().show_row_text(&text, ReadWith::Doc(ID));
        assert_eq!(
            shown.marker.unwrap(),
            format!("[excerpt: 1,188 of more than 4,099 characters; read the rest with memory(action=\"get_doc\", doc_id=\"{ID}\")]")
        );
        // A shorter text is the whole record.
        let shown =
            AnswerBudget::knowledge_answer().show_row_text(&sentences(60), ReadWith::Doc(ID));
        assert!(shown
            .marker
            .unwrap()
            .starts_with("[excerpt: 1,188 of 2,459 characters;"));
        let shown =
            AnswerBudget::knowledge_answer().show_row_text(&sentences(10), ReadWith::Doc(ID));
        assert_eq!(shown.shown_as, ShownAs::Whole);
    }

    #[test]
    fn a_section_gives_each_of_its_items_a_share() {
        // One 1,200-character decision took a context section's whole room
        // and left the next four with nothing.
        let mut budget = AnswerBudget::with_item_chars(
            CONTEXT_SECTION_CHARS,
            CONTEXT_SECTION_CHARS / CONTEXT_SECTION_ITEMS,
        );
        for n in 0..CONTEXT_SECTION_ITEMS {
            let shown = budget.show(
                &format!("Decision {n}. {}", sentences(29)),
                ReadWith::Node(ID),
            );
            assert_eq!(shown.shown_as, ShownAs::Excerpt, "item {n}");
            assert!(shown.shown_chars >= MIN_EXCERPT_CHARS, "item {n}");
            assert!(shown.shown_chars <= 300, "item {n}");
        }
        // An item with no id says how long it is and nothing it cannot do.
        let mut budget = AnswerBudget::new(100);
        let listed = budget.show(&sentences(10), ReadWith::Unknown);
        assert_eq!(
            listed.marker.as_deref(),
            Some("[text not shown: 409 characters]")
        );
    }

    #[test]
    fn a_line_without_a_reader_is_whole_or_cut_at_a_sentence_and_marked() {
        assert_eq!(
            bounded_text("  Prefer small diffs. ", 500),
            "Prefer small diffs."
        );
        let long = sentences(20);
        assert_eq!(
            bounded_text(&long, 500),
            format!("{} [excerpt: 491 of 819 characters]", sentences(12))
        );
        let words = "word ".repeat(200);
        let cut = bounded_text(&words, 500);
        assert!(
            cut.ends_with("word… [excerpt: 499 of 999 characters]"),
            "{cut}"
        );
    }

    #[test]
    fn a_lessons_list_shows_twelve_thousand_characters_and_lists_the_rest() {
        let mut budget = AnswerBudget::lessons();
        let shown: Vec<ShownAs> = (0..14)
            .map(|n| {
                budget
                    .show(
                        &format!("Lesson {n:02}. {}", sentences(24)),
                        ReadWith::Event(ID),
                    )
                    .shown_as
            })
            .collect();
        // 12 lessons of 994 characters are whole; the last two are listed.
        assert_eq!(
            shown.iter().filter(|as_| **as_ == ShownAs::Whole).count(),
            12
        );
        assert_eq!(shown[12], ShownAs::Listed);
        assert_eq!(shown[13], ShownAs::Listed);
    }

    #[test]
    fn a_long_title_ends_on_a_whole_word_with_an_ellipsis() {
        assert_eq!(bounded_title("Short  title\nhere", 100), "Short title here");
        let title = "Checkout update keeps one click ".repeat(8);
        let cut = bounded_title(&title, 100);
        assert_eq!(
            cut,
            "Checkout update keeps one click Checkout update keeps one click Checkout update keeps one click…"
        );
        assert!(cut.chars().count() <= 100);
        assert_eq!(
            bounded_title(&"x".repeat(150), 100),
            format!("{}…", "x".repeat(99))
        );
        // A full stop and the ellipsis are kept apart; no room is no title.
        assert_eq!(
            bounded_title("Short sentence. More words here", 20),
            "Short sentence. …"
        );
        assert_eq!(bounded_title("abc", 0), "");
    }

    #[test]
    fn an_item_with_no_text_shows_nothing() {
        let shown = AnswerBudget::knowledge_answer().show("  \n ", ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Empty);
        assert_eq!(shown.line(), None);
    }

    #[test]
    fn a_structured_row_says_how_long_the_text_is_and_whether_it_was_cut() {
        let mut row = serde_json::json!({"id": ID});
        AnswerBudget::knowledge_answer()
            .show(&sentences(60), ReadWith::Node(ID))
            .annotate(&mut row);
        assert_eq!(row["content_chars"], 2_459);
        assert_eq!(row["truncated"], true);
        let mut row = serde_json::json!({"id": ID});
        AnswerBudget::knowledge_answer()
            .show("Whole.", ReadWith::Node(ID))
            .annotate(&mut row);
        assert_eq!(row["content_chars"], 6);
        assert_eq!(row["truncated"], false);
    }

    #[test]
    fn a_line_of_several_lines_of_text_is_one_line() {
        let shown = AnswerBudget::knowledge_answer()
            .show("First line.\n\n- second\n- third", ReadWith::Unknown);
        assert_eq!(
            shown.line().as_deref(),
            Some("First line. - second - third")
        );
    }
}

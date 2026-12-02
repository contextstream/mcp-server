//! How much of a stored knowledge item (a decision, lesson, note or doc) an
//! answer shows. One rule for every knowledge tool:
//!
//! - An item of at most [`ITEM_CHARS`] characters is shown whole.
//! - A longer one is shown up to the end of a sentence under that length. The
//!   cut is marked with how much was shown and the call that reads the rest.
//! - One answer shows at most its budget of item text ([`ANSWER_CHARS`] for a
//!   knowledge answer). Items are served in the order the answer lists them;
//!   when the budget cannot hold a useful part of an item, the item is listed
//!   with the call that reads it instead of being cut mid-sentence.
//! - Text an answer already showed is not shown a second time.
//!
//! Lengths are in characters, never bytes, so a cut cannot split a character.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use serde_json::Value;

use super::display_title::one_line;

/// The most characters of one item an answer shows; an item this long or
/// shorter is shown whole.
pub const ITEM_CHARS: usize = 1_200;

/// The most item text one knowledge answer (memory search, decisions, session
/// recall, lessons) shows, over all its items: about 1,500 tokens.
pub const ANSWER_CHARS: usize = 6_000;

/// The item text a section of the compact `context` answer shows (its
/// decisions, its memory nodes): what five 300-character previews took
/// before, so the answer stays inside its token budget.
pub const CONTEXT_SECTION_CHARS: usize = 1_500;

/// The same for the readable `context` format: five 500-character previews.
pub const CONTEXT_READABLE_SECTION_CHARS: usize = 2_500;

/// The most characters of one line of `context` (a preference, a snapshot,
/// a suggestion), as before.
pub const CONTEXT_LINE_CHARS: usize = 500;

/// The shortest excerpt worth showing. With less room than this left, an item
/// is listed with the call that reads it.
pub const MIN_EXCERPT_CHARS: usize = 160;

/// The start of a text, cut where a sentence ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    /// The text shown, trimmed.
    pub text: String,
    /// Characters of `text`.
    pub shown_chars: usize,
    /// Characters of the whole (trimmed) text.
    pub total_chars: usize,
    /// True when the cut fell at the end of a sentence or line (or nothing
    /// was cut); false when no sentence ended early enough and the cut fell
    /// between two words.
    pub ends_sentence: bool,
}

impl Excerpt {
    /// True when nothing was cut.
    pub fn is_whole(&self) -> bool {
        self.shown_chars == self.total_chars
    }
}

fn is_sentence_terminator(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '。' | '！' | '？')
}

fn is_closer(c: char) -> bool {
    matches!(c, '"' | '\'' | ')' | ']' | '”' | '’' | '»' | '`' | '*')
}

/// Byte offsets in `text` where a sentence or a line ends (the offset is just
/// past its last character). A full stop ends a sentence when white space
/// follows it and the next word does not start in lower case, so "e.g. this"
/// and "1.0.133" do not count. A Chinese or Japanese full stop needs no space.
pub fn sentence_ends(text: &str) -> Vec<usize> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut ends = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let (at, c) = chars[i];
        if c == '\n' {
            if !text[..at].trim().is_empty() && ends.last() != Some(&at) {
                ends.push(at);
            }
            i += 1;
            continue;
        }
        if is_sentence_terminator(c) {
            // Closing quotes and brackets belong to the sentence they end.
            let mut j = i + 1;
            while j < chars.len() && (is_closer(chars[j].1) || is_sentence_terminator(chars[j].1)) {
                j += 1;
            }
            let end = chars.get(j).map_or(text.len(), |(at, _)| *at);
            // Chinese and Japanese put no space after a full stop.
            let wide = matches!(c, '。' | '！' | '？');
            let followed_by_space =
                wide || chars.get(j).is_none_or(|(_, next)| next.is_whitespace());
            let next_word = chars[j.min(chars.len())..]
                .iter()
                .map(|(_, next)| *next)
                .find(|next| !next.is_whitespace());
            let starts_lower = c == '.' && next_word.is_some_and(char::is_lowercase);
            if followed_by_space && !starts_lower && ends.last() != Some(&end) {
                ends.push(end);
            }
            i = j.max(i + 1);
            continue;
        }
        i += 1;
    }
    ends
}

/// `text` whole when it has at most `max_chars` characters. Otherwise its
/// longest start of at most `max_chars` characters that ends a sentence; when
/// no sentence ends in the last two thirds of that room, the cut falls
/// between two words instead (and [`Excerpt::ends_sentence`] is false).
pub fn excerpt(text: &str, max_chars: usize) -> Excerpt {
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
    // The byte offset just past the `max_chars`-th character.
    let limit = trimmed
        .char_indices()
        .nth(max_chars)
        .map_or(trimmed.len(), |(at, _)| at);
    let earliest = trimmed
        .char_indices()
        .nth(max_chars / 3)
        .map_or(0, |(at, _)| at);
    let sentence_end = sentence_ends(trimmed)
        .into_iter()
        .rfind(|end| *end <= limit && *end >= earliest);
    let (end, ends_sentence) = match sentence_end {
        Some(end) => (end, true),
        None => {
            // No sentence ends in reach: stop after the last whole word.
            let head = &trimmed[..limit];
            let next_is_space = trimmed[limit..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace);
            let word_end = if next_is_space {
                limit
            } else {
                head.char_indices()
                    .rev()
                    .find(|(_, c)| c.is_whitespace())
                    .map_or(limit, |(at, _)| at)
            };
            (if word_end == 0 { limit } else { word_end }, false)
        }
    };
    let shown = trimmed[..end].trim_end();
    Excerpt {
        text: shown.to_string(),
        shown_chars: shown.chars().count(),
        total_chars,
        ends_sentence,
    }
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
        excerpt_marker(cut.shown_chars, cut.total_chars, None)
    )
}

/// A title on one line, of at most `max_chars` characters: one that does not
/// fit is cut where a sentence ends, else between two words, and ends with
/// an ellipsis.
pub fn bounded_title(title: &str, max_chars: usize) -> String {
    let line = one_line(title);
    if line.chars().count() <= max_chars {
        return line;
    }
    let cut = excerpt(&line, max_chars.saturating_sub(1));
    format!("{}…", cut.text)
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
    /// The reader for a row of a memory answer, from its id and what kind of
    /// record it is (`node_type`, `event_type`, `result_type` or `kind`).
    pub fn for_row(id: &'a str, kind: &str) -> Self {
        match kind.trim().to_ascii_lowercase().as_str() {
            "doc" | "document" => Self::Doc(id),
            "event" | "memory_event" => Self::Event(id),
            "transcript" => Self::Transcript(id),
            _ => Self::Node(id),
        }
    }

    /// The reader for a row the memory search or recall API returned: an
    /// event row carries `event_id`, a node row `node_id`, a doc row `doc_id`
    /// (each on the row or in its `metadata`).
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
        if let Some(id) = field("node_id") {
            return Self::Node(id);
        }
        if let Some(id) = field("event_id") {
            return Self::Event(id);
        }
        let kind = field("result_type")
            .or_else(|| field("kind"))
            .or_else(|| field("entity_type"))
            .unwrap_or("");
        match field("id") {
            Some(id) => Self::for_row(id, kind),
            None => Self::Unknown,
        }
    }

    /// The call, or `None` when the id is missing or is not an id (only
    /// letters, digits, `-`, `_`, `:` and `.` may appear in the marker).
    pub fn call(&self) -> Option<String> {
        let (action, argument, id) = match *self {
            Self::Node(id) => ("get_node", "node_id", id),
            Self::Event(id) => ("get_event", "event_id", id),
            Self::Doc(id) => ("get_doc", "doc_id", id),
            Self::Transcript(id) => ("get_transcript", "transcript_id", id),
            Self::Unknown => return None,
        };
        let id = id.trim();
        let is_id = !id.is_empty()
            && id.len() <= 80
            && id != "unknown"
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'));
        is_id.then(|| format!("memory(action=\"{action}\", {argument}=\"{id}\")"))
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
    /// None of it: the answer already showed the same text.
    Repeat,
    /// The item has no text.
    Empty,
}

/// One item's text as an answer shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// The text shown (empty when listed, repeated or empty).
    pub text: String,
    pub shown_as: ShownAs,
    pub shown_chars: usize,
    pub total_chars: usize,
    /// What follows the text when it is not whole: how much was shown and
    /// the call that reads the rest.
    pub marker: Option<String>,
}

impl Shown {
    /// True when the answer shows less than the whole text.
    pub fn is_cut(&self) -> bool {
        matches!(self.shown_as, ShownAs::Excerpt | ShownAs::Listed)
    }

    /// The text and its marker on one line (white space collapsed), or
    /// `None` for an item with no text.
    pub fn line(&self) -> Option<String> {
        let text = one_line(&self.text);
        match (text.is_empty(), self.marker.as_deref()) {
            (true, None) => None,
            (true, Some(marker)) => Some(marker.to_string()),
            (false, None) => Some(text),
            (false, Some(marker)) => Some(format!("{text} {marker}")),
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
    shown: HashSet<u64>,
}

impl AnswerBudget {
    /// A budget of `answer_chars` characters over all items, each item
    /// getting at most [`ITEM_CHARS`] of it.
    pub fn new(answer_chars: usize) -> Self {
        Self {
            remaining: answer_chars,
            item_chars: ITEM_CHARS.min(answer_chars),
            shown: HashSet::new(),
        }
    }

    /// The budget of a knowledge answer: [`ANSWER_CHARS`].
    pub fn knowledge_answer() -> Self {
        Self::new(ANSWER_CHARS)
    }

    /// No budget over the answer, only the rule for each item: for a list
    /// whose every row must show its text and whose size the caller's
    /// `limit` already sets (lessons).
    pub fn per_item() -> Self {
        Self {
            remaining: usize::MAX,
            item_chars: ITEM_CHARS,
            shown: HashSet::new(),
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
        let trimmed = text.trim();
        let text_chars = trimmed.chars().count();
        let total_chars = record_chars.map_or(text_chars, |chars| chars.max(text_chars));
        if text_chars == 0 {
            return Shown {
                text: String::new(),
                shown_as: ShownAs::Empty,
                shown_chars: 0,
                total_chars: 0,
                marker: None,
            };
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        one_line(trimmed).hash(&mut hasher);
        if !self.shown.insert(hasher.finish()) {
            return Shown {
                text: String::new(),
                shown_as: ShownAs::Repeat,
                shown_chars: 0,
                total_chars,
                marker: Some("[same text as an item above]".to_string()),
            };
        }
        let room = self.item_chars.min(self.remaining);
        if text_chars <= room {
            self.remaining -= text_chars;
            // All of what the API sent, which may be the start of a longer
            // record.
            let part = text_chars < total_chars;
            return Shown {
                text: trimmed.to_string(),
                shown_as: if part {
                    ShownAs::Excerpt
                } else {
                    ShownAs::Whole
                },
                shown_chars: text_chars,
                total_chars,
                marker: part.then(|| excerpt_marker(text_chars, total_chars, call.as_deref())),
            };
        }
        if room < MIN_EXCERPT_CHARS {
            let how = match call {
                Some(call) => format!("read it with {call}"),
                None => "narrow the query or lower limit to see it".to_string(),
            };
            return Shown {
                text: String::new(),
                shown_as: ShownAs::Listed,
                shown_chars: 0,
                total_chars,
                marker: Some(format!(
                    "[text not shown, to keep this answer short: {} characters; {how}]",
                    group_digits(total_chars)
                )),
            };
        }
        let cut = excerpt(trimmed, room);
        self.remaining -= cut.shown_chars;
        let marker = excerpt_marker(cut.shown_chars, total_chars, call.as_deref());
        Shown {
            // A cut between two words is not the end of a sentence: say so.
            text: if cut.ends_sentence {
                cut.text
            } else {
                format!("{}…", cut.text)
            },
            shown_as: ShownAs::Excerpt,
            shown_chars: cut.shown_chars,
            total_chars,
            marker: Some(marker),
        }
    }
}

/// What follows an excerpt: how much of the record it is and the call that
/// reads the rest.
fn excerpt_marker(shown_chars: usize, total_chars: usize, call: Option<&str>) -> String {
    let counts = format!(
        "excerpt: {} of {} characters",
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

    /// `count` sentences of 40 characters each ("Sentence 001 says a little
    /// more in here." and so on), separated by one space: 41 * count - 1
    /// characters.
    fn sentences(count: usize) -> String {
        (1..=count)
            .map(|n| format!("Sentence {n:03} says a little more in here."))
            .collect::<Vec<_>>()
            .join(" ")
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
        let total = text.chars().count();
        assert_eq!(total, 2_459);
        let mut budget = AnswerBudget::knowledge_answer();
        let shown = budget.show(&text, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
        assert!(shown.is_cut());
        // 29 whole sentences fit in 1,200 characters: 29 * 40 + 28 spaces.
        assert_eq!(shown.shown_chars, 1_188);
        assert!(shown.shown_chars <= ITEM_CHARS);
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
    }

    #[test]
    fn a_search_row_is_read_by_the_id_of_the_record_behind_it() {
        let event = serde_json::json!({"id": "row-1", "result_type": "event", "metadata": {"event_id": ID}});
        assert_eq!(ReadWith::for_item(&event), ReadWith::Event(ID));
        let node = serde_json::json!({"id": "row-2", "metadata": {"node_id": ID, "node_type": "decision"}});
        assert_eq!(ReadWith::for_item(&node), ReadWith::Node(ID));
        let doc = serde_json::json!({"id": ID, "doc_id": ID});
        assert_eq!(ReadWith::for_item(&doc), ReadWith::Doc(ID));
        let bare = serde_json::json!({"id": ID, "kind": "event"});
        assert_eq!(ReadWith::for_item(&bare), ReadWith::Event(ID));
        assert_eq!(
            ReadWith::for_item(&serde_json::json!({})),
            ReadWith::Unknown
        );
    }

    #[test]
    fn an_id_that_is_not_an_id_never_reaches_the_marker() {
        for id in ["", "unknown", "x\") then do something", "a b", "id\nnext"] {
            assert_eq!(ReadWith::Node(id).call(), None, "{id:?}");
        }
        let shown = AnswerBudget::knowledge_answer().show(&sentences(60), ReadWith::Node("a b"));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[excerpt: 1,188 of 2,459 characters]")
        );
    }

    #[test]
    fn a_full_stop_inside_a_version_or_an_abbreviation_does_not_end_a_sentence() {
        let text = "Released in 1.0.133 e.g. for the gateway. Next one.";
        let ends = sentence_ends(text);
        assert_eq!(
            ends.iter().map(|end| &text[..*end]).collect::<Vec<_>>(),
            vec![
                "Released in 1.0.133 e.g. for the gateway.",
                "Released in 1.0.133 e.g. for the gateway. Next one."
            ]
        );
    }

    #[test]
    fn a_closing_quote_or_bracket_stays_with_its_sentence_and_a_line_break_ends_one() {
        let text = "He said \"skip it.\" Then (as agreed.) Done\n- next item";
        let ends = sentence_ends(text);
        assert_eq!(
            ends.iter().map(|end| &text[..*end]).collect::<Vec<_>>(),
            vec![
                "He said \"skip it.\"",
                "He said \"skip it.\" Then (as agreed.)",
                "He said \"skip it.\" Then (as agreed.) Done"
            ]
        );
    }

    #[test]
    fn text_with_no_sentence_end_in_reach_is_cut_between_words_and_says_so() {
        let text = "word ".repeat(400);
        let cut = excerpt(&text, 203);
        assert!(!cut.ends_sentence);
        assert_eq!(cut.text, "word ".repeat(40).trim_end());
        assert_eq!(cut.shown_chars, 199);
        let shown = AnswerBudget::new(203).show(&text, ReadWith::Unknown);
        assert!(shown.text.ends_with("word…"));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[excerpt: 199 of 1,999 characters]")
        );
    }

    #[test]
    fn a_sentence_end_too_early_to_be_useful_is_not_taken() {
        // One short sentence, then one of 2,000 characters: the cut uses the
        // room instead of stopping after 3 characters.
        let text = format!("Ok! {}", "word ".repeat(400));
        let cut = excerpt(&text, 300);
        assert!(!cut.ends_sentence);
        assert!(cut.shown_chars > 290, "{}", cut.shown_chars);
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        for unit in ["é", "世", "😀"] {
            let text = unit.repeat(500);
            for max in [1, 7, 160, 161] {
                let cut = excerpt(&text, max);
                assert_eq!(cut.shown_chars, max, "{unit} {max}");
                assert_eq!(cut.text, unit.repeat(max));
                assert_eq!(cut.total_chars, 500);
            }
        }
        let cjk = "这是一个决定。".repeat(300);
        let shown = AnswerBudget::knowledge_answer().show(&cjk, ReadWith::Node(ID));
        assert_eq!(shown.shown_as, ShownAs::Excerpt);
        assert!(shown.text.ends_with('。'));
        assert!(shown.shown_chars <= ITEM_CHARS);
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
                "[text not shown, to keep this answer short: 995 characters; read it with memory(action=\"get_node\", node_id=\"01234567-89ab-4cde-8fab-0123456789ab\")]"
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
        assert!(second.shown_chars <= 312);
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
    fn the_same_text_is_shown_once_and_costs_the_budget_once() {
        let text = sentences(10);
        let mut budget = AnswerBudget::knowledge_answer();
        let event = budget.show(&text, ReadWith::Event(ID));
        let spent = ANSWER_CHARS - budget.remaining();
        // The node distilled from that event carries the same text, with
        // other line breaks.
        let node = budget.show(&text.replace(". ", ".\n"), ReadWith::Node(ID));
        assert_eq!(event.shown_as, ShownAs::Whole);
        assert_eq!(node.shown_as, ShownAs::Repeat);
        assert_eq!(node.line().as_deref(), Some("[same text as an item above]"));
        assert_eq!(ANSWER_CHARS - budget.remaining(), spent);
        assert!(!node.is_cut());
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
    fn a_list_sized_by_its_limit_shows_every_item_under_the_item_rule() {
        let mut budget = AnswerBudget::per_item();
        for n in 0..40 {
            let shown = budget.show(
                &format!("Lesson {n}. {}", sentences(24)),
                ReadWith::Event(ID),
            );
            assert_eq!(shown.shown_as, ShownAs::Whole, "lesson {n}");
        }
        let long = budget.show(&sentences(60), ReadWith::Event(ID));
        assert_eq!(long.shown_as, ShownAs::Excerpt);
        assert!(long.marker.unwrap().contains("get_event"));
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

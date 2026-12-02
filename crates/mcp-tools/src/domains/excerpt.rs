//! How much of one row's text a knowledge answer shows.
//!
//! - A text of at most [`ITEM_CHARS`] characters is shown whole.
//! - A longer one is shown up to the last sentence end in the second half of
//!   those characters; when no sentence ends there, up to the last word end
//!   there; when there is no white space there either, up to the limit. No
//!   cut falls inside a character or a grapheme cluster.
//! - One line under a cut text says how many characters are shown of how many
//!   the row carries, and names a call only for a row whose kind has one that
//!   returns the record ([`ReadCall`]).
//! - One answer shows at most [`ANSWER_CHARS`] characters of row text
//!   ([`AnswerText`]). The first text that does not fit and every text after
//!   it are not shown; each gets the same line, with its count.
//!
//! All counts are of the text as the answer displays it (on one line), and
//! of the text the row carries: a row can carry less than the record holds,
//! and nothing here says otherwise.

use serde_json::Value;
use unicode_segmentation::GraphemeCursor;
use uuid::Uuid;

/// The most characters of one row's text an answer shows; a text this long
/// or shorter is shown whole.
pub const ITEM_CHARS: usize = 1_200;

/// The most row text one answer shows, over all its rows. It is what the
/// largest of these answers could hold before: a default page of 50 decisions
/// with 200 characters of text and 160 of rationale each.
pub const ANSWER_CHARS: usize = 18_000;

/// How far past the limit the text is read to judge a sentence that ends
/// at it.
const LOOKAHEAD_CHARS: usize = 64;

/// Words a full stop follows without ending a sentence.
const ABBREVIATIONS: &[&str] = &[
    "eg", "ie", "etc", "vs", "cf", "dr", "mr", "mrs", "ms", "prof", "st", "fig", "approx", "inc",
    "ltd", "jr", "sr", "ca", "al", "no", "nr", "ref", "sec", "ver",
];

/// How a place puts a stored text on one line. Each is what that place did
/// before it cut the text, so a short text reads exactly as it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneLine {
    /// As `display_title::one_line`: each run of white space is one space,
    /// control characters are dropped, nothing at either end.
    Collapsed,
    /// Line feeds are spaces; every other character is kept.
    LineFeedsAsSpaces,
}

/// The characters `text` is displayed as, each with how many characters of
/// `text` were read to display it.
fn displayed(text: &str, line: OneLine) -> impl Iterator<Item = (char, usize)> + '_ {
    let mut started = false;
    let mut gap = false;
    text.chars().enumerate().flat_map(move |(index, c)| {
        let read = index + 1;
        let (space, shown) = match line {
            OneLine::LineFeedsAsSpaces => (None, Some((if c == '\n' { ' ' } else { c }, read))),
            OneLine::Collapsed if c.is_whitespace() => {
                gap = started;
                (None, None)
            }
            OneLine::Collapsed if c.is_control() => (None, None),
            OneLine::Collapsed => {
                started = true;
                // The space stands for the white space read before `c`.
                let space = std::mem::take(&mut gap).then_some((' ', index));
                (space, Some((c, read)))
            }
        };
        space.into_iter().chain(shown)
    })
}

/// The start of a text, as displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    /// The displayed text that is shown.
    pub text: String,
    /// Characters of `text`.
    pub shown_chars: usize,
    /// Characters of the whole displayed text.
    pub total_chars: usize,
    /// Characters of the stored text read to display `text`: where a reader
    /// that counts stored characters continues.
    pub source_chars: usize,
}

impl Excerpt {
    /// True when nothing was cut.
    pub fn is_whole(&self) -> bool {
        self.shown_chars == self.total_chars
    }
}

/// `text` as displayed, whole when that is at most `max_chars` characters,
/// and otherwise cut as the module describes.
///
/// Only the first `max_chars` + 64 displayed characters are kept in memory;
/// the rest of a long text is counted and not stored.
pub fn excerpt(text: &str, line: OneLine, max_chars: usize) -> Excerpt {
    let keep = max_chars + LOOKAHEAD_CHARS;
    let mut window = String::new();
    let mut read_through: Vec<usize> = Vec::new();
    let mut total_chars = 0;
    for (c, read) in displayed(text, line) {
        if total_chars < keep {
            window.push(c);
            read_through.push(read);
        }
        total_chars += 1;
    }
    if total_chars <= max_chars {
        return Excerpt {
            source_chars: read_through.last().copied().unwrap_or(0),
            text: window,
            shown_chars: total_chars,
            total_chars,
        };
    }
    let chars: Vec<char> = window.chars().collect();
    let mut offsets: Vec<usize> = window.char_indices().map(|(at, _)| at).collect();
    offsets.push(window.len());
    let shown_chars = cut_point(&window, &chars, &offsets, max_chars);
    window.truncate(offsets[shown_chars]);
    Excerpt {
        text: window,
        shown_chars,
        total_chars,
        source_chars: match shown_chars {
            0 => 0,
            shown => read_through[shown - 1],
        },
    }
}

/// How many of `chars` (more than `max_chars` of them) an excerpt keeps.
fn cut_point(window: &str, chars: &[char], offsets: &[usize], max_chars: usize) -> usize {
    let is_boundary = |at: usize| {
        GraphemeCursor::new(offsets[at], window.len(), true)
            .is_boundary(window, 0)
            .unwrap_or(false)
    };
    let from = (max_chars / 2).max(1);
    if let Some(at) = (from..=max_chars)
        .rev()
        .find(|at| ends_sentence(chars, *at) && is_boundary(*at))
    {
        return at;
    }
    if let Some(at) = (from..=max_chars).rev().find(|at| {
        chars[*at].is_whitespace() && !chars[*at - 1].is_whitespace() && is_boundary(*at)
    }) {
        return at;
    }
    (0..=max_chars)
        .rev()
        .find(|at| is_boundary(*at))
        .unwrap_or(0)
}

fn is_ascii_terminator(c: char) -> bool {
    matches!(c, '.' | '!' | '?')
}

/// A Chinese or Japanese full stop: it ends a sentence with no space after.
fn is_wide_terminator(c: char) -> bool {
    matches!(c, '。' | '！' | '？')
}

/// A closing quote or bracket: it belongs to the sentence it follows.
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

/// True when the first `at` of `chars` end with a sentence. When in doubt it
/// is not one: the excerpt then ends at another sentence or at a word.
///
/// A full stop, `!` or `?` (with any closing quotes or brackets after it)
/// ends a sentence when white space follows and the next word does not start
/// in lower case. A full stop does not when it follows an abbreviation
/// ("e.g.", "Dr."), a word with a full stop inside it ("1.0.137", "a.m"), a
/// single letter or a one- or two-digit number ("2." in a list). A Chinese
/// or Japanese full stop needs no space.
fn ends_sentence(chars: &[char], at: usize) -> bool {
    let mut mark_end = at;
    while mark_end > 0 && is_closer(chars[mark_end - 1]) {
        mark_end -= 1;
    }
    if mark_end == 0 {
        return false;
    }
    let mark = chars[mark_end - 1];
    let next = chars.get(at).copied();
    if is_wide_terminator(mark) {
        // The end of the run of marks and closers, not a place inside it.
        return next
            .is_none_or(|c| !is_closer(c) && !is_wide_terminator(c) && !is_ascii_terminator(c));
    }
    if !is_ascii_terminator(mark) || next.is_some_and(|c| !c.is_whitespace()) {
        return false;
    }
    if chars[at..]
        .iter()
        .find(|c| !c.is_whitespace())
        .is_some_and(|c| c.is_lowercase())
    {
        return false;
    }
    // The word the marks follow.
    let mut word_end = mark_end - 1;
    while word_end > 0 && is_ascii_terminator(chars[word_end - 1]) {
        word_end -= 1;
    }
    let word_start = chars[..word_end]
        .iter()
        .rposition(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '“' | '‘'))
        .map_or(0, |before| before + 1);
    let word = &chars[word_start..word_end];
    if word.is_empty() {
        return false;
    }
    let one_full_stop = mark == '.' && word_end == mark_end - 1;
    if one_full_stop {
        let lower: String = word.iter().flat_map(|c| c.to_lowercase()).collect();
        let list_number = word.len() <= 2 && word.iter().all(char::is_ascii_digit);
        let initial = word.len() == 1 && word[0].is_alphabetic();
        if word.contains(&'.') || ABBREVIATIONS.contains(&lower.as_str()) || list_number || initial
        {
            return false;
        }
    }
    true
}

/// The call that returns a row's record. A kind is here only when a test
/// runs the call an answer names against a recorded API response and gets
/// the whole text the row's text is the start of (`memory_excerpt_tests`,
/// `session_excerpt_tests`). Every other row gets no call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadCall<'a> {
    /// No call is named.
    None,
    /// `memory(action="get_node")` of a knowledge node.
    Node(&'a str),
    /// `memory(action="get_event")` of a memory event.
    Event(&'a str),
    /// `memory(action="get_doc")` of a doc, whose `offset` continues where
    /// an excerpt of its content stopped.
    Doc(&'a str),
}

/// `row[key]` when it is a UUID.
fn uuid_field<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|id| Uuid::parse_str(id).is_ok())
}

/// True when `row` names no other record under `key` than `id`.
fn names_no_other(row: &Value, key: &str, id: &str) -> bool {
    match row.get(key) {
        None | Some(Value::Null) => true,
        Some(other) => other.as_str() == Some(id),
    }
}

impl<'a> ReadCall<'a> {
    /// For a row of the decision read model (`GET /memory/decisions`, in
    /// `memory(action="decisions")` and under a recall's decisions): a row
    /// whose `source` is `node` is read by its `id` with `get_node`. A row
    /// from the events store, a row with no `source` and a row that also
    /// names another node get no call.
    pub fn for_decision_row(row: &'a Value) -> Self {
        match (
            uuid_field(row, "id"),
            row.get("source").and_then(Value::as_str),
        ) {
            (Some(id), Some("node")) if names_no_other(row, "node_id", id) => Self::Node(id),
            _ => Self::None,
        }
    }

    /// For a row of a recall's results: an event row of the caller's own
    /// workspace, whose `id` and `event_id` are the same UUID, is read with
    /// `get_event`. Every other row (a node, a transcript, a snapshot, a row
    /// of a linked workspace, a row whose ids differ) gets no call.
    pub fn for_recall_row(row: &'a Value) -> Self {
        let is_event = row
            .get("result_type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("event"));
        match uuid_field(row, "id") {
            Some(id)
                if is_event
                    && uuid_field(row, "event_id") == Some(id)
                    && !super::linked_workspaces::is_linked(row) =>
            {
                Self::Event(id)
            }
            _ => Self::None,
        }
    }

    /// For a row of the docs list (`GET /docs`) of the caller's own
    /// workspace, when the text shown is its `content`.
    pub fn for_doc_row(row: &'a Value, text_is_content: bool) -> Self {
        match uuid_field(row, "id") {
            Some(id) if text_is_content && !super::linked_workspaces::is_linked(row) => {
                Self::Doc(id)
            }
            _ => Self::None,
        }
    }

    /// The call as an answer writes it. `source_chars` is how much of the
    /// stored text the answer showed.
    fn written(self, source_chars: usize) -> Option<String> {
        match self {
            Self::None => None,
            Self::Node(id) => Some(format!(
                "read the record with memory(action=\"get_node\", node_id=\"{id}\")"
            )),
            Self::Event(id) => Some(format!(
                "read the record with memory(action=\"get_event\", event_id=\"{id}\")"
            )),
            Self::Doc(id) if source_chars == 0 => Some(format!(
                "read the doc with memory(action=\"get_doc\", doc_id=\"{id}\")"
            )),
            Self::Doc(id) => Some(format!(
                "read on with memory(action=\"get_doc\", doc_id=\"{id}\", offset={source_chars})"
            )),
        }
    }
}

/// What an answer shows of one text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// The text to print, when any of it is shown. A text that displays as
    /// nothing is shown as the empty string, as it was before.
    pub text: Option<String>,
    /// The line to print under it, when the text is cut or not shown.
    pub marker: Option<String>,
}

/// 600007 -> "600,007".
fn group_digits(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// The row text one answer has left to show.
#[derive(Debug)]
pub struct AnswerText {
    remaining: usize,
    full: bool,
}

impl Default for AnswerText {
    fn default() -> Self {
        Self::new()
    }
}

impl AnswerText {
    /// For one answer: [`ANSWER_CHARS`] of row text.
    pub fn new() -> Self {
        Self::with_limit(ANSWER_CHARS)
    }

    fn with_limit(limit: usize) -> Self {
        Self {
            remaining: limit,
            full: false,
        }
    }

    /// What the answer shows of `text`, displayed as `line`.
    ///
    /// `listed_id` is the row's own id for a row whose title line does not
    /// show one: it is printed only when the text is not shown and no call
    /// is named, so the row is still listed by title and id.
    pub fn show(
        &mut self,
        text: &str,
        line: OneLine,
        call: ReadCall<'_>,
        listed_id: Option<&str>,
    ) -> Shown {
        let cut = excerpt(text, line, ITEM_CHARS);
        if cut.total_chars == 0 {
            return Shown {
                text: Some(cut.text),
                marker: None,
            };
        }
        if self.full || cut.shown_chars > self.remaining || cut.shown_chars == 0 {
            // Once a text does not fit, no later one is shown either: the
            // answer keeps the order of its rows.
            self.full = self.full || cut.shown_chars > self.remaining;
            let why = if self.full {
                format!(
                    ": this answer shows at most {} characters of row text",
                    group_digits(ANSWER_CHARS)
                )
            } else {
                String::new()
            };
            let tail = match (call.written(0), listed_id) {
                (Some(call), _) => format!("; {call}"),
                (None, Some(id)) => format!("; id: {}", super::display_title::one_line(id)),
                (None, None) => String::new(),
            };
            return Shown {
                text: None,
                marker: Some(format!(
                    "[none of the {} characters in this row are shown{why}{tail}]",
                    group_digits(cut.total_chars)
                )),
            };
        }
        self.remaining -= cut.shown_chars;
        let marker = (!cut.is_whole()).then(|| {
            let tail = call
                .written(cut.source_chars)
                .map(|call| format!("; {call}"))
                .unwrap_or_default();
            format!(
                "[{} of the {} characters in this row are shown{tail}]",
                group_digits(cut.shown_chars),
                group_digits(cut.total_chars)
            )
        });
        Shown {
            text: Some(cut.text),
            marker,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domains::display_title::one_line;
    use unicode_segmentation::UnicodeSegmentation;

    const NODE: &str = "11111111-1111-4111-8111-111111111111";
    const EVENT: &str = "22222222-2222-4222-8222-222222222222";
    const DOC: &str = "33333333-3333-4333-8333-333333333333";

    /// `count` sentences of 40 characters each, a space between them.
    fn sentences(count: usize) -> String {
        (0..count)
            .map(|n| format!("Sentence number {n:05} has forty letters."))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn cut(text: &str, max_chars: usize) -> Excerpt {
        excerpt(text, OneLine::Collapsed, max_chars)
    }

    #[test]
    fn a_text_of_the_limit_is_whole_and_one_more_character_is_not() {
        let exactly = "a".repeat(ITEM_CHARS);
        let shown = cut(&exactly, ITEM_CHARS);
        assert!(shown.is_whole());
        assert_eq!(shown.text, exactly);
        assert_eq!((shown.shown_chars, shown.total_chars), (1_200, 1_200));

        let one_more = format!("{} b", "a".repeat(ITEM_CHARS - 1));
        let shown = cut(&one_more, ITEM_CHARS);
        assert!(!shown.is_whole());
        assert_eq!(shown.total_chars, 1_201);
        assert_eq!(shown.text, "a".repeat(ITEM_CHARS - 1));
    }

    #[test]
    fn a_short_text_is_displayed_as_it_was_before() {
        // The two ways a place put text on one line, kept exactly.
        let stored = "  First line.\r\n\tSecond\u{0007} line.  \n";
        let collapsed = excerpt(stored, OneLine::Collapsed, ITEM_CHARS);
        assert_eq!(collapsed.text, one_line(stored));
        assert_eq!(collapsed.text, "First line. Second line.");
        let spaced = excerpt(stored, OneLine::LineFeedsAsSpaces, ITEM_CHARS);
        assert_eq!(spaced.text, stored.replace('\n', " "));
        for text in [
            "",
            "   ",
            "\n",
            "a",
            " a  b ",
            "é\u{0301}\n\n\nx",
            "\u{0000}\u{0001}",
        ] {
            assert_eq!(
                excerpt(text, OneLine::Collapsed, ITEM_CHARS).text,
                one_line(text),
                "{text:?}"
            );
            assert_eq!(
                excerpt(text, OneLine::LineFeedsAsSpaces, ITEM_CHARS).text,
                text.replace('\n', " "),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_long_text_ends_at_the_last_sentence_that_fits() {
        // 40 sentences of 40 characters and the spaces between: 1,639.
        let text = sentences(40);
        let shown = cut(&text, ITEM_CHARS);
        assert_eq!(shown.total_chars, 1_639);
        // 29 sentences and 28 spaces.
        assert_eq!(shown.shown_chars, 29 * 40 + 28);
        assert!(shown
            .text
            .ends_with("Sentence number 00028 has forty letters."));
        assert_eq!(shown.text.chars().count(), shown.shown_chars);
        assert!(text.starts_with(&shown.text));
    }

    #[test]
    fn the_counts_are_of_the_text_as_displayed() {
        // Line breaks and runs of spaces are one space each when displayed,
        // and the count says what is displayed.
        let stored = sentences(40).replace(". ", ".\n\n   ");
        let shown = cut(&stored, ITEM_CHARS);
        assert_eq!(shown.total_chars, one_line(&stored).chars().count());
        assert_eq!(shown.total_chars, 1_639);
        assert_eq!(shown.shown_chars, shown.text.chars().count());
        assert!(one_line(&stored).starts_with(&shown.text));
        // Leading white space is not counted against the limit: a text that
        // displays as two words is whole.
        let padded = format!("A{}B", " ".repeat(1_500));
        let shown = cut(&padded, ITEM_CHARS);
        assert_eq!(shown.text, "A B");
        assert!(shown.is_whole());
        let padded = format!("{}{}", "\u{0007}".repeat(1_250), "B".repeat(100));
        assert_eq!(cut(&padded, ITEM_CHARS).text, "B".repeat(100));
    }

    #[test]
    fn where_the_stored_text_continues_is_counted_in_stored_characters() {
        let stored = sentences(40).replace(". ", ".\n\n   ");
        let shown = cut(&stored, ITEM_CHARS);
        let rest: String = stored.chars().skip(shown.source_chars).collect();
        assert_eq!(
            format!("{} {}", shown.text, one_line(&rest)),
            one_line(&stored)
        );
        // With line feeds as spaces the two counts are the same.
        let spaced = excerpt(&stored, OneLine::LineFeedsAsSpaces, ITEM_CHARS);
        assert_eq!(spaced.source_chars, spaced.shown_chars);
        let rest: String = stored.chars().skip(spaced.source_chars).collect();
        assert_eq!(
            format!("{}{}", spaced.text, rest.replace('\n', " ")),
            stored.replace('\n', " ")
        );
    }

    #[test]
    fn what_is_not_a_sentence_end_is_not_taken_for_one() {
        // Each text is cut at 80. A full stop, `!` or `?` stands in the
        // second half of each, where an excerpt may end, and none of them
        // ends a sentence: the excerpt ends where the first sentence does.
        const FIRST: &str = "The very first sentence in this text ends.";
        for rest in [
            "Use a standard engine e.g. Postgres for all the workloads we have today",
            "We set retry budget to i.e. 5 attempts for all of the jobs we have now",
            "It was reviewed with Dr. Smith and the others on the team that same day",
            "It shipped in version 1.0. Then nothing else was changed in the system",
            "The old Yahoo! service and its long tail of things remain in place",
            "Steps to deploy it: 1. Build the binary and then run it somewhere else",
            "See config.yaml. Then nothing else was changed in the whole system",
            "Take option B. Then nothing else was changed in the whole system",
            "It failed. then it was retried and nothing else changed in the system",
        ] {
            let text = format!("{FIRST} {rest}");
            assert!(text.chars().count() > 80);
            assert_eq!(cut(&text, 80).text, FIRST, "{rest}");
        }
    }

    #[test]
    fn a_sentence_keeps_its_closing_marks() {
        for (text, expected) in [
            (
                "He said \"stop it now.\" Then the rest went on for a while longer",
                "He said \"stop it now.\"",
            ),
            (
                "It works (mostly, anyway). Then the rest went on for a while longer",
                "It works (mostly, anyway).",
            ),
            (
                "Is it **really done?!** Then the rest went on for a while longer",
                "Is it **really done?!**",
            ),
            (
                "Wait for the answer... Then the rest went on for a while longer",
                "Wait for the answer...",
            ),
            (
                "这是一个很长的句子需要很多字「决定。」下一个句子在这里继续往下写没有结束",
                "这是一个很长的句子需要很多字「决定。」",
            ),
        ] {
            let limit = expected.chars().count() + 6;
            assert_eq!(cut(text, limit).text, expected);
        }
    }

    #[test]
    fn with_no_sentence_end_in_reach_the_cut_is_at_a_word_end() {
        let text = "word ".repeat(400);
        let shown = cut(&text, ITEM_CHARS);
        assert_eq!(shown.shown_chars, 1_199);
        assert!(shown.text.ends_with("word"));
        // A sentence end in the first half is not taken: the excerpt would
        // be a scrap.
        let text = format!("Short start. {}", "word ".repeat(400));
        let shown = cut(&text, ITEM_CHARS);
        assert!(shown.shown_chars > 1_190, "{}", shown.shown_chars);
        assert!(shown.text.ends_with("word"));
        // Neither is a word end there.
        let text = format!("See https://example.com/{} for more", "a".repeat(1_500));
        let shown = cut(&text, ITEM_CHARS);
        assert_eq!(shown.shown_chars, ITEM_CHARS);
    }

    /// Texts whose characters are made of several code points.
    fn clusters() -> Vec<String> {
        vec![
            "e\u{0301}".repeat(700),
            "👍🏽".repeat(700),
            "👩‍💻".repeat(500),
            "🇩🇪".repeat(700),
            "각".repeat(1_300),
            "\u{1100}\u{1161}\u{11A8}".repeat(500),
            "क्षि".repeat(400),
            "a\u{0308}\u{0301}\u{0327}".repeat(400),
            format!("{}👍🏽 and more text after it", "a".repeat(1_199)),
            format!("{}👩‍💻 and more text after it", "a".repeat(1_198)),
            format!("{} \u{0301}x{}", "a".repeat(1_199), "b".repeat(50)),
            format!(
                "{}.\u{0301} Next sentence {}",
                "a".repeat(1_100),
                "b".repeat(300)
            ),
            format!("{}\r\n{}", "a".repeat(1_199), "b".repeat(50)),
            "e\u{0301}".repeat(5_000),
        ]
    }

    #[test]
    fn a_cut_never_falls_inside_a_character_or_a_grapheme_cluster() {
        for text in clusters() {
            for line in [OneLine::Collapsed, OneLine::LineFeedsAsSpaces] {
                let displayed: String = super::displayed(&text, line).map(|(c, _)| c).collect();
                let boundaries: Vec<usize> = displayed
                    .grapheme_indices(true)
                    .map(|(at, _)| at)
                    .chain([displayed.len()])
                    .collect();
                for limit in [0, 1, 2, 3, 7, 599, 600, 1_198, 1_199, 1_200, 1_201] {
                    let shown = excerpt(&text, line, limit);
                    assert!(shown.shown_chars <= limit);
                    assert_eq!(shown.shown_chars, shown.text.chars().count());
                    assert!(displayed.starts_with(&shown.text));
                    assert!(
                        boundaries.contains(&shown.text.len()),
                        "{limit} {line:?}: cut inside a cluster after {:?}",
                        shown.text.chars().rev().take(4).collect::<String>()
                    );
                }
            }
        }
    }

    #[test]
    fn a_long_text_is_not_held_in_memory() {
        // Two megabytes: the excerpt is the same as that of its first 1,264
        // characters followed by anything, and holds only what it shows.
        let text = sentences(50_000);
        let shown = cut(&text, ITEM_CHARS);
        assert_eq!(shown.total_chars, 50_000 * 41 - 1);
        assert_eq!(shown.shown_chars, 29 * 40 + 28);
        assert!(shown.text.capacity() <= (ITEM_CHARS + LOOKAHEAD_CHARS) * 4);
    }

    fn decision_row() -> Value {
        // A row of GET /memory/decisions (values replaced).
        serde_json::json!({"id": NODE, "summary": "Keep the ledger in Postgres",
            "details": "One store.", "source": "node", "source_event_ids": [EVENT],
            "status": "active", "freshness": "fresh", "structured": {"scope": "project"}})
    }

    #[test]
    fn a_decision_row_names_a_call_only_for_a_node_under_its_own_id() {
        let row = decision_row();
        assert_eq!(ReadCall::for_decision_row(&row), ReadCall::Node(NODE));
        // A recall's decision row repeats the id as node_id.
        let mut same = row.clone();
        same["node_id"] = serde_json::json!(NODE);
        assert_eq!(ReadCall::for_decision_row(&same), ReadCall::Node(NODE));
        for (change, why) in [
            (
                serde_json::json!({"source": "event"}),
                "an event-sourced decision",
            ),
            (
                serde_json::json!({"source": null}),
                "a row that does not say",
            ),
            (
                serde_json::json!({"node_id": DOC}),
                "a row that names another node",
            ),
            (
                serde_json::json!({"id": "row-1"}),
                "an id that is not a UUID",
            ),
            (
                serde_json::json!({"id": null, "node_id": NODE}),
                "a row with no id of its own",
            ),
        ] {
            let mut row = row.clone();
            for (key, value) in change.as_object().unwrap() {
                row[key] = value.clone();
            }
            assert_eq!(ReadCall::for_decision_row(&row), ReadCall::None, "{why}");
        }
    }

    #[test]
    fn a_recall_row_names_a_call_only_for_an_event_under_its_own_id() {
        // A row of a recall's results (values replaced).
        let row = serde_json::json!({"id": EVENT, "event_id": EVENT, "event_type": "decision",
            "kind": "event", "result_type": "Event", "title": "Keep the ledger in Postgres",
            "content_preview": "One store.", "metadata": {"event_id": EVENT}});
        assert_eq!(ReadCall::for_recall_row(&row), ReadCall::Event(EVENT));
        for (change, why) in [
            (
                serde_json::json!({"result_type": "KnowledgeNode", "kind": "knowledgenode"}),
                "a node row",
            ),
            (
                serde_json::json!({"result_type": "transcript", "kind": "transcript"}),
                "a transcript",
            ),
            (
                serde_json::json!({"result_type": null}),
                "a row of no stated kind",
            ),
            (serde_json::json!({"event_id": NODE}), "ids that differ"),
            (serde_json::json!({"event_id": null}), "no event id"),
            (
                serde_json::json!({"id": "row-4", "event_id": "row-4"}),
                "an id that is not a UUID",
            ),
            (
                serde_json::json!({"linked": true, "workspace_name": "Other"}),
                "a linked workspace's row",
            ),
        ] {
            let mut row = row.clone();
            for (key, value) in change.as_object().unwrap() {
                row[key] = value.clone();
            }
            assert_eq!(ReadCall::for_recall_row(&row), ReadCall::None, "{why}");
        }
    }

    #[test]
    fn a_doc_row_names_a_call_only_when_its_content_is_what_is_shown() {
        let row = serde_json::json!({"id": DOC, "title": "Runbook", "doc_type": "runbook",
            "content": "Steps."});
        assert_eq!(ReadCall::for_doc_row(&row, true), ReadCall::Doc(DOC));
        assert_eq!(ReadCall::for_doc_row(&row, false), ReadCall::None);
        let mut linked = row.clone();
        linked["linked"] = serde_json::json!(true);
        assert_eq!(ReadCall::for_doc_row(&linked, true), ReadCall::None);
        let mut unknown = row.clone();
        unknown["id"] = serde_json::json!("unknown");
        assert_eq!(ReadCall::for_doc_row(&unknown, true), ReadCall::None);
    }

    #[test]
    fn the_line_under_a_cut_text_says_how_much_is_shown_and_names_the_call() {
        let text = sentences(40);
        let mut answer = AnswerText::new();
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::Node(NODE), None);
        assert_eq!(
            shown.text.as_deref().map(|text| text.chars().count()),
            Some(1_188)
        );
        assert_eq!(
            shown.marker.as_deref(),
            Some("[1,188 of the 1,639 characters in this row are shown; read the record with memory(action=\"get_node\", node_id=\"11111111-1111-4111-8111-111111111111\")]")
        );
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::Event(EVENT), None);
        assert!(shown.marker.unwrap().ends_with(
            "; read the record with memory(action=\"get_event\", event_id=\"22222222-2222-4222-8222-222222222222\")]"
        ));
        let shown = answer.show(&text, OneLine::LineFeedsAsSpaces, ReadCall::Doc(DOC), None);
        assert!(shown.marker.unwrap().ends_with(
            "; read on with memory(action=\"get_doc\", doc_id=\"33333333-3333-4333-8333-333333333333\", offset=1188)]"
        ));
        // A row of a kind with no proven call: only the counts, and no id.
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::None, Some(EVENT));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[1,188 of the 1,639 characters in this row are shown]")
        );
        // A whole text has no line under it, and an empty one shows nothing.
        let shown = answer.show("Short.", OneLine::Collapsed, ReadCall::Node(NODE), None);
        assert_eq!(
            (shown.text.as_deref(), shown.marker),
            (Some("Short."), None)
        );
        let shown = answer.show(" \n ", OneLine::Collapsed, ReadCall::Node(NODE), Some(NODE));
        assert_eq!((shown.text.as_deref(), shown.marker), (Some(""), None));
    }

    #[test]
    fn an_answer_shows_at_most_its_limit_and_lists_the_rest() {
        let text = "x".repeat(ITEM_CHARS);
        let mut answer = AnswerText::new();
        let mut shown_chars = 0;
        for _ in 0..15 {
            let shown = answer.show(&text, OneLine::Collapsed, ReadCall::Node(NODE), None);
            assert_eq!(shown.marker, None);
            shown_chars += shown.text.unwrap().chars().count();
        }
        assert_eq!(shown_chars, ANSWER_CHARS);
        // The sixteenth does not fit: it is listed with its call.
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::Node(NODE), None);
        assert_eq!(shown.text, None);
        assert_eq!(
            shown.marker.as_deref(),
            Some("[none of the 1,200 characters in this row are shown: this answer shows at most 18,000 characters of row text; read the record with memory(action=\"get_node\", node_id=\"11111111-1111-4111-8111-111111111111\")]")
        );
        // A doc is read from its start.
        let shown = answer.show(&text, OneLine::LineFeedsAsSpaces, ReadCall::Doc(DOC), None);
        assert!(shown.marker.unwrap().ends_with(
            "; read the doc with memory(action=\"get_doc\", doc_id=\"33333333-3333-4333-8333-333333333333\")]"
        ));
        // A row with no call is listed by the id it has, when it has one.
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::None, Some(EVENT));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[none of the 1,200 characters in this row are shown: this answer shows at most 18,000 characters of row text; id: 22222222-2222-4222-8222-222222222222]")
        );
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(
            shown.marker.as_deref(),
            Some("[none of the 1,200 characters in this row are shown: this answer shows at most 18,000 characters of row text]")
        );
    }

    #[test]
    fn once_a_text_does_not_fit_no_later_text_is_shown() {
        // Rows keep their order: a short text after the first one left out
        // is left out too, and no text is ever said to be shown elsewhere.
        let mut answer = AnswerText::with_limit(400);
        let first = answer.show(&"a".repeat(300), OneLine::Collapsed, ReadCall::None, None);
        assert!(first.text.is_some());
        let second = answer.show(&"b".repeat(300), OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(second.text, None);
        let third = answer.show(
            &"b".repeat(300),
            OneLine::Collapsed,
            ReadCall::Node(NODE),
            None,
        );
        assert_eq!(third.text, None);
        assert!(third.marker.unwrap().contains("get_node"));
        let fourth = answer.show("tiny", OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(fourth.text, None);
        assert!(fourth
            .marker
            .unwrap()
            .starts_with("[none of the 4 characters"));
        // The same text twice is shown twice.
        let mut answer = AnswerText::new();
        for _ in 0..2 {
            let shown = answer.show(
                "Required by the audit.",
                OneLine::Collapsed,
                ReadCall::None,
                None,
            );
            assert_eq!(shown.text.as_deref(), Some("Required by the audit."));
        }
    }
}

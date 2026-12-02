//! How much of one row's text a knowledge answer shows.
//!
//! - A text of at most [`ITEM_CHARS`] characters is shown whole.
//! - A longer one is shown up to the last likely sentence end in the second
//!   half of those characters; when none is found there, up to the last word
//!   end there; when there is no white space there either, up to the limit.
//!   No cut falls inside a character or a grapheme cluster.
//! - One line under a cut text says how many characters are shown of how many
//!   the row carries. It names a call only for a decision node whose shown
//!   text is the field that call returns ([`ReadCall`]); a row with no call
//!   and no id in its title line gives its id there.
//! - One answer shows up to [`ANSWER_CHARS`] characters of the texts longer
//!   than [`ALWAYS_SHOWN_CHARS`] ([`AnswerText`]). From the first such text
//!   that does not fit, each such text shows at most its first
//!   [`ALWAYS_SHOWN_CHARS`], cut the same way: what these answers showed
//!   before there was a limit. Its line says so, and where a list goes on.
//!   A text of at most [`ALWAYS_SHOWN_CHARS`] characters is always shown
//!   whole.
//!
//! All counts are of Unicode scalar values of one field of the row, as the
//! client receives it: on one line, without the control characters the
//! server removes from every answer. A row can carry less than the record
//! holds, and nothing here says otherwise.
//!
//! Sentence ends are found by a small rule ([`ends_sentence`]) on that one
//! line. It knows nothing of Markdown, lists or code, and it prefers missing
//! a sentence end to inventing one.

use serde_json::Value;
use unicode_segmentation::GraphemeCursor;
use uuid::Uuid;

/// The most characters of one row's text an answer shows; a text this long
/// or shorter is shown whole.
pub const ITEM_CHARS: usize = 1_200;

/// The most text one answer shows, over the texts longer than
/// [`ALWAYS_SHOWN_CHARS`]. It is what the largest of these answers could
/// hold before: a default page of 50 decisions with 200 characters of text
/// and 160 of rationale each.
pub const ANSWER_CHARS: usize = 18_000;

/// A text this long or shorter is shown whatever the answer already holds:
/// these answers showed the first 200 characters of every row, so such a
/// text was always whole.
pub const ALWAYS_SHOWN_CHARS: usize = 200;

/// How far past the limit the text is read to judge a sentence that ends
/// at it.
const LOOKAHEAD_CHARS: usize = 64;

/// Words a full stop follows without ending a sentence.
const ABBREVIATIONS: &[&str] = &[
    "eg", "ie", "etc", "vs", "cf", "dr", "mr", "mrs", "ms", "prof", "st", "fig", "approx", "inc",
    "ltd", "jr", "sr", "ca", "al", "no", "nr", "ref", "sec", "ver", "dept",
];

/// How a place puts a stored text on one line. Each is what the client
/// received from that place before it cut the text, so a short text reads
/// exactly as it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneLine {
    /// As `display_title::one_line`: each run of white space is one space,
    /// control characters are dropped, nothing at either end.
    Collapsed,
    /// Line feeds are spaces. The control characters the server removes
    /// from every answer (all but a tab) are left out here, so what is
    /// counted is what arrives.
    LineFeedsAsSpaces,
}

/// The characters `text` is displayed as.
fn displayed(text: &str, line: OneLine) -> impl Iterator<Item = char> + '_ {
    let mut started = false;
    let mut gap = false;
    text.chars().flat_map(move |c| {
        let (space, shown) = match line {
            OneLine::LineFeedsAsSpaces if c == '\n' => (None, Some(' ')),
            OneLine::LineFeedsAsSpaces if c.is_control() && c != '\t' => (None, None),
            OneLine::LineFeedsAsSpaces => (None, Some(c)),
            OneLine::Collapsed if c.is_whitespace() => {
                gap = started;
                (None, None)
            }
            OneLine::Collapsed if c.is_control() => (None, None),
            OneLine::Collapsed => {
                started = true;
                (std::mem::take(&mut gap).then_some(' '), Some(c))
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
    let mut total_chars = 0;
    for c in displayed(text, line) {
        if total_chars < keep {
            window.push(c);
        }
        total_chars += 1;
    }
    if total_chars <= max_chars {
        return Excerpt {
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

/// A mark that ends a sentence when white space follows it: a full stop,
/// `!`, `?`, an ellipsis, the Arabic question mark and full stop.
fn is_spaced_terminator(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…' | '؟' | '۔')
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
            | '›'
            | '`'
            | '*'
            | '」'
            | '』'
            | '）'
            | '］'
            | '｝'
            | '】'
            | '》'
            | '〉'
            | '〕'
            | '〗'
    )
}

/// True for a word with a full stop inside it whose every part is one or two
/// letters ("e.g", "U.S", "a.m", "Ph.D"): an abbreviation, whose last full
/// stop does not end a sentence. "3.14", "config.yaml" and a URL are not.
fn is_dotted_abbreviation(word: &[char]) -> bool {
    word.contains(&'.')
        && word
            .split(|c| *c == '.')
            .all(|part| part.len() <= 2 && part.iter().all(|c| c.is_alphabetic()))
}

/// True when the first `at` of `chars` end with a likely sentence. When in
/// doubt it is not one: the excerpt then ends at another sentence or at a
/// word.
///
/// A full stop, `!`, `?` or an ellipsis (with any closing quotes or brackets
/// after it) ends a sentence when white space follows and the next word,
/// which must be in sight, does not start in lower case. A full stop does
/// not when it follows a listed abbreviation ("Dr."), a dotted one ("e.g."),
/// a single letter or a one- or two-digit number ("2." in a list). A Chinese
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
            .is_none_or(|c| !is_closer(c) && !is_wide_terminator(c) && !is_spaced_terminator(c));
    }
    if !is_spaced_terminator(mark) || next.is_none_or(|c| !c.is_whitespace()) {
        return false;
    }
    match chars[at..].iter().find(|c| !c.is_whitespace()) {
        Some(c) if !c.is_lowercase() => {}
        // A next word in lower case, or none in sight.
        _ => return false,
    }
    // The word the marks follow.
    let mut word_end = mark_end - 1;
    while word_end > 0 && is_spaced_terminator(chars[word_end - 1]) {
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
        if is_dotted_abbreviation(word)
            || ABBREVIATIONS.contains(&lower.as_str())
            || list_number
            || initial
        {
            return false;
        }
    }
    true
}

/// The call that returns a row's record, when an answer names one.
///
/// Only one kind of row gets a call: a decision node, read with `get_node`.
/// `memory_excerpt_tests` runs the call an answer names, from a caller that
/// has no session and no default workspace, against API responses in the
/// recorded shape, and gets the row's whole text back. An event, a doc, a
/// transcript and every other row get no call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadCall<'a> {
    /// No call is named.
    None,
    /// `memory(action="get_node")` of a knowledge node, in the workspace the
    /// list was read in.
    Node { id: &'a str, workspace_id: &'a str },
}

/// `value` when it is a UUID.
fn uuid_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|id| Uuid::parse_str(id).is_ok())
}

/// True when `row` names nothing else under `key` than `expected`.
fn names_no_other(row: &Value, key: &str, expected: &str) -> bool {
    match row.get(key) {
        None | Some(Value::Null) => true,
        Some(other) => other.as_str() == Some(expected),
    }
}

impl<'a> ReadCall<'a> {
    /// For a row of the decision read model (`GET /memory/decisions`).
    ///
    /// `workspace` is the workspace the list was read in, as the API's
    /// answer states it, and `text_is_details` says that the text shown is
    /// the row's `details`, the field `get_node` prints. A call is named
    /// when all of this holds; one doubt and there is none:
    /// - the list's workspace is known, so the call can carry it;
    /// - the row's `source` is `node` and its `id` is a UUID;
    /// - the row names no other node, no other workspace, and is not marked
    ///   as a linked workspace's or as deleted;
    /// - the text shown is `details`.
    pub fn for_decision_row(
        row: &'a Value,
        workspace: Option<&'a Value>,
        text_is_details: bool,
    ) -> Self {
        let (Some(id), Some(workspace_id)) = (uuid_str(row.get("id")), uuid_str(workspace)) else {
            return Self::None;
        };
        let is_node = row.get("source").and_then(Value::as_str) == Some("node");
        let deleted = row.get("deleted_at").is_some_and(|at| !at.is_null());
        if text_is_details
            && is_node
            && !deleted
            && names_no_other(row, "node_id", id)
            && names_no_other(row, "workspace_id", workspace_id)
            && !super::linked_workspaces::is_linked(row)
            && [row.get("linked"), row.pointer("/metadata/linked")]
                .into_iter()
                .flatten()
                .all(|linked| linked == false)
        {
            Self::Node { id, workspace_id }
        } else {
            Self::None
        }
    }

    /// The call as an answer writes it.
    fn written(self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Node { id, workspace_id } => Some(format!(
                "read the record with memory(action=\"get_node\", node_id=\"{id}\", workspace_id=\"{workspace_id}\")"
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

/// The text one answer has left to show.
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
    /// For one answer: [`ANSWER_CHARS`] of text.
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
    /// show one: the line under a cut text gives it when no call is named,
    /// so the record can be found again.
    pub fn show(
        &mut self,
        text: &str,
        line: OneLine,
        call: ReadCall<'_>,
        listed_id: Option<&str>,
    ) -> Shown {
        self.show_row(text, line, call, listed_id, None)
    }

    /// As [`AnswerText::show`], for a row of a list that can be read on
    /// from a position: `list_offset` is the `offset` at which the list
    /// starts with this row. A row past the answer's limit says it.
    pub fn show_row(
        &mut self,
        text: &str,
        line: OneLine,
        call: ReadCall<'_>,
        listed_id: Option<&str>,
        list_offset: Option<usize>,
    ) -> Shown {
        let cut = excerpt(text, line, ITEM_CHARS);
        if cut.total_chars <= ALWAYS_SHOWN_CHARS {
            // Shown whole before there was a limit, and still.
            return Shown {
                text: Some(cut.text),
                marker: None,
            };
        }
        // Once a text does not fit, every later long one shows only its
        // start, as much as these answers showed before there was a limit:
        // the answer keeps the order of its rows. (A text with nothing to
        // show, one cluster longer than the item limit, fits: it does not
        // end the answer.)
        self.full = self.full || cut.shown_chars > self.remaining;
        let (cut, why) = if self.full {
            (
                excerpt(text, line, ALWAYS_SHOWN_CHARS),
                format!(
                    ": this answer shows at most {} characters of longer texts",
                    group_digits(ANSWER_CHARS)
                ),
            )
        } else {
            self.remaining -= cut.shown_chars;
            (cut, String::new())
        };
        let mut tail = match (call.written(), listed_id) {
            (Some(call), _) => format!("; {call}"),
            (None, Some(id)) => format!("; id: {}", super::display_title::one_line(id)),
            (None, None) => String::new(),
        };
        if let (true, Some(offset)) = (self.full, list_offset) {
            tail.push_str(&format!(
                "; the list goes on from here with offset={offset}"
            ));
        }
        if cut.shown_chars == 0 {
            return Shown {
                text: None,
                marker: Some(format!(
                    "[none of the {} characters in this row are shown{why}{tail}]",
                    group_digits(cut.total_chars)
                )),
            };
        }
        Shown {
            marker: (!cut.is_whole()).then(|| {
                format!(
                    "[{} of the {} characters in this row are shown{why}{tail}]",
                    group_digits(cut.shown_chars),
                    group_digits(cut.total_chars)
                )
            }),
            text: Some(cut.text),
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
    const WORKSPACE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    fn node_call() -> ReadCall<'static> {
        ReadCall::Node {
            id: NODE,
            workspace_id: WORKSPACE,
        }
    }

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

    /// What the server leaves of a line of an answer.
    fn on_the_wire(text: &str) -> String {
        text.chars()
            .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
            .collect()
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
    fn a_short_text_arrives_as_it_did_before() {
        // The two ways a place put text on one line. What the client got of
        // a short text (after the server took the control characters out)
        // is what it gets now.
        let stored = "  First line.\r\n\tSecond\u{0007} line.  \n";
        let collapsed = excerpt(stored, OneLine::Collapsed, ITEM_CHARS);
        assert_eq!(collapsed.text, one_line(stored));
        assert_eq!(collapsed.text, "First line. Second line.");
        for text in [
            stored,
            "",
            "   ",
            "\n",
            "a",
            " a  b ",
            "é\u{0301}\n\n\nx",
            "\u{0000}\u{0001}",
            "a\r\nb\u{001b}[0m",
        ] {
            assert_eq!(
                excerpt(text, OneLine::Collapsed, ITEM_CHARS).text,
                one_line(text),
                "{text:?}"
            );
            let spaced = excerpt(text, OneLine::LineFeedsAsSpaces, ITEM_CHARS);
            assert_eq!(
                spaced.text,
                on_the_wire(&text.replace('\n', " ")),
                "{text:?}"
            );
            assert_eq!(spaced.text, on_the_wire(&spaced.text), "{text:?}");
            assert_eq!(spaced.shown_chars, spaced.text.chars().count());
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
    fn the_counts_are_of_the_text_the_client_receives() {
        // Line breaks and runs of spaces are one space each when displayed,
        // and the count says what is displayed.
        let stored = sentences(40).replace(". ", ".\n\n   ");
        let shown = cut(&stored, ITEM_CHARS);
        assert_eq!(shown.total_chars, one_line(&stored).chars().count());
        assert_eq!(shown.total_chars, 1_639);
        assert_eq!(shown.shown_chars, shown.text.chars().count());
        // White space and control characters that are not displayed are not
        // counted against the limit.
        let padded = format!("A{}B", " ".repeat(1_500));
        let shown = cut(&padded, ITEM_CHARS);
        assert_eq!(shown.text, "A B");
        assert!(shown.is_whole());
        for line in [OneLine::Collapsed, OneLine::LineFeedsAsSpaces] {
            // 1,201 bells and a word: the word, whole.
            let belled = format!("{}visible", "\u{0007}".repeat(1_201));
            let shown = excerpt(&belled, line, ITEM_CHARS);
            assert_eq!((shown.text.as_str(), shown.total_chars), ("visible", 7));
            // Carriage returns are not counted: the server removes them.
            let crlf = "a\r\n".repeat(401);
            let shown = excerpt(&crlf, line, ITEM_CHARS);
            assert_eq!(shown.text, on_the_wire(&shown.text));
            assert_eq!(shown.shown_chars, shown.text.chars().count());
            assert!(shown.total_chars <= 802, "{line:?}");
            // A bell between a letter and its accent is gone on the wire,
            // so the cut must not fall between the two.
            let split = format!(
                "{}\u{0007}\u{0301} tail{}",
                "a".repeat(1_200),
                " x".repeat(90)
            );
            let shown = excerpt(&split, line, ITEM_CHARS);
            assert!(
                !shown.text.ends_with('a') || shown.shown_chars < 1_200,
                "{line:?}"
            );
            let whole = on_the_wire(&split.replace('\n', " "));
            let boundaries: Vec<usize> = whole.grapheme_indices(true).map(|(at, _)| at).collect();
            assert!(boundaries.contains(&shown.text.len()), "{line:?}");
        }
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
            "Consult the Dept. Operations desk about all of the jobs we have today",
            "The old Yahoo! service and its long tail of things remain in place",
            "Steps to deploy it: 1. Build the binary and then run it somewhere else",
            "Take option B. Then nothing else was changed in the whole system",
            "It failed. then it was retried and nothing else changed in the system",
        ] {
            let text = format!("{FIRST} {rest}");
            assert!(text.chars().count() > 80);
            assert_eq!(cut(&text, 80).text, FIRST, "{rest}");
        }
        // A mark followed by more white space than is read ahead: the next
        // word is not in sight, so the mark is not taken for an end.
        let text = format!(
            "{}!{}lowercase continues",
            "X".repeat(1_189),
            " ".repeat(75)
        );
        let shown = excerpt(&text, OneLine::LineFeedsAsSpaces, ITEM_CHARS);
        assert_eq!(shown.shown_chars, 1_190, "the word end, not a sentence");
    }

    #[test]
    fn a_full_stop_after_a_number_a_file_name_or_a_url_ends_its_sentence() {
        // The full stop inside each is not an end; the one after it is.
        for (middle, ends_with) in [
            ("Use 3.14. Then apply defaults", "Use 3.14."),
            (
                "Use https://example.org/. Then apply defaults",
                "example.org/.",
            ),
            ("Edit config.yaml. Then apply defaults", "config.yaml."),
            ("It shipped in 1.0.137. Then nothing", "1.0.137."),
            ("Wait here… Then go", "Wait here…"),
            ("هل انتهينا؟ نعم", "انتهينا؟"),
            ("示例［结束。］下一条", "结束。］"),
            ("She said “It works.”] Then go", "works.”]"),
        ] {
            let text = format!("{}. {middle}{}", "x".repeat(600), " more".repeat(180));
            let shown = cut(&text, ITEM_CHARS);
            assert!(shown.text.ends_with(ends_with), "{middle}: {:?}", {
                let tail: String = shown.text.chars().skip(595).collect();
                tail
            });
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
            format!(
                "{}\u{0007}\u{0301}tail{}",
                "a".repeat(1_199),
                "b".repeat(50)
            ),
            format!("{}\r\u{0301}{}", "a".repeat(1_200), "b".repeat(50)),
            "e\u{0301}".repeat(5_000),
        ]
    }

    #[test]
    fn a_cut_never_falls_inside_a_character_or_a_grapheme_cluster() {
        // Judged on the text the client receives.
        for text in clusters() {
            for line in [OneLine::Collapsed, OneLine::LineFeedsAsSpaces] {
                let received = match line {
                    OneLine::Collapsed => one_line(&text),
                    OneLine::LineFeedsAsSpaces => on_the_wire(&text.replace('\n', " ")),
                };
                let boundaries: Vec<usize> = received
                    .grapheme_indices(true)
                    .map(|(at, _)| at)
                    .chain([received.len()])
                    .collect();
                for limit in [0, 1, 2, 3, 7, 599, 600, 1_198, 1_199, 1_200, 1_201] {
                    let shown = excerpt(&text, line, limit);
                    assert!(shown.shown_chars <= limit);
                    assert_eq!(shown.shown_chars, shown.text.chars().count());
                    assert!(received.starts_with(&shown.text));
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

    #[test]
    fn a_decision_row_names_a_call_only_for_a_node_whose_details_are_shown() {
        // A row of GET /memory/decisions (values replaced).
        let row = serde_json::json!({"id": NODE, "summary": "Keep the ledger in Postgres",
            "details": "One store.", "source": "node", "source_event_ids": [EVENT],
            "status": "active", "freshness": "fresh", "structured": {"scope": "project"}});
        let workspace = serde_json::json!(WORKSPACE);
        let call = |row: &Value, details: bool| {
            ReadCall::for_decision_row(row, Some(&workspace), details) == node_call()
        };
        assert!(call(&row, true));
        assert_eq!(
            ReadCall::for_decision_row(&row, Some(&workspace), false),
            ReadCall::None,
            "another field than details is shown"
        );
        assert_eq!(
            ReadCall::for_decision_row(&row, None, true),
            ReadCall::None,
            "the list's workspace is not known"
        );
        assert_eq!(
            ReadCall::for_decision_row(&row, Some(&serde_json::json!("home")), true),
            ReadCall::None
        );
        for (change, expected, why) in [
            (
                serde_json::json!({"node_id": NODE}),
                true,
                "the same node again",
            ),
            (
                serde_json::json!({"workspace_id": WORKSPACE, "linked": false}),
                true,
                "the list's own",
            ),
            (
                serde_json::json!({"source": "event"}),
                false,
                "an event-sourced decision",
            ),
            (
                serde_json::json!({"source": null}),
                false,
                "a row that does not say",
            ),
            (
                serde_json::json!({"node_id": EVENT}),
                false,
                "a row that names another node",
            ),
            (
                serde_json::json!({"id": "row-1"}),
                false,
                "an id that is not a UUID",
            ),
            (
                serde_json::json!({"id": null, "node_id": NODE}),
                false,
                "no id of its own",
            ),
            (
                serde_json::json!({"linked": true, "workspace_name": "Other"}),
                false,
                "a linked row",
            ),
            (
                serde_json::json!({"linked": "yes"}),
                false,
                "an unreadable linked flag",
            ),
            (
                serde_json::json!({"workspace_id": EVENT}),
                false,
                "another workspace's row",
            ),
            (
                serde_json::json!({"deleted_at": "2026-01-01T00:00:00Z"}),
                false,
                "a deleted row",
            ),
        ] {
            let mut row = row.clone();
            for (key, value) in change.as_object().unwrap() {
                row[key] = value.clone();
            }
            assert_eq!(call(&row, true), expected, "{why}");
        }
    }

    #[test]
    fn the_line_under_a_cut_text_says_how_much_is_shown_and_names_the_call() {
        let text = sentences(40);
        let mut answer = AnswerText::new();
        let shown = answer.show(&text, OneLine::Collapsed, node_call(), None);
        assert_eq!(
            shown.text.as_deref().map(|text| text.chars().count()),
            Some(1_188)
        );
        assert_eq!(
            shown.marker.as_deref(),
            Some("[1,188 of the 1,639 characters in this row are shown; read the record with memory(action=\"get_node\", node_id=\"11111111-1111-4111-8111-111111111111\", workspace_id=\"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\")]")
        );
        // A row with no call gives its id when it has one, else the counts.
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::None, Some(EVENT));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[1,188 of the 1,639 characters in this row are shown; id: 22222222-2222-4222-8222-222222222222]")
        );
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(
            shown.marker.as_deref(),
            Some("[1,188 of the 1,639 characters in this row are shown]")
        );
        // A whole text has no line under it, and an empty one shows nothing.
        let shown = answer.show("Short.", OneLine::Collapsed, node_call(), None);
        assert_eq!(
            (shown.text.as_deref(), shown.marker),
            (Some("Short."), None)
        );
        let shown = answer.show(" \n ", OneLine::Collapsed, node_call(), Some(NODE));
        assert_eq!((shown.text.as_deref(), shown.marker), (Some(""), None));
    }

    #[test]
    fn an_answer_shows_at_most_its_limit_of_long_texts_and_lists_the_rest() {
        let text = "x".repeat(ITEM_CHARS);
        let mut answer = AnswerText::new();
        let mut shown_chars = 0;
        for _ in 0..15 {
            let shown = answer.show(&text, OneLine::Collapsed, node_call(), None);
            assert_eq!(shown.marker, None);
            shown_chars += shown.text.unwrap().chars().count();
        }
        assert_eq!(shown_chars, ANSWER_CHARS);
        // The sixteenth does not fit: it shows its first 200 characters, as
        // much as before there was a limit, with its call; a row of a list
        // says where the list goes on.
        let shown = answer.show_row(&text, OneLine::Collapsed, node_call(), None, Some(15));
        assert_eq!(shown.text, Some("x".repeat(ALWAYS_SHOWN_CHARS)));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[200 of the 1,200 characters in this row are shown: this answer shows at most 18,000 characters of longer texts; read the record with memory(action=\"get_node\", node_id=\"11111111-1111-4111-8111-111111111111\", workspace_id=\"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\"); the list goes on from here with offset=15]")
        );
        // A row with no call gives the id it has, when it has one.
        let shown = answer.show(&text, OneLine::Collapsed, ReadCall::None, Some(EVENT));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[200 of the 1,200 characters in this row are shown: this answer shows at most 18,000 characters of longer texts; id: 22222222-2222-4222-8222-222222222222]")
        );
        // At a word end when there is one.
        let words = "word ".repeat(300);
        let shown = answer.show(&words, OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(shown.text, Some("word ".repeat(40).trim_end().to_string()));
        assert_eq!(
            shown.marker.as_deref(),
            Some("[199 of the 1,499 characters in this row are shown: this answer shows at most 18,000 characters of longer texts]")
        );
    }

    #[test]
    fn a_text_that_was_always_shown_whole_still_is() {
        // After the answer is full, a text of up to 200 characters is shown
        // whole, and so is every later one; a longer text shows its first
        // 200.
        let mut answer = AnswerText::with_limit(400);
        let first = answer.show(&"a".repeat(300), OneLine::Collapsed, ReadCall::None, None);
        assert!(first.text.is_some());
        let second = answer.show(&"b".repeat(300), OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(second.text, Some("b".repeat(200)));
        let short = answer.show("Rollback now", OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(
            (short.text.as_deref(), short.marker),
            (Some("Rollback now"), None)
        );
        let edge = answer.show(&"c".repeat(200), OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(edge.text, Some("c".repeat(200)));
        let long = answer.show(&"d".repeat(201), OneLine::Collapsed, node_call(), None);
        assert_eq!(long.text, Some("d".repeat(200)));
        assert!(long.marker.unwrap().contains("get_node"));
        // Short texts do not use the allowance up.
        let mut answer = AnswerText::with_limit(400);
        for _ in 0..10 {
            let shown = answer.show(&"s".repeat(150), OneLine::Collapsed, ReadCall::None, None);
            assert!(shown.text.is_some());
        }
        let long = answer.show(&"l".repeat(400), OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(long.text, Some("l".repeat(400)));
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
        // One cluster longer than the item limit shows nothing and does not
        // end the answer: the next long text is shown.
        let mut answer = AnswerText::new();
        let cluster = format!("e{}", "\u{0301}".repeat(1_400));
        let shown = answer.show(&cluster, OneLine::Collapsed, ReadCall::None, None);
        assert_eq!(
            (shown.text, shown.marker.as_deref()),
            (
                None,
                Some("[none of the 1,401 characters in this row are shown]")
            )
        );
        let next = answer.show(&"n".repeat(300), OneLine::Collapsed, ReadCall::None, None);
        assert!(next.text.is_some());
    }
}

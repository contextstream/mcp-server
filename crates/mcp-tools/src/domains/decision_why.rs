//! The why of a decision: what a capture carries, and what a reader is told
//! when none was saved.
//!
//! Nothing here calls a model or guesses. A reason is taken only from text
//! the decision itself holds, where that text says it is the reason (a
//! `Why:` / `Rationale:` label, or a sentence with "because", "so that",
//! "in order to", "due to", "the reason"). A decision whose text states no
//! reason is saved as it is, tagged [`NO_RATIONALE_TAG`], and every reader
//! is told the why was not recorded, so nobody takes the what for the why.

use serde_json::Value;

use super::excerpt::sentence_ends;

/// Tag a decision carries when it was captured with no stated reason.
pub const NO_RATIONALE_TAG: &str = "no-rationale";

/// What a reader is told about a decision saved without a why.
pub const WHY_NOT_RECORDED: &str =
    "why: not recorded (this decision was saved without a rationale; the text shown is all it holds)";

/// What a reader is told about a decision in an answer whose rows do not
/// say whether a rationale was saved (session recall): where to read it.
/// `call` reads the decision whole, rationale included.
pub fn why_elsewhere(call: &str) -> String {
    format!("why: not part of this answer; {call} shows the rationale, or says none was saved")
}

/// What a reader is told about the why of a decision row that carries no
/// rationale. Nothing when its text states a reason. "Not recorded" only
/// when the row is one that would carry a rationale had one been saved (it
/// has the decision's `structured` fields or the node's `context`); a row
/// with neither (session recall sends the text alone) names `call`, which
/// reads the decision whole, instead.
pub fn missing_why_line(decision: &Value, text: &str, call: Option<String>) -> Option<String> {
    if !lacks_a_why(decision, text) {
        return None;
    }
    let knows = ["structured", "context"]
        .into_iter()
        .any(|field| decision.get(field).is_some_and(Value::is_object));
    if knows {
        return Some(WHY_NOT_RECORDED.to_string());
    }
    call.map(|call| why_elsewhere(&call))
}

/// The most characters of a derived rationale; a longer stated reason is the
/// decision's content, not a rationale beside it.
const DERIVED_RATIONALE_MAX_CHARS: usize = 600;

/// Labels that introduce a reason, as a line's first words or a heading.
const REASON_LABELS: &[&str] = &["why", "rationale", "reason", "reasoning", "motivation"];

/// Labels that introduce the options that were not chosen.
const ALTERNATIVE_LABELS: &[&str] = &[
    "alternatives",
    "alternatives considered",
    "alternative",
    "rejected",
    "options considered",
];

/// Words that make a sentence a stated reason.
const REASON_PHRASES: &[&str] = &["because", "so that", "in order to", "due to", "the reason"];

/// True when `haystack` (lower case) holds `phrase` as whole words.
fn has_phrase(haystack: &str, phrase: &str) -> bool {
    let mut from = 0;
    while let Some(found) = haystack[from..].find(phrase) {
        let start = from + found;
        let end = start + phrase.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        from = end;
    }
    false
}

/// A line's label and what follows it: `Why: text`, `**Rationale:** text`,
/// `### Rationale` (nothing follows on the line). `None` when the line does
/// not start with one of `labels`.
fn labelled<'a>(line: &'a str, labels: &[&str]) -> Option<&'a str> {
    let stripped = line
        .trim()
        .trim_start_matches(['#', '-', '*', '>', ' '])
        .trim_start();
    let lower = stripped.to_lowercase();
    // Longest label first, so "alternatives considered" is not read as
    // "alternatives" followed by text.
    let mut labels: Vec<&str> = labels.to_vec();
    labels.sort_by_key(|label| std::cmp::Reverse(label.len()));
    for label in labels {
        if !lower.starts_with(label) {
            continue;
        }
        let Some(rest) = stripped.get(label.len()..) else {
            continue;
        };
        let rest = rest.trim_start_matches(['*', '_']);
        if rest.trim().is_empty() {
            return Some("");
        }
        if let Some(after) = rest.strip_prefix(':') {
            return Some(after.trim_start_matches(['*', '_', ' ']).trim());
        }
    }
    None
}

/// The lines under a label, up to the next blank line or heading.
fn block_after<'a>(lines: &[&'a str], from: usize) -> Vec<&'a str> {
    lines[from..]
        .iter()
        .copied()
        .take_while(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .collect()
}

fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for end in sentence_ends(text) {
        if end > start {
            out.push(text[start..end].trim());
        }
        start = end;
    }
    if start < text.len() {
        out.push(text[start..].trim());
    }
    out.retain(|sentence| !sentence.is_empty());
    out
}

/// The reason `text` itself states, in its own words: what follows a
/// `Why:` / `Rationale:` / `Reason:` label, else its sentences that say
/// "because", "so that", "in order to", "due to" or "the reason". `None`
/// when the text states no reason (nothing is inferred), or states one too
/// long to be a rationale beside the content.
pub fn stated_reason(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let Some(rest) = labelled(line, REASON_LABELS) else {
            continue;
        };
        let reason = if rest.is_empty() {
            block_after(&lines, index + 1).join(" ")
        } else {
            let mut block = vec![rest];
            block.extend(block_after(&lines, index + 1));
            block.join(" ")
        };
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        if !reason.is_empty() {
            return fits(reason);
        }
    }
    let stated: Vec<&str> = sentences(text)
        .into_iter()
        .filter(|sentence| {
            let lower = sentence.to_lowercase();
            REASON_PHRASES
                .iter()
                .any(|phrase| has_phrase(&lower, phrase))
        })
        .collect();
    if stated.is_empty() {
        return None;
    }
    fits(
        stated
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn fits(reason: String) -> Option<String> {
    (reason.chars().count() <= DERIVED_RATIONALE_MAX_CHARS).then_some(reason)
}

/// True when `text` states a reason, of any length.
pub fn states_a_reason(text: &str) -> bool {
    if text
        .lines()
        .any(|line| labelled(line, REASON_LABELS).is_some())
    {
        return true;
    }
    let lower = text.to_lowercase();
    REASON_PHRASES
        .iter()
        .any(|phrase| has_phrase(&lower, phrase))
}

/// The options `text` says were not chosen, in its own words: the items
/// under an `Alternatives:` / `Alternatives considered:` / `Rejected:` label.
/// Empty when the text names none.
pub fn stated_alternatives(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let Some(rest) = labelled(line, ALTERNATIVE_LABELS) else {
            continue;
        };
        let mut items: Vec<String> = Vec::new();
        if !rest.is_empty() {
            // On one line they are separated by semicolons.
            items.extend(rest.split(';').map(str::to_string));
        }
        items.extend(
            block_after(&lines, index + 1)
                .into_iter()
                .map(str::to_string),
        );
        let items: Vec<String> = items
            .iter()
            .map(|item| {
                item.trim()
                    .trim_start_matches(['-', '*', '•', ' '])
                    .trim_end_matches('.')
                    .trim()
                    .to_string()
            })
            .filter(|item| !item.is_empty() && item.chars().count() <= 300)
            .take(8)
            .collect();
        if !items.is_empty() {
            return items;
        }
    }
    Vec::new()
}

/// The rationale a decision carries, when it is not blank: on a row of the
/// decisions list (`structured.rationale`), on a node read by id
/// (`context.decision.rationale`), or `rationale` on the row or in its
/// metadata.
pub fn recorded_rationale(decision: &Value) -> Option<&str> {
    [
        decision.pointer("/structured/rationale"),
        decision.pointer("/context/decision/rationale"),
        decision.get("rationale"),
        decision.pointer("/context/rationale"),
        decision.pointer("/metadata/rationale"),
        decision.pointer("/metadata/decision/rationale"),
        decision.pointer("/metadata/structured/rationale"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|rationale| !rationale.is_empty())
}

/// True when a reader should be told the why was not recorded: the decision
/// carries no rationale and its text states no reason.
pub fn lacks_a_why(decision: &Value, text: &str) -> bool {
    recorded_rationale(decision).is_none() && !states_a_reason(text)
}

/// What a capture of a decision carries about its why, from what the caller
/// gave and what the decision's own text states.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CapturedWhy {
    /// The rationale to save: the caller's, else the one the content states.
    pub rationale: Option<String>,
    /// True when `rationale` was taken from the content, not given.
    pub derived: bool,
    /// True when the content states a reason too long to copy beside it:
    /// the decision has its why, in its content.
    pub in_content: bool,
    /// Options the content names as not chosen (only when the caller gave none).
    pub alternatives: Vec<String>,
}

impl CapturedWhy {
    /// True when neither the caller nor the content gives a reason.
    pub fn is_missing(&self) -> bool {
        self.rationale.is_none() && !self.in_content
    }
}

/// The why of a decision being captured. A rationale the caller gave is
/// kept as given; otherwise the reason the title and content state is
/// taken in their own words; otherwise there is none and none is made up.
pub fn captured_why(
    title: &str,
    content: &str,
    rationale: Option<&str>,
    has_alternatives: bool,
) -> CapturedWhy {
    let alternatives = if has_alternatives {
        Vec::new()
    } else {
        stated_alternatives(content)
    };
    if let Some(given) = rationale.map(str::trim).filter(|given| !given.is_empty()) {
        return CapturedWhy {
            rationale: Some(given.to_string()),
            derived: false,
            in_content: false,
            alternatives,
        };
    }
    let derived = stated_reason(content).or_else(|| stated_reason(title));
    // A reason too long to copy is still a reason: the decision has its why
    // in its content, so it is not marked as lacking one.
    let in_content = derived.is_none() && states_a_reason(content);
    CapturedWhy {
        derived: derived.is_some(),
        rationale: derived,
        in_content,
        alternatives,
    }
}

/// What the capture tools say after saving a decision that has no why.
pub fn missing_why_notice(retry: &str) -> String {
    format!(
        "[NO_RATIONALE] Saved without a why: no rationale was given and the content states no reason, so readers will be told the why was not recorded. If this session knows the reason (the person said it, or you weighed options), save it now with {retry}. Do not make one up."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_what_without_a_why_states_no_reason() {
        // The shape of the decision in the report: what was built and where
        // it is checked, with a consequence ("so no migration is needed")
        // but no reason for choosing it.
        let content = "Added a per-branch linear-history rule. It is checked in the merge \
                       check (web, API, auto-merge, merge queue; force-merge cannot bypass it). \
                       Config is stored as JSON, so no database migration is needed.";
        assert_eq!(stated_reason(content), None);
        assert!(!states_a_reason(content));
        let why = captured_why("Linear history per branch", content, None, false);
        assert!(why.is_missing());
        assert!(!why.derived);
        assert!(why.alternatives.is_empty());
    }

    #[test]
    fn a_sentence_that_says_because_is_the_reason_in_its_own_words() {
        let content = "Force-merge cannot bypass the rule. I chose this because you said every \
                       way of merging must respect it. Config is stored as JSON.";
        assert_eq!(
            stated_reason(content).as_deref(),
            Some("I chose this because you said every way of merging must respect it.")
        );
        let why = captured_why("Linear history", content, None, false);
        assert_eq!(
            why.rationale.as_deref(),
            Some("I chose this because you said every way of merging must respect it.")
        );
        assert!(why.derived);
        assert!(!why.is_missing());
    }

    #[test]
    fn a_labelled_reason_is_taken_whole_and_a_heading_takes_its_paragraph() {
        assert_eq!(
            stated_reason("Use Postgres.\nWhy: the team already runs it\nand knows its failure modes.\n\nNext steps: migrate.")
                .as_deref(),
            Some("the team already runs it and knows its failure modes.")
        );
        assert_eq!(
            stated_reason(
                "Use Postgres.\n\n### Rationale\nOne engine to operate.\n\n### Scope\nAPI only."
            )
            .as_deref(),
            Some("One engine to operate.")
        );
        assert_eq!(
            stated_reason("**Reason:** fewer moving parts").as_deref(),
            Some("fewer moving parts")
        );
    }

    #[test]
    fn a_word_that_only_contains_a_reason_word_is_not_a_reason() {
        // "whyever", "reasonable", "becauses" are not labels or phrases.
        for text in [
            "Kept the reasonable default.",
            "Whyever not: ship it.",
            "The dueto library is pinned.",
        ] {
            assert_eq!(stated_reason(text), None, "{text}");
            assert!(!states_a_reason(text), "{text}");
        }
    }

    #[test]
    fn each_reason_phrase_counts() {
        for text in [
            "We cache it so that a cold start costs one call.",
            "Batches of 100 in order to stay under the body limit.",
            "Pinned due to a regression in 2.4.",
            "The reason is the 2 MB request limit.",
            "Because the owner asked for it.",
        ] {
            assert_eq!(stated_reason(text).as_deref(), Some(text), "{text}");
        }
    }

    #[test]
    fn a_rationale_the_caller_gave_is_kept_as_given() {
        let why = captured_why(
            "Use Postgres",
            "We use Postgres because it is there.",
            Some("  One engine to operate.  "),
            false,
        );
        assert_eq!(why.rationale.as_deref(), Some("One engine to operate."));
        assert!(!why.derived);
    }

    #[test]
    fn a_reason_too_long_to_copy_stays_in_the_content_and_is_not_marked_missing() {
        let content = format!(
            "We chose it because {}.",
            "the constraint is long ".repeat(40).trim_end()
        );
        assert!(content.chars().count() > DERIVED_RATIONALE_MAX_CHARS);
        assert_eq!(stated_reason(&content), None);
        assert!(states_a_reason(&content));
        let why = captured_why("Choice", &content, None, false);
        assert!(!why.is_missing());
        assert!(!why.derived);
        assert!(why.in_content);
        assert_eq!(why.rationale, None);
    }

    #[test]
    fn alternatives_are_taken_where_the_text_lists_them() {
        assert_eq!(
            stated_alternatives("Use Postgres.\nAlternatives considered:\n- MySQL\n- SQLite, single writer.\n\nScope: API."),
            vec!["MySQL".to_string(), "SQLite, single writer".to_string()]
        );
        assert_eq!(
            stated_alternatives("Alternatives: a queue; a cron job."),
            vec!["a queue".to_string(), "a cron job".to_string()]
        );
        assert!(stated_alternatives("We use Postgres instead of MySQL.").is_empty());
        // The caller's own alternatives are not added to.
        let why = captured_why("T", "Alternatives: a queue", Some("r"), true);
        assert!(why.alternatives.is_empty());
        let why = captured_why("T", "Alternatives: a queue", Some("r"), false);
        assert_eq!(why.alternatives, vec!["a queue".to_string()]);
    }

    #[test]
    fn a_reader_is_told_only_when_no_why_exists_anywhere() {
        let bare = json!({"id": "d1", "details": "Config is stored as JSON."});
        assert!(lacks_a_why(&bare, "Config is stored as JSON."));
        let typed = json!({"id": "d1", "structured": {"rationale": "One engine."}});
        assert_eq!(recorded_rationale(&typed), Some("One engine."));
        assert!(!lacks_a_why(&typed, "Config is stored as JSON."));
        let blank = json!({"id": "d1", "structured": {"rationale": "  "}});
        assert_eq!(recorded_rationale(&blank), None);
        assert!(lacks_a_why(&blank, "Config is stored as JSON."));
        assert!(!lacks_a_why(&bare, "JSON, because no migration is needed."));
        let in_metadata = json!({"metadata": {"structured": {"rationale": "Asked for."}}});
        assert_eq!(recorded_rationale(&in_metadata), Some("Asked for."));
        // A node read by id keeps it in its context.
        let node = json!({"id": "d1", "context": {"decision": {"rationale": "One engine."}}});
        assert_eq!(recorded_rationale(&node), Some("One engine."));
    }

    #[test]
    fn an_answer_that_cannot_know_points_at_the_call_that_does() {
        assert_eq!(
            why_elsewhere("memory(action=\"get_node\", node_id=\"n1\")"),
            "why: not part of this answer; memory(action=\"get_node\", node_id=\"n1\") shows the rationale, or says none was saved"
        );
    }

    #[test]
    fn a_row_is_called_without_a_why_only_when_it_would_carry_one() {
        let call = || Some("memory(action=\"get_node\", node_id=\"n1\")".to_string());
        let text = "Config is stored as JSON.";
        // The decisions list and a node read by id carry the fields.
        for row in [
            json!({"id": "n1", "structured": {"scope": "project"}}),
            json!({"id": "n1", "context": {}}),
        ] {
            assert_eq!(
                missing_why_line(&row, text, call()).as_deref(),
                Some(WHY_NOT_RECORDED),
                "{row}"
            );
        }
        // A recalled row is its text alone: it cannot say.
        let recalled = json!({"id": "n1", "details": text});
        assert_eq!(
            missing_why_line(&recalled, text, call()),
            Some(why_elsewhere("memory(action=\"get_node\", node_id=\"n1\")"))
        );
        assert_eq!(missing_why_line(&recalled, text, None), None);
        // A why that exists, in the row or in the text, needs no line.
        let typed = json!({"structured": {"rationale": "One engine."}});
        assert_eq!(missing_why_line(&typed, text, call()), None);
        assert_eq!(
            missing_why_line(&recalled, "JSON, because it needs no migration.", call()),
            None
        );
    }

    #[test]
    fn the_notice_names_the_call_and_forbids_inventing() {
        let notice = missing_why_notice("session_capture(..., rationale=\"...\")");
        assert!(notice.starts_with("[NO_RATIONALE] Saved without a why"));
        assert!(notice.contains("session_capture(..., rationale=\"...\")"));
        assert!(notice.ends_with("Do not make one up."));
    }
}

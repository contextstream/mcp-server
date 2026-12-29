//! A card that stands open in a session of Claude Code, and when it stands no
//! longer.
//!
//! No hook says when a person answered a card where the agent runs, but the
//! session's own log does (`transcript_path`): the call behind the card starts
//! (`call-started`), or it has a result, or the agent has gone on to its next
//! message. The log can miss the call itself while its card stands open; it is
//! written with the answer then. Which call it is, its name and what it was
//! given tell. A hook that rewrites a call leaves what the agent said the call
//! is for (`description`).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::durable_capture::sha256_hex;

/// The tool with which the agent lets its person choose.
pub(super) const QUESTION: &str = "AskUserQuestion";
/// The call stands in the log's last lines. This far back, it is found also
/// behind what other calls of the same message brought.
const LOOKS_BACK: u64 = 4 * 1024 * 1024;
/// Another hook can allow a call before this one has begun.
const JUST_BEFORE_MS: u64 = 1_000;

/// What tells the call behind a card from others: nothing of what it was given
/// but fingerprints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Card {
    pub(super) tool: String,
    given: BTreeMap<String, String>,
    pub(super) opened_ms: u64,
}

/// How surely a call of the log is the card's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Likeness {
    Name,
    Purpose,
    Same,
}

impl Card {
    pub(super) fn of(input: &Value, opened_ms: u64) -> Option<Self> {
        let tool = input.get("tool_name")?.as_str()?.to_owned();
        let given = fingerprints(&tool, input.get("tool_input")?);
        Some(Self {
            tool,
            given,
            opened_ms,
        })
    }

    fn likeness(&self, tool: &str, input: &Value) -> Option<Likeness> {
        if tool != self.tool {
            return None;
        }
        let given = fingerprints(tool, input);
        let is_same = |name: &String| given.get(name) == self.given.get(name);
        // The client adds what the agent left out.
        if !given.is_empty() && given.keys().all(is_same) {
            return Some(Likeness::Same);
        }
        let purpose = "description".to_owned();
        let is_for_the_same = given.contains_key(&purpose) && is_same(&purpose);
        Some(if is_for_the_same {
            Likeness::Purpose
        } else {
            Likeness::Name
        })
    }
}

/// Each thing a call was given, by name.
fn fingerprints(tool: &str, input: &Value) -> BTreeMap<String, String> {
    let print = |value: &str| sha256_hex(value.as_bytes())[..16].to_owned();
    if tool == QUESTION {
        // The client adds something to each question.
        let asked = |question: &Value| question.get("question")?.as_str().map(str::to_owned);
        let questions = input.get("questions").and_then(Value::as_array);
        let asked: Vec<String> = questions.into_iter().flatten().filter_map(asked).collect();
        return BTreeMap::from([("questions".to_owned(), print(&asked.join("\n")))]);
    }
    input
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.as_str() != Some(""))
        .map(|(name, value)| (name.clone(), print(&value.to_string())))
        .collect()
}

/// A call of the log that can be the card's.
#[derive(Debug)]
struct Call {
    id: String,
    likeness: Likeness,
    over_ms: Option<u64>,
}

/// The session's own log, read as far as it is written.
#[derive(Debug)]
pub(super) struct Log {
    path: PathBuf,
    read_to: u64,
    /// The beginning of a line whose end is not written yet.
    line: Vec<u8>,
    message: String,
    calls: Vec<Call>,
}

impl Log {
    /// `None` when there is no log to read: nothing would say when a card is
    /// over.
    pub(super) fn open(path: PathBuf) -> Option<Self> {
        let written = std::fs::metadata(&path).ok()?.len();
        Some(Self {
            path,
            read_to: written.saturating_sub(LOOKS_BACK),
            line: Vec::new(),
            message: String::new(),
            calls: Vec::new(),
        })
    }

    /// Whether `card` stands no longer.
    pub(super) fn says_over(&mut self, card: &Card) -> bool {
        // A log that is gone says nothing any more.
        if self.read_on(card).is_none() {
            return true;
        }
        let can_be = |call: &&Call| match call.over_ms {
            None => true,
            Some(over) if over >= card.opened_ms => true,
            Some(over) => call.likeness > Likeness::Name && over + JUST_BEFORE_MS >= card.opened_ms,
        };
        let Some(best) = self
            .calls
            .iter()
            .filter(can_be)
            .map(|call| call.likeness)
            .max()
        else {
            return false;
        };
        let mut its = self
            .calls
            .iter()
            .filter(can_be)
            .filter(|c| c.likeness == best);
        its.all(|call| call.over_ms.is_some())
    }

    fn read_on(&mut self, card: &Card) -> Option<()> {
        let mut file = File::open(&self.path).ok()?;
        let written = file.metadata().ok()?.len();
        if written < self.read_to {
            return None;
        }
        file.seek(SeekFrom::Start(self.read_to)).ok()?;
        let mut added = Vec::new();
        file.take(written - self.read_to)
            .read_to_end(&mut added)
            .ok()?;
        self.read_to += added.len() as u64;
        for piece in added.split_inclusive(|byte| *byte == b'\n') {
            self.line.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                let line = std::mem::take(&mut self.line);
                // Where the reading began in the middle of a line, it is none.
                if let Ok(line) = serde_json::from_slice(&line) {
                    self.hears(&line, card);
                }
            }
        }
        Some(())
    }

    fn hears(&mut self, line: &Value, card: &Card) {
        // A subagent has cards of its own.
        if line.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let at = written_ms(line).unwrap_or(card.opened_ms);
        match text(line, "type") {
            "assistant" => {
                let message = &line["message"];
                let id = text(message, "id");
                if self.message != id {
                    self.message = id.to_owned();
                    self.ends(|_| true, at);
                }
                for part in parts(message).filter(|part| text(part, "type") == "tool_use") {
                    self.notes(card, text(part, "id"), text(part, "name"), &part["input"]);
                }
            }
            "user" => {
                let results = parts(&line["message"]).filter(|p| text(p, "type") == "tool_result");
                for result in results {
                    let id = text(result, "tool_use_id");
                    self.ends(|call| call.id == id, at);
                }
            }
            "call-started" => {
                let id = text(line, "toolUseId");
                self.notes(card, id, text(line, "name"), &line["input"]);
                self.ends(|call| call.id == id, at);
            }
            _ => {}
        }
    }

    fn notes(&mut self, card: &Card, id: &str, tool: &str, input: &Value) {
        let is_known = self.calls.iter().any(|call| call.id == id);
        if let Some(likeness) = card.likeness(tool, input).filter(|_| !is_known) {
            self.calls.push(Call {
                id: id.to_owned(),
                likeness,
                over_ms: None,
            });
        }
    }

    fn ends(&mut self, is_it: impl Fn(&Call) -> bool, at: u64) {
        for call in self.calls.iter_mut().filter(|call| is_it(call)) {
            call.over_ms.get_or_insert(at);
        }
    }
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn parts(message: &Value) -> impl Iterator<Item = &Value> {
    let parts = message.get("content").and_then(Value::as_array);
    parts.into_iter().flatten()
}

fn written_ms(line: &Value) -> Option<u64> {
    let at = chrono::DateTime::parse_from_rfc3339(text(line, "timestamp")).ok()?;
    u64::try_from(at.timestamp_millis()).ok()
}

#[cfg(test)]
#[path = "card_tests.rs"]
mod tests;

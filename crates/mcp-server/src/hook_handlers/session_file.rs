//! A host's session file (`transcript_path`), read for the hooks that store it: `session-end` and
//! `pre-compact` (mcp-server tickets 69d6f22d and 53a789bf).
//!
//! What it keeps is what the live capture keeps: the prompts the person typed, the agent's reply
//! text, and of tool calls only their names and counts. Tool inputs, tool results, file paths,
//! thinking, compaction summaries, notifications and command output never leave the machine.
//!
//! The file of a long session has gigabytes, so it is read line by line, and what is held of it at
//! any moment has a fixed limit.

mod lines;

use lines::{Line, Lines, MAX_STRING_BYTES};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::time::Instant;

#[derive(Default)]
pub(crate) struct SessionFile {
    pub(crate) tool_call_count: usize,
    /// Calls per tool name. Names and counts are all that is kept of tool calls.
    pub(crate) tool_counts: BTreeMap<String, usize>,
    pub(crate) duration_seconds: i64,
    /// Distinct files the agent edited, counted from the edit inputs, which are never sent.
    pub(crate) files_modified: usize,
    /// The names of the last [`LAST_TOOLS`] tools called, oldest first.
    pub(crate) last_tools: Vec<String>,
    /// The newest messages, up to [`MAX_MESSAGES_BYTES`].
    pub(crate) messages: Vec<Value>,
    /// How many messages the file has, those left out of `messages` too.
    pub(crate) message_count: usize,
    /// The time was up before the whole file was read: the counts are of its beginning and end.
    pub(crate) is_partly_read: bool,
    /// The last texts the agent wrote in its latest reply, oldest first, at most [`LATEST_TEXTS`]. A
    /// long run is one reply: the message that holds it begins with what was said at its start.
    pub(crate) latest_texts: Vec<String>,
    pub(crate) started_at: String,
}

impl SessionFile {
    /// Say in a transcript's `metadata` what it lacks, if anything.
    pub(crate) fn note_gaps(&self, metadata: &mut Value) {
        if self.message_count > self.messages.len() {
            metadata["older_messages_left_out"] = (self.message_count - self.messages.len()).into();
        }
        if self.is_partly_read {
            metadata["counts_are_partial"] = true.into();
        }
    }
}

/// The most the messages take as JSON. The API answers a body over 2 MiB with 413 and keeps
/// nothing of it; the rest is room for the other fields.
const MAX_MESSAGES_BYTES: usize = (2 * 1024 - 64) * 1024;
/// Bytes read at a time.
const READ_BYTES: usize = 1024 * 1024;

/// Tools that change files. A turn that called one did work (the live capture names them the
/// same way on its reply).
const FILE_EDIT_TOOLS: [&str; 4] = ["Edit", "MultiEdit", "Write", "NotebookEdit"];
/// How many of the last tool names [`SessionFile::last_tools`] keeps.
const LAST_TOOLS: usize = 10;
/// How many texts of the latest reply [`SessionFile::latest_texts`] keeps.
const LATEST_TEXTS: usize = 8;
/// Most file edits named on one reply.
const MAX_TURN_FILE_EDITS: usize = 64;
/// Most edited files told apart for `files_modified`.
const MAX_FILES_MODIFIED: usize = 100_000;
/// Most tool names counted in `tool_counts`; later new names are only in `tool_call_count`.
const MAX_TOOL_COUNT_NAMES: usize = 64;
/// Longest tool name kept, in bytes.
const MAX_TOOL_NAME_BYTES: usize = 128;
/// The reply of a turn that edited files and wrote no text.
const EDITS_ONLY_REPLY: &str = "(edited files)";
/// Tags of the lines Claude Code writes for slash commands and shell mode.
const HARNESS_TAGS: [&str; 7] = [
    "<command-name>",
    "<command-message>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
];

/// One prompt and what the agent wrote back, as the live capture stores a turn.
#[derive(Default)]
struct Turn {
    /// Its texts joined, no more of them than can matter: [`sendable`] keeps 16 KiB.
    reply: String,
    /// Its last [`LATEST_TEXTS`] texts.
    latest: Vec<String>,
    edits: Vec<&'static str>,
    timestamp: Option<String>,
}

impl Turn {
    fn say(&mut self, text: &str) {
        if self.reply.len() < MAX_STRING_BYTES {
            if !self.reply.is_empty() {
                self.reply.push_str("\n\n");
            }
            self.reply.push_str(text);
        }
        if self.latest.len() == LATEST_TEXTS {
            self.latest.remove(0);
        }
        self.latest.push(text.to_string());
    }

    /// The reply as one message naming the turn's file edits, if the agent wrote or edited
    /// anything, and its last texts in `latest`, if it has any.
    fn flush(&mut self, messages: &mut Newest, latest: &mut Vec<String>) {
        let turn = std::mem::take(self);
        if turn.reply.is_empty() && turn.edits.is_empty() {
            return;
        }
        let mut message = serde_json::json!({
            "role": "assistant",
            "content": if turn.reply.is_empty() { EDITS_ONLY_REPLY } else { &turn.reply },
            "timestamp": turn.timestamp,
        });
        if !turn.edits.is_empty() {
            message["tool_calls"] = turn
                .edits
                .iter()
                .map(|name| serde_json::json!({ "name": name }))
                .collect();
        }
        messages.push(message);
        if !turn.latest.is_empty() {
            *latest = turn.latest;
        }
    }
}

/// The newest messages, as they are sent, up to [`MAX_MESSAGES_BYTES`].
#[derive(Default)]
struct Newest {
    messages: VecDeque<Sendable>,
    bytes: usize,
    /// All that were pushed.
    count: usize,
}

struct Sendable {
    message: Value,
    /// The message where the session set an account up, if it differs. Whether it did is known
    /// only at the end of the file.
    in_setup: Option<Value>,
    bytes: usize,
}

impl Newest {
    fn push(&mut self, message: Value) {
        let text = message["content"].as_str().unwrap_or_default();
        let plain = sendable(text, false);
        let in_setup = sendable(text, true);
        let with = |text: String| {
            let mut message = message.clone();
            message["content"] = text.into();
            message
        };
        let in_setup = (in_setup != plain).then(|| with(in_setup));
        let message = with(plain);
        // With the comma after it.
        let size = |message: &Value| message.to_string().len() + 1;
        let bytes = size(&message).max(in_setup.as_ref().map_or(0, size));
        self.messages.push_back(Sendable {
            message,
            in_setup,
            bytes,
        });
        self.bytes += bytes;
        self.count += 1;
        while self.bytes > MAX_MESSAGES_BYTES {
            let Some(oldest) = self.messages.pop_front() else {
                break;
            };
            self.bytes -= oldest.bytes;
        }
    }

    fn into_messages(self, account_setup: bool) -> Vec<Value> {
        self.messages
            .into_iter()
            .map(|kept| match kept.in_setup {
                Some(message) if account_setup => message,
                _ => kept.message,
            })
            .collect()
    }
}

/// `text` as it may leave the machine. Account-setup secrets (codes, phone numbers, keys) never
/// enter a transcript. The text is scrubbed first, then capped as the live capture does: a secret
/// cut by the cap could pass the scrub.
fn sendable(text: &str, account_setup: bool) -> String {
    let scrubbed = if account_setup {
        super::common::scrub_setup_secrets(text)
    } else {
        super::common::scrub_credential_tokens(text)
    };
    // A text this long may have been cut while it was read (an escape takes up to six bytes for
    // one), and a secret with it. Its end is sent only if scrubbing left less than the cap.
    let end = if text.len() >= MAX_STRING_BYTES / 6 {
        scrubbed.len().saturating_sub(1024)
    } else {
        scrubbed.len()
    };
    capped(super::common::prefix_within_bytes(&scrubbed, end))
}

/// Parse a host session file: one user message per typed prompt and one assistant message per
/// reply (its text joined, naming the turn's file edits). Tool inputs, tool results and thinking
/// are never kept: of tool calls only their names and counts are.
///
/// Reads Claude Code's lines (`{"type": "user" | "assistant", "message": {"content": ...}}`, where
/// the content is a string or text, thinking, `tool_use` and `tool_result` blocks), and the older
/// flat lines (a top-level `content` string, top-level `tool_use` lines). Meta lines (a command's
/// output, a caveat) and subagent lines are not the person's prompts and are left out.
///
/// At `read_until` the rest of a large file is passed over but for its end.
pub(crate) fn parse_session_file(transcript_path: &str, read_until: Instant) -> SessionFile {
    // Looked at before it is opened: opening a pipe would wait for its writer.
    let Some((file, len)) = std::fs::metadata(transcript_path)
        .ok()
        .filter(|meta| meta.is_file())
        .and_then(|meta| Some((std::fs::File::open(transcript_path).ok()?, meta.len())))
    else {
        return SessionFile::default();
    };
    let file = std::io::BufReader::with_capacity(READ_BYTES, file);
    let mut lines = Lines::new(file, len, read_until);

    let mut stats = SessionFile::default();
    // Only counted, so a hash stands for each path.
    let mut modified_files = HashSet::new();
    let path_hash = RandomState::new();
    let mut account_setup = false;
    let mut messages = Newest::default();
    let mut turn = Turn::default();
    let mut latest_texts: Vec<String> = Vec::new();
    let mut first_timestamp: Option<chrono::DateTime<chrono::FixedOffset>> = None;
    let mut last_timestamp: Option<chrono::DateTime<chrono::FixedOffset>> = None;

    let mut tool_call = |stats: &mut SessionFile, turn: &mut Turn, name: &str, input: &Value| {
        stats.tool_call_count += 1;
        // A name is copied from the file as it is; MCP names carry the person's server names.
        let name = super::common::prefix_within_bytes(name, MAX_TOOL_NAME_BYTES);
        stats.last_tools.push(name.to_string());
        if stats.last_tools.len() > LAST_TOOLS {
            stats.last_tools.remove(0);
        }
        if stats.tool_counts.len() < MAX_TOOL_COUNT_NAMES || stats.tool_counts.contains_key(name) {
            *stats.tool_counts.entry(name.to_string()).or_default() += 1;
        }
        if let Some(tool) = FILE_EDIT_TOOLS.iter().find(|tool| **tool == name) {
            if turn.edits.len() < MAX_TURN_FILE_EDITS {
                turn.edits.push(tool);
            }
            if let Some(path) = input
                .get("file_path")
                .or_else(|| input.get("notebook_path"))
                .and_then(Value::as_str)
            {
                if modified_files.len() < MAX_FILES_MODIFIED {
                    modified_files.insert(path_hash.hash_one(path));
                }
            }
        }
    };

    while let Some(line) = lines.next() {
        let line = match line {
            // A line that is not all UTF-8 is read with its bad bytes replaced.
            Line::Json(bytes) => String::from_utf8_lossy(bytes),
            Line::PassedOver => {
                // What was not read cannot rule out account setup.
                account_setup = true;
                continue;
            }
            Line::Skipped => {
                stats.is_partly_read = true;
                account_setup = true;
                turn.flush(&mut messages, &mut latest_texts);
                continue;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let entry: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        account_setup |= super::common::names_account_tool(&entry);
        let flag = |key: &str| entry.get(key).and_then(Value::as_bool) == Some(true);
        if flag("isSidechain") {
            continue;
        }

        // Some hosts write a flat line with a bare `role` and no `type`. A bare-role line whose
        // text sits in a `message` object is another host's format and is not read.
        let msg_type = entry
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| {
                entry
                    .get("message")
                    .is_none()
                    .then(|| entry.get("role").and_then(Value::as_str))
                    .flatten()
            })
            .unwrap_or("");
        // One invalid time would reject the entire save. Preserve the host's
        // exact spelling when valid and send null when the time is unknown.
        let timestamp = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .filter(|_| matches!(msg_type, "user" | "assistant" | "tool_use" | "tool_result"))
            .and_then(|raw| {
                let ts = chrono::DateTime::parse_from_rfc3339(raw).ok()?;
                if first_timestamp.is_none_or(|first| ts < first) {
                    first_timestamp = Some(ts);
                    stats.started_at = raw.to_owned();
                }
                if last_timestamp.is_none_or(|last| ts > last) {
                    last_timestamp = Some(ts);
                }
                Some(raw)
            });

        // Claude Code nests the content in `message`; older flat lines carry it at the top.
        let content = entry
            .get("message")
            .and_then(|message| message.get("content"))
            .or_else(|| entry.get("content"));
        match msg_type {
            "user" => {
                // Not the person's words: a command's output or a caveat (meta), and the
                // compaction summary Claude Code writes as a user line (it holds paths and code).
                if flag("isMeta") || flag("isCompactSummary") || flag("isVisibleInTranscriptOnly") {
                    continue;
                }
                if let Some(prompt) = typed_prompt(content) {
                    turn.flush(&mut messages, &mut latest_texts);
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": prompt,
                        "timestamp": timestamp,
                    }));
                }
            }
            "assistant" => {
                match content {
                    Some(Value::String(text)) if !text.trim().is_empty() => {
                        turn.say(text.trim());
                    }
                    Some(Value::Array(blocks)) => {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(text) = block
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|text| !text.is_empty())
                                    {
                                        turn.say(text);
                                    }
                                }
                                Some("tool_use") => {
                                    let name = block.get("name").and_then(Value::as_str);
                                    let input = block.get("input").unwrap_or(&Value::Null);
                                    tool_call(&mut stats, &mut turn, name.unwrap_or(""), input);
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if let Some(raw) = timestamp {
                    turn.timestamp = Some(raw.to_owned());
                }
            }
            "tool_use" => {
                let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                let input = entry.get("input").unwrap_or(&Value::Null);
                tool_call(&mut stats, &mut turn, name, input);
            }
            _ => {}
        }
    }
    turn.flush(&mut messages, &mut latest_texts);

    stats.duration_seconds = match (first_timestamp, last_timestamp) {
        (Some(first), Some(last)) => (last - first).num_seconds(),
        _ => 0,
    };
    stats.files_modified = modified_files.len();
    if stats.started_at.is_empty() {
        stats.started_at = chrono::Utc::now().to_rfc3339();
    }

    stats.message_count = messages.count;
    stats.messages = messages.into_messages(account_setup);
    stats.latest_texts = latest_texts
        .iter()
        .map(|text| sendable(text, account_setup))
        .collect();
    stats
}

/// The words of a prompt the person typed: a string, or text blocks with no tool result.
fn typed_prompt(content: Option<&Value>) -> Option<String> {
    let text = match content? {
        Value::String(text) => text.trim().to_string(),
        Value::Array(blocks) => {
            if blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            {
                return None;
            }
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => return None,
    };
    if text.is_empty() || is_harness_text(&text) {
        return None;
    }
    Some(text)
}

/// Text the host wrote on the person's line: a task or subagent notification (its result and
/// output file), or a slash command or shell-mode command with its output. The live capture never
/// stores these either.
fn is_harness_text(text: &str) -> bool {
    super::transcript_capture::is_harness_notification(text)
        || HARNESS_TAGS.iter().any(|tag| text.contains(tag))
}

/// SessionEnd can supply just the final reply. Without a usable transcript we
/// cannot rule out account setup, so apply the full scrub before truncating.
pub(crate) fn fallback_reply(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || is_harness_text(text) {
        return None;
    }
    Some(capped(&super::common::scrub_setup_secrets(text)))
}

/// A message as the live capture bounds it: at most 16 KiB, cut on a character boundary.
fn capped(text: &str) -> String {
    super::transcript_capture::cap_transcript_message(
        text,
        super::transcript_capture::MAX_TRANSCRIPT_MESSAGE_BYTES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(lines: &[Value]) -> SessionFile {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&path, text.join("\n")).unwrap();
        parse_session_file(path.to_str().unwrap(), far())
    }

    fn far() -> Instant {
        Instant::now() + std::time::Duration::from_secs(3600)
    }

    #[test]
    fn missing_host_times_do_not_invalidate_the_whole_session() {
        #[derive(serde::Deserialize)]
        struct Message {
            timestamp: Option<chrono::DateTime<chrono::Utc>>,
        }

        let stats = parse(&[
            serde_json::json!({"type":"user","content":"First"}),
            serde_json::json!({"type":"tool_use","name":"Edit"}),
            serde_json::json!({"type":"user","content":"Second","timestamp":"invalid"}),
            serde_json::json!({"type":"assistant","content":"Done","timestamp":""}),
            serde_json::json!({"role":"user","content":"Third","timestamp":"2026-01-01T03:00:00+03:00"}),
            serde_json::json!({"type":"assistant","content":"Ok","timestamp":"2026-01-01T00:00:03Z"}),
        ]);
        let messages: Vec<Message> =
            serde_json::from_value(serde_json::json!(stats.messages)).unwrap();
        assert_eq!(messages.len(), 6);
        assert!(messages[..4].iter().all(|m| m.timestamp.is_none()));
        assert!(messages[4..].iter().all(|m| m.timestamp.is_some()));
        assert_eq!(stats.messages[1]["content"], EDITS_ONLY_REPLY);
        assert_eq!(stats.messages[4]["timestamp"], "2026-01-01T03:00:00+03:00");
        assert_eq!(stats.started_at, "2026-01-01T03:00:00+03:00");
        assert_eq!(stats.duration_seconds, 3);
    }

    #[test]
    fn a_tool_result_is_never_kept() {
        let stats = parse(&[
            serde_json::json!({"type": "user", "content": "Read it"}),
            serde_json::json!({"type": "tool_use", "name": "Read", "input": {"file_path": "a"}}),
            serde_json::json!({"type": "tool_result", "name": "Read", "content": "RESULT"}),
            serde_json::json!({"type": "assistant", "content": "Done"}),
        ]);
        let text = serde_json::to_string(&stats.messages).unwrap();
        assert!(!text.contains("RESULT"), "{text}");
        assert!(!text.contains("\"a\""), "{text}");
        assert_eq!(stats.messages.len(), 2, "{text}");
        assert_eq!(stats.tool_call_count, 1);
        assert_eq!(stats.files_modified, 0);
    }

    #[test]
    fn flat_lines_keep_their_turns_and_count_distinct_edited_files() {
        let stats = parse(&[
            serde_json::json!({"type": "user", "content": "Fix both", "timestamp": "2026-01-01T00:00:00Z"}),
            serde_json::json!({"type": "tool_use", "name": "Edit", "input": {"file_path": "a"}}),
            serde_json::json!({"type": "tool_use", "name": "Edit", "input": {"file_path": "a"}}),
            serde_json::json!({"type": "tool_use", "name": "NotebookEdit", "input": {"notebook_path": "b"}}),
            serde_json::json!({"type": "assistant", "content": "Fixed", "timestamp": "2026-01-01T00:00:09Z"}),
        ]);
        assert_eq!(stats.files_modified, 2);
        assert_eq!(stats.duration_seconds, 9);
        assert_eq!(stats.started_at, "2026-01-01T00:00:00Z");
        assert_eq!(
            stats.messages[1]["tool_calls"],
            serde_json::json!([{"name": "Edit"}, {"name": "Edit"}, {"name": "NotebookEdit"}])
        );
        assert_eq!(stats.tool_counts.get("Edit"), Some(&2));
    }

    #[test]
    fn secrets_are_scrubbed_before_a_message_is_capped() {
        // In an account-setup session a phone number is redacted from 8 digits on. Cut by the
        // 16 KiB cap first, it would keep only 6 digits and pass the scrub.
        let prompt = format!("{} +15555550123", "x".repeat(16 * 1024 - 11));
        let stats = parse(&[
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "mcp__contextstream__account", "input": {}}]}}),
            serde_json::json!({"type": "user", "message": {"content": prompt}}),
        ]);
        let sent = stats.messages[0]["content"].as_str().unwrap();
        assert!(sent.len() <= 16 * 1024, "{}", sent.len());
        assert!(!sent.contains("+155555"), "{}", &sent[sent.len() - 40..]);
    }

    #[test]
    fn the_latest_texts_are_the_end_of_the_latest_reply_and_scrubbed() {
        let said = |text: &str| serde_json::json!({"type": "assistant", "content": text});
        let mut lines = vec![
            serde_json::json!({"type": "user", "content": "Land it"}),
            said("An older reply"),
            serde_json::json!({"type": "user", "content": "And now release it"}),
        ];
        lines.extend((0..20).map(|step| said(&format!("Step {step}"))));
        // A run that has only called tools since the latest prompt keeps the reply before it.
        let mut asked_again = lines.clone();
        asked_again.push(serde_json::json!({"type": "user", "content": "Go on"}));
        asked_again.push(serde_json::json!({"type": "tool_use", "name": "Edit", "input": {}}));
        for lines in [lines, asked_again] {
            let stats = parse(&lines);
            assert_eq!(stats.latest_texts.len(), LATEST_TEXTS);
            assert_eq!(stats.latest_texts.last().unwrap(), "Step 19");
        }

        let stats = parse(&[
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "mcp__contextstream__account", "input": {}},
                {"type": "text", "text": "I call +15555550123"}]}}),
        ]);
        assert!(
            !stats.latest_texts[0].contains("5555550123"),
            "{:?}",
            stats.latest_texts
        );
    }

    #[test]
    fn a_tool_name_is_kept_to_128_bytes() {
        let long = "mcp__".to_string() + &"n".repeat(300);
        let stats = parse(&[serde_json::json!({"type": "tool_use", "name": long, "input": {}})]);
        let name = stats.tool_counts.keys().next().unwrap();
        assert!(name.len() <= 128, "{}", name.len());
    }

    #[test]
    fn the_newest_messages_are_kept_up_to_what_a_request_takes_and_all_are_counted() {
        let text = "word \"quoted\"\n".repeat(1_000);
        let lines: Vec<Value> = (0..400)
            .map(|at| serde_json::json!({"type": "user", "content": format!("{at} {text}")}))
            .collect();
        let stats = parse(&lines);
        assert_eq!(stats.message_count, 400);
        let size = serde_json::to_string(&stats.messages).unwrap().len();
        assert!(size <= MAX_MESSAGES_BYTES + 1, "{size}");
        assert!(size > MAX_MESSAGES_BYTES - 20_000, "{size}");
        let first = 400 - stats.messages.len();
        for (at, message) in (first..400).zip(&stats.messages) {
            let content = message["content"].as_str().unwrap();
            assert!(content.starts_with(&format!("{at} ")));
        }

        let mut metadata = serde_json::json!({});
        stats.note_gaps(&mut metadata);
        assert_eq!(
            metadata,
            serde_json::json!({"older_messages_left_out": first})
        );
    }

    #[test]
    fn a_reply_of_a_whole_day_is_sent_as_it_begins() {
        let said: Vec<String> = (0..3_000)
            .map(|step| format!("Step {step}: {}", "a word ".repeat(40).trim()))
            .collect();
        let lines: Vec<Value> = said
            .iter()
            .map(|text| serde_json::json!({"type": "assistant", "content": text}))
            .collect();
        let stats = parse(&lines);
        assert_eq!(stats.messages[0]["content"], capped(&said.join("\n\n")));
        assert_eq!(stats.latest_texts, said[3_000 - LATEST_TEXTS..]);
    }

    #[test]
    fn a_secret_cut_while_it_was_read_is_not_sent() {
        // Masking leaves so little of this text that its end, half a phone number, would be sent.
        let key = format!("cbiq_{}", "a".repeat(MAX_STRING_BYTES - 15));
        let stats = parse(&[
            serde_json::json!({"type": "tool_use", "name": "account", "input": {}}),
            serde_json::json!({"type": "user", "content": format!("{key} +15555550123")}),
            serde_json::json!({"type": "user", "content": "Next"}),
        ]);
        let text = serde_json::to_string(&stats.messages).unwrap();
        assert!(!text.contains("5555"), "{text}");
        assert!(text.contains("Next"), "{text}");
    }

    #[test]
    fn a_line_passed_over_cannot_rule_out_account_setup() {
        let stats = parse(&[
            serde_json::json!({"type": "user", "content": "The code is 123456"}),
            serde_json::json!({"type": "assistant", "content": vec![0; 2 * MAX_STRING_BYTES]}),
            serde_json::json!({"type": "assistant", "content": "Thanks"}),
        ]);
        assert_eq!(stats.messages[0]["content"], "The code is [code]");
        assert_eq!(stats.messages[1]["content"], "Thanks");
    }

    #[test]
    fn when_the_time_is_up_the_newest_messages_are_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let output = serde_json::json!({"type": "tool_result", "content": "x".repeat(1 << 20)});
        let mut text = serde_json::json!({"type": "user", "content": "First"}).to_string();
        text.push('\n');
        text.push_str(&format!("{output}\n").repeat(70));
        text.push_str(&serde_json::json!({"type": "user", "content": "Last 123456"}).to_string());
        std::fs::write(&path, text).unwrap();
        let stats = parse_session_file(path.to_str().unwrap(), Instant::now());
        assert!(stats.is_partly_read);
        // A call that set an account up may be in what was not read.
        assert_eq!(stats.messages.last().unwrap()["content"], "Last [code]");
        let mut metadata = serde_json::json!({});
        stats.note_gaps(&mut metadata);
        assert_eq!(metadata, serde_json::json!({"counts_are_partial": true}));
    }

    #[test]
    fn a_missing_file_is_empty() {
        let stats = parse_session_file("/nonexistent/transcript.jsonl", far());
        assert!(stats.messages.is_empty());
        assert_eq!(stats.tool_call_count, 0);
    }
}

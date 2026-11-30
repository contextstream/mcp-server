//! SessionEnd (Stop) hook handler.
//!
//! Saves the full transcript when a session ends.
//! This captures the final exchange that the lagging UserPromptSubmit hook misses.

use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use super::{read_stdin_json, write_stdout_json, HookOutput};

/// Handle the Stop/SessionEnd hook.
pub async fn handle() -> Result<()> {
    if std::env::var("CONTEXTSTREAM_SESSION_END_ENABLED")
        .ok()
        .is_some_and(|v| super::common::parse_hook_bool(&v) == Some(false))
    {
        // Silent exit - no output needed for Stop hooks
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    let input = read_stdin_json()?;
    // The session is over: its open runs end now, honestly.
    super::run_progress::session_ended(&input, &super::common::extract_cwd(&input)).await;

    let session_id = input
        .get("session_id")
        .and_then(|v| v.as_str())
        .or_else(|| input.get("trajectory_id").and_then(|v| v.as_str()))
        .or_else(|| input.get("execution_id").and_then(|v| v.as_str()))
        .unwrap_or("unknown");
    let transcript_path = input
        .get("transcript_path")
        .and_then(|v| v.as_str())
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("transcript_path"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("");
    let reason = input
        .get("reason")
        .and_then(|v| v.as_str())
        .or_else(|| input.get("agent_action_name").and_then(|v| v.as_str()))
        .unwrap_or("user_exit");
    let last_assistant_message = input
        .get("last_assistant_message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from);
    let cwd = input
        .get("cwd")
        .and_then(|v| v.as_str())
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("cwd"))
                .and_then(|v| v.as_str())
        })
        .map(String::from)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|p| p.to_str().map(String::from))
        })
        .unwrap_or_default();

    let config = load_config(&cwd);

    if config.api_key.is_empty() {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    // Parse transcript
    let mut stats = if !transcript_path.is_empty() && Path::new(transcript_path).exists() {
        parse_transcript_stats(transcript_path)
    } else {
        TranscriptStats::default()
    };

    if stats.messages.is_empty() {
        if let Some(message) = last_assistant_message {
            stats.messages.push(serde_json::json!({
                "role": "assistant",
                "content": message,
                "timestamp": chrono::Utc::now().to_rfc3339(),
            }));
        }
    }

    // Save transcript if enabled (disabled by default).
    // Priority:
    // 1) Hook payload override (`transcripts_enabled` / `save_transcript`)
    // 2) Environment / .mcp.json policy
    let save_transcript = input
        .get("transcripts_enabled")
        .and_then(|v| v.as_bool())
        .or_else(|| input.get("save_transcript").and_then(|v| v.as_bool()))
        .unwrap_or(config.save_transcript_default);

    if save_transcript && !stats.messages.is_empty() {
        let _ = save_full_transcript(&config, session_id, &stats, reason).await;
    }

    // Save summary event
    let _ = save_summary_event(&config, session_id, &stats, reason).await;

    // Silent exit - no output for Stop hooks
    write_stdout_json(&HookOutput::empty())?;
    Ok(())
}

// ============================================================================
// Config Loading
// ============================================================================

struct ApiConfig {
    api_key: String,
    api_url: String,
    workspace_id: Option<String>,
    project_id: Option<String>,
    save_transcript_default: bool,
}

fn load_config(cwd: &str) -> ApiConfig {
    let resolved = super::common::load_transcript_hook_config(
        cwd,
        "CONTEXTSTREAM_SESSION_END_SAVE_TRANSCRIPT",
        true,
    );
    ApiConfig {
        api_key: resolved.api_key,
        api_url: resolved.api_url,
        workspace_id: resolved.workspace_id,
        project_id: resolved.project_id,
        save_transcript_default: resolved.save_transcript_default,
    }
}

// ============================================================================
// Transcript Parsing
// ============================================================================

#[derive(Default)]
struct TranscriptStats {
    tool_call_count: usize,
    /// Calls per tool name. Names and counts are all that is kept of tool calls.
    tool_counts: BTreeMap<String, usize>,
    duration_seconds: i64,
    /// Distinct files the agent edited, counted from the edit inputs, which are never sent.
    files_modified: usize,
    messages: Vec<Value>,
    started_at: String,
}

/// Tools that change files. A turn that called one did work (the live capture names them the
/// same way on its reply).
const FILE_EDIT_TOOLS: [&str; 4] = ["Edit", "MultiEdit", "Write", "NotebookEdit"];
/// Most file edits named on one reply.
const MAX_TURN_FILE_EDITS: usize = 64;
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
    reply: Vec<String>,
    edits: Vec<&'static str>,
    timestamp: String,
}

impl Turn {
    /// The reply as one message naming the turn's file edits, if the agent wrote or edited
    /// anything.
    fn flush(&mut self, messages: &mut Vec<Value>) {
        let turn = std::mem::take(self);
        if turn.reply.is_empty() && turn.edits.is_empty() {
            return;
        }
        let mut message = serde_json::json!({
            "role": "assistant",
            "content": if turn.reply.is_empty() {
                EDITS_ONLY_REPLY.to_string()
            } else {
                turn.reply.join("\n\n")
            },
            "timestamp": turn.timestamp,
        });
        if !turn.edits.is_empty() {
            message["tool_calls"] = Value::Array(
                turn.edits
                    .iter()
                    .take(MAX_TURN_FILE_EDITS)
                    .map(|name| serde_json::json!({ "name": name }))
                    .collect(),
            );
        }
        messages.push(message);
    }
}

/// Parse a host session file: one user message per typed prompt and one assistant message per
/// reply (its text joined, naming the turn's file edits). Tool inputs, tool results and thinking
/// are never kept: of tool calls only their names and counts are.
///
/// Reads Claude Code's lines (`{"type": "user" | "assistant", "message": {"content": ...}}`, where
/// the content is a string or text, thinking, `tool_use` and `tool_result` blocks), and the older
/// flat lines (a top-level `content` string, top-level `tool_use` lines). Meta lines (a command's
/// output, a caveat) and subagent lines are not the person's prompts and are left out.
fn parse_transcript_stats(transcript_path: &str) -> TranscriptStats {
    // A file that is not all UTF-8 still yields its readable lines.
    let content = match std::fs::read(transcript_path) {
        Ok(bytes) => String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
        Err(_) => return TranscriptStats::default(),
    };

    let mut stats = TranscriptStats::default();
    let mut modified_files = HashSet::new();
    let mut turn = Turn::default();
    let mut first_timestamp: Option<chrono::DateTime<chrono::FixedOffset>> = None;
    let mut last_timestamp: Option<chrono::DateTime<chrono::FixedOffset>> = None;

    let mut tool_call = |stats: &mut TranscriptStats,
                         turn: &mut Turn,
                         name: &str,
                         input: &Value| {
        stats.tool_call_count += 1;
        // A name is copied from the file as it is; MCP names carry the person's server names.
        let name = super::common::prefix_within_bytes(name, MAX_TOOL_NAME_BYTES);
        if stats.tool_counts.len() < MAX_TOOL_COUNT_NAMES || stats.tool_counts.contains_key(name) {
            *stats.tool_counts.entry(name.to_string()).or_default() += 1;
        }
        if let Some(tool) = FILE_EDIT_TOOLS.iter().find(|tool| **tool == name) {
            turn.edits.push(tool);
            if let Some(path) = input
                .get("file_path")
                .or_else(|| input.get("notebook_path"))
                .and_then(Value::as_str)
            {
                modified_files.insert(path.to_string());
            }
        }
    };

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let entry: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let flag = |key: &str| entry.get(key).and_then(Value::as_bool) == Some(true);
        if flag("isSidechain") {
            continue;
        }

        let msg_type = entry.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let timestamp = entry
            .get("timestamp")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        if matches!(msg_type, "user" | "assistant" | "tool_use" | "tool_result") {
            if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&timestamp) {
                if first_timestamp.is_none_or(|first| ts < first) {
                    first_timestamp = Some(ts);
                    stats.started_at = timestamp.clone();
                }
                if last_timestamp.is_none_or(|last| ts > last) {
                    last_timestamp = Some(ts);
                }
            }
        }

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
                    turn.flush(&mut stats.messages);
                    stats.messages.push(serde_json::json!({
                        "role": "user",
                        "content": prompt,
                        "timestamp": timestamp,
                    }));
                }
            }
            "assistant" => {
                match content {
                    Some(Value::String(text)) if !text.trim().is_empty() => {
                        turn.reply.push(text.trim().to_string());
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
                                        turn.reply.push(text.to_string());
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
                turn.timestamp = timestamp;
            }
            "tool_use" => {
                let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                let input = entry.get("input").unwrap_or(&Value::Null);
                tool_call(&mut stats, &mut turn, name, input);
            }
            _ => {}
        }
    }
    turn.flush(&mut stats.messages);

    stats.duration_seconds = match (first_timestamp, last_timestamp) {
        (Some(first), Some(last)) => (last - first).num_seconds(),
        _ => 0,
    };
    stats.files_modified = modified_files.len();
    if stats.started_at.is_empty() {
        stats.started_at = chrono::Utc::now().to_rfc3339();
    }

    // Account-setup secrets (codes, phone numbers, keys) never enter a
    // transcript. Scrub whole messages, then cap them as the live capture
    // does: a secret cut by the cap first could pass the scrub.
    stats.messages = super::common::scrub_account_setup_messages_with_hint(
        std::mem::take(&mut stats.messages),
        super::common::transcript_has_account_setup(&content),
    );
    for message in &mut stats.messages {
        if let Some(text) = message.get("content").and_then(Value::as_str) {
            message["content"] = Value::String(capped(text));
        }
    }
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

/// A message as the live capture bounds it: at most 16 KiB, cut on a character boundary.
fn capped(text: &str) -> String {
    super::transcript_capture::cap_transcript_message(
        text,
        super::transcript_capture::MAX_TRANSCRIPT_MESSAGE_BYTES,
    )
}

// ============================================================================
// API Saves
// ============================================================================

async fn save_full_transcript(
    config: &ApiConfig,
    session_id: &str,
    stats: &TranscriptStats,
    reason: &str,
) -> Result<()> {
    let mut payload = serde_json::json!({
        "session_id": session_id,
        "messages": stats.messages,
        "started_at": stats.started_at,
        "source_type": "session_end",
        "title": format!("Session transcript ({})", reason),
        "metadata": {
            "reason": reason,
            "tool_call_count": stats.tool_call_count,
            "tool_counts": stats.tool_counts,
            "files_modified_count": stats.files_modified,
            "duration_seconds": stats.duration_seconds,
        },
        "tags": ["session_end", reason],
    });

    if let Some(ref ws_id) = config.workspace_id {
        payload
            .as_object_mut()
            .unwrap()
            .insert("workspace_id".to_string(), Value::String(ws_id.clone()));
    }
    if let Some(ref proj_id) = config.project_id {
        payload
            .as_object_mut()
            .unwrap()
            .insert("project_id".to_string(), Value::String(proj_id.clone()));
    }

    let client = super::api_http_client();
    let _ = client
        .post(format!("{}/api/v1/transcripts", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await;

    Ok(())
}

async fn save_summary_event(
    config: &ApiConfig,
    session_id: &str,
    stats: &TranscriptStats,
    reason: &str,
) -> Result<()> {
    let summary_content = serde_json::json!({
        "session_id": session_id,
        "reason": reason,
        "stats": {
            "messages": stats.messages.len(),
            "tool_calls": stats.tool_call_count,
            "duration_seconds": stats.duration_seconds,
            "files_modified": stats.files_modified,
        },
        "ended_at": chrono::Utc::now().to_rfc3339(),
    });

    let mut payload = serde_json::json!({
        "event_type": "uncategorized",
        "title": format!("Session Ended: {}", reason),
        "content": summary_content.to_string(),
        "importance": "low",
        "tags": ["session", "end", reason],
        "source_type": "hook",
    });

    if let Some(ref ws_id) = config.workspace_id {
        payload
            .as_object_mut()
            .unwrap()
            .insert("workspace_id".to_string(), Value::String(ws_id.clone()));
    }

    let client = super::api_http_client();
    let _ = client
        .post(format!("{}/api/v1/memory/events", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(lines: &[Value]) -> TranscriptStats {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&path, text.join("\n")).unwrap();
        parse_transcript_stats(path.to_str().unwrap())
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
    fn a_tool_name_is_kept_to_128_bytes() {
        let long = "mcp__".to_string() + &"n".repeat(300);
        let stats = parse(&[serde_json::json!({"type": "tool_use", "name": long, "input": {}})]);
        let name = stats.tool_counts.keys().next().unwrap();
        assert!(name.len() <= 128, "{}", name.len());
    }

    #[test]
    fn a_missing_file_is_empty() {
        let stats = parse_transcript_stats("/nonexistent/transcript.jsonl");
        assert!(stats.messages.is_empty());
        assert_eq!(stats.tool_call_count, 0);
    }
}

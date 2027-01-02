//! PreCompact hook handler.
//!
//! Saves session state before context compaction occurs.
//! This preserves conversation context that would otherwise be lost.
//!
//! Snapshot-first save strategy:
//! 1. Save a compact structured `session_snapshot` (primary restore artifact)
//! 2. Save full transcript as archival secondary support (optional)

use anyhow::Result;
use serde_json::Value;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::answer::{self, Answer};
use super::{read_stdin_json, write_stdout_json, HookOutput};

/// How long this hook takes at most, counted from its process's start: Claude Code stops it at
/// 30 s and Cursor at 15 s (the limits setup writes), and the compaction waits for it. At the
/// deadline it answers as ever and ends, and what it had not sent is not sent.
const BUDGET: Duration = Duration::from_secs(25);
const CURSOR_BUDGET: Duration = Duration::from_secs(12);
/// The process ends this long after its deadline at the latest.
const END_AFTER_DEADLINE: Duration = Duration::from_millis(500);

/// Handle the PreCompact hook.
pub async fn handle() -> Result<()> {
    // Check if disabled
    if std::env::var("CONTEXTSTREAM_PRECOMPACT_ENABLED")
        .ok()
        .is_some_and(|v| super::common::parse_hook_bool(&v) == Some(false))
    {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    let started = answer::process_started();
    let input = read_stdin_json()?;
    let budget = if super::input_is_cursor(&input) {
        CURSOR_BUDGET
    } else {
        BUDGET
    };
    let budget = answer::default_budget(budget, answer::START_IS_READ);
    let deadline = started + budget;

    // Claude Code's PreCompact hook schema does not accept hook-specific output.
    // The answer is empty whatever becomes of the saves below, so that the
    // hook validates cleanly across supported editors.
    let empty = Answer::new(super::stdout_json_line(&HookOutput::empty()).ok().flatten());
    answer::publish(empty.clone());
    answer::answer_by(deadline, deadline + END_AFTER_DEADLINE);

    // The rest of the budget is for the two requests.
    save(&input, started + budget * 3 / 5).await;

    answer::give(empty);
    Ok(())
}

/// Save the snapshot and the transcript of the session `input` names, reading its file until
/// `read_until`. Nothing while another process does.
async fn save(input: &Value, read_until: Instant) {
    let Ok(_turn) = Turn::take(input) else {
        return;
    };

    // The compaction goes in the session's journal, which is kept on this
    // machine and only where it is turned on (`journal`).
    if let Some(session) = super::common::host_session_key(input) {
        super::journal::record(&session, super::journal::Event::Compacted);
    }

    let session_id = input
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let trigger = input
        .get("trigger")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let transcript_path = input
        .get("transcript_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let cwd = super::common::extract_cwd(input);

    // The key, address, workspace and project the session's context is asked
    // with, and the transcript policy of the env and the editors' MCP configs.
    let config = load_config(input, &cwd);

    // Auto-save if enabled and we have an API key (enabled by default).
    // Priority:
    // 1) What the person said of this conversation (`save_choice`)
    // 2) Hook payload override (`transcripts_enabled` / `auto_save`)
    // 3) Environment / remote HTTP headers / local stdio env policy
    let auto_save = super::save_choice::may_be_copied_whole(input)
        && input
            .get("transcripts_enabled")
            .and_then(|v| v.as_bool())
            .or_else(|| input.get("auto_save").and_then(|v| v.as_bool()))
            .unwrap_or(config.auto_save_default);

    let mut save_status = String::new();
    if auto_save && !config.api_key.is_empty() {
        let transcript_data = if !transcript_path.is_empty() && Path::new(transcript_path).exists()
        {
            parse_transcript(transcript_path, read_until)
        } else {
            TranscriptData::default()
        };
        let snapshot_result = save_snapshot(&config, session_id, &transcript_data, trigger).await;
        let transcript_result =
            save_full_transcript(&config, session_id, &transcript_data, trigger).await;

        if snapshot_result.success {
            if transcript_result.success {
                save_status = format!(
                    "\n[ContextStream: {} | {}]",
                    snapshot_result.message, transcript_result.message
                );
            } else {
                save_status = format!(
                    "\n[ContextStream: {} | Transcript archival failed: {}]",
                    snapshot_result.message, transcript_result.message
                );
            }
        } else if transcript_result.success {
            save_status = format!(
                "\n[ContextStream: Transcript archived but snapshot save failed: {}]",
                snapshot_result.message
            );
        } else {
            save_status = format!(
                "\n[ContextStream: Auto-save failed - snapshot: {}; transcript: {}]",
                snapshot_result.message, transcript_result.message
            );
        }
    }

    let _ = save_status;
}

// ============================================================================
// One save at a time
// ============================================================================

/// Held while this process saves a session. Two of these hooks have been seen at work for one
/// session at the same moment, each reading the same file to send the same thing.
struct Turn {
    /// The lock file, and its path. The system lets go of the lock when the process ends, however
    /// it ends. `None` where no lock can be had: the session is saved all the same.
    lock: Option<(File, PathBuf)>,
}

/// Another process saves the session.
struct Taken;

impl Turn {
    fn take(input: &Value) -> std::result::Result<Self, Taken> {
        let Some((lock, path)) = Self::open(input) else {
            return Ok(Self { lock: None });
        };
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => Ok(Self {
                lock: Some((lock, path)),
            }),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Err(Taken)
            }
            Err(_) => Ok(Self { lock: None }),
        }
    }

    fn open(input: &Value) -> Option<(File, PathBuf)> {
        let session = super::common::host_session_key(input)?;
        let dir = super::durable_capture::state_dir()?.join("pre-compact");
        std::fs::create_dir_all(&dir).ok()?;
        let name = super::durable_capture::sha256_hex(session.as_bytes());
        let path = dir.join(format!("{name}.lock"));
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        Some((lock, path))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some((_, path)) = &self.lock {
            let _ = std::fs::remove_file(path);
        }
    }
}

// ============================================================================
// Config Loading
// ============================================================================

struct ApiConfig {
    api_key: String,
    api_url: String,
    workspace_id: Option<String>,
    project_id: Option<String>,
    auto_save_default: bool,
}

/// The snapshot and transcript are saved where the session's context comes
/// from: the scope and key the prompt hook asks for it with.
fn load_config(input: &Value, cwd: &str) -> ApiConfig {
    let resolved = super::common::session_transcript_hook_config(
        input,
        cwd,
        "CONTEXTSTREAM_PRECOMPACT_AUTO_SAVE",
        true,
    );
    ApiConfig {
        api_key: resolved.api_key,
        api_url: resolved.api_url,
        workspace_id: resolved.workspace_id,
        project_id: resolved.project_id,
        auto_save_default: resolved.save_transcript_default,
    }
}

#[cfg(test)]
/// Read API credentials from a .mcp.json file.
fn read_mcp_json_credentials(path: &Path) -> Option<(String, Option<String>)> {
    let content = std::fs::read_to_string(path).ok()?;
    let config: Value = serde_json::from_str(&content).ok()?;
    let env = config.get("mcpServers")?.get("contextstream")?.get("env")?;
    let key = env
        .get("CONTEXTSTREAM_API_KEY")
        .and_then(|k| k.as_str())?
        .to_string();
    let url = env
        .get("CONTEXTSTREAM_API_URL")
        .and_then(|u| u.as_str())
        .map(String::from);
    if crate::setup::mcp_config::old_keys::known_old(&key, url.as_deref()) {
        return None;
    }
    Some((key, url))
}

/// Read workspace/project IDs from a .contextstream/config.json file.
#[cfg(test)]
fn read_contextstream_ids(path: &Path) -> Option<(Option<String>, Option<String>)> {
    let content = std::fs::read_to_string(path).ok()?;
    let config: Value = serde_json::from_str(&content).ok()?;
    let workspace_id = config
        .get("workspace_id")
        .and_then(|w| w.as_str())
        .map(String::from);
    let project_id = config
        .get("project_id")
        .and_then(|p| p.as_str())
        .map(String::from);

    (workspace_id.is_some() || project_id.is_some()).then_some((workspace_id, project_id))
}

// ============================================================================
// Transcript Parsing
// ============================================================================

/// The session file as the hooks read it: prompts, reply text, tool names and counts only.
type TranscriptData = super::session_file::SessionFile;

/// Parse a host session file (shared with `session-end`).
fn parse_transcript(transcript_path: &str, read_until: Instant) -> TranscriptData {
    super::session_file::parse_session_file(transcript_path, read_until)
}

// ============================================================================
// API Saves
// ============================================================================

struct SaveResult {
    success: bool,
    message: String,
}

/// Save full transcript to the /transcripts API (primary).
async fn save_full_transcript(
    config: &ApiConfig,
    session_id: &str,
    data: &TranscriptData,
    trigger: &str,
) -> SaveResult {
    if config.api_key.is_empty() {
        return SaveResult {
            success: false,
            message: "No API key configured".to_string(),
        };
    }

    if data.messages.is_empty() {
        return SaveResult {
            success: false,
            message: "No messages to save".to_string(),
        };
    }

    let mut payload = serde_json::json!({
        "session_id": session_id,
        "messages": data.messages,
        "started_at": data.started_at,
        "source_type": "pre_compact",
        "title": format!("Pre-compaction save ({})", trigger),
        "metadata": {
            "trigger": trigger,
            "tool_call_count": data.tool_call_count,
            "tool_counts": data.tool_counts,
            "files_modified_count": data.files_modified,
        },
        "tags": ["pre_compaction", trigger],
    });
    data.note_gaps(&mut payload["metadata"]);

    if let Some(ref ws_id) = config.workspace_id {
        payload
            .as_object_mut()
            .unwrap()
            .insert("workspace_id".to_string(), Value::String(ws_id.clone()));
    }
    if let Some(ref project_id) = config.project_id {
        payload
            .as_object_mut()
            .unwrap()
            .insert("project_id".to_string(), Value::String(project_id.clone()));
    }

    let client = super::api_http_client();
    let result = client
        .post(format!("{}/api/v1/transcripts", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;

    match result {
        Ok(r) if mcp_client::http::taken(&r) => SaveResult {
            success: true,
            message: format!("Transcript saved ({} messages)", data.messages.len()),
        },
        Ok(r) => SaveResult {
            success: false,
            message: format!("API error: {}", r.status()),
        },
        Err(e) => SaveResult {
            success: false,
            message: e.to_string(),
        },
    }
}

/// Save session snapshot to /memory/events (fallback).
async fn save_snapshot(
    config: &ApiConfig,
    session_id: &str,
    data: &TranscriptData,
    trigger: &str,
) -> SaveResult {
    if config.api_key.is_empty() {
        return SaveResult {
            success: false,
            message: "No API key configured".to_string(),
        };
    }

    let captured_at = chrono::Utc::now().to_rfc3339();
    let recent_requests = recent_user_requests(data);
    let assistant_summary = last_assistant_summary(data);
    let summary = if !assistant_summary.is_empty() {
        assistant_summary.clone()
    } else {
        recent_requests
            .last()
            .map(|request| format!("Working on: {}", request))
            .unwrap_or_else(|| format!("Recent session snapshot captured ({})", trigger))
    };
    let mut snapshot_content = serde_json::json!({
        "version": "v1",
        "session_id": session_id,
        "trigger": trigger,
        "captured_at": captured_at,
        "summary": summary,
        "files_modified_count": data.files_modified,
        "recent_user_requests": recent_requests,
        "last_assistant_summary": assistant_summary,
        "tool_call_count": data.tool_call_count,
        "message_count": data.message_count,
        "last_tools": data.last_tools,
        "started_at": data.started_at,
        "auto_captured": true,
    });
    data.note_partial_counts(&mut snapshot_content);

    let mut payload = serde_json::json!({
        "event_type": "session_snapshot",
        "title": format!("Auto Pre-compaction Snapshot ({})", trigger),
        "content": snapshot_content.to_string(),
        "metadata": {
            "session_id": session_id,
            "trigger": trigger,
            "captured_at": captured_at,
            "auto_captured": true,
            "source_hook": "pre_compact",
            "summary": summary,
            "project_id": config.project_id.as_deref(),
            "files_modified_count": data.files_modified,
            "last_tools": data.last_tools,
            "tool_call_count": data.tool_call_count,
            "message_count": data.message_count
        },
        "importance": "high",
        "tags": ["session_snapshot", "pre_compaction", "auto_captured"],
        "source_type": "hook",
    });
    data.note_partial_counts(&mut payload["metadata"]);

    if let Some(ref ws_id) = config.workspace_id {
        payload
            .as_object_mut()
            .unwrap()
            .insert("workspace_id".to_string(), Value::String(ws_id.clone()));
    }
    if let Some(ref project_id) = config.project_id {
        payload
            .as_object_mut()
            .unwrap()
            .insert("project_id".to_string(), Value::String(project_id.clone()));
    }

    let client = super::api_http_client();
    let result = client
        .post(format!("{}/api/v1/memory/events", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;

    match result {
        Ok(r) if mcp_client::http::taken(&r) => SaveResult {
            success: true,
            message: format!(
                "Snapshot saved ({} files modified, {} recent requests)",
                data.files_modified,
                recent_user_requests(data).len()
            ),
        },
        Ok(r) => SaveResult {
            success: false,
            message: format!("API error: {}", r.status()),
        },
        Err(e) => SaveResult {
            success: false,
            message: e.to_string(),
        },
    }
}

/// Longest summary of a snapshot, in characters.
const SUMMARY_CHARS: usize = 400;

fn recent_user_requests(data: &TranscriptData) -> Vec<String> {
    data.messages
        .iter()
        .rev()
        .filter(|msg| msg.get("role").and_then(|r| r.as_str()) == Some("user"))
        .filter_map(|msg| msg.get("content").and_then(|c| c.as_str()))
        .take(3)
        .map(|content| truncate_text(content, 160))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// The last things the agent said, as many whole texts of its latest reply as fit, the latest always
/// in it. In a long run the reply's own beginning is hours old.
fn last_assistant_summary(data: &TranscriptData) -> String {
    let mut latest = data.latest_texts.iter().rev();
    if let Some(last) = latest.next() {
        let mut summary = truncate_text(last, SUMMARY_CHARS);
        for text in latest {
            if summary.chars().count() + text.chars().count() + 2 > SUMMARY_CHARS {
                break;
            }
            summary = format!("{text}\n\n{summary}");
        }
        return summary;
    }
    data.messages
        .iter()
        .rev()
        .find(|msg| {
            msg.get("role").and_then(|r| r.as_str()) == Some("assistant")
                && !msg
                    .get("content")
                    .and_then(|c| c.as_str())
                    .unwrap_or_default()
                    .starts_with("[Tool:")
        })
        .and_then(|msg| msg.get("content").and_then(|c| c.as_str()))
        .map(|content| truncate_text(content, SUMMARY_CHARS))
        .unwrap_or_default()
}

fn truncate_text(value: &str, max_chars: usize) -> String {
    let mut out = value.trim().chars().take(max_chars).collect::<String>();
    if value.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_snapshot_text_comes_from_the_shared_parser() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","content":"Hello","timestamp":"2026-01-01T00:00:00Z"}"#,
                "\n",
                r#"{"type":"assistant","content":"Done editing","timestamp":"2026-01-01T00:00:04Z"}"#,
            ),
        )
        .unwrap();
        let data = parse_transcript(
            path.to_str().unwrap(),
            Instant::now() + Duration::from_secs(60),
        );
        assert_eq!(recent_user_requests(&data), vec!["Hello"]);
        assert_eq!(last_assistant_summary(&data), "Done editing");
        assert_eq!(data.started_at, "2026-01-01T00:00:00Z");
    }

    #[test]
    fn test_read_mcp_json_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        let content = r#"{
            "mcpServers": {
                "contextstream": {
                    "command": "contextstream-mcp",
                    "env": {
                        "CONTEXTSTREAM_API_KEY": "test-key-123",
                        "CONTEXTSTREAM_API_URL": "https://test.example.com"
                    }
                }
            }
        }"#;
        std::fs::write(&path, content).unwrap();

        let result = read_mcp_json_credentials(&path);
        assert!(result.is_some());
        let (key, url) = result.unwrap();
        assert_eq!(key, "test-key-123");
        assert_eq!(url, Some("https://test.example.com".to_string()));
    }

    #[test]
    fn test_read_contextstream_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let content = r#"{
            "workspace_id": "550e8400-e29b-41d4-a716-446655440000",
            "project_id": "660e8400-e29b-41d4-a716-446655440000"
        }"#;
        std::fs::write(&path, content).unwrap();

        let result = read_contextstream_ids(&path).unwrap();
        assert_eq!(
            result.0.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert_eq!(
            result.1.as_deref(),
            Some("660e8400-e29b-41d4-a716-446655440000")
        );
    }

    #[test]
    fn test_read_contextstream_ids_missing_file() {
        let result = read_contextstream_ids(Path::new("/nonexistent/config.json"));
        assert!(result.is_none());
    }

    #[test]
    fn test_transcript_data_default() {
        let data = TranscriptData::default();
        assert_eq!(data.tool_call_count, 0);
        assert_eq!(data.files_modified, 0);
        assert!(data.last_tools.is_empty());
        assert!(data.messages.is_empty());
    }

    #[test]
    fn test_recent_user_requests_prefers_latest_three_in_original_order() {
        let data = TranscriptData {
            messages: vec![
                serde_json::json!({"role":"user","content":"first"}),
                serde_json::json!({"role":"assistant","content":"done"}),
                serde_json::json!({"role":"user","content":"second"}),
                serde_json::json!({"role":"user","content":"third"}),
                serde_json::json!({"role":"user","content":"fourth"}),
            ],
            ..Default::default()
        };

        assert_eq!(
            recent_user_requests(&data),
            vec![
                "second".to_string(),
                "third".to_string(),
                "fourth".to_string()
            ]
        );
    }

    #[test]
    fn test_last_assistant_summary_ignores_tool_markers() {
        let data = TranscriptData {
            messages: vec![
                serde_json::json!({"role":"assistant","content":"[Tool: Read]"}),
                serde_json::json!({"role":"assistant","content":"Implemented the migration guard and updated tests."}),
            ],
            ..Default::default()
        };

        assert_eq!(
            last_assistant_summary(&data),
            "Implemented the migration guard and updated tests.".to_string()
        );
    }

    /// A run of a day is one reply. Its snapshot began with the first sentence of that day.
    #[test]
    fn a_long_runs_summary_is_what_was_said_last() {
        let texts: Vec<String> = (0..60)
            .map(|step| format!("Step {step}: {}", "a sentence about it ".repeat(4)))
            .collect();
        let data = TranscriptData {
            messages: vec![serde_json::json!({"role": "assistant", "content": texts.join("\n\n")})],
            latest_texts: texts[52..].to_vec(),
            ..Default::default()
        };
        let summary = last_assistant_summary(&data);
        assert!(!summary.contains("Step 0:"), "{summary}");
        assert!(summary.starts_with("Step 56:"), "{summary}");
        assert!(summary.trim_end().ends_with("about it"), "{summary}");
        assert!(summary.contains("Step 59:"), "{summary}");
        assert!(summary.chars().count() <= SUMMARY_CHARS);

        // One text longer than the summary is cut at its end, as before.
        let data = TranscriptData {
            latest_texts: vec!["Earlier".to_string(), "b".repeat(500)],
            ..Default::default()
        };
        assert_eq!(
            last_assistant_summary(&data),
            format!("{}...", "b".repeat(400))
        );
    }

    #[test]
    fn test_truncate_text_appends_ellipsis_when_needed() {
        let value = "a".repeat(10);
        assert_eq!(truncate_text(&value, 5), "aaaaa...".to_string());
        assert_eq!(truncate_text("short", 10), "short".to_string());
    }
}

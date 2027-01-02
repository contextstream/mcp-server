//! SessionEnd (Stop) hook handler.
//!
//! Saves the full transcript when a session ends.
//! This captures the final exchange that the lagging UserPromptSubmit hook misses.

use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

use super::common::ApiConfig;
use super::{read_stdin_json, write_stdout_json, HookOutput};

/// How long the session file is read at most. Claude Code stops this hook at 10 s (the limit setup
/// writes), and what was read has still to be sent.
const READ_TIME: Duration = Duration::from_secs(3);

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
    super::orders::session_over(&input, &super::common::extract_cwd(&input));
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
    let cwd = super::common::extract_cwd(&input);

    // The session's last edits reach the index before it is gone.
    super::dirty_drain::flush_best_effort(&cwd, std::time::Duration::from_secs(3)).await;

    let (config, saves_by_default) = load_config(&input, &cwd);

    if config.api_key.is_empty() {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    // Parse transcript
    let mut stats = if !transcript_path.is_empty() && Path::new(transcript_path).exists() {
        parse_transcript_stats(transcript_path, Instant::now() + READ_TIME)
    } else {
        TranscriptStats::default()
    };

    if stats.messages.is_empty() {
        if let Some(message) = input
            .get("last_assistant_message")
            .and_then(Value::as_str)
            .and_then(super::session_file::fallback_reply)
        {
            stats.messages.push(serde_json::json!({
                "role": "assistant",
                "content": message,
                "timestamp": chrono::Utc::now().to_rfc3339(),
            }));
            stats.message_count = 1;
        }
    }

    // Save the whole transcript if enabled.
    // Priority:
    // 1) What the person said of this conversation (`save_choice`)
    // 2) Hook payload override (`transcripts_enabled` / `save_transcript`)
    // 3) Environment / .mcp.json policy
    let save_transcript = super::common::saves(&input, || saves_by_default)
        && super::save_choice::may_be_copied_whole(&input);

    if save_transcript && !stats.messages.is_empty() {
        let _ = save_full_transcript(&config, session_id, &stats, reason).await;
    }

    // Mark the coordination agent session offline so dead sessions don't absorb live deliveries.
    let mut offline = serde_json::json!({"status": "offline"});
    if !matches!(session_id, "" | "unknown") {
        offline["session_id"] = serde_json::json!(session_id);
    }
    let offline_fut = super::check_in::check_in(&config, &input, &cwd, offline);
    // Save summary event
    let summary_fut = save_summary_event(&config, session_id, &stats, reason);
    let (_, _) = tokio::join!(offline_fut, summary_fut);

    // Silent exit - no output for Stop hooks
    write_stdout_json(&HookOutput::empty())?;
    Ok(())
}

// ============================================================================
// Config Loading
// ============================================================================

/// The session's transcript and summary are saved where its context comes
/// from: the scope and key the prompt hook asks for it with. And whether
/// transcripts are saved there by default.
fn load_config(input: &Value, cwd: &str) -> (ApiConfig, bool) {
    let resolved = super::common::session_transcript_hook_config(
        input,
        cwd,
        "CONTEXTSTREAM_SESSION_END_SAVE_TRANSCRIPT",
        true,
    );
    let config = ApiConfig {
        api_key: resolved.api_key,
        api_url: resolved.api_url,
        workspace_id: resolved.workspace_id,
        project_id: resolved.project_id,
    };
    (config, resolved.save_transcript_default)
}

// ============================================================================
// Transcript Parsing
// ============================================================================

use super::session_file::{
    parse_session_file as parse_transcript_stats, SessionFile as TranscriptStats,
};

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
        // A final reply alone gives no session start. An empty string rejects the whole save.
        "started_at": (!stats.started_at.is_empty()).then_some(&stats.started_at),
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
    stats.note_gaps(&mut payload["metadata"]);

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
    let mut summary_content = serde_json::json!({
        "session_id": session_id,
        "reason": reason,
        "stats": {
            "messages": stats.message_count,
            "tool_calls": stats.tool_call_count,
            "duration_seconds": stats.duration_seconds,
            "files_modified": stats.files_modified,
        },
        "ended_at": chrono::Utc::now().to_rfc3339(),
    });
    stats.note_partial_counts(&mut summary_content["stats"]);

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

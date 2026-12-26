//! SessionEnd (Stop) hook handler.
//!
//! Saves the full transcript when a session ends.
//! This captures the final exchange that the lagging UserPromptSubmit hook misses.

use anyhow::Result;
use serde_json::Value;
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

    let config = load_config(&input, &cwd);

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
        }
    }

    // Save the whole transcript if enabled.
    // Priority:
    // 1) What the person said of this conversation (`save_choice`)
    // 2) Hook payload override (`transcripts_enabled` / `save_transcript`)
    // 3) Environment / .mcp.json policy
    let save_transcript = super::common::saves(&input, || config.save_transcript_default)
        && super::save_choice::may_be_copied_whole(&input);

    if save_transcript && !stats.messages.is_empty() {
        let _ = save_full_transcript(&config, session_id, &stats, reason).await;
    }

    // Mark the coordination agent session offline so dead sessions don't absorb live deliveries.
    let offline_fut = report_coordination_offline(&config, &input, &cwd, session_id);
    // Save summary event
    let summary_fut = save_summary_event(&config, session_id, &stats, reason);
    let (_, _) = tokio::join!(offline_fut, summary_fut);

    // Silent exit - no output for Stop hooks
    write_stdout_json(&HookOutput::empty())?;
    Ok(())
}

/// Best-effort presence transition to `offline` when the session ends.
async fn report_coordination_offline(
    config: &ApiConfig,
    input: &Value,
    cwd: &str,
    fallback_session_id: &str,
) {
    if !super::mid_run_notices::mid_run_notices_enabled() {
        return;
    }
    let host_sid = super::common::host_session_key(input);
    let api_sid = host_sid
        .as_deref()
        .and_then(super::durable_capture::session_api_session_id);
    let session_id = api_sid.or_else(|| host_sid.clone()).or_else(|| {
        (!fallback_session_id.is_empty() && fallback_session_id != "unknown")
            .then(|| fallback_session_id.to_string())
    });
    let Some(session_id) = session_id else {
        return;
    };
    let mut body = serde_json::json!({
        "session_id": session_id,
        "status": "offline",
        "transport": "hook",
    });
    if let Some(ref ws) = config.workspace_id {
        body["workspace_id"] = serde_json::json!(ws);
    }
    if let Some(ref proj) = config.project_id {
        body["project_id"] = serde_json::json!(proj);
    }
    if let Some(host) = host_sid {
        body["host_session_id"] = serde_json::json!(host);
    }
    if let Some(dev_id) = mcp_client::ContextStreamClient::local_machine_id() {
        body["device_id"] = serde_json::json!(dev_id);
    }
    if let Some(dev_name) = mcp_client::agent_handle::local_device_name() {
        body["device_name"] = serde_json::json!(dev_name);
    }
    if let Some(title) = super::mid_run_notices::derive_agent_title(input, cwd) {
        body["title"] = serde_json::json!(title);
    }
    let _ = super::api_http_client()
        .post(format!("{}/api/v1/coordination/check-in", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&body)
        .timeout(std::time::Duration::from_millis(800))
        .send()
        .await;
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

/// The session's transcript and summary are saved where its context comes
/// from: the scope and key the prompt hook asks for it with.
fn load_config(input: &Value, cwd: &str) -> ApiConfig {
    let resolved = super::common::session_transcript_hook_config(
        input,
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

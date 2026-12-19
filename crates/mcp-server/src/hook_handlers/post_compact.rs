//! PostCompact hook handler.
//!
//! Runs AFTER conversation context is compacted. Fetches a compact restored session
//! payload from ContextStream and injects the essential recent state.

use super::common::ApiConfig;
use anyhow::Result;
use serde_json::Value;

use super::{input_is_codex, read_stdin_json, write_stdout_json, HookOutput};

/// Handle the PostCompact hook.
pub async fn handle() -> Result<()> {
    if std::env::var("CONTEXTSTREAM_POSTCOMPACT_ENABLED")
        .map(|v| v == "false")
        .unwrap_or(false)
    {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    let input = read_stdin_json()?;

    // The compaction dropped what the prompt hook showed earlier: its next
    // prompt is delivered in full.
    super::mid_run_notices::reset_prompt_standing_window(
        &input,
        &super::common::extract_cwd(&input),
    );

    // Codex takes no context from a PostCompact hook: its output type holds only
    // the universal fields (continue, stopReason, suppressOutput, systemMessage)
    // and a `{"additionalContext": ...}` answer fails the hook as invalid JSON
    // output. Codex runs `SessionStart` with source `compact` before the next
    // turn, and that handler restores the saved state, so there is nothing to
    // fetch or print here.
    if input_is_codex(&input) {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    let session_id = input
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let trigger = input
        .get("trigger")
        .and_then(|v| v.as_str())
        .unwrap_or("compact");
    let cwd = super::common::extract_cwd(&input);

    let config = super::mid_run_notices::resolve_hook_scope(&input, &cwd).config;

    let restored = if !session_id.is_empty() && !config.api_key.is_empty() {
        fetch_restore_payload(&config, session_id, trigger).await
    } else {
        None
    };

    let context = match restored {
        Some(payload) if payload.restored => format!(
            "[POST-COMPACTION - Context Restored]\n\n\
             {}\n\n\
             ContextStream restored the essential recent session state from {}. Call `mcp__contextstream__context(user_message=\"resuming after compaction\")` only if you need broader context beyond this compact restore.",
            payload.summary,
            payload.source.as_deref().unwrap_or("saved state"),
        ),
        _ => "[POST-COMPACTION - Context Restored]\n\nNo saved state found. Starting fresh.\n\nCall `mcp__contextstream__context(user_message=\"resuming after compaction\")` if you need a broader context refresh.".to_string(),
    };

    write_stdout_json(&HookOutput::context(context))?;

    Ok(())
}

// ============================================================================
// Restore Fetching
// ============================================================================

#[derive(Default, serde::Deserialize)]
struct RestorePayload {
    restored: bool,
    source: Option<String>,
    summary: String,
}

async fn fetch_restore_payload(
    config: &ApiConfig,
    session_id: &str,
    trigger: &str,
) -> Option<RestorePayload> {
    let mut payload = serde_json::json!({
        "session_id": session_id,
        "trigger": trigger,
        "include_durable_context": true,
    });
    if let Some(ref ws_id) = config.workspace_id {
        payload["workspace_id"] = Value::String(ws_id.clone());
    }
    if let Some(ref project_id) = config.project_id {
        payload["project_id"] = Value::String(project_id.clone());
    }

    let client = super::api_http_client();
    let response = client
        .post(format!("{}/api/v1/session/restore", config.api_url))
        .header("X-API-Key", &config.api_key)
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    let raw: Value = response.json().await.ok()?;
    let data = raw.get("data").cloned().unwrap_or(raw);
    serde_json::from_value(data).ok()
}

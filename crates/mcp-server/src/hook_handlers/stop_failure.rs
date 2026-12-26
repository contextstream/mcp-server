//! StopFailure hook handler.
//!
//! Records Claude turn-ending API failures for later diagnosis.

use anyhow::Result;
use serde_json::Value;

use super::common::{extract_cwd, keeps_replies, keeps_words, load_config, post_memory_event};
use super::transcript_capture::mask_message;
use super::{read_stdin_json, write_stdout_json, HookOutput};

/// Handle the StopFailure hook.
pub async fn handle() -> Result<()> {
    let input = read_stdin_json()?;
    let cwd = extract_cwd(&input);
    let config = load_config(&cwd);

    if config.is_configured() {
        // Where an event may hold no words, it says the kind of the failure
        // (`rate_limit`) and nothing of its text.
        let words = keeps_words(&input, &cwd);
        let error = input
            .get("error")
            .and_then(|value| value.as_str())
            .filter(|error| words || is_a_kind(error))
            .unwrap_or("unknown");
        let reply = input
            .get("last_assistant_message")
            .and_then(Value::as_str)
            .filter(|_| keeps_replies(&input, &cwd))
            .and_then(|reply| mask_message(reply, &input));

        let content = serde_json::json!({
            "error": error,
            "error_details": input.get("error_details").filter(|_| words).cloned(),
            "last_assistant_message": reply,
            "captured_at": chrono::Utc::now().to_rfc3339(),
        });

        post_memory_event(
            &config,
            &format!("Stop failure: {}", error),
            content,
            &["hook", "stop_failure", error],
        )
        .await;
    }

    write_stdout_json(&HookOutput::empty())?;
    Ok(())
}

/// Whether an editor names the kind of a failure, not what it says: one
/// word such as `server_error`.
fn is_a_kind(error: &str) -> bool {
    let of_a_name = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_';
    (1..=40).contains(&error.len()) && error.bytes().all(of_a_name)
}

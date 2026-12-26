//! Stop hook handler.
//!
//! Fires whenever Claude finishes responding. Captures a lightweight checkpoint
//! so recent progress is not lost between full SessionEnd events, and when
//! transcripts are enabled, appends the final assistant reply to the session's
//! transcript so saved sessions hold both prompts and replies.

use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use super::answer::{self, Answer};
use super::common::{
    extract_cwd, host_session_key, post_memory_event, session_transcript_hook_config, ApiConfig,
};
use super::hosted_hook::{stop_call, StopBody};
use super::journal;
use super::transcript_capture::{
    append_assistant_reply, cap_transcript_message, mask_message, MAX_TRANSCRIPT_MESSAGE_BYTES,
};
use super::{read_stdin_json, write_stdout_json, HookOutput};

/// How long the Stop hook takes at most in Claude Code, which stops it at
/// 15 s (the limit setup writes) and shows the person an error, and in
/// Cursor, which stops it at 10 s. Without an answer from workspace hook rules,
/// at its deadline it answers `{}` and ends, and what it had not sent waits
/// for the next hook (the transcript's queue) or is not sent (the checkpoint).
/// `CONTEXTSTREAM_STOP_HOOK_BUDGET_MS` changes it, within 1000 to the
/// client's own. Where the process's start is not read (macOS, Windows) the
/// defaults are a second shorter ([`answer::default_budget`]).
const STOP_HOOK_BUDGET: Duration = Duration::from_millis(12_000);
const CURSOR_STOP_HOOK_BUDGET: Duration = Duration::from_millis(7_000);
const STOP_HOOK_BUDGET_ENV: &str = "CONTEXTSTREAM_STOP_HOOK_BUDGET_MS";
const MIN_STOP_HOOK_BUDGET_MS: u64 = 1_000;
/// The process ends this long after the deadline at the latest.
const STOP_END_AFTER_DEADLINE: Duration = Duration::from_millis(500);
/// How long the Stop hook waits for the coaching state's lock.
const COACHING_LOCK_WAIT: Duration = Duration::from_secs(1);

/// The Stop hook's budget for this client, `None` for one that stops it at
/// no limit setup knows of: Codex runs no Stop hook of ours (its turns
/// reach `codex-notify`), and other clients are given none.
fn stop_hook_budget(input: &Value, raw: Option<&str>, start_is_read: bool) -> Option<Duration> {
    let most = if super::input_is_codex(input) {
        return None;
    } else if super::input_is_cursor(input) {
        CURSOR_STOP_HOOK_BUDGET
    } else if input.get("hook_event_name").and_then(Value::as_str) == Some("Stop") {
        STOP_HOOK_BUDGET
    } else {
        return None;
    };
    Some(
        raw.and_then(|raw| raw.trim().parse::<u64>().ok())
            .map(|ms| Duration::from_millis(ms.max(MIN_STOP_HOOK_BUDGET_MS)).min(most))
            .unwrap_or(answer::default_budget(most, start_is_read)),
    )
}

/// Handle the Stop hook.
pub async fn handle() -> Result<()> {
    if std::env::var("CONTEXTSTREAM_STOP_ENABLED")
        .map(|v| v == "false")
        .unwrap_or(false)
    {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }

    let started = answer::process_started();
    let input = read_stdin_json()?;
    let deadline = stop_hook_budget(
        &input,
        std::env::var(STOP_HOOK_BUDGET_ENV).ok().as_deref(),
        answer::START_IS_READ,
    )
    .map(|budget| started + budget);
    if let Some(deadline) = deadline {
        answer::publish(empty_answer());
        answer::answer_by(deadline, deadline + STOP_END_AFTER_DEADLINE);
    }
    let cwd = extract_cwd(&input);
    let host_session = host_session_key(&input);
    // The turn's end goes in the session's journal, which is kept on this
    // machine and only where it is turned on (`journal`), once the answer is
    // printed.
    let blocked = Arc::new(AtomicBool::new(false));
    if let Some(session) = host_session.clone().filter(|_| journal::enabled()) {
        let blocked = blocked.clone();
        answer::after_the_answer(Arc::new(move || {
            if blocked.load(Ordering::Acquire) {
                super::hook_rules::send_journal(&session);
            } else {
                journal::record(&session, journal::Event::TurnEnded);
            }
        }));
    }
    // The reply and the checkpoint are saved where the session's context
    // comes from: the scope and key the prompt hook asks for it with.
    let transcript_config =
        session_transcript_hook_config(&input, &cwd, "CONTEXTSTREAM_STOP_SAVE_TRANSCRIPT", true);
    let config = ApiConfig {
        api_key: transcript_config.api_key.clone(),
        api_url: transcript_config.api_url.clone(),
        workspace_id: transcript_config.workspace_id.clone(),
        project_id: transcript_config.project_id.clone(),
    };
    // The turn is over: this session's runs wait on a person, and it can be
    // woken from the Agent Hub.
    super::run_progress::turn_ended(&input, &cwd);
    super::orders::reply_over(&input, &cwd);
    // Keep the reply for the coaching loop; the next prompt hook sends it
    // with the person's answer (see `coaching_turn`). Kept before anything
    // goes over the network, so that a slow API does not cost it. Not of a
    // conversation the person said not to save.
    if super::coaching_turn::enabled()
        && config.is_configured()
        && !super::save_choice::is_not_saved(&input)
    {
        let reply = input
            .get("last_assistant_message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let (Some(session), Some(reply)) = (host_session.as_deref(), reply) {
            super::coaching_turn::remember_reply_within(session, reply, COACHING_LOCK_WAIT);
        }
    }
    // Resolve once. Only an eligible call may overlap the existing work.
    let hosted = host_session
        .as_deref()
        .filter(|_| {
            input.get("hook_event_name").and_then(Value::as_str) == Some("Stop")
                && !super::input_is_codex(&input)
                && !super::input_is_cursor(&input)
                && super::host::named_host().is_none()
                && super::hook_rules::enabled()
        })
        .map(|key| (key, super::hook_rules::load_checked(key)));
    let overlap = matches!(&hosted, Some((_, Ok((cache, _)))) if cache.rules.calls.stop.is_some());
    let prepare = async {
        let ready = if let (Some((key, rules)), Some(deadline)) = (hosted, deadline) {
            hosted_answer(&input, &cwd, key, deadline, blocked, rules).await
        } else {
            empty_answer()
        };
        answer::publish(ready.clone());
        ready
    };
    // And its last edits reach the index now, not at the next prompt,
    // with what the turn's shell commands changed that no earlier look
    // queued (ticket 0176c376).
    let changes =
        super::dirty_drain::observe_shell_changes(&cwd, Duration::from_millis(3500), true);

    let save = async {
        if !config.is_configured() {
            return;
        }
        let session_id = input
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let reason = input
            .get("reason")
            .or_else(|| input.get("stop_reason"))
            .and_then(|v| v.as_str())
            .unwrap_or("response_complete");
        let save_transcript =
            super::common::saves(&input, || transcript_config.save_transcript_default);
        // Like the transcript, the checkpoint holds no secrets of the reply,
        // and no reply at all where the conversation is not saved.
        let reply = input
            .get("last_assistant_message")
            .and_then(|v| v.as_str())
            .filter(|_| save_transcript)
            .and_then(|reply| prepare_assistant_reply(reply, &input));

        let content = serde_json::json!({
            "session_id": session_id,
            "reason": reason,
            "hook": "stop",
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "tool_name": input.get("tool_name").and_then(|v| v.as_str()),
            "model": input.get("model").and_then(|v| v.as_str()),
            "stop_hook_active": input.get("stop_hook_active").and_then(|v| v.as_bool()),
            "last_assistant_message": reply,
        });

        let checkpoint_fut = post_memory_event(
            &config,
            "Stop checkpoint",
            content,
            &["hook", "stop", "checkpoint"],
        );
        let transcript_fut = async {
            if let Some(reply) = &reply {
                let reply = cap_transcript_message(reply, MAX_TRANSCRIPT_MESSAGE_BYTES);
                append_assistant_reply(&transcript_config, &input, &reply).await;
            }
        };

        let presence_fut = report_coordination_idle(&config, &input, &cwd);

        tokio::join!(checkpoint_fut, transcript_fut, presence_fut);
    };
    // Start the bounded call first. An unrelated slow checkpoint should
    // not consume its budget, nor should these waits add up on a fast call.
    let (response, ()) = tokio::join!(biased; prepare, finish_records(overlap, changes, save));
    answer::give(response);
    Ok(())
}

/// Indexing and saving may run together with the hosted call. Keep the
/// original ordering when there is no eligible endpoint.
async fn finish_records(
    hosted: bool,
    changes: impl std::future::Future<Output = ()>,
    save: impl std::future::Future<Output = ()>,
) {
    if hosted {
        tokio::join!(changes, save);
    } else {
        changes.await;
        save.await;
    }
}

/// Only Claude Code understands this Stop response. The local tree read
/// and the HTTP call share the configured time, inside the hook deadline.
async fn hosted_answer(
    input: &Value,
    cwd: &str,
    key: &str,
    deadline: Instant,
    blocked: Arc<AtomicBool>,
    loaded: Result<(super::hook_rules::Cache, ApiConfig), &'static str>,
) -> Answer {
    let started = Instant::now();
    let Some(dir) = journal::session_dir(key) else {
        return empty_answer();
    };
    let current = journal::upload::state(&dir).unwrap_or_default();
    let turn = current.turn;
    let observed = |answer: Answer,
                    result: &'static str,
                    call: Option<journal::CallTimes>,
                    request_id: Option<String>| {
        if !journal::enabled() {
            return answer;
        }
        let dir = dir.clone();
        let wait = started.elapsed();
        // Records run for the version actually flushed to stdout, once.
        // No result file is read or sent as part of the journal upload.
        let record: answer::Record = Arc::new(move || {
            journal::stop_result(
                &dir,
                turn,
                result,
                wait,
                answer::process_started().elapsed(),
                call,
                request_id.as_deref(),
            );
        });
        answer.recording_all([record])
    };
    let skip = |why| observed(empty_answer(), why, None, None);
    let (cache, cfg) = match loaded {
        Ok(value) => value,
        Err(reason) => return skip(reason),
    };
    let rules = &cache.rules;
    let Some(call) = rules.calls.stop.as_ref() else {
        return skip("no_endpoint");
    };
    let wait = Duration::from_millis(call.budget_ms.min(2000));
    let until = deadline.min(answer::process_started() + wait);
    if Instant::now() >= until {
        return skip("budget_expired");
    }
    let active = input
        .get("stop_hook_active")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let entries = if journal::enabled() {
        let Some(snapshot) =
            journal::upload::turn_entries(&dir, key, cache.after_seq, &current, rules)
        else {
            return skip("journal_error");
        };
        snapshot
    } else {
        Vec::new()
    };
    let runs = cache.runs(key, &cfg, &current);
    // The answer goes by what the turn did, so its entries go out all the same.
    // A turn that was not saved in part is called unsaved.
    let mut saving = cache.saving(key, input);
    if let Some(saving) = &mut saving {
        saving.transcripts_off |= journal::upload::turn_was_unsaved(&dir, &entries, &current);
    }
    let message = super::common::scrub_credential_tokens(
        input
            .get("last_assistant_message")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    if Instant::now() >= until {
        return skip("budget_expired");
    }
    let checkout_started = Instant::now();
    let mut request_start = None;
    let mut request_id = None;
    let reply = tokio::time::timeout_at(until.into(), async {
        let snapshot = tokio::time::timeout(
            checkout_budget(
                until.saturating_duration_since(Instant::now()),
                active,
                &current,
            ),
            mcp_client::checkout_snapshot::compute_target_tree(Path::new(cwd)),
        )
        .await;
        request_start = Some((Instant::now(), snapshot.is_err()));
        let body = StopBody {
            client: super::hook_rules::client(&cfg),
            session_key: key,
            turn,
            message: &message,
            stop_hook_active: active,
            tree: snapshot.ok().flatten(),
            repo_key: cache.repo_key,
            entries,
            runs,
            saving,
        };
        let left = until.saturating_duration_since(Instant::now());
        stop_call(rules, body, left, &mut request_id).await
    })
    .await;
    let call = request_start.map(|(at, checkout_timeout)| journal::CallTimes {
        checkout_ms: at.duration_since(checkout_started).as_millis(),
        checkout_timeout,
        request_ms: at.elapsed().as_millis(),
    });
    let reply = match reply {
        Ok(Some(reply)) => reply,
        Err(_) => return observed(empty_answer(), "timeout", call, request_id),
        Ok(None) if Instant::now() >= until => {
            return observed(empty_answer(), "timeout", call, request_id)
        }
        Ok(None) => return observed(empty_answer(), "error", call, request_id),
    };
    let mut result = "allowed";
    let mut output = HookOutput::empty();
    let mut record = None;
    if reply.decision.as_deref() == Some("block") {
        result = "suppressed";
        if let Some(reason) = reply.reason.filter(|r| !r.trim().is_empty()) {
            let limit = match rules.budgets.stop_blocks_per_turn {
                0 => 2,
                n => n,
            };
            let timed_out = call.is_some_and(|t| t.checkout_timeout);
            if let Some(count) = journal::block_record(&dir, turn, active, limit, timed_out) {
                output = HookOutput::block(reason);
                result = "blocked";
                record = Some(Arc::new(move || {
                    blocked.store(true, Ordering::Release);
                    count();
                }) as answer::Record);
            }
        }
    }
    output.system_message = reply.system_message;
    let Ok(line) = super::stdout_json_line(&output) else {
        return skip("error");
    };
    observed(Answer::new(line), result, call, request_id).recording_all(record)
}

/// A large checkout can exhaust a short deadline before the server replies.
/// Reserve three quarters of the remaining time for the call. A timed-out
/// read still omits the tree instead of substituting an older checkout.
fn tree_budget(remaining: Duration) -> Duration {
    (remaining / 4).min(Duration::from_millis(300))
}

fn checkout_budget(remaining: Duration, active: bool, state: &journal::JournalState) -> Duration {
    let budget = tree_budget(remaining);
    // When this turn already exhausted its checkout read, allow a new
    // fast snapshot and reserve more of the same deadline for the reply.
    if active && state.stop_blocks > 0 && state.stop_tree_timed_out {
        budget.min(Duration::from_millis(50))
    } else {
        budget
    }
}

/// The default answer.
fn empty_answer() -> Answer {
    Answer::new(super::stdout_json_line(&HookOutput::empty()).ok().flatten())
}

/// Best-effort presence transition to `idle` when the turn ends.
async fn report_coordination_idle(config: &ApiConfig, input: &Value, cwd: &str) {
    if !super::mid_run_notices::mid_run_notices_enabled() {
        return;
    }
    let host_sid = host_session_key(input);
    let api_sid = host_sid
        .as_deref()
        .and_then(super::durable_capture::session_api_session_id);
    let Some(session_id) = api_sid.or_else(|| host_sid.clone()) else {
        return;
    };
    let mut body = serde_json::json!({
        "session_id": session_id,
        "status": "idle",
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

/// Scrub secrets from an assistant reply before it is saved.
fn prepare_assistant_reply(reply: &str, input: &Value) -> Option<String> {
    mask_message(reply, input)
}

#[cfg(test)]
fn cap_assistant_message(text: &str, max_bytes: usize) -> String {
    super::transcript_capture::cap_transcript_message(text, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_checkout_leaves_time_for_the_hosted_answer() {
        let ms = Duration::from_millis;
        assert_eq!(tree_budget(ms(600)), ms(150));
        assert_eq!(tree_budget(ms(200)), ms(50));
        assert_eq!(tree_budget(ms(0)), ms(0));
        assert_eq!(tree_budget(ms(2000)), ms(300));
    }

    #[test]
    fn only_a_retry_of_a_printed_block_whose_checkout_timed_out_gets_a_shorter_read() {
        let ms = Duration::from_millis;
        let dir = tempfile::tempdir().unwrap();
        let printed = journal::block_record(dir.path(), 0, false, 2, true).unwrap();
        let pending = journal::upload::state(dir.path()).unwrap();
        assert_eq!(checkout_budget(ms(600), true, &pending), ms(150));
        printed();
        let mut after = journal::upload::state(dir.path()).unwrap();
        assert_eq!(checkout_budget(ms(600), true, &after), ms(50));
        assert_eq!(checkout_budget(ms(80), true, &after), ms(20));
        assert_eq!(checkout_budget(ms(600), false, &after), ms(150));
        journal::apply(&mut after, journal::Event::TurnEnded);
        assert_eq!(checkout_budget(ms(600), true, &after), ms(150));
        assert!(!after.stop_tree_timed_out);
        let fast = tempfile::tempdir().unwrap();
        journal::block_record(fast.path(), 0, false, 2, false).unwrap()();
        let state = journal::upload::state(fast.path()).unwrap();
        assert_eq!(checkout_budget(ms(600), true, &state), ms(150));
    }

    #[tokio::test]
    async fn the_checkpoint_can_start_while_indexing_after_a_hosted_call() {
        for hosted in [false, true] {
            let (release, wait) = tokio::sync::oneshot::channel();
            let saves = std::cell::Cell::new(0);
            let work = finish_records(hosted, async { wait.await.unwrap() }, async {
                saves.set(saves.get() + 1)
            });
            tokio::pin!(work);

            assert!(futures::poll!(&mut work).is_pending());
            assert_eq!(saves.get(), u32::from(hosted));
            release.send(()).unwrap();
            work.await;
            assert_eq!(saves.get(), 1);
        }
    }

    #[test]
    fn the_stop_hooks_deadline_stays_inside_each_clients_limit() {
        let claude = serde_json::json!({"session_id": "s", "hook_event_name": "Stop"});
        let cursor = serde_json::json!({"conversation_id": "c", "hook_event_name": "stop"});
        let codex = serde_json::json!({
            "session_id": "s", "turn_id": "t", "model": "gpt-6.1-sol", "hook_event_name": "Stop"
        });
        assert_eq!(
            stop_hook_budget(&claude, None, true),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            stop_hook_budget(&cursor, None, true),
            Some(Duration::from_secs(7))
        );
        assert_eq!(stop_hook_budget(&codex, None, true), None);
        assert_eq!(stop_hook_budget(&serde_json::json!({}), None, true), None);
        assert_eq!(
            stop_hook_budget(&claude, Some(" 1500 "), true),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            stop_hook_budget(&claude, Some("0"), true),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            stop_hook_budget(&cursor, Some("60000"), true),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            stop_hook_budget(&claude, Some("soon"), true),
            Some(Duration::from_secs(12))
        );
        // Where the process's start is not read, each default is a second
        // shorter; a budget that is set is kept.
        assert_eq!(
            stop_hook_budget(&claude, None, false),
            Some(Duration::from_secs(11))
        );
        assert_eq!(
            stop_hook_budget(&cursor, None, false),
            Some(Duration::from_secs(6))
        );
        assert_eq!(
            stop_hook_budget(&cursor, Some("60000"), false),
            Some(Duration::from_secs(7))
        );
        assert_eq!(stop_hook_budget(&codex, None, false), None);
    }

    const MULTI_BYTE_CHARS: [&str; 3] = ["\u{1F600}", "\u{4E16}", "\u{E9}"];

    #[test]
    fn cap_assistant_message_keeps_short_text_and_bounds_long_utf8() {
        assert_eq!(cap_assistant_message("short reply", 100), "short reply");
        assert_eq!(cap_assistant_message("exact", 5), "exact");

        for ch in MULTI_BYTE_CHARS {
            let repeated = ch.repeat(20);
            for limit in 4..20 {
                let capped = cap_assistant_message(&repeated, limit);
                assert!(capped.len() <= limit, "limit {limit} for {ch:?}");
                assert!(capped.ends_with("..."), "limit {limit} for {ch:?}");
            }
        }
    }

    #[test]
    fn prepare_assistant_reply_scrubs_credentials_and_setup_flows() {
        let normal = prepare_assistant_reply(
            "  token cbiq_live_123 and cbst_setup_456 for #123456  ",
            &serde_json::json!({}),
        )
        .expect("prepared normal reply");
        assert_eq!(
            normal,
            "token [redacted-credential] and [redacted-credential] for #123456"
        );

        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                serde_json::json!({"type": "tool_use", "name": "mcp__contextstream__account"})
            ),
        )
        .unwrap();
        let setup = prepare_assistant_reply(
            "Code 654321 phone +15555550123 device ABCD-EFGH key cbiq_abc",
            &serde_json::json!({"transcript_path": transcript}),
        )
        .expect("prepared setup reply");
        assert!(!setup.contains("654321"));
        assert!(!setup.contains("+15555550123"));
        assert!(!setup.contains("ABCD-EFGH"));
        assert!(!setup.contains("cbiq_abc"));
        assert!(setup.contains("[code]"));
        assert!(setup.contains("[phone]"));
        assert!(setup.contains("[device-code]"));
        assert!(setup.contains("[redacted-credential]"));
    }

    #[test]
    fn a_byte_that_is_not_utf8_early_in_the_file_hides_no_setup_call() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let mut bytes = b"{\"type\":\"user\",\"message\":{\"content\":\"caf\xe9\"}}\n".to_vec();
        bytes.extend(
            format!(
                "{}\n",
                serde_json::json!({"type": "tool_use", "name": "mcp__contextstream__account"})
            )
            .bytes(),
        );
        std::fs::write(&transcript, bytes).unwrap();
        let reply = prepare_assistant_reply(
            "Code 654321",
            &serde_json::json!({"transcript_path": transcript}),
        )
        .expect("prepared setup reply");
        assert!(!reply.contains("654321"), "{reply}");
    }

    #[test]
    fn prepare_assistant_reply_skips_blank_text() {
        assert_eq!(
            prepare_assistant_reply("   \n\t ", &serde_json::json!({})),
            None
        );
    }
}

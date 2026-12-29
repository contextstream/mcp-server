//! StopFailure hook handler: an error of the model's API ended the turn.
//!
//! The failure is recorded for later diagnosis. And the session rests since,
//! which nobody should have to find out at its window: its card on the Agent
//! Hub says what broke the reply off and, of an account that is out of usage,
//! until when. From there its person lets it go on.

use anyhow::Result;
use chrono::{DateTime, Datelike, Days, Duration, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use serde_json::{json, Value};

use super::common::{
    extract_cwd, keeps_replies, keeps_words, post_memory_event, session_transcript_hook_config,
    ApiConfig,
};
use super::transcript_capture::mask_message;
use super::{read_stdin_json, write_stdout_json, HookOutput};

/// A time that went by so shortly before is over. Said of a longer time ago,
/// the next day's is meant.
const JUST_OVER: Duration = Duration::minutes(15);

/// Handle the StopFailure hook.
pub async fn handle() -> Result<()> {
    let input = read_stdin_json()?;
    let cwd = extract_cwd(&input);
    // As at the end of every reply (`stop`): saved where the session's context
    // comes from.
    let session =
        session_transcript_hook_config(&input, &cwd, "CONTEXTSTREAM_STOP_SAVE_TRANSCRIPT", true);
    let config = ApiConfig {
        api_key: session.api_key,
        api_url: session.api_url,
        workspace_id: session.workspace_id,
        project_id: session.project_id,
    };
    // A subagent's error is an answer to the agent that started it.
    let rests = input.get("agent_id").is_none_or(Value::is_null);
    if rests {
        super::run_progress::turn_ended(&input, &cwd);
        super::orders::reply_over(&input, &cwd);
    }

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

        let content = json!({
            "error": error,
            "error_details": input.get("error_details").filter(|_| words).cloned(),
            "last_assistant_message": reply,
            "captured_at": Utc::now().to_rfc3339(),
        });

        let title = format!("Stop failure: {error}");
        let tags = ["hook", "stop_failure", error];
        let recorded = post_memory_event(&config, &title, content, &tags);
        let told = async {
            if rests {
                let says = json!({"status": "idle", "waiting": what_holds(&input, &Local::now())});
                super::check_in::check_in(&config, &input, &cwd, says).await;
            }
        };
        tokio::join!(recorded, told);
    }

    write_stdout_json(&HookOutput::empty())?;
    Ok(())
}

/// What the session waits for since. Of the failure's text only a time is read
/// (`until`), and nothing else of it is sent.
fn what_holds<Zone: TimeZone>(input: &Value, now: &DateTime<Zone>) -> Value {
    let said = |name| input.get(name).and_then(Value::as_str).unwrap_or_default();
    match said("error") {
        "rate_limit" | "billing_error" => {
            let until = resets_at(said("last_assistant_message"), now);
            json!({"on": "rate_limit", "until": until})
        }
        "authentication_failed" | "oauth_org_not_allowed" => json!({"on": "sign_in"}),
        _ => json!({"on": "error"}),
    }
}

/// When an account has usage again, as Claude Code says it with a limit:
/// "resets 4:20pm (UTC)", or of another day "resets Dec 30, 9am
/// (America/New_York)". It names this machine's zone. `None` where it says no
/// time, and once that is over.
fn resets_at<Zone: TimeZone>(said: &str, now: &DateTime<Zone>) -> Option<DateTime<Utc>> {
    let said = said.to_lowercase();
    let (_, when) = said.split_once("resets ")?;
    let when = when.split(['·', '∙', '\n']).next()?;
    let (when, zone) = when.split_once('(').unwrap_or((when, ""));
    if zone.starts_with("utc)") {
        comes_at(when, &now.with_timezone(&Utc))
    } else {
        comes_at(when, now)
    }
}

/// The next time that "4:20pm" or "dec 30, 9am" names, in the zone of `now`.
fn comes_at<Zone: TimeZone>(when: &str, now: &DateTime<Zone>) -> Option<DateTime<Utc>> {
    let words: Vec<&str> = when
        .split([' ', ','])
        .filter(|word| !matches!(*word, "" | "at"))
        .collect();
    let (day, time) = match words.as_slice() {
        [month, day, time @ ..] if month.starts_with(char::is_alphabetic) => {
            (Some(format!("{month} {day}")), time.concat())
        }
        time => (None, time.concat()),
    };
    let (clock, half) = ["am", "pm"]
        .into_iter()
        .find_map(|half| Some((time.strip_suffix(half)?, half)))?;
    let minutes = if clock.contains(':') { "" } else { ":00" };
    let time = NaiveTime::parse_from_str(&format!("{clock}{minutes}{half}"), "%I:%M%P").ok()?;

    let today = now.date_naive();
    let comes = |later: u8| {
        let date = match &day {
            None => today.checked_add_days(Days::new(later.into()))?,
            Some(day) => {
                let year = today.year() + i32::from(later);
                NaiveDate::parse_from_str(&format!("{year} {day}"), "%Y %b %d").ok()?
            }
        };
        let at = now.timezone().from_local_datetime(&date.and_time(time));
        Some(at.earliest()?.with_timezone(&Utc))
    };
    let now = now.with_timezone(&Utc);
    let at = comes(0)?;
    let at = if at + JUST_OVER < now { comes(1)? } else { at };
    (at > now).then_some(at)
}

/// Whether an editor names the kind of a failure, not what it says: one
/// word such as `server_error`.
fn is_a_kind(error: &str) -> bool {
    let of_a_name = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_';
    (1..=40).contains(&error.len()) && error.bytes().all(of_a_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().expect("a time")
    }

    /// What Claude Code 2.1.358 says, at noon in New York on December 29.
    #[test]
    fn the_time_is_read_that_an_account_has_usage_again() {
        let now =
            at("2026-12-29T17:00:00Z").with_timezone(&FixedOffset::west_opt(5 * 3600).unwrap());
        for (said, expected) in [
            (
                "You've hit your 5-hour limit · resets 4:20pm (UTC) · out of usage credits",
                Some("2026-12-30T16:20:00Z"),
            ),
            (
                "You've hit your 5-hour limit · resets 4:20pm (America/New_York)",
                Some("2026-12-29T21:20:00Z"),
            ),
            (
                "You've hit your weekly limit · resets Dec 30, 9am (UTC) · out of usage credits",
                Some("2026-12-30T09:00:00Z"),
            ),
            (
                "You've hit your weekly limit · resets Jan 2 at 9:30 AM",
                Some("2027-01-02T14:30:00Z"),
            ),
            (
                "5-hour limit reached ∙ resets 3pm",
                Some("2026-12-29T20:00:00Z"),
            ),
            ("Limit reached · resets 12am", Some("2026-12-30T05:00:00Z")),
            // Over by a few minutes: it has usage again.
            ("Limit reached · resets 11:55am", None),
            ("Limit reached · resets Dec 29, 11:55am", None),
            ("Limit reached · resets 5:00pm (UTC)", None),
            // No time that this reads.
            ("Limit reached · resets in 3 hours", None),
            ("Limit reached · resets 25pm", None),
            ("Limit reached · resets Febtember 3, 9am", None),
            ("Limit reached · resets ·", None),
            ("API Error: 429", None),
            ("", None),
        ] {
            assert_eq!(resets_at(said, &now), expected.map(at), "{said}");
        }
    }

    #[test]
    fn the_hub_learns_the_kind_of_what_holds_it_and_none_of_its_words() {
        let now = at("2026-12-29T12:00:00Z");
        for (error, expected) in [
            (
                "rate_limit",
                json!({"on": "rate_limit", "until": "2026-12-29T16:20:00Z"}),
            ),
            (
                "billing_error",
                json!({"on": "rate_limit", "until": "2026-12-29T16:20:00Z"}),
            ),
            ("authentication_failed", json!({"on": "sign_in"})),
            ("oauth_org_not_allowed", json!({"on": "sign_in"})),
            ("server_error", json!({"on": "error"})),
            ("what it was asked, in its words", json!({"on": "error"})),
        ] {
            let input = json!({"error": error, "error_details": "invoice 1207",
                "last_assistant_message": "Limit for invoice 1207 · resets 4:20pm (UTC)"});
            assert_eq!(what_holds(&input, &now), expected, "{error}");
        }
        assert_eq!(what_holds(&json!({}), &now), json!({"on": "error"}));
    }
}

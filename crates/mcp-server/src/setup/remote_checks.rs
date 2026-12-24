//! A remote-checks choice is staged with other wizard choices and applied on Save.

use std::path::Path;

use anyhow::Result;
use mcp_client::remote_checks::{ProjectLanguages, RemoteChecks};
use mcp_client::ContextStreamClient;
use mcp_tools::domains::remote_checks::{local_languages, settings};

use super::ui::{self, Mark};
use super::{prompts, safe_edit, wizard};

/// What a person gets, in one sentence. It promises no speed: the published recording times checks on
/// MachineStream and has no run on a developer's machine to compare them with.
const BENEFIT: &str =
    "Your agent's builds, tests and type checks run on a machine kept for your account, not on this one.";

/// The one number the step shows, with its date and its source: MachineStream's published recording of
/// December 24, 2026 (`RECORDING_URL`), workload "ruff", `parallel.elapsedNs`. Four checkouts of Ruff 0.17.6, each
/// with a one-line edit of its own, ran `cargo check --workspace --all-targets --locked` at the same time through
/// the live service (`scale.single`: 49 crates each). The clock starts when all four are let go and stops when
/// the last client exits. A newer recording replaces the date, the address and the number together.
const RECORDED_ON: &str = "December 24, 2026";
const RECORDING_URL: &str = "https://machinestream.io/benchmarks/2026-12-24.json";
const RUFF_FOUR_AT_ONCE_NS: u64 = 13_302_687_946;

/// The page for a person: the film, how it works, and every number of the recording with what it measured.
const PAGE_URL: &str = "https://contextstream.io/machinestream";

fn recorded_line() -> String {
    format!(
        "Recorded {RECORDED_ON}: four agents each ran cargo check on Ruff (49 crates) at the same time, with an edit of their own. The last finished in {:.2} s.",
        RUFF_FOUR_AT_ONCE_NS as f64 / 1e9
    )
}

/// Where the answer is changed afterwards: the `remote-checks` command of this binary, and the account's own
/// switch in the web app.
const CHANGE_LATER: &str =
    "Change it any time: contextstream-mcp remote-checks off, or Settings → Profile in the app.";

/// How a line of the step is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tone {
    Plain,
    Muted,
    Strong,
}

/// What the step says before it asks, in order: the recorded number, where it is published, the page where it
/// can be watched, what remote checks cost this account, and the account's balance when the API gave one.
fn pitch(state: &RemoteChecks) -> Vec<(String, Tone)> {
    let mut lines = vec![
        (recorded_line(), Tone::Plain),
        (RECORDING_URL.to_owned(), Tone::Muted),
        (format!("Watch it run: {PAGE_URL}"), Tone::Muted),
        (state.price_line(), Tone::Plain),
    ];
    lines.extend(state.balance_line().map(|balance| (balance, Tone::Strong)));
    lines
}

/// `text` as the rows the step prints behind the gutter, for a card `card_width` columns wide. A row ends
/// where the card below it ends: the card's width has the gutter in it (`Ui::card`), so a row has that much less.
fn gutter_rows(text: &str, card_width: usize) -> Vec<String> {
    ui::wrap(text, card_width.saturating_sub(ui::GUTTER.len()))
}

/// The answers, in the order the question lists them.
const CHOICES: [Choice; 3] = [Choice::Standard, Choice::More, Choice::Off];

/// The row Enter accepts for `choice`.
fn default_answer(choice: Choice) -> usize {
    CHOICES
        .iter()
        .position(|listed| *listed == choice)
        .unwrap_or(2)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Choice {
    Standard,
    More,
    Off,
}

impl Choice {
    fn recommended(project: Option<&ProjectLanguages>) -> Self {
        match project.map(ProjectLanguages::recommendation) {
            Some((true, true)) => Self::More,
            Some((true, false)) => Self::Standard,
            _ => Self::Off,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Standard => "On",
            Self::More => "On · with extra engines",
            Self::Off => "Off",
        }
    }
}

pub(super) struct Step {
    state: RemoteChecks,
    project: Option<ProjectLanguages>,
    pub choice: Choice,
    already_on: bool,
}

fn on_line(state: &RemoteChecks, project: Option<&ProjectLanguages>) -> String {
    let names: Vec<_> = project
        .into_iter()
        .flat_map(|project| {
            project.standard.iter().chain(
                project
                    .more
                    .iter()
                    .filter(|_| state.more_engines == Some(true)),
            )
        })
        .cloned()
        .collect();
    if names.is_empty() {
        "Remote checks: on".into()
    } else {
        format!("Remote checks: on ({})", names.join(", "))
    }
}

impl Step {
    pub(super) fn is_editable(&self) -> bool {
        !self.already_on
    }

    pub(super) async fn prepare(
        client: &ContextStreamClient,
        folder: Option<&Path>,
        explicit: Option<bool>,
        in_wizard: bool,
    ) -> Result<Option<Self>> {
        let state = match client.remote_checks_status().await {
            Ok(state) => state,
            Err(error) => {
                report_error(&error);
                return Ok(None);
            }
        };
        let project = local_languages(folder, &state);
        // The step keeps its place in the wizard's numbering even when there is nothing to choose.
        if in_wizard {
            wizard::print_step(4, "Remote checks", BENEFIT);
        }
        if state.enabled && explicit != Some(false) {
            ui::say(Mark::Ok, &on_line(&state, project.as_ref()), None);
            let choice = if state.more_engines == Some(true) {
                Choice::More
            } else {
                Choice::Standard
            };
            return Ok(Some(Self {
                state,
                project,
                choice,
                already_on: true,
            }));
        }
        if !state.available && !state.enabled {
            ui::say(
                Mark::Info,
                "Remote checks are unavailable for this account.",
                None,
            );
            return Ok(None);
        }
        let recommended = Choice::recommended(project.as_ref());
        let choice = match explicit {
            Some(false) => Choice::Off,
            Some(true) if recommended == Choice::More || state.more_engines == Some(true) => {
                Choice::More
            }
            Some(true) => Choice::Standard,
            None => recommended,
        };
        let mut step = Self {
            state,
            project,
            choice,
            already_on: false,
        };
        if explicit.is_none() {
            step.prompt()?;
        }
        Ok(Some(step))
    }

    pub(super) fn prompt(&mut self) -> Result<()> {
        let ui = ui::ui();
        let mut said = pitch(&self.state).into_iter().peekable();
        while let Some((line, tone)) = said.next() {
            for row in gutter_rows(&line, ui.card_width()) {
                let row = match tone {
                    Tone::Plain => row,
                    Tone::Muted => ui.muted(&row),
                    Tone::Strong => ui.strong(&row),
                };
                println!("{}{row}", ui::GUTTER);
            }
            // The number and its two addresses stand apart from the price.
            let next_is_muted = said.peek().is_some_and(|(_, next)| *next == Tone::Muted);
            if tone == Tone::Muted && !next_is_muted {
                println!();
            }
        }
        let summary = self
            .project
            .as_ref()
            .map(ProjectLanguages::summary)
            .unwrap_or_else(|| "No project folder to check.".into());
        let width = ui.card_width().saturating_sub(8);
        let mut rows = vec![ui.heading("This project")];
        rows.extend(ui::wrap(&summary, width));
        if self
            .project
            .as_ref()
            .is_some_and(|p| !p.local.is_empty() && !p.recommendation().0)
        {
            rows.push("No detected language runs remotely.".into());
        }
        println!("{}", ui.card(&rows));
        for row in gutter_rows(CHANGE_LATER, ui.card_width()) {
            println!("{}{}", ui::GUTTER, ui.muted(&row));
        }
        let selected = default_answer(self.choice);
        let recommended = Choice::recommended(self.project.as_ref());
        let options = option_labels(self.project.as_ref(), recommended);
        self.choice = CHOICES[prompts::select_with_default(
            "Where should checks run?",
            &options.each_ref().map(String::as_str),
            selected,
        )?];
        Ok(())
    }

    pub(super) async fn apply(&self, client: &ContextStreamClient, workspace: Option<&str>) {
        if self.already_on {
            if !safe_edit::is_dry_run() {
                // Account already has remote checks enabled (e.g. MachineStream
                // web sign-up): populate the local command_hints cache now so the
                // first Bash/check command routes immediately without waiting for
                // an async SessionStart refresh.
                mcp_tools::domains::hosted_tools::refresh_settings(client, workspace).await;
            }
            return;
        }
        let enabled = self.choice != Choice::Off;
        if !enabled && !self.state.enabled {
            ui::say(Mark::Info, "Remote checks: off", None);
            return;
        }
        if safe_edit::is_dry_run() {
            ui::say(
                Mark::Pending,
                "Would set remote checks",
                Some(self.choice.label()),
            );
            return;
        }
        let more = enabled.then_some(self.choice == Choice::More);
        match settings(client, workspace, Some(enabled), more).await {
            Ok(state) => {
                let line = match (state.enabled, state.more_engines) {
                    (true, Some(true)) => "Remote checks: on, with extra engines",
                    (true, Some(false)) => "Remote checks: on",
                    (true, None) => "Remote checks: on",
                    (false, _) => "Remote checks: off",
                };
                ui::say(Mark::Ok, line, None);
            }
            Err(error) => report_error(&error),
        }
    }
}

/// The three answers, worded for this project: the extra engines are named by the languages that need them here, and
/// the recommended one says so.
fn option_labels(project: Option<&ProjectLanguages>, recommended: Choice) -> [String; 3] {
    let extra = match project.map(|project| project.more.as_slice()) {
        Some(more) if !more.is_empty() => {
            format!("Turn on, with extra engines for {}", more.join(", "))
        }
        _ => "Turn on, with extra engines (Java, .NET, Ruby, PHP, C/C++ and more)".to_owned(),
    };
    let labels = [
        (Choice::Standard, "Turn on".to_owned()),
        (Choice::More, extra),
        (Choice::Off, "Keep checks on this machine".to_owned()),
    ];
    labels.map(|(choice, label)| {
        if choice == recommended {
            format!("{label} (recommended)")
        } else {
            label
        }
    })
}

fn report_error(error: &mcp_types::Error) {
    let text = match error {
        mcp_types::Error::Http { status: 403, .. } => {
            "Remote checks are unavailable for this account."
        }
        mcp_types::Error::Tool(message) => message,
        _ => "Could not confirm remote checks. Setup will continue.",
    };
    ui::say(Mark::Info, text, None);
}

pub(super) async fn scripted(
    client: &ContextStreamClient,
    folder: Option<&Path>,
    workspace: Option<&str>,
    choice: Option<bool>,
) {
    if let Some(choice) = choice {
        if let Ok(Some(step)) = Step::prepare(client, folder, Some(choice), false).await {
            step.apply(client, workspace).await;
        }
    } else if !safe_edit::is_dry_run() {
        mcp_tools::domains::hosted_tools::refresh_settings(client, workspace).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommend_only_engines_the_project_can_use() {
        let mut project = ProjectLanguages::default();
        assert_eq!(Choice::recommended(None), Choice::Off);
        project.local.push("Haskell".into());
        assert_eq!(Choice::recommended(Some(&project)), Choice::Off);
        project.standard.push("Rust".into());
        assert_eq!(Choice::recommended(Some(&project)), Choice::Standard);
        project.more.push("Ruby".into());
        assert_eq!(Choice::recommended(Some(&project)), Choice::More);
        project.standard.clear();
        assert_eq!(Choice::recommended(Some(&project)), Choice::More);
    }

    #[test]
    fn the_answers_name_the_projects_languages_and_mark_the_recommendation() {
        let project = ProjectLanguages {
            standard: vec!["Rust".into()],
            more: vec!["Ruby".into(), "PHP".into()],
            local: vec![],
        };
        assert_eq!(
            option_labels(Some(&project), Choice::More),
            [
                "Turn on".to_owned(),
                "Turn on, with extra engines for Ruby, PHP (recommended)".to_owned(),
                "Keep checks on this machine".to_owned(),
            ]
        );
        let labels = option_labels(None, Choice::Off);
        assert_eq!(labels[0], "Turn on");
        assert!(labels[1].starts_with("Turn on, with extra engines (Java"));
        assert_eq!(labels[2], "Keep checks on this machine (recommended)");
    }

    /// The state the API gives an account that is charged: 20 Context Credits per 10 s, 9,400 credits left.
    fn charged() -> RemoteChecks {
        serde_json::from_value(serde_json::json!({
            "tool":"check","enabled":false,"available":true,"more_engines":false,
            "pricing":{"credits_per_10s":20,"unit":"Context Credits","billing":"run_time","free":["cache hits"]},
            "credits":{"available":9400,"no_charge":false}
        }))
        .unwrap()
    }

    #[test]
    fn the_step_says_what_you_get_in_one_plain_sentence_and_promises_no_speed() {
        assert_eq!(
            BENEFIT,
            "Your agent's builds, tests and type checks run on a machine kept for your account, not on this one."
        );
        assert_eq!(BENEFIT.matches('.').count(), 1);
        for word in ["fraction", "faster", "free", "warm", "instant"] {
            assert!(!BENEFIT.to_lowercase().contains(word), "{word}");
        }
    }

    #[test]
    fn the_one_number_is_the_december_24_recordings_and_says_what_it_measures() {
        // https://machinestream.io/benchmarks/2026-12-24.json, workload "ruff": parallel.elapsedNs, scale.single.
        assert_eq!(RUFF_FOUR_AT_ONCE_NS, 13_302_687_946);
        assert_eq!(
            RECORDING_URL,
            "https://machinestream.io/benchmarks/2026-12-24.json"
        );
        assert_eq!(
            recorded_line(),
            "Recorded December 24, 2026: four agents each ran cargo check on Ruff (49 crates) at the same time, with an edit of their own. The last finished in 13.30 s."
        );
    }

    #[test]
    fn before_it_asks_the_step_gives_the_number_its_source_the_price_and_the_balance() {
        assert_eq!(
            pitch(&charged()),
            [
                (recorded_line(), Tone::Plain),
                (RECORDING_URL.to_owned(), Tone::Muted),
                (
                    "Watch it run: https://contextstream.io/machinestream".to_owned(),
                    Tone::Muted
                ),
                (
                    "20 Context Credits per 10 s of run time. Exact repeats and checks that run on your machine are not charged."
                        .to_owned(),
                    Tone::Plain
                ),
                ("You have 9,400 credits".to_owned(), Tone::Strong),
            ]
        );
        // Nothing the step says before the question calls remote checks free.
        for (line, _) in pitch(&charged()) {
            assert!(!line.to_lowercase().contains("free"), "{line}");
        }
    }

    #[test]
    fn the_step_says_where_to_change_the_answer_later() {
        assert_eq!(
            CHANGE_LATER,
            "Change it any time: contextstream-mcp remote-checks off, or Settings → Profile in the app."
        );
    }

    #[test]
    fn every_row_before_the_question_fits_the_terminal_behind_its_gutter() {
        // The card is one column narrower than the terminal, gutter included (`Ui::card_width`): 79 on an
        // 80-column terminal. A row printed behind the gutter has to end where the card ends, or the terminal
        // breaks it in the middle of a word.
        let said = pitch(&charged())
            .into_iter()
            .map(|(line, _)| line)
            .chain([CHANGE_LATER.to_owned()]);
        for line in said {
            for card_width in [59, 79, 92] {
                for row in gutter_rows(&line, card_width) {
                    assert!(
                        ui::GUTTER.len() + row.chars().count() <= card_width,
                        "{card_width}: {row}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_step_names_the_page_where_it_can_be_watched() {
        // The recording's address is a JSON file. The page a person can read and watch is named too.
        assert!(pitch(&charged()).iter().any(|(line, tone)| {
            *tone == Tone::Muted && line.ends_with(": https://contextstream.io/machinestream")
        }));
    }

    #[test]
    fn the_default_answer_is_still_the_projects_recommendation() {
        // The step does not opt anyone in: Enter accepts what the project's languages recommend, as before.
        let mut project = ProjectLanguages::default();
        assert_eq!(default_answer(Choice::recommended(None)), 2);
        project.standard.push("Rust".into());
        assert_eq!(default_answer(Choice::recommended(Some(&project))), 0);
        project.more.push("Ruby".into());
        assert_eq!(default_answer(Choice::recommended(Some(&project))), 1);
        assert_eq!(CHOICES, [Choice::Standard, Choice::More, Choice::Off]);
    }

    #[test]
    fn already_on_shows_only_the_projects_active_engines() {
        let mut state: RemoteChecks = serde_json::from_value(serde_json::json!({
            "tool":"check","enabled":true,"available":true,"more_engines":false
        }))
        .unwrap();
        let project = ProjectLanguages {
            standard: vec!["Rust".into()],
            more: vec!["Ruby".into()],
            local: vec!["Haskell".into()],
        };
        assert_eq!(on_line(&state, Some(&project)), "Remote checks: on (Rust)");
        state.more_engines = Some(true);
        assert_eq!(
            on_line(&state, Some(&project)),
            "Remote checks: on (Rust, Ruby)"
        );
        assert_eq!(on_line(&state, None), "Remote checks: on");
    }
}

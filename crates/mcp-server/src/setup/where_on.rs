//! Setup's one question: "Where should ContextStream be on?"
//!
//! The first setup on a machine asks it (the wizard), or takes its answer
//! from `setup --active everywhere|projects|account`, or from its default
//! (`--yes`, a setup profile): the account's choice when setup can read one,
//! else "Only in my projects". An answer that is the account's choice, on a
//! machine with no setting of its own, is recorded as following the account:
//! nothing of this machine's own is written, so the machine goes on
//! following its account's choice when that changes. Any other answer
//! becomes this machine's own setting (`active` in
//! `~/.contextstream/active.json`) through the path `configure --active`
//! takes ([`crate::active::apply_setting`]), so the global rules, the relay
//! entries and the sync bridge follow it. `--active account` takes this
//! machine's own setting away ([`crate::active::apply_follow_account`]).
//! Setup never writes the account's setting.
//!
//! A machine set up before setup asked keeps the setting it had: setup and
//! `update` never ask it and never change it, and it is told once, at its
//! next session start, that ContextStream can be on only in its projects
//! ([`crate::active_account::take_notice`]). "Set up before" is read from
//! `~/.contextstream/installation.json`
//! ([`mcp_client::activation::SetupRecord`]): an earlier setup finished
//! there (`last_install_completed_at`, written by every setup that saved
//! its editor selection) and none recorded putting the question
//! (`active_question_at`, written by the first setup that has it). A
//! machine where setup already put the question is not asked again either.
//!
//! The folder setup runs in: [`looks_like_a_project`] mirrors ContextCode's
//! rules (`internal/contextstream/scope_home.go`, `generic_folder.go`).
//! Setup never takes a folder that holds a person's files rather than one
//! project ([`broad_folder`]) as the project to link by itself.

use super::ui::{self, Mark};
use super::{prompts, safe_edit};
use crate::active::ActiveChoice;
// The broad folders, generic names and project files are the ones the first
// session in a folder uses too.
use crate::project_folder::{self, canonical, Places};
use mcp_client::activation::SetupRecord;
use mcp_session::active::{read_active_file, ActiveContext, ActiveSetting};
use std::path::Path;
use std::sync::Mutex;

/// The question, as the wizard puts it.
pub(crate) const QUESTION: &str = "Where should ContextStream be on?";

/// The two answers, each with one line of what it means, in the order the
/// wizard lists them.
pub(crate) const ANSWERS: [(ActiveSetting, &str); 2] = [
    (
        ActiveSetting::Projects,
        "Only in my projects · on in folders you link or turn on, off in every other folder",
    ),
    (
        ActiveSetting::Everywhere,
        "Everywhere · on in every folder you open, except folders you turn off",
    ),
];

/// What the wizard adds to the answer that is the account's choice.
pub(crate) const ACCOUNTS_CHOICE: &str = "your account's choice";

/// `setup --active`, for this run.
static ANSWER: Mutex<Option<ActiveChoice>> = Mutex::new(None);

/// Set the answer `setup --active` gave (`None`: not given).
pub fn set_answer(answer: Option<ActiveChoice>) {
    *ANSWER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = answer;
}

/// The answer `setup --active` gave in this run.
pub(crate) fn given_answer() -> Option<ActiveChoice> {
    *ANSWER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether `--active`, when given, says what is in effect on this machine
/// already, from its own setting or as its account's choice it follows. A
/// re-run of `setup --yes` that would change nothing may then stop early.
pub(crate) fn given_answer_holds() -> bool {
    let Some(answer) = given_answer() else {
        return true;
    };
    let context = ActiveContext::from_process();
    match (answer, machine_setting(&context)) {
        (_, Err(_)) => false,
        (ActiveChoice::Account, Ok(own)) => own.is_none(),
        (ActiveChoice::Setting(answer), Ok(Some(own))) => own == answer,
        (ActiveChoice::Setting(answer), Ok(None)) => context
            .account_choice()
            .is_some_and(|account| account.active == answer),
    }
}

/// The setting in words, as the review and the summary say it.
pub(crate) fn words(setting: ActiveSetting) -> &'static str {
    match setting {
        ActiveSetting::Projects => "Only in my projects",
        ActiveSetting::Everywhere => "Everywhere",
    }
}

/// Why setup leaves the setting as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kept {
    /// An earlier setup finished here before setup asked, or a setup asked
    /// already.
    SetUpBefore,
    /// This machine chose for itself already.
    MachineChose(ActiveSetting),
    /// This machine's list or `installation.json` cannot be read: nothing is
    /// written.
    Unreadable,
}

/// What setup does about where ContextStream is on, decided before it
/// writes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The answer setup applies when it saves; `None` leaves the setting as
    /// it is.
    pub answer: Option<ActiveChoice>,
    /// Put the question to the person (the wizard), `answer` offered first.
    pub ask: bool,
    /// The answer came from `--active`.
    pub given: bool,
    /// Why the setting stays as it is, when it does.
    pub kept: Option<Kept>,
    /// The account's choice as setup read it: the answer offered first, and
    /// an answer that takes it follows the account.
    pub account: Option<ActiveSetting>,
}

impl Plan {
    /// The plan for what setup knows: `--active` (`given`), what
    /// `installation.json` says, this machine's own setting, and the
    /// account's choice.
    pub(crate) fn decide(
        given: Option<ActiveChoice>,
        record: Result<SetupRecord, String>,
        machine: Result<Option<ActiveSetting>, String>,
        account: Option<ActiveSetting>,
    ) -> Self {
        let keep = |kept| Plan {
            answer: None,
            ask: false,
            given: false,
            kept: Some(kept),
            account,
        };
        if let Some(answer) = given {
            return Plan {
                answer: Some(answer),
                ask: false,
                given: true,
                kept: None,
                account,
            };
        }
        let (Ok(record), Ok(machine)) = (record, machine) else {
            return keep(Kept::Unreadable);
        };
        if record.setup_finished || record.active_question_at.is_some() {
            return keep(Kept::SetUpBefore);
        }
        if let Some(chosen) = machine {
            return keep(Kept::MachineChose(chosen));
        }
        Plan {
            answer: Some(ActiveChoice::Setting(
                account.unwrap_or(ActiveSetting::Projects),
            )),
            ask: true,
            given: false,
            kept: None,
            account,
        }
    }

    /// The plan for this process: `--active`, its home folder's files, and
    /// `account` (the account's choice as setup just read it).
    pub(crate) fn for_process(account: Option<ActiveSetting>) -> Self {
        let context = ActiveContext::from_process();
        Self::decide(
            given_answer(),
            mcp_client::activation::setup_record().map_err(|error| error.to_string()),
            machine_setting(&context),
            account,
        )
    }

    /// The answer the wizard highlights first when it asks: the answer so
    /// far, else the account's choice, else "Only in my projects".
    pub(crate) fn offered(&self) -> ActiveSetting {
        match self.answer {
            Some(ActiveChoice::Setting(setting)) => setting,
            Some(ActiveChoice::Account) => self.account.unwrap_or(ActiveSetting::Everywhere),
            None => self.account.unwrap_or(ActiveSetting::Projects),
        }
    }

    /// The row the wizard's review shows; `current` is the setting in effect
    /// now, for a plan that leaves it as it is.
    pub(crate) fn review_value(&self, current: Option<ActiveSetting>) -> String {
        match (self.answer, self.kept, current) {
            (Some(ActiveChoice::Account), _, _) => {
                let follows = match self.account {
                    Some(account) => format!("{} · {ACCOUNTS_CHOICE}", words(account)),
                    None => "Your account's choice, else everywhere".to_string(),
                };
                if self.given {
                    format!("{follows} · from --active")
                } else {
                    follows
                }
            }
            (Some(ActiveChoice::Setting(answer)), _, _) if self.given => {
                format!("{} · from --active", words(answer))
            }
            (Some(ActiveChoice::Setting(answer)), _, _) if self.account == Some(answer) => {
                format!("{} · {ACCOUNTS_CHOICE}", words(answer))
            }
            (Some(ActiveChoice::Setting(answer)), _, _) => words(answer).to_string(),
            (None, Some(Kept::MachineChose(setting)), _) => {
                format!("{} · chosen on this machine", words(setting))
            }
            (None, _, Some(setting)) => format!("{} · as before", words(setting)),
            (None, _, None) => "As before".to_string(),
        }
    }
}

/// This machine's own setting: `Ok(None)` when it has not chosen.
fn machine_setting(context: &ActiveContext) -> Result<Option<ActiveSetting>, String> {
    match context.active_file_path() {
        Some(path) => read_active_file(&path).map(|list| list.active),
        None => Ok(None),
    }
}

/// The wizard's answers, the account's choice (`account`) marked as such.
pub(crate) fn answer_labels(account: Option<ActiveSetting>) -> Vec<String> {
    ANSWERS
        .iter()
        .map(|(setting, label)| {
            if account == Some(*setting) {
                format!("{label} · {ACCOUNTS_CHOICE}")
            } else {
                label.to_string()
            }
        })
        .collect()
}

/// Put the question, `offered` first and the account's choice (`account`)
/// marked. Returns the answer.
pub(crate) fn ask(
    offered: ActiveSetting,
    account: Option<ActiveSetting>,
) -> anyhow::Result<ActiveSetting> {
    let labels = answer_labels(account);
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let default = ANSWERS
        .iter()
        .position(|(setting, _)| *setting == offered)
        .unwrap_or(0);
    let choice = prompts::select_with_default(QUESTION, &labels, default)?;
    Ok(ANSWERS[choice].0)
}

/// What [`apply`] did, for the summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// Nothing to do: the setting stays as it is.
    Kept,
    /// This machine has no setting of its own: it follows the account's
    /// choice (`None`: none is known here, so the default, everywhere).
    FollowsAccount(Option<ActiveSetting>),
    /// This machine's own setting is this answer now.
    Saved(ActiveSetting),
    /// A dry run: what would be written.
    WouldSave(ActiveChoice),
}

/// What setup says when this machine follows its account's choice.
fn say_follows(account: Option<ActiveSetting>) {
    let what = match account {
        Some(account) => format!(
            "{} · your account's choice, which this machine follows",
            words(account).to_lowercase()
        ),
        None => "everywhere · this machine follows your account's choice, and none is known here"
            .to_string(),
    };
    ui::say(Mark::Ok, "Where ContextStream is on", Some(&what));
}

/// Apply `plan` when setup saves: before any editor is configured, so the
/// rules and the relay entries setup writes follow the setting. An answer
/// that is the account's choice (as setup read it), on a machine with no
/// setting of its own, follows the account: nothing of this machine's own
/// is written. Any other answer is saved for this machine. Records that
/// setup put the question.
pub(crate) async fn apply(plan: &Plan) -> Applied {
    let Some(answer) = plan.answer else {
        return Applied::Kept;
    };
    if safe_edit::is_dry_run() {
        let what = match answer {
            ActiveChoice::Setting(setting) => {
                format!("{} · this machine", words(setting).to_lowercase())
            }
            ActiveChoice::Account => "your account's choice · this machine follows it".to_string(),
        };
        ui::say(
            Mark::Info,
            "Would set where ContextStream is on",
            Some(&what),
        );
        return Applied::WouldSave(answer);
    }
    let context = ActiveContext::from_process();
    // A list that cannot be read is never followed past: nothing is saved,
    // and the person is told how to fix it.
    let own = match machine_setting(&context) {
        Ok(own) => own,
        Err(error) => {
            let path = context
                .active_file_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "~/.contextstream/active.json".to_string());
            return could_not_save(
                &anyhow::anyhow!(
                    "{path} cannot be read ({error}). Fix or delete it, then run the command again."
                ),
                answer,
            );
        }
    };
    let kept_account = context.account_choice().map(|account| account.active);
    // The setting in effect before the answer is saved, after setup read the
    // account's choice.
    let before = crate::known_projects::setting_in_effect();
    let applied = match answer {
        ActiveChoice::Account => match crate::active::apply_follow_account(&context).await {
            Ok(done) => {
                say_follows(kept_account);
                say_what_followed(&done);
                Applied::FollowsAccount(kept_account)
            }
            Err(error) => return could_not_save(&error, answer),
        },
        // The account's choice, taken: followed, not saved. The read setup
        // made is kept when the one at Save gave none, so the machine
        // follows it from now on.
        ActiveChoice::Setting(setting)
            if own.is_none() && kept_account.or(plan.account) == Some(setting) =>
        {
            if kept_account.is_none() && crate::active_account::keep_setup_read(&context, setting) {
                // The setting in effect may be another one now: the running
                // sync bridge decides again.
                let _ = crate::watch::request_active_recheck();
            }
            say_follows(Some(setting));
            Applied::FollowsAccount(Some(setting))
        }
        ActiveChoice::Setting(setting) => {
            match crate::active::apply_setting(&context, setting).await {
                Ok(done) => {
                    ui::say(
                        Mark::Ok,
                        "Where ContextStream is on",
                        Some(&format!(
                            "{} · saved for this machine",
                            words(setting).to_lowercase()
                        )),
                    );
                    say_what_followed(&done);
                    Applied::Saved(setting)
                }
                Err(error) => return could_not_save(&error, answer),
            }
        }
    };
    // The answer made the setting `projects`: the account's projects are
    // read now, once, so the first session start in a checkout of one of
    // them links it. Setup read them with the account's choice only when
    // the setting was `projects` already.
    crate::known_projects::refresh_if_turned_to_projects(before).await;
    if let Err(error) = mcp_client::activation::record_active_question() {
        tracing::warn!(%error, "could not record that setup asked where ContextStream is on");
    }
    applied
}

/// What came along with a change of the setting, when there is something to
/// say about it.
fn say_what_followed(done: &crate::active::SettingApplied) {
    if let Some(line) = &done.new_session {
        ui::say(Mark::Info, line, None);
    }
    if let Some(error) = &done.rules_error {
        ui::say(
            Mark::Warn,
            "Could not refresh the global rules",
            Some(&format!(
                "{error} · run: contextstream-mcp update-rules --scope global"
            )),
        );
    }
}

/// The setting could not be written: said, with the command that writes it.
fn could_not_save(error: &anyhow::Error, answer: ActiveChoice) -> Applied {
    ui::say(
        Mark::Warn,
        "Could not save where ContextStream is on",
        Some(&format!(
            "{error:#} · run: contextstream-mcp configure --active {}",
            answer.as_str()
        )),
    );
    Applied::Kept
}

// ============================================================================
// The folder setup runs in
// ============================================================================

/// A folder that holds a person's files or other folders rather than one
/// project: the filesystem root, a home folder (this person's, or one whose
/// `.contextstream` holds account data), a folder that holds the home
/// folder (`/home`), a temporary folder itself, and Downloads, Desktop and
/// Documents themselves (`crate::project_folder::broad_folder`, for this
/// process). Setup never links one by itself.
pub(crate) fn broad_folder(dir: &Path) -> bool {
    project_folder::broad_folder(&canonical(dir), &Places::of_process()).is_some()
}

/// Whether `dir` looks like a project: a Git checkout or a folder with a
/// package manifest, and neither a [`broad_folder`] nor a folder whose name
/// names no project (`crate::project_folder::looks_like_a_project`, for this
/// process).
pub(crate) fn looks_like_a_project(dir: &Path) -> bool {
    project_folder::looks_like_a_project(&canonical(dir), &Places::of_process())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_folder::generic_folder_name;
    use chrono::Utc;

    fn record(finished: bool, asked: bool) -> Result<SetupRecord, String> {
        Ok(SetupRecord {
            setup_finished: finished,
            active_question_at: asked.then(Utc::now),
        })
    }

    #[test]
    fn a_new_machine_is_asked_with_the_accounts_choice_else_projects_offered() {
        let plan = Plan::decide(None, record(false, false), Ok(None), None);
        assert!(plan.ask);
        assert_eq!(
            plan.answer,
            Some(ActiveChoice::Setting(ActiveSetting::Projects))
        );
        assert_eq!(plan.offered(), ActiveSetting::Projects);
        assert_eq!(plan.review_value(None), "Only in my projects");
        let plan = Plan::decide(
            None,
            record(false, false),
            Ok(None),
            Some(ActiveSetting::Everywhere),
        );
        assert!(plan.ask);
        assert_eq!(
            plan.answer,
            Some(ActiveChoice::Setting(ActiveSetting::Everywhere))
        );
        assert_eq!(plan.offered(), ActiveSetting::Everywhere);
        // The review says that the answer taken is the account's choice: the
        // machine follows the account rather than saving it.
        assert_eq!(
            plan.review_value(None),
            "Everywhere · your account's choice"
        );
        let other = Plan {
            answer: Some(ActiveChoice::Setting(ActiveSetting::Projects)),
            ..plan
        };
        assert_eq!(other.review_value(None), "Only in my projects");
    }

    #[test]
    fn the_wizard_marks_the_answer_that_is_the_accounts_choice() {
        assert_eq!(
            answer_labels(None),
            ANSWERS
                .iter()
                .map(|(_, label)| label.to_string())
                .collect::<Vec<_>>()
        );
        let labels = answer_labels(Some(ActiveSetting::Everywhere));
        assert_eq!(labels[0], ANSWERS[0].1);
        assert_eq!(
            labels[1],
            "Everywhere · on in every folder you open, except folders you turn off · your account's choice"
        );
        let labels = answer_labels(Some(ActiveSetting::Projects));
        assert!(labels[0].ends_with(" · your account's choice"));
        assert_eq!(labels[1], ANSWERS[1].1);
    }

    #[test]
    fn a_machine_set_up_before_or_already_asked_keeps_its_setting() {
        for (finished, asked) in [(true, false), (false, true), (true, true)] {
            let plan = Plan::decide(
                None,
                record(finished, asked),
                Ok(None),
                Some(ActiveSetting::Projects),
            );
            assert_eq!(plan.answer, None, "{finished} {asked}");
            assert!(!plan.ask);
            assert_eq!(plan.kept, Some(Kept::SetUpBefore));
        }
        let plan = Plan::decide(
            None,
            record(false, false),
            Ok(Some(ActiveSetting::Everywhere)),
            None,
        );
        assert_eq!(plan.answer, None);
        assert_eq!(
            plan.kept,
            Some(Kept::MachineChose(ActiveSetting::Everywhere))
        );
        for unreadable in [
            Plan::decide(None, Err("bad".into()), Ok(None), None),
            Plan::decide(None, record(false, false), Err("bad".into()), None),
        ] {
            assert_eq!(unreadable.answer, None);
            assert_eq!(unreadable.kept, Some(Kept::Unreadable));
        }
    }

    #[test]
    fn active_given_on_the_command_line_is_the_answer_on_any_machine() {
        for (finished, asked) in [(false, false), (true, false), (true, true)] {
            for given in [
                ActiveChoice::Setting(ActiveSetting::Everywhere),
                ActiveChoice::Account,
            ] {
                let plan = Plan::decide(
                    Some(given),
                    record(finished, asked),
                    Ok(Some(ActiveSetting::Projects)),
                    Some(ActiveSetting::Projects),
                );
                assert_eq!(plan.answer, Some(given));
                assert!(plan.given);
                assert!(!plan.ask);
            }
        }
        // `--active account`, as the review says it.
        let plan = Plan::decide(
            Some(ActiveChoice::Account),
            record(false, false),
            Ok(None),
            Some(ActiveSetting::Projects),
        );
        assert_eq!(
            plan.review_value(None),
            "Only in my projects · your account's choice · from --active"
        );
        let plan = Plan::decide(
            Some(ActiveChoice::Account),
            record(false, false),
            Ok(None),
            None,
        );
        assert_eq!(
            plan.review_value(None),
            "Your account's choice, else everywhere · from --active"
        );
    }

    #[test]
    fn generic_names_are_contextcodes() {
        for name in ["work", "Work", "tmp", "src", "_scratch_", " dev "] {
            assert!(generic_folder_name(&Path::new("/x").join(name)), "{name}");
        }
        for name in ["contextstream", "billing-api", "work-notes"] {
            assert!(!generic_folder_name(&Path::new("/x").join(name)), "{name}");
        }
        assert!(generic_folder_name(Path::new("/")));
    }

    /// HOME moved to a temporary folder while the test runs.
    struct TemporaryHome {
        previous: Option<std::ffi::OsString>,
    }

    impl TemporaryHome {
        fn at(home: &Path) -> Self {
            let previous = std::env::var_os("HOME");
            std::env::set_var("HOME", home);
            Self { previous }
        }
    }

    impl Drop for TemporaryHome {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    /// The wizard read the account's choice and offered it; the person took
    /// it; the read when they saved gave no answer. The machine follows the
    /// account all the same: nothing of its own is written, and the choice
    /// read is kept as the account's.
    #[test]
    fn taking_the_accounts_choice_follows_it_even_when_the_read_at_save_gave_none() {
        use mcp_session::active::SettingSource;
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let home = canonical(temp.path()).join("home");
        std::fs::create_dir_all(&home).unwrap();
        let _home = TemporaryHome::at(&home);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        let plan = Plan::decide(
            None,
            record(false, false),
            Ok(None),
            Some(ActiveSetting::Projects),
        );
        assert_eq!(
            runtime.block_on(apply(&plan)),
            Applied::FollowsAccount(Some(ActiveSetting::Projects))
        );
        assert!(!home.join(".contextstream/active.json").exists());
        let context = ActiveContext::from_process();
        assert_eq!(
            context.account_choice().map(|account| account.active),
            Some(ActiveSetting::Projects)
        );
        assert_eq!(
            context.effective_setting().unwrap(),
            (ActiveSetting::Projects, SettingSource::Account)
        );
        // `--active account` on a machine with no setting of its own: there
        // is nothing to write either.
        let plan = Plan::decide(
            Some(ActiveChoice::Account),
            record(false, true),
            Ok(None),
            None,
        );
        assert_eq!(
            runtime.block_on(apply(&plan)),
            Applied::FollowsAccount(Some(ActiveSetting::Projects))
        );
        assert!(!home.join(".contextstream/active.json").exists());
    }

    #[test]
    fn a_checkout_or_a_manifest_looks_like_a_project_and_a_broad_folder_does_not() {
        let _env = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let base = canonical(temp.path());
        let home = base.join("people/someone");
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        std::fs::create_dir_all(home.join("Documents/thesis")).unwrap();
        // A home folder kept in Git is no checkout of the folders under it.
        std::fs::create_dir_all(home.join(".git")).unwrap();
        std::fs::create_dir_all(home.join("loose")).unwrap();
        let _home = TemporaryHome::at(&home);
        let checkout = base.join("billing-api");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        std::fs::create_dir_all(checkout.join("crates/ledger")).unwrap();
        let manifest = base.join("site");
        std::fs::create_dir_all(&manifest).unwrap();
        std::fs::write(manifest.join("package.json"), "{}").unwrap();
        let solution = base.join("desktop-tool");
        std::fs::create_dir_all(&solution).unwrap();
        std::fs::write(solution.join("Tool.sln"), "").unwrap();
        let loose = base.join("notes");
        std::fs::create_dir_all(&loose).unwrap();
        let scratch = base.join("work");
        std::fs::create_dir_all(scratch.join(".git")).unwrap();
        let account_home = base.join("other-home");
        std::fs::create_dir_all(account_home.join(".contextstream")).unwrap();
        std::fs::write(account_home.join(".contextstream/credentials.json"), "{}").unwrap();

        assert!(looks_like_a_project(&checkout));
        assert!(looks_like_a_project(&checkout.join("crates/ledger")));
        assert!(looks_like_a_project(&manifest));
        assert!(looks_like_a_project(&solution));
        assert!(!looks_like_a_project(&loose));
        assert!(!looks_like_a_project(&scratch));
        assert!(!looks_like_a_project(&account_home));
        assert!(broad_folder(&account_home));
        assert!(broad_folder(Path::new("/")));
        assert!(broad_folder(&std::env::temp_dir()));
        assert!(!broad_folder(&checkout));
        assert!(broad_folder(&home));
        assert!(broad_folder(&home.join("Downloads")));
        assert!(broad_folder(&home.join("Desktop")));
        assert!(broad_folder(&home.join("Documents")));
        assert!(!broad_folder(&home.join("Documents/thesis")));
        // The folder that holds the home folder (`/home`).
        assert!(broad_folder(&base.join("people")));
        assert!(!looks_like_a_project(&home.join("loose")));
    }
}

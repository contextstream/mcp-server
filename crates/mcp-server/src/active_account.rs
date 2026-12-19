//! The account's choice of where ContextStream is on, as this machine last
//! saw it.
//!
//! A person can choose `everywhere` or `projects` for their account in the
//! dashboard. A machine that has not chosen for itself follows that choice
//! (`mcp_session::active`, rule 5). The rules read local files only, so this
//! module is the one place that asks the API for it ([`refresh`]) and keeps
//! the answer in `~/.contextstream/active-account.json`
//! ([`mcp_session::active::ACCOUNT_FILE_NAME`], part of the contract other
//! programs read).
//!
//! It never writes `active.json`. That file holds the folders the person
//! turned on and off, and only the commands the person runs change it: no
//! program takes a lock on it, so a refresh that wrote back a copy it read a
//! moment before the person's `off` would turn that folder on again.
//!
//! Asking never gets in anyone's way: one request with a short deadline, and
//! an API that does not know the route (404), a key it refuses (401), a
//! timeout or any other failure changes nothing and says nothing. It is
//! asked by `where`, `on`, `doctor`, `configure --active` and setup, and
//! after a session start in a folder where ContextStream is on
//! ([`refresh_after_session_start`]: in the detached process the hook
//! already starts, at most once in six hours for the machine). No hook asks
//! in a folder where ContextStream is off, and the rules never ask.
//!
//! When what was read changes the setting in effect on this machine, the
//! global rules are written again as `configure --active` writes them, the
//! sync bridge is told to decide again, and the person is told once, at the
//! next session start ([`take_notice`]).
//!
//! Both files this module writes, the account file and its own record
//! (`active-account-state.json`: when a session start last asked, the line
//! the person is still to be told), are written whole: a new file renamed
//! into place, so no reader ever sees half of one. No lock is taken, and none
//! is needed: neither file holds anything the person wrote, so what two
//! processes that write at the same moment (two session starts) can lose
//! costs little. Of two answers of the API the older can land last, until
//! the next question; a lost `asked_at` costs one more request; a line two
//! session starts take at once is told twice; and a line written while
//! another process rewrites the record can go untold, while `where` still
//! says what is in effect. The line for a machine set up before setup asked
//! where ContextStream should be on ([`offer_line`]) is kept apart: the one
//! process that creates its file ([`OFFER_TOLD_FILE_NAME`]) tells it, so it
//! is told once.

use crate::active::write_json_file;
use mcp_session::active::{
    read_active_file, AccountSetting, ActiveContext, ActiveSetting, SettingSource,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

/// The route that answers with the caller's own account's choice.
const ROUTE: &str = "/api/v1/users/me/active";

/// How long the one request may take, connecting included.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);

/// A session start asks at most this often, for the whole machine.
const SESSION_START_INTERVAL: chrono::Duration = chrono::Duration::hours(6);

/// This module's own record beside the account file. Not part of the
/// contract: no other program reads it.
const STATE_FILE_NAME: &str = "active-account-state.json";

/// Made when this machine is told [`offer_line`], and by nothing else: the
/// process that creates it tells the line, so it is told once, whatever
/// rewrites [`STATE_FILE_NAME`] meanwhile and however many session starts
/// come at once. Not part of the contract.
const OFFER_TOLD_FILE_NAME: &str = "active-offer-told";

/// Keeps a test or a script from asking (`0`, `false`, `no`, `off`).
const REFRESH_ENV: &str = "CONTEXTSTREAM_ACTIVE_ACCOUNT_REFRESH";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    /// When a session start last asked the API (RFC 3339), answered or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked_at: Option<String>,
    /// The change the person has not been told of yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notice: Option<Change>,
    /// The account's choice was forgotten ([`forget`]) and that changed the
    /// setting in effect: the global rules are written again at the next
    /// refresh, which can wait for what the API says. Nothing is told.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rules_stale: bool,
    /// Following the setting changed a client's ContextStream entry
    /// (`contextstream-mcp relay`): the line that names the clients that
    /// need a new session, told with the notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    new_session: Option<String>,
}

/// A change of the setting in effect on this machine, made by what was read
/// from the account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// The setting now in effect.
    pub setting: ActiveSetting,
    /// Whose choice it is now: the account's, or the default when the
    /// account has none any more.
    pub source: SettingSource,
}

/// Where to ask, and as whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Api {
    pub url: String,
    pub api_key: Option<String>,
    pub jwt: Option<String>,
}

impl Api {
    /// The API and the credentials the commands of this program use: the
    /// environment, else what setup saved. `None` without credentials, and
    /// when asking is turned off ([`REFRESH_ENV`]).
    pub fn from_process() -> Option<Self> {
        // A unit test never asks an API with the credentials of the machine
        // it runs on; the tests of this module ask a stub ([`refresh_in`]).
        if cfg!(test) || asking_is_off() {
            return None;
        }
        let api_key = crate::setup::get_api_key().filter(|key| !key.trim().is_empty());
        let jwt = crate::setup::get_jwt().filter(|jwt| !jwt.trim().is_empty());
        if api_key.is_none() && jwt.is_none() {
            return None;
        }
        Some(Self {
            url: crate::setup::get_api_url(),
            api_key,
            jwt,
        })
    }
}

/// Whether asking is turned off for this process ([`REFRESH_ENV`]).
fn asking_is_off() -> bool {
    std::env::var(REFRESH_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

/// The account's choice in an answer of the route: `Some(Some(_))` a choice,
/// `Some(None)` the account has not chosen (`"active": null`), `None` an
/// answer that says neither (nothing is learned from it). The API wraps its
/// answers in `{"data": …}`; the bare object is read too.
fn choice_in(answer: &Value) -> Option<Option<ActiveSetting>> {
    let body = match answer.get("data") {
        Some(data) if data.is_object() => data,
        _ => answer,
    };
    match body.as_object()?.get("active")? {
        Value::Null => Some(None),
        Value::String(text) => match text.as_str() {
            "everywhere" => Some(Some(ActiveSetting::Everywhere)),
            "projects" => Some(Some(ActiveSetting::Projects)),
            // A value a later API knows and this program does not.
            _ => None,
        },
        _ => None,
    }
}

/// Ask the API once. `None` for anything but an answer that states the
/// choice: no route (404), a refused key (401), a timeout, a body that is
/// not what the route answers.
async fn ask(api: &Api) -> Option<Option<ActiveSetting>> {
    let url = format!("{}{ROUTE}", api.url.trim_end_matches('/'));
    let mut request = crate::hook_handlers::api_http_client()
        .get(&url)
        .timeout(REQUEST_TIMEOUT);
    request = match (&api.api_key, &api.jwt) {
        (Some(key), _) => request.header("X-API-Key", key),
        (None, Some(jwt)) => request.bearer_auth(jwt),
        (None, None) => return None,
    };
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    choice_in(&response.json::<Value>().await.ok()?)
}

/// The change from the setting in effect `before` to the one `after`, when
/// the account's choice made it. `None` when either is not known (this
/// machine's list cannot be read), when the setting is the same, and when
/// this machine's own choice is in effect now: a command the person ran
/// meanwhile changed it, not the account.
fn change_between(
    before: Option<(ActiveSetting, SettingSource)>,
    after: Option<(ActiveSetting, SettingSource)>,
) -> Option<Change> {
    let ((before, _), (setting, source)) = (before?, after?);
    (setting != before && source != SettingSource::Machine).then_some(Change { setting, source })
}

/// The account's choice, asked of `api` and kept nowhere: for the setup
/// wizard, which writes nothing before the person saves. `Some(None)`: the
/// account has not chosen; `None`: no answer.
pub async fn read_choice(api: &Api) -> Option<Option<ActiveSetting>> {
    if asking_is_off() {
        return None;
    }
    ask(api).await
}

/// Keep `choice`, the account's choice the setup wizard read a moment ago
/// ([`read_choice`]), in the account file when none is kept there: the read
/// setup made when the person saved did not answer. A setup answer that
/// takes the account's choice then follows the account from the start.
/// Returns whether the account file holds `choice` now.
pub fn keep_setup_read(context: &ActiveContext, choice: ActiveSetting) -> bool {
    if context.account_choice().is_none() {
        store(context, Some(choice), &now_text());
    }
    context
        .account_choice()
        .is_some_and(|account| account.active == choice)
}

/// Keep `choice` as the account's choice, read at `read_at`, in the account
/// file; `None` (the account has not chosen) removes the file. Nothing else
/// is written: this machine's `active.json` is read, never written. Returns
/// the change of the setting in effect this made.
fn store(context: &ActiveContext, choice: Option<ActiveSetting>, read_at: &str) -> Option<Change> {
    let path = context.account_file_path()?;
    let before = context.effective_setting().ok();
    match choice {
        Some(active) => {
            let account = AccountSetting {
                active,
                read_at: Some(read_at.to_string()),
            };
            write_json_file(&path, &account.file_content()).ok()?;
        }
        None => std::fs::remove_file(&path).ok()?,
    }
    change_between(before, context.effective_setting().ok())
}

fn now_text() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Ask `api` for the account's choice and keep it in `context`'s account
/// file. Returns the change when the setting in effect on this machine is
/// another one now. Silent, and nothing is changed, when the API does not
/// answer with a choice.
pub async fn refresh_in(context: &ActiveContext, api: &Api) -> Option<Change> {
    let choice = ask(api).await?;
    store(context, choice, &now_text())
}

/// The global rules written again as `configure --active` writes them (under
/// `projects` an editor with no dependable start line has no global block;
/// under `everywhere` it has one again), and the sync bridge told to decide
/// again which folders it keeps. Nothing is printed: a rules file that
/// cannot be written is left for `update-rules` to report.
async fn follow_the_setting() -> Option<String> {
    // A unit test never writes the rules of the machine it runs on.
    if cfg!(test) {
        return None;
    }
    let _ = crate::watch::request_active_recheck();
    let was_quiet = crate::setup::ui::is_quiet();
    crate::setup::ui::set_quiet(true);
    let _ = crate::setup::update_rules_scoped("global", None, None, None, true).await;
    crate::setup::ui::set_quiet(was_quiet);
    // Codex and Antigravity keep ContextStream off by folder only through
    // `contextstream-mcp relay`: their entries follow the setting too.
    crate::setup::mcp_config::relay::refresh_line()
}

/// Ask with this process's credentials and home folder, and do what a
/// change asks for: the person is told at the next session start, and the
/// rules and the sync bridge follow ([`follow_the_setting`]). For `where`,
/// `on`, `doctor`, `configure --active` and setup. Without credentials
/// nothing is asked and nothing is written.
pub async fn refresh() -> Option<Change> {
    let api = Api::from_process()?;
    let context = ActiveContext::from_process();
    let change = refresh_and_follow(&context, &api).await;
    // Under `projects`, the person's projects as well: what a session start
    // in a folder that is off matches the folder against
    // (`crate::known_projects`). Asked after the choice, which decides
    // whether it is wanted.
    crate::known_projects::refresh_in(&context, &api).await;
    change
}

async fn refresh_and_follow(context: &ActiveContext, api: &Api) -> Option<Change> {
    let change = refresh_in(context, api).await;
    let mut state = read_state(context);
    if change.is_none() && !state.rules_stale {
        return None;
    }
    if change.is_some() {
        state.notice = change;
    }
    state.rules_stale = false;
    write_state(context, &state);
    if let Some(line) = follow_the_setting().await {
        let mut state = read_state(context);
        state.new_session = Some(line);
        write_state(context, &state);
    }
    change
}

/// [`refresh`] for the detached process a session start leaves behind, in a
/// folder where ContextStream is on: at most once in
/// [`SESSION_START_INTERVAL`] for the whole machine, whatever the API
/// answered the last time.
pub async fn refresh_after_session_start() {
    let Some(api) = Api::from_process() else {
        return;
    };
    let context = ActiveContext::from_process();
    if claim_session_start_turn(&context, chrono::Utc::now()) {
        refresh_and_follow(&context, &api).await;
    }
}

/// Whether a session start asks now: none asked within the interval. The
/// time is written before the API is asked, so session starts that come
/// together do not all ask.
fn claim_session_start_turn(context: &ActiveContext, now: chrono::DateTime<chrono::Utc>) -> bool {
    let mut state = read_state(context);
    let asked = state
        .asked_at
        .as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&chrono::Utc));
    // A time in the future (a clock that was set back) does not hold the
    // next question off for longer than the interval.
    if asked.is_some_and(|asked| asked <= now && now - asked < SESSION_START_INTERVAL) {
        return false;
    }
    state.asked_at = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    write_state(context, &state)
}

/// Forget the account's choice: the credentials it was read with are gone or
/// are another account's now. The account file goes, and this module's
/// record with it, so the next session start asks at once and nothing is
/// told of the old account. When that changed the setting in effect (now or
/// at an earlier forgetting no refresh has followed yet), the record keeps
/// only that: the global rules follow at the next refresh. Nothing is
/// created where nothing was kept. Returns whether the setting in effect is
/// another one now.
pub fn forget(context: &ActiveContext) -> bool {
    // The account's projects go with its choice.
    crate::known_projects::forget(context);
    let Some(path) = context.account_file_path() else {
        return false;
    };
    let before = context.effective_setting().ok();
    let removed = std::fs::remove_file(&path).is_ok();
    let changed = removed
        && before
            .zip(context.effective_setting().ok())
            .is_some_and(|(before, after)| before.0 != after.0);
    if changed || read_state(context).rules_stale {
        write_state(
            context,
            &State {
                rules_stale: true,
                ..State::default()
            },
        );
    } else if let Some(state_path) = state_path(context) {
        let _ = std::fs::remove_file(state_path);
    }
    changed
}

/// [`forget`] for this process's home folder, when credentials are removed
/// or another key is saved. The sync bridge decides again when that changed
/// the setting in effect.
pub fn forget_for_process() {
    if forget(&ActiveContext::from_process()) {
        let _ = crate::watch::request_active_recheck();
    }
}

fn state_path(context: &ActiveContext) -> Option<PathBuf> {
    context
        .contextstream_dir()
        .map(|dir| dir.join(STATE_FILE_NAME))
}

fn read_state(context: &ActiveContext) -> State {
    // A regular file only: a hook reads this, and must never wait on a pipe.
    state_path(context)
        .filter(|path| path.is_file())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_state(context: &ActiveContext, state: &State) -> bool {
    state_path(context).is_some_and(|path| write_json_file(&path, state).is_ok())
}

/// The one line for the person about `change`.
pub fn notice_line(change: Change) -> String {
    let (what, other) = match change.setting {
        ActiveSetting::Everywhere => ("on in every folder", ActiveSetting::Projects),
        ActiveSetting::Projects => (
            "on only in your projects (folders linked to a project, and folders you turn on with `contextstream-mcp on`)",
            ActiveSetting::Everywhere,
        ),
    };
    match change.source {
        SettingSource::Default => format!(
            "ContextStream: your account no longer has a choice of where ContextStream is on, so this machine is back to the default, {what}. To choose for this machine: contextstream-mcp configure --active {}",
            other.as_str()
        ),
        _ => format!(
            "ContextStream: this machine now follows your account's choice, {what}. To choose differently for this machine: contextstream-mcp configure --active {}",
            other.as_str()
        ),
    }
}

/// The one line for a machine set up before setup asked where ContextStream
/// should be on, that has no setting of its own and no choice of its
/// account: it stays on everywhere, and one command switches.
pub fn offer_line() -> String {
    "ContextStream: you can now have ContextStream on only in your projects (folders linked to a project, and folders you turn on with `contextstream-mcp on`); this machine keeps it on everywhere, as before. To switch: contextstream-mcp configure --active projects".to_string()
}

/// Whether [`offer_line`] is for this machine: setup finished here before
/// it asked where ContextStream should be on
/// ([`mcp_client::activation::SetupRecord::set_up_before_the_question`]),
/// this machine has not chosen (its list is read and holds no setting),
/// and no choice of its account is known here. Local files only, read
/// without a lock: a hook asks.
fn offer_applies(context: &ActiveContext) -> bool {
    let Some(home) = context.home.as_deref() else {
        return false;
    };
    let installation = mcp_client::activation::installation_path_in(home);
    let set_up_before = mcp_client::activation::setup_record_at(&installation)
        .is_ok_and(|record| record.set_up_before_the_question());
    if !set_up_before || context.account_choice().is_some() {
        return false;
    }
    context
        .active_file_path()
        .is_some_and(|path| read_active_file(&path).is_ok_and(|list| list.active.is_none()))
}

/// Take the telling of [`offer_line`]: true for the one process that
/// creates [`OFFER_TOLD_FILE_NAME`], readable by the person alone. One made
/// readable by others before is made the person's alone.
fn claim_offer(context: &ActiveContext) -> bool {
    use std::io::Write;
    let Some(path) = context
        .contextstream_dir()
        .map(|dir| dir.join(OFFER_TOLD_FILE_NAME))
    else {
        return false;
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            let _ = writeln!(file, "{}", now_text());
            true
        }
        Err(_) => {
            crate::active::keep_private(&path);
            false
        }
    }
}

/// The line the person is still to be told, taken: it is told once. Local
/// files only. `None` when there is none, and when the setting in effect is
/// no longer the one the line is about (the person chose for this machine
/// meanwhile, or the account's choice changed back). A machine set up
/// before setup asked where ContextStream should be on is told once that
/// it can be on only in its projects ([`offer_line`]).
pub fn take_notice(context: &ActiveContext) -> Option<String> {
    let mut state = read_state(context);
    let change = state.notice.take();
    let new_session = state.new_session.take();
    let offer = (offer_applies(context) && claim_offer(context)).then(offer_line);
    if change.is_some() || new_session.is_some() {
        write_state(context, &state);
    }
    if change.is_none() && new_session.is_none() && offer.is_none() {
        return None;
    }
    let line = change.and_then(|change| {
        let now = context.effective_setting().ok()?;
        (now == (change.setting, change.source)).then(|| notice_line(change))
    });
    let lines: Vec<String> = [line, new_session, offer].into_iter().flatten().collect();
    (!lines.is_empty()).then(|| lines.join(" "))
}

/// What `where` and `doctor` say about the setting: what it is, whose choice
/// it is, and the account's choice with the time it was read. Nothing about
/// the setting when it is not known.
pub fn setting_words(
    setting: Option<ActiveSetting>,
    source: Option<SettingSource>,
    account: Option<&AccountSetting>,
) -> String {
    let words = |setting: ActiveSetting| match setting {
        ActiveSetting::Everywhere => "on everywhere",
        ActiveSetting::Projects => "on only in your projects",
    };
    let read = |account: &AccountSetting| match &account.read_at {
        Some(at) => format!("last read {at}"),
        None => "read time unknown".to_string(),
    };
    let (Some(setting), Some(source)) = (setting, source) else {
        return "Setting: not known, because this machine's active.json cannot be read."
            .to_string();
    };
    match (source, account) {
        (SettingSource::Machine, Some(account)) => format!(
            "Setting: {}, chosen on this machine. (Your account's choice, {}: {}.) To follow your account's choice instead: contextstream-mcp configure --active account",
            words(setting),
            read(account),
            words(account.active)
        ),
        (SettingSource::Machine, None) => format!(
            "Setting: {}, chosen on this machine. To follow your account's choice instead: contextstream-mcp configure --active account",
            words(setting)
        ),
        (SettingSource::Account, account) => format!(
            "Setting: {}, your account's choice ({}); this machine has not chosen. Choose for this machine: contextstream-mcp configure --active everywhere|projects",
            words(setting),
            account.map_or_else(|| "read time unknown".to_string(), read)
        ),
        (SettingSource::Default, _) => format!(
            "Setting: {}, the default: this machine has not chosen, and no choice of your account is known here.",
            words(setting)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_session::active::ACCOUNT_FILE_NAME;
    use serde_json::json;

    struct Machine {
        _temp: tempfile::TempDir,
        context: ActiveContext,
    }

    impl Machine {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = std::fs::canonicalize(temp.path()).unwrap().join("home");
            std::fs::create_dir_all(home.join(".contextstream")).unwrap();
            Self {
                _temp: temp,
                context: ActiveContext {
                    env_value: None,
                    home: Some(home),
                },
            }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.context.contextstream_dir().unwrap().join(name)
        }

        fn write_list(&self, text: &str) {
            std::fs::write(self.path("active.json"), text).unwrap();
        }

        fn write_account(&self, active: &str) {
            std::fs::write(
                self.path(ACCOUNT_FILE_NAME),
                json!({"version": 1, "active": active, "read_at": AT}).to_string(),
            )
            .unwrap();
        }

        fn account(&self) -> Value {
            std::fs::read_to_string(self.path(ACCOUNT_FILE_NAME))
                .map(|text| serde_json::from_str(&text).unwrap())
                .unwrap_or(Value::Null)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> =
                std::fs::read_dir(self.context.contextstream_dir().unwrap())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
                    .collect();
            names.sort();
            names
        }

        /// What every file of `.contextstream` holds, byte for byte.
        fn snapshot(&self) -> Vec<(String, Vec<u8>)> {
            self.names()
                .into_iter()
                .map(|name| {
                    let bytes = std::fs::read(self.path(&name)).unwrap_or_default();
                    (name, bytes)
                })
                .collect()
        }
    }

    const AT: &str = "2026-12-17T10:00:00Z";
    const LATER: &str = "2026-12-17T16:00:00Z";

    #[test]
    fn the_answer_is_read_wrapped_or_bare_and_anything_else_teaches_nothing() {
        use ActiveSetting::{Everywhere, Projects};
        assert_eq!(
            choice_in(
                &json!({"success": true, "data": {"active": "projects", "effective": "projects", "updated_at": AT}})
            ),
            Some(Some(Projects))
        );
        assert_eq!(
            choice_in(&json!({"active": "everywhere", "effective": "everywhere"})),
            Some(Some(Everywhere))
        );
        assert_eq!(
            choice_in(
                &json!({"data": {"active": null, "effective": "everywhere", "updated_at": null}})
            ),
            Some(None)
        );
        for nothing in [
            json!({"data": {"effective": "projects"}}),
            json!({"data": {"active": "sometimes"}}),
            json!({"data": {"active": 1}}),
            json!({"error": "not found"}),
            json!([]),
            json!("projects"),
        ] {
            assert_eq!(choice_in(&nothing), None, "{nothing}");
        }
    }

    #[test]
    fn storing_writes_the_account_file_and_never_the_list() {
        let machine = Machine::new();
        let list = r#"{"version":1,"offers":{"declined":["/a"]},"folders":[{"path":"/work/x","state":"off","note":"client"}],"zeta":7}"#;
        machine.write_list(list);
        assert_eq!(
            store(&machine.context, Some(ActiveSetting::Projects), AT),
            Some(Change {
                setting: ActiveSetting::Projects,
                source: SettingSource::Account
            })
        );
        assert_eq!(
            machine.account(),
            json!({"version": 1, "active": "projects", "read_at": AT})
        );
        // The list is exactly as the person left it.
        assert_eq!(
            std::fs::read_to_string(machine.path("active.json")).unwrap(),
            list
        );
        // No temporary file is left beside them, and nothing else is made.
        assert_eq!(machine.names(), ["active-account.json", "active.json"]);

        // The same choice read again: a new read time, and no change.
        assert_eq!(
            store(&machine.context, Some(ActiveSetting::Projects), LATER),
            None
        );
        assert_eq!(machine.account()["read_at"], LATER);

        // `"active": null` takes the file away: the default is back.
        assert_eq!(
            store(&machine.context, None, LATER),
            Some(Change {
                setting: ActiveSetting::Everywhere,
                source: SettingSource::Default
            })
        );
        assert!(!machine.path(ACCOUNT_FILE_NAME).exists());
        assert_eq!(
            std::fs::read_to_string(machine.path("active.json")).unwrap(),
            list
        );
        // And again: nothing to take away, nothing made.
        assert_eq!(store(&machine.context, None, LATER), None);
        assert_eq!(machine.names(), ["active.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn the_account_file_is_the_persons_alone() {
        use std::os::unix::fs::PermissionsExt;
        let machine = Machine::new();
        store(&machine.context, Some(ActiveSetting::Everywhere), AT);
        let mode = std::fs::metadata(machine.path(ACCOUNT_FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(claim_session_start_turn(
            &machine.context,
            chrono::Utc::now()
        ));
        let mode = std::fs::metadata(machine.path(STATE_FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn an_unreadable_list_is_left_alone_and_no_change_is_reported() {
        let machine = Machine::new();
        machine.write_list("{ nope");
        // The account's choice is kept; what it means here is not known
        // until the person fixes the list.
        assert_eq!(
            store(&machine.context, Some(ActiveSetting::Projects), AT),
            None
        );
        assert_eq!(machine.account()["active"], "projects");
        assert_eq!(
            std::fs::read_to_string(machine.path("active.json")).unwrap(),
            "{ nope"
        );
    }

    #[test]
    fn the_machines_own_choice_is_not_changed_by_the_accounts() {
        let machine = Machine::new();
        let list = r#"{"version":1,"active":"everywhere","folders":[]}"#;
        machine.write_list(list);
        assert_eq!(
            store(&machine.context, Some(ActiveSetting::Projects), AT),
            None
        );
        assert_eq!(
            std::fs::read_to_string(machine.path("active.json")).unwrap(),
            list
        );
        assert_eq!(machine.account()["active"], "projects");
        assert_eq!(
            machine.context.effective_setting(),
            Ok((ActiveSetting::Everywhere, SettingSource::Machine))
        );
    }

    #[test]
    fn a_change_the_person_made_meanwhile_is_not_the_accounts() {
        use ActiveSetting::{Everywhere, Projects};
        assert_eq!(
            change_between(
                Some((Everywhere, SettingSource::Default)),
                Some((Projects, SettingSource::Machine))
            ),
            None
        );
        assert_eq!(
            change_between(None, Some((Projects, SettingSource::Account))),
            None
        );
        assert_eq!(
            change_between(
                Some((Everywhere, SettingSource::Default)),
                Some((Everywhere, SettingSource::Account))
            ),
            None
        );
        assert_eq!(
            change_between(
                Some((Projects, SettingSource::Account)),
                Some((Everywhere, SettingSource::Default))
            ),
            Some(Change {
                setting: Everywhere,
                source: SettingSource::Default
            })
        );
    }

    #[test]
    fn a_session_start_asks_at_most_once_in_six_hours() {
        let machine = Machine::new();
        let start = chrono::DateTime::parse_from_rfc3339(AT)
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(claim_session_start_turn(&machine.context, start));
        assert!(!claim_session_start_turn(&machine.context, start));
        assert!(!claim_session_start_turn(
            &machine.context,
            start + chrono::Duration::minutes(359)
        ));
        assert!(claim_session_start_turn(
            &machine.context,
            start + chrono::Duration::hours(6)
        ));
        // A clock set back does not hold the question off.
        assert!(claim_session_start_turn(
            &machine.context,
            start - chrono::Duration::days(2)
        ));
        // Only this module's own record was written.
        assert_eq!(machine.names(), [STATE_FILE_NAME]);
    }

    #[test]
    fn the_person_is_told_once_and_only_while_it_is_still_so() {
        let machine = Machine::new();
        let change = Change {
            setting: ActiveSetting::Projects,
            source: SettingSource::Account,
        };
        let pending = State {
            asked_at: Some(AT.to_string()),
            notice: Some(change),
            rules_stale: false,
            new_session: None,
        };

        machine.write_account("projects");
        write_state(&machine.context, &pending);
        let line = take_notice(&machine.context).expect("a line");
        assert!(
            line.contains("this machine now follows your account's choice"),
            "{line}"
        );
        assert!(line.contains("only in your projects"), "{line}");
        assert!(
            line.ends_with("contextstream-mcp configure --active everywhere"),
            "{line}"
        );
        assert!(!line.contains('\n'));
        // Told once; when a session start last asked is kept.
        assert_eq!(take_notice(&machine.context), None);
        assert_eq!(read_state(&machine.context).asked_at.as_deref(), Some(AT));

        // The person chose for this machine meanwhile: nothing to tell.
        machine.write_list(r#"{"active":"projects"}"#);
        write_state(&machine.context, &pending);
        assert_eq!(take_notice(&machine.context), None);
        assert_eq!(read_state(&machine.context).notice, None);

        // Nothing pending: nothing is read but the record, nothing written.
        let before = machine.snapshot();
        assert_eq!(take_notice(&machine.context), None);
        assert_eq!(machine.snapshot(), before);
    }

    #[test]
    fn a_client_that_needs_a_new_session_is_named_with_the_notice() {
        let machine = Machine::new();
        machine.write_account("projects");
        let new_session = "Start a new Codex session: ContextStream there now stays off.";
        write_state(
            &machine.context,
            &State {
                notice: Some(Change {
                    setting: ActiveSetting::Projects,
                    source: SettingSource::Account,
                }),
                new_session: Some(new_session.to_string()),
                ..State::default()
            },
        );
        let line = take_notice(&machine.context).expect("a line");
        assert!(
            line.contains("this machine now follows your account's choice"),
            "{line}"
        );
        assert!(line.ends_with(new_session), "{line}");
        assert!(!line.contains('\n'));
        assert_eq!(take_notice(&machine.context), None);

        // By itself it is told too, once.
        write_state(
            &machine.context,
            &State {
                new_session: Some(new_session.to_string()),
                ..State::default()
            },
        );
        assert_eq!(take_notice(&machine.context).as_deref(), Some(new_session));
        assert_eq!(take_notice(&machine.context), None);
    }

    /// `installation.json` as a setup of an earlier version leaves it:
    /// finished, and the question never put.
    fn set_up_before_the_question(machine: &Machine) {
        std::fs::write(
            machine.path("installation.json"),
            json!({
                "schema_version": 1,
                "installation_id": "55555555-5555-4555-8555-555555555555",
                "created_at": AT,
                "configured_clients": ["claude"],
                "last_install_completed_at": AT,
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn a_machine_set_up_before_the_question_is_told_once_that_it_can_switch() {
        let machine = Machine::new();
        set_up_before_the_question(&machine);
        let line = take_notice(&machine.context).expect("the offer");
        assert_eq!(line, offer_line());
        assert!(line.contains("on only in your projects"), "{line}");
        assert!(
            line.ends_with("To switch: contextstream-mcp configure --active projects"),
            "{line}"
        );
        assert!(!line.contains('\n'));
        // Told once: still once after a session start's refresh rewrote this
        // module's record from a copy it read before, and after the account's
        // choice is forgotten.
        assert_eq!(take_notice(&machine.context), None);
        write_state(
            &machine.context,
            &State {
                asked_at: Some(AT.to_string()),
                ..State::default()
            },
        );
        assert_eq!(take_notice(&machine.context), None);
        forget(&machine.context);
        assert_eq!(take_notice(&machine.context), None);

        // Not told: the machine chose, the account chose, a setup asked, a
        // list that cannot be read, or no setup finished here.
        let chose = Machine::new();
        set_up_before_the_question(&chose);
        chose.write_list(r#"{"active":"everywhere"}"#);
        assert_eq!(take_notice(&chose.context), None);
        let follows = Machine::new();
        set_up_before_the_question(&follows);
        follows.write_account("everywhere");
        assert_eq!(take_notice(&follows.context), None);
        let asked = Machine::new();
        std::fs::write(
            asked.path("installation.json"),
            json!({
                "schema_version": 1,
                "installation_id": "55555555-5555-4555-8555-555555555555",
                "created_at": AT,
                "configured_clients": ["claude"],
                "last_install_completed_at": AT,
                "active_question_at": AT,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(take_notice(&asked.context), None);
        let unreadable = Machine::new();
        set_up_before_the_question(&unreadable);
        unreadable.write_list("{ not json");
        assert_eq!(take_notice(&unreadable.context), None);
        let new = Machine::new();
        let before = new.snapshot();
        assert_eq!(take_notice(&new.context), None);
        assert_eq!(new.snapshot(), before);
    }

    #[test]
    fn forgetting_takes_the_choice_and_the_pending_line_away() {
        let machine = Machine::new();
        let list = r#"{"version":1,"folders":[],"zeta":7}"#;
        machine.write_list(list);
        machine.write_account("projects");
        write_state(
            &machine.context,
            &State {
                asked_at: Some(AT.to_string()),
                notice: Some(Change {
                    setting: ActiveSetting::Projects,
                    source: SettingSource::Account,
                }),
                rules_stale: false,
                new_session: None,
            },
        );
        assert!(forget(&machine.context));
        assert!(!machine.path(ACCOUNT_FILE_NAME).exists());
        assert_eq!(
            std::fs::read_to_string(machine.path("active.json")).unwrap(),
            list
        );
        // The next session start asks at once, nothing is told of the old
        // account, and the rules follow at the next refresh.
        assert_eq!(
            read_state(&machine.context),
            State {
                rules_stale: true,
                ..State::default()
            }
        );
        assert_eq!(take_notice(&machine.context), None);

        // Forgotten again (another key saved) before any refresh: the rules
        // still have to follow.
        assert!(!forget(&machine.context));
        assert!(read_state(&machine.context).rules_stale);

        // A choice that did not decide here (this machine chose) is
        // forgotten without a change.
        let machine = Machine::new();
        machine.write_list(r#"{"active":"everywhere"}"#);
        machine.write_account("projects");
        assert!(!forget(&machine.context));
        assert!(!machine.path(ACCOUNT_FILE_NAME).exists());
        assert_eq!(machine.names(), ["active.json"]);

        // Nothing kept, nothing made.
        let machine = Machine::new();
        assert!(!forget(&machine.context));
        assert!(machine.names().is_empty());
    }

    /// A local API that answers every request with `status` and `body`
    /// after `delay`, and keeps what it was asked.
    struct Stub {
        url: String,
        asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Stub {
        async fn new(status: u16, body: &str, delay: Duration) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (seen, body) = (asked.clone(), body.to_string());
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let (seen, body) = (seen.clone(), body.clone());
                    tokio::spawn(async move {
                        let mut request = Vec::new();
                        let mut chunk = [0u8; 2048];
                        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(read) => request.extend_from_slice(&chunk[..read]),
                            }
                        }
                        seen.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&request).to_string());
                        tokio::time::sleep(delay).await;
                        let answer = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(answer.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            Self { url, asked }
        }

        fn api(&self) -> Api {
            Api {
                url: self.url.clone(),
                api_key: Some("test-key".to_string()),
                jwt: None,
            }
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    const NO_DELAY: Duration = Duration::ZERO;

    #[tokio::test]
    async fn a_refresh_keeps_the_accounts_choice_and_reports_a_change_of_the_setting() {
        let machine = Machine::new();
        let list = r#"{"version":1,"folders":[],"zeta":7}"#;
        machine.write_list(list);
        let stub = Stub::new(
            200,
            r#"{"success":true,"data":{"active":"projects","effective":"projects","updated_at":"2026-12-01T00:00:00Z"}}"#,
            NO_DELAY,
        )
        .await;
        assert_eq!(
            refresh_in(&machine.context, &stub.api()).await,
            Some(Change {
                setting: ActiveSetting::Projects,
                source: SettingSource::Account
            })
        );
        let account = machine.account();
        assert_eq!(account["version"], 1);
        assert_eq!(account["active"], "projects");
        assert!(chrono::DateTime::parse_from_rfc3339(account["read_at"].as_str().unwrap()).is_ok());
        assert_eq!(
            std::fs::read_to_string(machine.path("active.json")).unwrap(),
            list
        );
        // One request, for the caller's own account, with the key.
        let asked = stub.asked();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(
            asked[0].starts_with("GET /api/v1/users/me/active HTTP/1.1"),
            "{asked:?}"
        );
        assert!(
            asked[0]
                .to_ascii_lowercase()
                .contains("x-api-key: test-key"),
            "{asked:?}"
        );

        // The same answer again: no change to report.
        assert_eq!(refresh_in(&machine.context, &stub.api()).await, None);

        // The account has no choice any more: the file goes, the default is
        // back.
        let unset = Stub::new(
            200,
            r#"{"data":{"active":null,"effective":"everywhere","updated_at":null}}"#,
            NO_DELAY,
        )
        .await;
        assert_eq!(
            refresh_in(&machine.context, &unset.api()).await,
            Some(Change {
                setting: ActiveSetting::Everywhere,
                source: SettingSource::Default
            })
        );
        assert!(!machine.path(ACCOUNT_FILE_NAME).exists());
        assert_eq!(
            std::fs::read_to_string(machine.path("active.json")).unwrap(),
            list
        );
    }

    #[tokio::test]
    async fn a_refresh_after_forgetting_writes_the_rules_again_once() {
        let machine = Machine::new();
        machine.write_list(r#"{"version":1,"folders":[]}"#);
        machine.write_account("projects");
        assert!(forget(&machine.context));
        assert!(read_state(&machine.context).rules_stale);
        // The new account has no choice: no change, nothing to tell, and
        // the rules follow the default the forgetting brought back.
        let unset = Stub::new(200, r#"{"data":{"active":null}}"#, NO_DELAY).await;
        assert_eq!(
            refresh_and_follow(&machine.context, &unset.api()).await,
            None
        );
        assert_eq!(read_state(&machine.context), State::default());
        assert_eq!(take_notice(&machine.context), None);
    }

    #[tokio::test]
    async fn an_api_that_does_not_answer_with_a_choice_changes_nothing() {
        for (status, body, delay) in [
            // The route is not deployed.
            (
                404,
                r#"{"success":false,"error":{"message":"Not found"}}"#,
                NO_DELAY,
            ),
            (
                401,
                r#"{"success":false,"error":{"message":"Unauthorized"}}"#,
                NO_DELAY,
            ),
            (500, "oops", NO_DELAY),
            (200, "<html>a proxy's page</html>", NO_DELAY),
            (200, r#"{"data":{"active":"sometimes"}}"#, NO_DELAY),
            (200, r#"{"data":{"effective":"everywhere"}}"#, NO_DELAY),
            // Slower than the deadline.
            (
                200,
                r#"{"data":{"active":"everywhere"}}"#,
                REQUEST_TIMEOUT + Duration::from_secs(2),
            ),
        ] {
            let machine = Machine::new();
            machine.write_list(r#"{"version":1,"folders":[]}"#);
            machine.write_account("projects");
            let before = machine.snapshot();
            let stub = Stub::new(status, body, delay).await;
            let started = std::time::Instant::now();
            assert_eq!(
                refresh_and_follow(&machine.context, &stub.api()).await,
                None,
                "{status} {body}"
            );
            assert!(
                started.elapsed() < REQUEST_TIMEOUT + Duration::from_secs(1),
                "{status} {body}: {:?}",
                started.elapsed()
            );
            assert_eq!(machine.snapshot(), before, "{status} {body}");
        }
        // Nothing listens: the same.
        let machine = Machine::new();
        machine.write_account("projects");
        let before = machine.snapshot();
        let nowhere = Api {
            url: "http://127.0.0.1:9".to_string(),
            api_key: Some("test-key".to_string()),
            jwt: None,
        };
        assert_eq!(refresh_and_follow(&machine.context, &nowhere).await, None);
        assert_eq!(machine.snapshot(), before);
    }

    /// The file that says the person was told they can be on only in their
    /// projects is theirs alone; one made readable by others before is made
    /// so when it is next claimed.
    #[cfg(unix)]
    #[test]
    fn the_offer_told_file_is_the_persons_alone() {
        use std::os::unix::fs::PermissionsExt;
        let machine = Machine::new();
        let path = machine.path(OFFER_TOLD_FILE_NAME);
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert!(claim_offer(&machine.context));
        assert_eq!(mode(&path), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(!claim_offer(&machine.context));
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn the_setting_is_said_with_whose_choice_it_is() {
        use ActiveSetting::{Everywhere, Projects};
        let account = AccountSetting {
            active: Projects,
            read_at: Some(AT.to_string()),
        };
        assert_eq!(
            setting_words(Some(Everywhere), Some(SettingSource::Default), None),
            "Setting: on everywhere, the default: this machine has not chosen, and no choice of your account is known here."
        );
        assert_eq!(
            setting_words(Some(Projects), Some(SettingSource::Account), Some(&account)),
            format!(
                "Setting: on only in your projects, your account's choice (last read {AT}); this machine has not chosen. Choose for this machine: contextstream-mcp configure --active everywhere|projects"
            )
        );
        assert_eq!(
            setting_words(Some(Everywhere), Some(SettingSource::Machine), Some(&account)),
            format!("Setting: on everywhere, chosen on this machine. (Your account's choice, last read {AT}: on only in your projects.) To follow your account's choice instead: contextstream-mcp configure --active account")
        );
        assert_eq!(
            setting_words(Some(Projects), Some(SettingSource::Machine), None),
            "Setting: on only in your projects, chosen on this machine. To follow your account's choice instead: contextstream-mcp configure --active account"
        );
        // Not known: no setting is stated, whatever the account's file says.
        let unknown = setting_words(None, None, Some(&account));
        assert_eq!(
            unknown,
            "Setting: not known, because this machine's active.json cannot be read."
        );
    }
}

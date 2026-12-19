//! The person's projects as this machine last saw them.
//!
//! Under the setting `projects` a folder linked to no project is off, and a
//! hook in a folder where ContextStream is off asks the API nothing. So the
//! first session start in a checkout that is plainly one of the person's
//! projects (`crate::first_session`) matches it against this list, kept in
//! `~/.contextstream/known-projects.json`: for each project only what the
//! ranking reads ([`KnownProject`]), never a folder's path, the folder's
//! remote or anything of the folder being matched. Readable by the person
//! alone, written whole, and tied to the account by a digest of the
//! credential it was read with: a list of another account's projects is not
//! used.
//!
//! It is asked for only where a request is made already: by `where`, `on`,
//! `doctor`, `configure --active` and setup, beside the account's choice
//! (`crate::active_account::refresh`), and in the detached process a session
//! start in a folder where ContextStream is on leaves behind, at most once in
//! six hours for the machine ([`refresh_after_session_start`]). Only under
//! the setting `projects`: elsewhere no folder is off for want of a link.
//! A change that makes the setting `projects` asks for it at once, whatever
//! made it (setup's save, `configure --active`, the account's choice):
//! [`refresh_if_turned_to_projects`]. One bounded listing; a failure changes
//! nothing and says nothing. Signing out or saving another key forgets it
//! ([`forget`]).
//!
//! No other program reads this file: it is not part of the contract in
//! `testing/on-off-by-folder/README.md`.

use crate::active::write_json_file;
use crate::active_account::Api;
use mcp_session::active::{ActiveContext, ActiveSetting};
use mcp_session::project_link::{load_candidates, KnownProject};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

/// The list's file in `~/.contextstream`.
pub const FILE_NAME: &str = "known-projects.json";

/// How long the listing may take, every workspace included.
const LIST_TIMEOUT: Duration = Duration::from_secs(3);

/// A session start asks at most this often, for the whole machine.
const SESSION_START_INTERVAL: chrono::Duration = chrono::Duration::hours(6);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct KnownFile {
    #[serde(default)]
    version: u32,
    /// The account the list is of: a digest of the credential it was read
    /// with (`local:` and 16 hex digits), never the credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    /// When the list was read (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_at: Option<String>,
    /// When a session start last asked for it, answered or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked_at: Option<String>,
    #[serde(default)]
    projects: Vec<KnownProject>,
}

fn path(context: &ActiveContext) -> Option<PathBuf> {
    context.contextstream_dir().map(|dir| dir.join(FILE_NAME))
}

fn read(context: &ActiveContext) -> KnownFile {
    // A regular file only: a hook reads this, and must never wait on a pipe.
    path(context)
        .filter(|path| path.is_file())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write(context: &ActiveContext, file: &KnownFile) -> bool {
    path(context).is_some_and(|path| write_json_file(&path, file).is_ok())
}

fn now_text() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The account a credential belongs to, as the list names it.
fn account_of_credential(credential: &str) -> String {
    mcp_client::command_hints::local_identity(credential.trim())
}

fn account_of(api: &Api) -> Option<String> {
    api.api_key
        .as_deref()
        .or(api.jwt.as_deref())
        .filter(|credential| !credential.trim().is_empty())
        .map(account_of_credential)
}

/// The account of the credentials this process's commands use (the
/// environment, else what setup saved), as the list names it. Local files
/// only. `None` in a unit test, which never reads the machine's credentials.
pub fn account_of_process() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    crate::setup::get_api_key()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| crate::setup::get_jwt().filter(|jwt| !jwt.trim().is_empty()))
        .map(|credential| account_of_credential(&credential))
}

/// The projects kept for `account`. `None` when no list is kept for it: none
/// was read yet, it was read with another account's credentials, or the
/// file cannot be read. Local files only.
pub fn load(context: &ActiveContext, account: &str) -> Option<Vec<KnownProject>> {
    let file = read(context);
    (file.version >= 1 && file.read_at.is_some() && file.account.as_deref() == Some(account))
        .then_some(file.projects)
}

/// Whether the setting in effect here is `projects`: the list is kept only
/// then.
fn wanted(context: &ActiveContext) -> bool {
    matches!(
        context.effective_setting(),
        Ok((ActiveSetting::Projects, _))
    )
}

/// Ask `api` for every project the account can open, and keep what the
/// ranking reads of each. Only under the setting `projects`. Returns whether
/// the list was written; silent either way.
pub async fn refresh_in(context: &ActiveContext, api: &Api) -> bool {
    if !wanted(context) {
        return false;
    }
    let Some(account) = account_of(api) else {
        return false;
    };
    let client = mcp_client::ContextStreamClient::new(mcp_types::Config {
        api_url: api.url.clone(),
        api_key: api.api_key.clone(),
        jwt: api.jwt.clone(),
        ..Default::default()
    });
    let Ok(Ok(candidates)) = tokio::time::timeout(LIST_TIMEOUT, load_candidates(&client)).await
    else {
        return false;
    };
    let file = KnownFile {
        version: 1,
        account: Some(account),
        read_at: Some(now_text()),
        asked_at: read(context).asked_at,
        projects: candidates.iter().map(KnownProject::of).collect(),
    };
    write(context, &file)
}

/// [`refresh_in`] with this process's credentials and home folder: for
/// `where`, `on`, `doctor`, `configure --active` and setup, which ask for the
/// account's choice already. Without credentials nothing is asked.
pub async fn refresh() -> bool {
    let Some(api) = Api::from_process() else {
        return false;
    };
    refresh_in(&ActiveContext::from_process(), &api).await
}

/// The setting in effect on this machine now (this process's home folder):
/// what a change is measured against ([`refresh_if_turned_to_projects`]).
/// `None` when the list cannot be read.
pub fn setting_in_effect() -> Option<ActiveSetting> {
    ActiveContext::from_process()
        .effective_setting()
        .ok()
        .map(|(setting, _)| setting)
}

/// After a change of where ContextStream is on: when it made the setting in
/// effect `projects`, and `before` (the setting in effect before the
/// change) was not, ask for the list now, once. Under `projects` a hook in
/// a folder that is off asks the API nothing, so without the list the first
/// session start in a checkout of one of the person's projects could not
/// link it. Returns whether the list was written; silent either way.
pub async fn refresh_if_turned_to_projects_in(
    context: &ActiveContext,
    api: &Api,
    before: Option<ActiveSetting>,
) -> bool {
    before != Some(ActiveSetting::Projects) && refresh_in(context, api).await
}

/// [`refresh_if_turned_to_projects_in`] with this process's credentials and
/// home folder: for setup's save and `configure --active account`. Without
/// credentials nothing is asked.
pub async fn refresh_if_turned_to_projects(before: Option<ActiveSetting>) -> bool {
    let Some(api) = Api::from_process() else {
        return false;
    };
    refresh_if_turned_to_projects_in(&ActiveContext::from_process(), &api, before).await
}

/// [`refresh`] for the detached process a session start leaves behind, in a
/// folder where ContextStream is on: at most once in
/// [`SESSION_START_INTERVAL`] for the whole machine, whatever the API
/// answered the last time. `before` is the setting in effect before this
/// process read the account's choice: when that choice made the setting
/// `projects`, the list is asked for now, whatever the interval.
pub async fn refresh_after_session_start(before: Option<ActiveSetting>) {
    let Some(api) = Api::from_process() else {
        return;
    };
    let context = ActiveContext::from_process();
    refresh_after_session_start_in(&context, &api, before, chrono::Utc::now()).await;
}

async fn refresh_after_session_start_in(
    context: &ActiveContext,
    api: &Api,
    before: Option<ActiveSetting>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if !wanted(context) {
        return false;
    }
    let turn = if before == Some(ActiveSetting::Projects) {
        claim_session_start_turn(context, now)
    } else {
        // Turned to `projects` just now: asked at once, and the turn is
        // taken, so the next session starts wait for the interval.
        take_session_start_turn(context, read(context), now)
    };
    turn && refresh_in(context, api).await
}

/// Whether a session start asks now: none asked within the interval. The
/// time is written before the API is asked, so session starts that come
/// together do not all ask.
fn claim_session_start_turn(context: &ActiveContext, now: chrono::DateTime<chrono::Utc>) -> bool {
    let file = read(context);
    let asked = file
        .asked_at
        .as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&chrono::Utc));
    // A time in the future (a clock that was set back) does not hold the
    // next question off for longer than the interval.
    if asked.is_some_and(|asked| asked <= now && now - asked < SESSION_START_INTERVAL) {
        return false;
    }
    take_session_start_turn(context, file, now)
}

/// Write that a session start asked at `now`. Returns whether it was
/// written.
fn take_session_start_turn(
    context: &ActiveContext,
    mut file: KnownFile,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    file.version = file.version.max(1);
    file.asked_at = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    write(context, &file)
}

/// Forget the list: the credentials it was read with are gone, or are
/// another account's now.
pub fn forget(context: &ActiveContext) {
    if let Some(path) = path(context) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    const WORKSPACE: &str = "22222222-2222-4222-8222-222222222222";
    const PROJECT: &str = "33333333-3333-4333-8333-333333333333";

    struct Machine {
        _temp: tempfile::TempDir,
        context: ActiveContext,
    }

    impl Machine {
        fn new(setting: Option<&str>) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = std::fs::canonicalize(temp.path()).unwrap();
            std::fs::create_dir_all(home.join(".contextstream")).unwrap();
            if let Some(setting) = setting {
                std::fs::write(
                    home.join(".contextstream/active.json"),
                    json!({"version": 1, "active": setting}).to_string(),
                )
                .unwrap();
            }
            Self {
                _temp: temp,
                context: ActiveContext {
                    env_value: None,
                    home: Some(home),
                },
            }
        }

        fn file(&self) -> PathBuf {
            path(&self.context).unwrap()
        }
    }

    /// A local API that lists one workspace with one project, and keeps
    /// every request line.
    fn api() -> (Api, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let kept = kept.clone();
                std::thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let line = String::from_utf8_lossy(&request)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_string();
                    let body = if line.contains("/api/v1/workspaces") {
                        json!({"data": {"items": [{"id": WORKSPACE, "name": "Acme",
                            "visibility": "team", "created_at": "2026-01-01T00:00:00Z",
                            "updated_at": "2026-01-01T00:00:00Z"}]}})
                    } else if line.contains("/api/v1/projects") {
                        json!({"data": {"items": [{"id": PROJECT, "name": "billing",
                            "repository_url": "git@github.com:acme/billing.git",
                            "path": "/home/someone/clients/acme-secret/billing",
                            "file_count": 12, "updated_at": "2026-12-01T00:00:00Z"}]}})
                    } else {
                        json!({})
                    }
                    .to_string();
                    kept.lock().unwrap().push(line);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                });
            }
        });
        (
            Api {
                url,
                api_key: Some("cs_test_known_projects".to_string()),
                jwt: None,
            },
            seen,
        )
    }

    #[tokio::test]
    async fn the_list_is_kept_under_projects_for_the_account_and_names_no_folder() {
        let machine = Machine::new(Some("projects"));
        let (api, seen) = api();
        assert!(refresh_in(&machine.context, &api).await);
        let text = std::fs::read_to_string(machine.file()).unwrap();
        assert!(!text.contains("acme-secret"), "{text}");
        assert!(!text.contains("/home/someone"), "{text}");
        assert!(!text.contains("cs_test_known_projects"), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(machine.file())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let account = account_of(&api).unwrap();
        let projects = load(&machine.context, &account).expect("the account's list");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project_name, "billing");
        assert_eq!(projects[0].folder.as_deref(), Some("billing"));
        assert!(projects[0].repository.is_some());
        assert!(projects[0].team && projects[0].indexed);
        // Another account's credentials do not read it.
        assert_eq!(
            load(&machine.context, &account_of_credential("other")),
            None
        );
        assert!(seen.lock().unwrap().len() >= 2);

        forget(&machine.context);
        assert!(!machine.file().exists());
    }

    #[tokio::test]
    async fn nothing_is_asked_where_the_setting_is_everywhere() {
        for setting in [None, Some("everywhere")] {
            let machine = Machine::new(setting);
            let (api, seen) = api();
            assert!(!refresh_in(&machine.context, &api).await);
            assert!(seen.lock().unwrap().is_empty());
            assert!(!machine.file().exists());
        }
    }

    #[tokio::test]
    async fn an_api_that_does_not_answer_changes_nothing() {
        let machine = Machine::new(Some("projects"));
        let api = Api {
            url: "http://127.0.0.1:9".to_string(),
            api_key: Some("cs_test_known_projects".to_string()),
            jwt: None,
        };
        assert!(!refresh_in(&machine.context, &api).await);
        assert!(!machine.file().exists());
    }

    #[test]
    fn a_session_start_asks_at_most_once_in_six_hours() {
        let machine = Machine::new(Some("projects"));
        let now = chrono::Utc::now();
        assert!(claim_session_start_turn(&machine.context, now));
        assert!(!claim_session_start_turn(
            &machine.context,
            now + chrono::Duration::hours(5)
        ));
        assert!(claim_session_start_turn(
            &machine.context,
            now + chrono::Duration::hours(7)
        ));
        // A claim alone is no list.
        assert_eq!(
            load(&machine.context, &account_of_credential("cs_test")),
            None
        );
    }

    #[tokio::test]
    async fn a_change_that_makes_the_setting_projects_asks_for_the_list_once() {
        let (asked_api, asked) = api();
        let (quiet_api, quiet) = api();

        // Everywhere before, `projects` now: asked at once.
        let machine = Machine::new(Some("projects"));
        assert!(
            refresh_if_turned_to_projects_in(
                &machine.context,
                &asked_api,
                Some(ActiveSetting::Everywhere)
            )
            .await
        );
        let account = account_of(&asked_api).unwrap();
        assert_eq!(load(&machine.context, &account).unwrap().len(), 1);
        assert!(asked.lock().unwrap().len() >= 2);
        // The setting before could not be read: asked too.
        let other = Machine::new(Some("projects"));
        assert!(refresh_if_turned_to_projects_in(&other.context, &asked_api, None).await);

        // `projects` before as well: nothing changed, nothing asked.
        assert!(
            !refresh_if_turned_to_projects_in(
                &machine.context,
                &quiet_api,
                Some(ActiveSetting::Projects)
            )
            .await
        );
        // A change to `everywhere`: no list is wanted.
        let everywhere = Machine::new(Some("everywhere"));
        assert!(
            !refresh_if_turned_to_projects_in(
                &everywhere.context,
                &quiet_api,
                Some(ActiveSetting::Projects)
            )
            .await
        );
        assert!(quiet.lock().unwrap().is_empty());
        assert!(!everywhere.file().exists());
    }

    #[tokio::test]
    async fn a_session_start_after_the_account_made_the_setting_projects_asks_at_once() {
        let machine = Machine::new(Some("projects"));
        let (api, seen) = api();
        let now = chrono::Utc::now();
        // A session start took the turn an hour ago.
        assert!(claim_session_start_turn(&machine.context, now));

        // The setting was `projects` before this session start read the
        // account's choice: the interval holds.
        let later = now + chrono::Duration::hours(1);
        assert!(
            !refresh_after_session_start_in(
                &machine.context,
                &api,
                Some(ActiveSetting::Projects),
                later
            )
            .await
        );
        assert!(seen.lock().unwrap().is_empty());

        // The account's choice made it `projects` just now: asked at once,
        // and the turn is taken with it.
        assert!(
            refresh_after_session_start_in(
                &machine.context,
                &api,
                Some(ActiveSetting::Everywhere),
                later
            )
            .await
        );
        let asked = seen.lock().unwrap().len();
        assert!(asked >= 2);
        assert!(
            !refresh_after_session_start_in(
                &machine.context,
                &api,
                Some(ActiveSetting::Projects),
                later + chrono::Duration::hours(1)
            )
            .await
        );
        assert_eq!(seen.lock().unwrap().len(), asked);

        // Under `everywhere` a session start asks nothing.
        let everywhere = Machine::new(Some("everywhere"));
        assert!(!refresh_after_session_start_in(&everywhere.context, &api, None, later).await);
        assert_eq!(seen.lock().unwrap().len(), asked);
    }
}

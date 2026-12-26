//! Workspace hook rules fetched after a prompt. Tool hooks only read the local copy.
use super::{
    common, durable_capture::sha256_hex, folder, journal,
    transcript_capture::candidate_session_ids, verification_gate::GATE_CHECK_TIMEOUT,
};
use mcp_client::hook_rules::{self, Client, HookRules};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(crate) const HOOK_RULES_DEFAULT: bool = false;
pub(crate) const FETCH_HOOK: &str = "hook-rules-fetch";
/// The fetched rules, in the session's folder ([`journal::session_dir`]).
pub(super) const RULES_FILE: &str = "rules.json";

fn enabled_by(value: Option<&str>) -> bool {
    journal::switch(value).unwrap_or(HOOK_RULES_DEFAULT)
}

pub(super) fn enabled() -> bool {
    enabled_by(std::env::var("CONTEXTSTREAM_HOOK_RULES").ok().as_deref())
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Cache {
    cwd: String,
    scope: String,
    pub(super) repo_key: Option<String>,
    #[serde(default)]
    pub(super) after_seq: u64,
    written: u64,
    pub(super) rules: HookRules,
}

/// What a request says of the conversation it is from, in the fields the other
/// hooks say it in. An id that is not known is left out.
#[derive(Serialize)]
pub(super) struct Saving {
    /// ContextStream's id of it, beside the editor's.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    /// The session that started this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_session_id: Option<String>,
    /// The conversation is not saved. Said only where that is so.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) transcripts_off: bool,
}

impl Cache {
    fn ttl(&self) -> u64 {
        match self.rules.ttl_secs {
            0 => 300,
            t => t,
        }
    }

    /// Whether `folder` is where these rules were fetched, or another folder
    /// of the same checkout: a session's shell moves about in it.
    fn covers(&self, folder: &Path) -> bool {
        let here = Path::new(&self.cwd);
        here == folder
            || folder::checkout_of(folder).is_some_and(|top| folder::checkout_of(here) == Some(top))
    }

    fn fresh(&self, now: u64) -> bool {
        now.checked_sub(self.written)
            .is_some_and(|age| age < self.ttl())
    }

    /// The runs to name in a request of the session `key` that goes out under
    /// `cfg`: the ones it reported under that account (`state`), and none
    /// unless the server said that it takes them.
    pub(super) fn runs(
        &self,
        key: &str,
        cfg: &common::ApiConfig,
        state: &journal::JournalState,
    ) -> Vec<uuid::Uuid> {
        if self.rules.takes_runs() && state.runs_account == account(key, cfg) {
            state.newest_runs().to_vec()
        } else {
            Vec::new()
        }
    }

    /// What to say of the conversation of `input`, the session `key`. `None`
    /// unless the server said that it takes it.
    pub(super) fn saving(&self, key: &str, input: &Value) -> Option<Saving> {
        self.rules.takes_saving().then(|| Saving {
            // As its transcript goes by it.
            session_id: candidate_session_ids(input)
                .into_iter()
                .find(|id| id != key),
            parent_session_id: common::parent_session(input),
            transcripts_off: !common::keeps_words(input, &common::extract_cwd(input)),
        })
    }

    fn covers_prompt(&self, now: u64) -> bool {
        // Renew active rules in the background at a prompt in the second
        // half of their lifetime. Never extend their actual expiry.
        self.fresh(now)
            && (self.rules.calls.stop.is_none() || self.fresh(now.saturating_add(self.ttl() / 2)))
    }
}

fn scope(key: &str, cfg: &common::ApiConfig) -> String {
    digest(json!([
        key,
        mcp_client::command_hints::local_identity(&cfg.api_key),
        cfg.api_url,
        cfg.workspace_id,
        cfg.project_id
    ]))
}

/// Under whom the session `key` sends with `cfg`: its key, the API and the
/// workspace, as a digest. A project is no part of it: the runs of one
/// workspace go to the same API under the same key, whichever of its folders
/// the session works in.
fn account(key: &str, cfg: &common::ApiConfig) -> String {
    digest(json!([
        key,
        mcp_client::command_hints::local_identity(&cfg.api_key),
        cfg.api_url,
        cfg.workspace_id
    ]))
}

fn digest(parts: Value) -> String {
    sha256_hex(parts.to_string().as_bytes())
}

/// Remember that the session `key` reported `run` while it worked in `cwd`,
/// for the requests that name its runs where the server asks for them
/// ([`Cache::runs`]). They need workspace hook rules, so where those are off
/// nothing is kept.
///
/// The run is kept for the folder's account, and no other account's request
/// names it. The editor's ContextStream server can be another account's than
/// the folder's: it goes on under the one it was started with when the session
/// moves to another folder. So a run that is known to be in another workspace
/// is not kept: `workspace` when the call or its answer named one, else the
/// one the session's `init` resolved.
pub(super) fn note_run(key: &str, cwd: &str, run: uuid::Uuid, workspace: Option<&str>) {
    if !enabled() {
        return;
    }
    let cfg = common::load_config(cwd);
    let reported_in = workspace.map(str::to_owned).or_else(|| {
        super::durable_capture::session_primary_scope(key)
            .map(|(workspace, _)| workspace.to_string())
    });
    if reported_in.is_none_or(|id| common::scope_id_matches(cfg.workspace_id.as_deref(), &id)) {
        journal::remember_run(key, run, account(key, &cfg));
    }
}

fn path(key: &str) -> Option<PathBuf> {
    Some(journal::session_dir(key)?.join(RULES_FILE))
}

pub(crate) fn cached(session_key: &str) -> Option<HookRules> {
    load(session_key).map(|(cache, _)| cache.rules)
}

fn read(session_key: &str) -> Option<Cache> {
    let file = path(session_key)?;
    let meta = fs::symlink_metadata(&file).ok()?;
    if !meta.is_file() || meta.len() > hook_rules::MAX_BYTES as u64 {
        return None;
    }
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

pub(super) fn load(session_key: &str) -> Option<(Cache, common::ApiConfig)> {
    if !enabled() {
        return None;
    }
    load_checked(session_key).ok()
}

/// Static local diagnostics only. Do not record the caller or destination.
pub(super) fn load_checked(session_key: &str) -> Result<(Cache, common::ApiConfig), &'static str> {
    let mut entry = read(session_key).ok_or("no_rules")?;
    if !entry.fresh(journal::now_unix_ms() / 1000) {
        return Err("expired");
    }
    let folder = folder::of_session(session_key)
        .filter(|folder| entry.covers(folder))
        .ok_or("session_changed")?;
    let cfg = common::load_config(&folder.to_string_lossy());
    if entry.scope != scope(session_key, &cfg) {
        return Err("scope_changed");
    }
    entry.rules = entry.rules.checked(&cfg.api_url).ok_or("invalid_rules")?;
    Ok((entry, cfg))
}

pub(super) fn send_journal(key: &str) {
    if let Some((cache, _)) = load(key) {
        if cache.rules.calls.upload.is_some() && !journal::upload::sending(key) {
            let input = folder::stdin_json_or(Value::Null);
            spawn(
                journal::upload::SEND_HOOK,
                &sender_job(key, &cache.cwd, &input),
            );
        }
    }
}

/// The person is about to have the conversation of `input` saved again. No
/// upload holds what was done until now, also where none was due while it was
/// not saved. A server that does not take the word gets its uploads as before.
pub(super) fn saved_again(input: &Value) {
    if !enabled() || !journal::enabled() {
        return;
    }
    let Some(key) = common::host_session_key(input) else {
        return;
    };
    let rules = load(&key).map(|(cache, _)| cache);
    if rules
        .as_ref()
        .is_none_or(|cache| cache.rules.takes_saving())
    {
        journal::upload::leave_out_until_now(&key, rules.map(|cache| cache.after_seq));
    }
}

/// The input of the session's sender. What this hook's own `input` says of the
/// conversation, beside its settings, holds there too ([`Cache::saving`]).
fn sender_job(key: &str, cwd: &str, input: &Value) -> Value {
    let mut job = json!({"session_id":key,"cwd":cwd});
    for field in common::SAVES_FIELDS
        .iter()
        .chain(&common::PARENT_SESSION_FIELDS)
    {
        if let Some(said) = input.get(*field) {
            job[*field] = said.clone();
        }
    }
    job
}

fn ready_for_prompt(key: &str) -> bool {
    load(key).is_some_and(|(entry, _)| entry.covers_prompt(journal::now_unix_ms() / 1000))
}

pub(super) fn on_prompt(input: &Value, cwd: &str) {
    if !enabled() {
        return;
    }
    if let Some(key) = common::host_session_key(input) {
        if !ready_for_prompt(&key) {
            spawn(FETCH_HOOK, &json!({"session_id":key,"cwd":cwd}));
        }
    }
}

fn spawn(name: &str, job: &Value) {
    if cfg!(test) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    command
        .args(["hook", name])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0200 | 0x0800_0000);
    }
    if let Ok(mut child) = command.spawn() {
        if let Some(stdin) = child.stdin.take() {
            let _ = serde_json::to_writer(stdin, job);
        }
    }
}

pub(super) fn client(cfg: &common::ApiConfig) -> Client<'_> {
    Client {
        api_url: &cfg.api_url,
        api_key: &cfg.api_key,
        workspace_id: cfg.workspace_id.as_deref(),
        project_id: cfg.project_id.as_deref(),
        timeout: GATE_CHECK_TIMEOUT,
    }
}

pub(super) async fn run_fetch() -> anyhow::Result<()> {
    if enabled() {
        if let Ok(input) = super::read_stdin_json() {
            let _ = refresh(input).await;
        }
    }
    Ok(())
}

async fn refresh(input: Value) -> Option<()> {
    let key = common::host_session_key(&input)?;
    if ready_for_prompt(&key) {
        return None;
    }
    let cwd = common::extract_cwd(&input);
    let cfg = common::load_config(&cwd);
    if !cfg.is_configured() {
        return None;
    }
    let repo_key = mcp_client::checkout_snapshot::compute_repo_key(Path::new(&cwd)).await;
    let rules = hook_rules::fetch(&client(&cfg), &key, repo_key.as_deref())
        .await
        .ok()??;
    let scope = scope(&key, &cfg);
    // A new caller or checkout must not inherit the previous one's backlog.
    let after_seq = read(&key)
        .filter(|prev| {
            prev.scope == scope && prev.covers(Path::new(&cwd)) && prev.repo_key == repo_key
        })
        .map(|prev| prev.after_seq)
        .unwrap_or_else(|| {
            journal::session_dir(&key)
                .and_then(|dir| journal::upload::state(&dir))
                .map_or(0, |s| s.seq)
        });
    let entry = Cache {
        cwd,
        after_seq,
        scope,
        repo_key,
        written: journal::now_unix_ms() / 1000,
        rules,
    };
    let file = path(&key)?;
    let dir = file.parent()?;
    fs::create_dir_all(dir).ok()?;
    let temp = tempfile::NamedTempFile::new_in(dir).ok()?;
    serde_json::to_writer(temp.as_file(), &entry).ok()?;
    temp.persist(file).ok()?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_cache_is_not_used() {
        let mut entry = Cache {
            written: 20,
            ..Default::default()
        };
        assert!(!entry.fresh(19));
        assert!(entry.fresh(319));
        assert!(!entry.fresh(320));
        entry.rules.ttl_secs = 1;
        assert!(entry.fresh(20));
        assert!(!entry.fresh(21));
    }

    #[test]
    fn only_an_active_endpoint_renews_early_and_expiry_is_unchanged() {
        let mut entry = Cache {
            written: 20,
            ..Default::default()
        };
        assert!(entry.covers_prompt(319));
        entry.rules.calls.stop = Some(Default::default());
        assert!(!entry.covers_prompt(19));
        assert!(entry.covers_prompt(169));
        assert!(!entry.covers_prompt(170));
        assert!(entry.fresh(319));
        assert!(!entry.fresh(320));
        entry.rules.ttl_secs = 60;
        assert!(entry.covers_prompt(49));
        assert!(!entry.covers_prompt(50));
        assert!(entry.fresh(79));
        assert!(!entry.fresh(80));
    }

    #[test]
    fn nothing_is_fetched_when_the_switch_is_off() {
        for value in [None, Some("off"), Some("false"), Some("unknown")] {
            assert!(!enabled_by(value));
        }
        assert!(enabled_by(Some("on")));
    }
}

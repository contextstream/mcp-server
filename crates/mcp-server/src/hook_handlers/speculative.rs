//! Debounced speculative background checks on file edits (`hook hosted-speculative`).
//!
//! After a quiet interval, only the latest edit can offer its tree. Start the
//! most recent check this editor session asked for in this checkout, within
//! the separate local credit budget. No history means no call.

use anyhow::Result;
use mcp_client::checkout_snapshot::CheckoutSnapshot;
use mcp_client::{command_hints, ContextStreamClient};
use mcp_session::SessionManager;
use mcp_tools::domains::hosted_tools::run_ahead::{self, History};
use mcp_tools::domains::hosted_tools::{
    local_speculative_override, prepare_repo_key, run_speculative_check_noting_upload,
    SpeculativeCallStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{common, prompt_state};

pub(crate) const SPECULATIVE_HOOK: &str = "hosted-speculative";
const DEFAULT_DEBOUNCE_MS: u64 = 250;
const DEBOUNCE_ENV: &str = "CONTEXTSTREAM_SPECULATIVE_DEBOUNCE_MS";
const GLOBAL_HOURLY_CAP_ENV: &str = "CONTEXTSTREAM_SPECULATIVE_HOURLY_CAP";
const REPO_HOURLY_CAP_ENV: &str = "CONTEXTSTREAM_SPECULATIVE_REPO_HOURLY_CAP";
const DEFAULT_GLOBAL_HOURLY_CAP: u32 = 30;
const DEFAULT_REPO_HOURLY_CAP: u32 = 15;
const DEFAULT_COOLDOWN_SECS: u64 = 300;
const BURST_WINDOW_NS: u64 = 10_000_000_000;
const BURST_LIMIT: usize = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SpeculativeJobPayload {
    pub cwd: String,
    pub host_session: String,
    pub edit_ns: u64,
    #[serde(default)]
    pub debounce_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct SpeculativeCreditState {
    pub hour_epoch: u64,
    pub global_used: u32,
    #[serde(default)]
    pub per_repo_used: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until_epoch_s: Option<u64>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
}

fn is_noise_path(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    norm.contains("/.git/")
        || norm.ends_with("/.git")
        || norm.contains("/.contextstream/")
        || norm.ends_with("/.contextstream")
}

fn speculative_config(cwd: &str) -> Option<common::ApiConfig> {
    if cwd.trim().is_empty()
        || command_hints::off_in_env()
        || local_speculative_override() == Some(false)
    {
        return None;
    }
    let config = common::load_config(cwd);
    if !config.is_configured() {
        return None;
    }
    let identity = command_hints::local_identity(&config.api_key);
    may_schedule(
        local_speculative_override(),
        command_hints::read(&identity, &config.api_url).as_ref(),
    )
    .then_some(config)
}

fn edit_path(config: &common::ApiConfig, host_session: &str, cwd: &str) -> Option<PathBuf> {
    // Coalesce edits from different folders of the same worktree. A linked
    // worktree's .git is a file. No snapshot or Git process on the edit path.
    let root = Path::new(cwd)
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .and_then(Path::to_str)
        .unwrap_or(cwd);
    command_hints::speculative_path(
        "edit",
        &[
            &command_hints::local_identity(&config.api_key),
            &config.api_url,
            config.workspace_id.as_deref().unwrap_or_default(),
            host_session,
            root,
        ],
    )
}

// A local opt-in may need an initial catalog read. The debounced worker confirms that
// the current caller actually has the check tool before it takes or sends a snapshot.
fn may_schedule(choice: Option<bool>, cache: Option<&command_hints::Cache>) -> bool {
    if cache.is_some_and(|c| {
        c.is_fresh(mcp_client::hosted_tools::KNOWN_TTL) && c.tool_named("check").is_none()
    }) {
        return false;
    }
    choice.unwrap_or_else(|| {
        cache.is_some_and(|c| c.speculative_checks == Some(true) && c.tool_named("check").is_some())
    })
}

/// Record edit timestamp and spawn a detached debounced speculative runner.
pub(crate) fn maybe_spawn(cwd: &str, edited_paths: &[String], host_session: Option<String>) {
    if cfg!(test) || !edited_paths.iter().any(|p| !is_noise_path(p)) {
        return;
    }
    let Some(host_session) = run_ahead::host_session().or(host_session) else {
        return;
    };
    let Some(config) = speculative_config(cwd) else {
        return;
    };
    let Some(state_path) = edit_path(&config, &host_session, cwd) else {
        return;
    };
    let edit_ns = now_unix_nanos();
    if prompt_state::record_edit(&state_path, edit_ns).is_err() {
        return;
    }
    let debounce_ms = env_u64(DEBOUNCE_ENV).unwrap_or(DEFAULT_DEBOUNCE_MS);
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    command
        .args(["hook", SPECULATIVE_HOOK])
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
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let payload = SpeculativeJobPayload {
        cwd: cwd.to_string(),
        host_session,
        edit_ns,
        debounce_ms: Some(debounce_ms),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = serde_json::to_writer(&mut stdin, &payload);
    }
}

pub(crate) fn reserve_speculative_slot_at(
    path: &Path,
    repo_key: &str,
    now_secs: u64,
    global_cap: u32,
    repo_cap: u32,
) -> Result<u32, &'static str> {
    if global_cap == 0 || repo_cap == 0 {
        return Err("local speculative cap is 0");
    }
    let current_hour = now_secs / 3600;
    command_hints::update_speculative_state(path, |state: &mut SpeculativeCreditState| {
        if state.hour_epoch != current_hour {
            state.hour_epoch = current_hour;
            state.global_used = 0;
            state.per_repo_used.clear();
        }
        if state
            .cooldown_until_epoch_s
            .is_some_and(|until| now_secs < until)
        {
            return Err("speculative cooldown active");
        }
        if state.global_used >= global_cap {
            return Err("global hourly speculative cap reached");
        }
        let repo_used = state.per_repo_used.get(repo_key).copied().unwrap_or(0);
        if repo_used >= repo_cap {
            return Err("repo hourly speculative cap reached");
        }
        let reserved = (global_cap - state.global_used)
            .min(repo_cap - repo_used)
            .min(i32::MAX as u32);
        state.global_used += reserved;
        state
            .per_repo_used
            .insert(repo_key.to_string(), repo_used + reserved);
        Ok(reserved)
    })
    .map_err(|_| "failed to update speculative credit state")?
}

fn refund(path: &Path, repo: &str, at: u64, amount: u32) {
    let _ = command_hints::update_speculative_state(path, |s: &mut SpeculativeCreditState| {
        if s.hour_epoch == at / 3600 {
            if let Some(used) = s.per_repo_used.get_mut(repo) {
                let refund = amount.min(*used);
                *used -= refund;
                s.global_used = s.global_used.saturating_sub(refund);
            }
        }
    });
}

pub(crate) fn record_speculative_cooldown_at(path: &Path, now_secs: u64, retry_after_secs: u64) {
    let next_hour = (now_secs / 3600 + 1) * 3600;
    let until = now_secs
        .saturating_add(retry_after_secs.max(DEFAULT_COOLDOWN_SECS))
        .min(next_hour);
    let _ = command_hints::update_speculative_state(path, |state: &mut SpeculativeCreditState| {
        state.cooldown_until_epoch_s = Some(
            state
                .cooldown_until_epoch_s
                .map_or(until, |existing| existing.max(until)),
        );
    });
}

/// Count dispatches, independently of how soon the credits are refunded.
/// All sessions in this checkout share one rolling window.
fn claim_start(path: &Path, clock: impl FnOnce() -> u64) -> bool {
    command_hints::update_speculative_state(path, |starts: &mut Vec<u64>| {
        let now = clock();
        starts.retain(|&at| now.saturating_sub(at) < BURST_WINDOW_NS);
        if starts.len() >= BURST_LIMIT {
            return false;
        }
        starts.push(now);
        true
    })
    .unwrap_or(false)
}

pub(crate) async fn run_speculative_job_with(
    client: &ContextStreamClient,
    session: &SessionManager,
    state_path: &Path,
    credit_path: &Path,
    known: Option<(&command_hints::Hints, &History)>,
    payload: SpeculativeJobPayload,
) -> usize {
    let debounce_ms = payload.debounce_ms.unwrap_or(DEFAULT_DEBOUNCE_MS);
    if debounce_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(debounce_ms)).await;
    }

    let current = || {
        std::fs::read(state_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<prompt_state::SpeculativeEdit>(&raw).ok())
            .is_some_and(|s| s.last_edit_ns == payload.edit_ns)
    };
    if !current() {
        return 0;
    }
    let Ok(start) = CheckoutSnapshot::begin(Path::new(&payload.cwd)).await else {
        return 0;
    };
    let history = if let Some((_, history)) = known {
        history.clone()
    } else {
        let Some(history) = History::for_checkout(
            client,
            session,
            &payload.host_session,
            start.root(),
            start.origin_sha256(),
        )
        .await
        else {
            return 0;
        };
        history
    };
    let Some(check) = history.latest() else {
        return 0;
    };
    let hints = match known {
        Some((hints, _)) => Some(hints.clone()),
        None => run_ahead::current_hints(client, session).await,
    };
    if !hints.is_some_and(|hints| hints.matches(&check.command)) || !current() {
        return 0;
    }
    let Ok(snapshot) = start.complete().await else {
        return 0;
    };
    let mut changes = snapshot
        .overlay
        .iter()
        .map(|entry| &entry.path)
        .chain(snapshot.deletes.iter());
    if !changes.any(|path| !snapshot.withheld.iter().any(|hidden| hidden.path == *path)) {
        return 0;
    }
    let Some(starts) =
        command_hints::speculative_path("starts", &[&snapshot.root.to_string_lossy()])
    else {
        return 0;
    };
    let repo_key = prepare_repo_key(&snapshot.repo_name, &snapshot.origin_sha256);
    let digest = command_hints::command_digest(&check.cwd, &check.command);
    let claimed = command_hints::update_speculative_state(
        state_path,
        |s: &mut prompt_state::SpeculativeEdit| {
            if s.last_edit_ns != payload.edit_ns
                || s.claimed
                || (s.repo_key == repo_key
                    && s.last_checked_tree == snapshot.target_tree
                    && s.last_checked_command == digest)
            {
                return false;
            }
            if s.repo_key != repo_key {
                s.last_checked_tree.clear();
            }
            s.repo_key.clone_from(&repo_key);
            s.target_tree.clone_from(&snapshot.target_tree);
            s.claimed = true;
            true
        },
    );
    if !matches!(claimed, Ok(true)) {
        return 0;
    }
    let global_cap = env_u32(GLOBAL_HOURLY_CAP_ENV).unwrap_or(DEFAULT_GLOBAL_HOURLY_CAP);
    let repo_cap = env_u32(REPO_HOURLY_CAP_ENV).unwrap_or(DEFAULT_REPO_HOURLY_CAP);
    let now_s = now_unix_secs();
    let Ok(reserved) =
        reserve_speculative_slot_at(credit_path, &repo_key, now_s, global_cap, repo_cap)
    else {
        return 0;
    };
    if !current() || !history.clear_offer(&check) || !claim_start(&starts, now_unix_nanos) {
        refund(credit_path, &repo_key, now_s, reserved);
        return 0;
    }
    let status = run_speculative_check_noting_upload(
        client,
        session,
        &snapshot,
        &check.cwd,
        &check.command,
        reserved,
        || {
            if current() {
                history.offer(&check, &snapshot.target_tree, payload.edit_ns);
            }
        },
    )
    .await;
    if !matches!(
        status,
        SpeculativeCallStatus::Completed {
            ran: true,
            exit: Some(0),
            ..
        }
    ) {
        history.withdraw_offer(payload.edit_ns).await;
    }
    match status {
        SpeculativeCallStatus::Completed {
            ran: true,
            exit,
            credits,
        } => {
            refund(
                credit_path,
                &repo_key,
                now_s,
                reserved.saturating_sub(credits),
            );
            if exit.is_none_or(|e| matches!(e, 75 | 124 | 126 | 127 | 134 | 137)) {
                return 0;
            }
        }
        // A machine that declines background work needs no further calls
        // during the cooldown. Explicit checks have their own budget.
        SpeculativeCallStatus::Completed { ran: false, .. }
        | SpeculativeCallStatus::RateLimited { .. } => {
            record_speculative_cooldown_at(credit_path, now_unix_secs(), DEFAULT_COOLDOWN_SECS);
            refund(credit_path, &repo_key, now_s, reserved);
            return 0;
        }
        SpeculativeCallStatus::NotStarted => {
            refund(credit_path, &repo_key, now_s, reserved);
            return 0;
        }
        // Keep the reservation if the stream outcome is unknown.
        SpeculativeCallStatus::Failed => return 0,
    }
    let _ = command_hints::update_speculative_state(
        state_path,
        |s: &mut prompt_state::SpeculativeEdit| {
            if s.last_edit_ns == payload.edit_ns {
                s.last_checked_tree = snapshot.target_tree;
                s.last_checked_command = digest;
            }
        },
    );
    1
}

/// Detached worker entrypoint for `contextstream-mcp hook hosted-speculative`.
pub(crate) async fn run_background_speculative() -> Result<()> {
    let raw = super::read_stdin_json().unwrap_or(Value::Null);
    let Ok(payload) = serde_json::from_value::<SpeculativeJobPayload>(raw) else {
        return Ok(());
    };
    let Some(config) = speculative_config(&payload.cwd) else {
        return Ok(());
    };
    let Some(state_path) = edit_path(&config, &payload.host_session, &payload.cwd) else {
        return Ok(());
    };
    let identity = command_hints::local_identity(&config.api_key);
    let Some(credit_path) =
        command_hints::speculative_path("credits", &[&identity, &config.api_url])
    else {
        return Ok(());
    };
    let client_config = mcp_types::Config {
        api_url: config.api_url,
        api_key: Some(config.api_key),
        default_workspace_id: config
            .workspace_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        default_project_id: config
            .project_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        ..Default::default()
    };
    let client = ContextStreamClient::new(client_config.clone());
    let session = SessionManager::new(client.clone(), client_config.clone());
    session
        .initialize(
            client_config.default_workspace_id,
            client_config.default_project_id,
            Some(payload.cwd.clone()),
            None,
        )
        .await;
    let _ =
        run_speculative_job_with(&client, &session, &state_path, &credit_path, None, payload).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_go_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(
            dir.path().join("go.mod"),
            "module example.com/spec\n\ngo 1.24\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("go.sum"), "").unwrap();
        std::fs::create_dir_all(dir.path().join("pkg")).unwrap();
        std::fs::write(dir.path().join("pkg/lib.go"), "package pkg\n").unwrap();
        git_ok(dir.path(), &["add", "-A"]);
        git_ok(
            dir.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-qm",
                "init",
            ],
        );
        std::fs::write(dir.path().join("pkg/lib.go"), "package pkg\n// edited\n").unwrap();
        dir
    }

    #[test]
    fn speculative_opt_in_requires_consent_and_a_current_tool() {
        let mut cache = command_hints::Cache::new("test", "https://example.invalid", vec![]);
        assert!(!may_schedule(None, None));
        assert!(may_schedule(Some(true), None)); // worker still has to fetch the catalog
        assert!(!may_schedule(Some(true), Some(&cache))); // known denied
        cache.tools.push(command_hints::CachedTool {
            name: "check".into(),
            transport: "stream".into(),
            attachments: vec![],
            hints: command_hints::Hints {
                argument: "command".into(),
                cwd_argument: None,
                patterns: vec![],
            },
        });
        assert!(!may_schedule(None, Some(&cache)));
        assert!(may_schedule(Some(true), Some(&cache)));
        cache.speculative_checks = Some(true);
        assert!(may_schedule(None, Some(&cache)));
        assert!(!may_schedule(Some(false), Some(&cache)));
    }

    #[test]
    fn start_limit_rolls_forward_one_dispatch_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("starts.json");
        let start = |millis: u64| claim_start(&path, || millis * 1_000_000);
        assert!(start(9_900));
        assert!(start(10_250));
        assert!(!start(19_899));
        assert!(start(19_900));
        assert!(!start(20_249));
        assert!(start(20_250));
    }

    #[test]
    fn local_hourly_credit_cap_and_cooldown_isolate_from_explicit_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let credit_path = tmp.path().join("speculative-credits.json");
        let t = 1_800_000_000_u64;
        assert_eq!(
            reserve_speculative_slot_at(&credit_path, "repo-1", t, 3, 2),
            Ok(2)
        );
        refund(&credit_path, "repo-1", t, 1);
        assert_eq!(
            reserve_speculative_slot_at(&credit_path, "repo-1", t, 3, 2),
            Ok(1)
        );
        // Repo cap 2 reached.
        assert!(reserve_speculative_slot_at(&credit_path, "repo-1", t, 3, 2).is_err());
        // Different repo uses remaining global slot (3rd).
        assert!(reserve_speculative_slot_at(&credit_path, "repo-2", t, 3, 2).is_ok());
        // Global cap 3 reached.
        assert!(reserve_speculative_slot_at(&credit_path, "repo-2", t, 3, 2).is_err());

        // Next hour resets counters.
        assert!(reserve_speculative_slot_at(&credit_path, "repo-1", t + 3600, 3, 2).is_ok());

        // Cooldown blocks subsequent speculative reservation within the window.
        record_speculative_cooldown_at(&credit_path, t + 3600, 300);
        assert!(reserve_speculative_slot_at(&credit_path, "repo-1", t + 3610, 3, 2).is_err());
    }

    #[tokio::test]
    #[ignore = "requires the hosted machine source, Go and Node"]
    async fn debounced_runner_supersedes_burst_edits_dedups_tree_and_warms_real_mcd_cache() {
        let source = std::env::var_os("CONTEXTSTREAM_TEST_MACHINE_SOURCE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .ancestors()
                    .nth(3)
                    .unwrap()
                    .join("contextstream")
            });
        let mcd_py = source.join("scripts/ops/microcompiler/mcd.py");
        assert!(mcd_py.is_file(), "set CONTEXTSTREAM_TEST_MACHINE_SOURCE");

        let repo = init_go_repo();
        let cwd = repo.path().to_string_lossy().to_string();
        let tmp = tempfile::tempdir().unwrap();
        let mc_root = tmp.path().join("mcroot");
        let stub_bin = tmp.path().join("bin");
        std::fs::create_dir_all(&stub_bin).unwrap();
        let exec_log = tmp.path().join("mcd_exec.log");
        let go = which::which("go").expect("acceptance test requires Go on PATH");
        // Count actual invocations and keep dependency resolution offline. Use the installed
        // Go toolchain; the fixture has no third-party dependencies.
        let go = command_hints::shell_quote(go.to_str().unwrap());
        let log = command_hints::shell_quote(exec_log.to_str().unwrap());
        std::fs::write(stub_bin.join("go"), format!(
            "#!/bin/sh\ncase $1 in vet|test) echo ran >> {log};; esac\nexport GOPROXY=off GOSUMDB=off GOTOOLCHAIN=local\nexec {go} \"$@\"\n"
        )).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(stub_bin.join("go"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        // Copy core mcd files into tmp core dir stripping mc_env.py just like test_mcd_prewarm.py.
        let mcd_dir = mcd_py.parent().unwrap();
        let core_dir = tmp.path().join("mcd_core");
        std::fs::create_dir_all(&core_dir).unwrap();
        for entry in std::fs::read_dir(mcd_dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("py") {
                std::fs::copy(&path, core_dir.join(path.file_name().unwrap())).unwrap();
            }
        }
        let mcd_text = std::fs::read_to_string(core_dir.join("mcd.py")).unwrap();
        std::fs::write(
            core_dir.join("mcd.py"),
            mcd_text.replace(", \"mc_env.py\")", ")"),
        )
        .unwrap();
        let core_mcd = core_dir.join("mcd.py");

        // Start a real WebSocket bridge that spawns `python3 mcd.py serve` per connection.
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let mc_path_env = format!(
            "{}:{}",
            stub_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let ws_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = ws_listener.accept().await else {
                    break;
                };
                let core_mcd = core_mcd.clone();
                let mc_root = mc_root.clone();
                let mc_path_env = mc_path_env.clone();
                tokio::spawn(async move {
                    let ws = accept_async(stream).await.unwrap();
                    let mut child = tokio::process::Command::new("python3")
                        .arg(&core_mcd)
                        .arg("serve")
                        .env("MC_ROOT", &mc_root)
                        .env("MC_SCOPE", "0")
                        .env("MC_TOOLCHAIN_ID", "test")
                        .env("MC_GO_VERSION", "1.24.0")
                        .env("MC_FREE_MIN_GB", "0")
                        .env("MC_PATH", &mc_path_env)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap();
                    let mut child_in = child.stdin.take().unwrap();
                    let mut child_out = child.stdout.take().unwrap();

                    let (mut ws_sink, mut ws_stream) = ws.split();
                    let to_child = tokio::spawn(async move {
                        use tokio::io::AsyncWriteExt;
                        while let Some(Ok(msg)) = ws_stream.next().await {
                            if let Message::Binary(data) = msg {
                                if child_in.write_all(&data).await.is_err() {
                                    break;
                                }
                                let _ = child_in.flush().await;
                            }
                        }
                    });
                    let from_child = tokio::spawn(async move {
                        use tokio::io::AsyncReadExt;
                        let mut buf = [0u8; 65536];
                        loop {
                            match child_out.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if ws_sink
                                        .send(Message::binary(buf[..n].to_vec()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    let _ = tokio::join!(to_child, from_child);
                    let _ = child.kill().await;
                });
            }
        });

        #[derive(Clone)]
        struct ApiState {
            ws_url: String,
            calls: Arc<Mutex<Vec<Value>>>,
            call_seq: Arc<AtomicUsize>,
        }
        let api_state = ApiState {
            ws_url: format!("ws://{ws_addr}/run"),
            calls: Arc::new(Mutex::new(Vec::new())),
            call_seq: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route(
                "/mcp/hosted-tools",
                get(|| async {
                    Json(json!({
                        "success": true,
                        "data": {
                            "tools": [{
                                "name": "check",
                                "description": "Remote check",
                                "input_schema": {"type": "object"},
                                "transport": {"kind": "stream"},
                                "attachments": ["checkout_snapshot"],
                                "command_hints": {
                                    "argument": "command",
                                    "cwd_argument": "cwd",
                                    "patterns": ["^go (vet|test)( .*)?$"],
                                    "speculative_checks": true
                                }
                            }],
                            "speculative_checks": true
                        }
                    }))
                }),
            )
            .route(
                "/mcp/hosted-tools/check/call",
                post(
                    |State(st): State<ApiState>, Json(body): Json<Value>| async move {
                        st.calls.lock().unwrap().push(body.clone());
                        let seq = st.call_seq.fetch_add(1, Ordering::SeqCst);
                        let cmd = body["arguments"]["command"].as_str().unwrap().to_string();
                        let cwd_arg = body["arguments"]["cwd"].as_str().unwrap_or("").to_string();
                        let speculative =
                            body["arguments"]["speculative"].as_bool().unwrap_or(false);
                        let mut req = json!({
                            "id": format!("mc-{seq:016x}"),
                            "command": cmd,
                            "cwd": cwd_arg,
                            "env_names": [],
                            "timeout_s": 60,
                            "wait_s": if speculative { 1 } else { 30 },
                            "pipefail": false,
                            "repo_key": "spec-e2e-12345678",
                            "tool_result": true,
                        });
                        if speculative {
                            req["speculative"] = json!(true);
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "success": true,
                                "data": {
                                    "stream": {
                                        "url": st.ws_url,
                                        "token": format!("tok-{seq}"),
                                        "protocol": mcp_client::frames::PROTOCOL,
                                        "request": req,
                                    },
                                    "call": { "id": format!("call-{seq}"), "speculative_credit_limit": body["arguments"]["speculative_credit_limit"], "credits_per_10s": 1 }
                                }
                            })),
                        )
                    },
                ),
            )
            .with_state(api_state.clone());

        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_server = tokio::spawn(async move {
            axum::serve(api_listener, Router::new().nest("/api/v1", app))
                .await
                .unwrap();
        });

        let api_url = format!("http://{api_addr}");
        let client_cfg = mcp_types::Config {
            api_url,
            api_key: Some("cs_e2e_key".into()),
            ..Default::default()
        };
        let client = ContextStreamClient::new(client_cfg.clone());
        let session = SessionManager::new(client.clone(), client_cfg);
        session
            .initialize(None, None, Some(cwd.clone()), None)
            .await;

        let state_path = tmp.path().join("speculative-state.json");
        let credit_path = tmp.path().join("speculative-credits.json");
        let history = History(tmp.path().join("checks.json"));
        for command in ["go test ./pkg/...", "go vet ./..."] {
            history.record(
                run_ahead::Check {
                    command: command.to_owned(),
                    cwd: String::new(),
                },
                "",
            );
        }
        let hints = command_hints::Hints {
            argument: "command".into(),
            cwd_argument: Some("cwd".into()),
            patterns: vec!["^go (vet|test)( .*)?$".into()],
        };

        std::fs::write(repo.path().join("pkg/lib.go"), "package pkg\n// saved v2\n").unwrap();
        let saved = tokio::time::Instant::now();
        // 1. Simulate burst edits: edit_ns=100 is superseded by edit_ns=200.
        prompt_state::record_edit(&state_path, 100).unwrap();
        prompt_state::record_edit(&state_path, 200).unwrap();

        let superseded = run_speculative_job_with(
            &client,
            &session,
            &state_path,
            &credit_path,
            Some((&hints, &history)),
            SpeculativeJobPayload {
                host_session: "editor".to_owned(),
                cwd: cwd.clone(),
                edit_ns: 100,
                debounce_ms: Some(10),
            },
        )
        .await;
        assert_eq!(superseded, 0, "superseded edit must exit without API calls");

        // Latest edit (edit_ns=200) runs speculative checks against real mcd.py.
        let background = run_speculative_job_with(
            &client,
            &session,
            &state_path,
            &credit_path,
            Some((&hints, &history)),
            SpeculativeJobPayload {
                host_session: "editor".to_owned(),
                cwd: cwd.clone(),
                edit_ns: 200,
                debounce_ms: Some(DEFAULT_DEBOUNCE_MS),
            },
        );
        let explicit_checks = async {
            // Wait 5s to match ">= 5s after save" contract before explicit repeat checks.
            tokio::time::sleep_until(saved + std::time::Duration::from_secs(5)).await;

            let gate = mcp_tools::domains::hosted_tools::HostedToolsGate::new();
            let tool = mcp_tools::domains::hosted_tools::find(&gate, &client, &session, "check")
                .await
                .unwrap();

            // Include an eligible, unpredicted command as a negative control.
            let explicit_cmds = ["go vet ./...", "go test ./pkg/..."];
            let mut hits = 0;
            let mut samples = Vec::new();
            // The microcompiler Worker's module: deploy/<edge>/<name>-microcompiler/src/worker.ts.
            let deploy = source.join("deploy");
            let worker_module = std::fs::read_dir(&deploy)
                .unwrap()
                .flatten()
                .filter_map(|edge| std::fs::read_dir(edge.path()).ok())
                .flatten()
                .flatten()
                .map(|worker| worker.path())
                .filter(|worker| {
                    worker
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().ends_with("-microcompiler"))
                })
                .map(|worker| worker.join("src/worker.ts"))
                .find(|module| module.is_file())
                .expect("the sibling checkout's microcompiler Worker module");
            for cmd in explicit_cmds {
                let after_save = saved.elapsed();
                assert!(after_save >= std::time::Duration::from_secs(5));
                let start = std::time::Instant::now();
                let res = mcp_tools::domains::hosted_tools::run(
                    &client,
                    &session,
                    &tool,
                    json!({"command":cmd}),
                )
                .await;
                let elapsed = start.elapsed();
                assert!(!res.is_error, "explicit check failed");
                let frame = res.structured_content.as_ref().unwrap();
                let hit = frame["cache"] == "hit";
                assert_eq!(hit, cmd == "go vet ./...");
                if hit {
                    hits += 1;
                    assert!(
                        elapsed < std::time::Duration::from_secs(1),
                        "cache hit took {elapsed:?}"
                    );
                }
                let usage=std::process::Command::new("node").args(["--disable-warning=ExperimentalWarning","--input-type=module","-e",
                "import {pathToFileURL} from 'node:url'; const {usageBody}=await import(pathToFileURL(process.argv[1])); console.log(usageBody({result:JSON.parse(process.argv[2])},null,'go',Number(process.argv[3]),0));"])
                .arg(&worker_module).arg(frame.to_string()).arg(elapsed.as_millis().to_string()).output().unwrap();
                assert!(usage.status.success(), "worker usage adapter failed");
                let usage: Value = serde_json::from_slice(&usage.stdout).unwrap();
                if hit {
                    assert_eq!(usage["server_ms"], 0);
                }
                eprintln!(
                    "{cmd} after_save={after_save:?} elapsed={elapsed:?} cache={} server_ms={}",
                    frame["cache"], usage["server_ms"]
                );
                samples.push(usage);
            }
            assert_eq!(hits, 1);
            eprintln!("usage_samples={}", serde_json::to_string(&samples).unwrap());
            // One speculative execution and just the negative control on the explicit path.
            assert_eq!(
                std::fs::read_to_string(&exec_log).unwrap().lines().count(),
                2
            );
        };
        let (ran, ()) = tokio::join!(background, explicit_checks);

        assert_eq!(
            ran,
            1,
            "expected only the latest check; API calls={}",
            api_state.calls.lock().unwrap().len()
        );

        // Unchanged target_tree on edit_ns=300 skips redundant speculative run.
        prompt_state::record_edit(&state_path, 300).unwrap();
        let deduped = run_speculative_job_with(
            &client,
            &session,
            &state_path,
            &credit_path,
            Some((&hints, &history)),
            SpeculativeJobPayload {
                host_session: "editor".to_owned(),
                cwd: cwd.clone(),
                edit_ns: 300,
                debounce_ms: Some(10),
            },
        )
        .await;
        assert_eq!(deduped, 0, "unchanged target_tree must deduplicate");

        ws_server.abort();
        api_server.abort();
    }
}

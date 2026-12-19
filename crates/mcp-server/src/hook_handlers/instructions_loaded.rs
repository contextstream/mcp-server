//! InstructionsLoaded hook handler.
//!
//! Records rule/instruction file loads so the workspace has a trace of which
//! guidance entered Claude's context during the session.

use anyhow::Result;
use mcp_session::active::{resolve_active_in, ActiveContext};
use mcp_types::HarnessId;
use serde_json::Value;
use std::fs::{File, Metadata};
use std::io::{Read, Take};
use std::path::{Path, PathBuf};

use super::common::{extract_cwd, load_config, post_memory_event};
use super::{read_stdin_json, write_stdout_json, HookOutput};

const MAX_LOADED_RULES_BYTES: u64 = 1024 * 1024;
const CONTEXTSTREAM_START: &str = "<contextstream>";
const CONTEXTSTREAM_END: &str = "</contextstream>";

#[cfg(windows)]
fn metadata_is_unsafe_file(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !metadata.is_file()
}

#[cfg(not(windows))]
fn metadata_is_unsafe_file(metadata: &Metadata) -> bool {
    metadata.file_type().is_symlink() || !metadata.is_file()
}

fn open_rules_file_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

fn read_bounded_loaded_rules(path: &Path) -> std::io::Result<String> {
    if !path.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "InstructionsLoaded file_path must be absolute",
        ));
    }

    let metadata = std::fs::symlink_metadata(path)?;
    if metadata_is_unsafe_file(&metadata) || metadata.len() > MAX_LOADED_RULES_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "InstructionsLoaded path is not a bounded regular file",
        ));
    }

    let mut file = open_rules_file_no_follow(path)?;
    let opened_metadata = file.metadata()?;
    if metadata_is_unsafe_file(&opened_metadata) || opened_metadata.len() > MAX_LOADED_RULES_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "InstructionsLoaded file changed while it was being validated",
        ));
    }

    let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
    let mut bounded: Take<&mut File> = Read::by_ref(&mut file).take(MAX_LOADED_RULES_BYTES + 1);
    bounded.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LOADED_RULES_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "InstructionsLoaded file exceeds the readiness evidence limit",
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "InstructionsLoaded rules are not valid UTF-8",
        )
    })
}

fn valid_rules_hash(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn managed_block_hash(content: &str) -> Option<String> {
    let mut remaining = content;
    while let Some(start) = remaining.find(CONTEXTSTREAM_START) {
        let after_start = &remaining[start..];
        let relative_end = after_start.find(CONTEXTSTREAM_END)?;
        let end = relative_end + CONTEXTSTREAM_END.len();
        let block = &after_start[..end];
        if let Some(hash) = mcp_types::rules_hash::extract_hash_marker(block) {
            if valid_rules_hash(&hash) {
                return Some(hash);
            }
        }
        remaining = &after_start[end..];
    }
    None
}

fn loaded_contextstream_rules_hash(input: &Value) -> std::io::Result<Option<String>> {
    if input.get("hook_event_name").and_then(Value::as_str) != Some("InstructionsLoaded") {
        return Ok(None);
    }
    let Some(file_path) = input.get("file_path").and_then(Value::as_str) else {
        return Ok(None);
    };
    let content = read_bounded_loaded_rules(Path::new(file_path))?;
    Ok(managed_block_hash(&content))
}

/// Whether loading rules of bundle `rules_hash` from `file` is `loaded`
/// readiness evidence. Rules of the current bundle are, from any file. Rules
/// of another bundle are only from the editor's global rules file
/// (`global_rules`), which `doctor --repair` and `update-rules --scope global`
/// rewrite. An older bundle left in a project's rules file is not: it made
/// doctor's readiness check fail after the repair it suggests, which does not
/// touch project files, and again in every session in that project. A
/// project's rules are its own check (`rules_project`, whose fix is
/// `update-rules --scope project` run in that project). With no current
/// bundle known, every load counts, as before.
fn records_loaded_evidence(
    file: &Path,
    rules_hash: &str,
    current: Option<&str>,
    global_rules: &[PathBuf],
) -> bool {
    if current.is_none_or(|current| current == rules_hash) {
        return true;
    }
    let file = canonical(file);
    global_rules.iter().any(|global| canonical(global) == file)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The global rules files `doctor --repair` keeps for Claude Code.
fn claude_global_rules_files() -> Vec<PathBuf> {
    let editor = crate::setup::editors::Editor::ClaudeCode;
    editor
        .rules_path(None)
        .into_iter()
        .chain(editor.legacy_rules_paths(None))
        .collect()
}

fn exact_instruction_load_harness(input: &Value) -> Option<HarnessId> {
    match super::compliance::exact_hook_harness(Some(input)) {
        Some(HarnessId::ClaudeCode) => Some(HarnessId::ClaudeCode),
        _ => None,
    }
}

fn record_loaded_evidence(input: &Value) {
    if !crate::hook_readiness_evidence_enabled() || !crate::managed_hook_invocation() {
        return;
    }
    let Some(harness_id) = exact_instruction_load_harness(input) else {
        tracing::debug!("InstructionsLoaded event had missing or conflicting Claude Code identity");
        return;
    };
    match loaded_contextstream_rules_hash(input) {
        Ok(Some(rules_hash)) => {
            let file = Path::new(input["file_path"].as_str().unwrap_or_default());
            let current = mcp_types::rules_hash::canonical_rules_hash();
            if !records_loaded_evidence(file, &rules_hash, current, &claude_global_rules_files()) {
                tracing::debug!(
                    "InstructionsLoaded: an older ContextStream bundle in a project's rules file is not readiness evidence"
                );
                return;
            }
            if let Err(error) = mcp_client::harness_readiness::record_direct_instruction_load(
                harness_id,
                &rules_hash,
            ) {
                tracing::warn!(
                    error = %error,
                    "InstructionsLoaded evidence could not be recorded"
                );
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::debug!(
                error = %error,
                "InstructionsLoaded event was not eligible for readiness evidence"
            );
        }
    }
}

/// Whether the session that loaded the file is in a folder where
/// ContextStream is off. Claude Code loads its global rules file there too,
/// with the block in it, and a project's file whose block `off` took out:
/// neither load is recorded or sent anywhere.
fn loaded_in_an_off_folder(cwd: &str, context: &ActiveContext) -> bool {
    !cwd.trim().is_empty() && !resolve_active_in(Path::new(cwd), context).is_on()
}

/// Handle the InstructionsLoaded hook.
pub async fn handle() -> Result<()> {
    let input = read_stdin_json()?;
    let cwd = extract_cwd(&input);
    if loaded_in_an_off_folder(&cwd, &ActiveContext::from_process()) {
        write_stdout_json(&HookOutput::empty())?;
        return Ok(());
    }
    record_loaded_evidence(&input);
    let config = load_config(&cwd);

    if config.is_configured() {
        let reason = input
            .get("load_reason")
            .or_else(|| input.get("reason"))
            .and_then(|value| value.as_str())
            .unwrap_or("unknown");

        let content = serde_json::json!({
            "reason": reason,
            "file_path": input
                .get("file_path")
                .or_else(|| input.get("instruction_path"))
                .cloned(),
            "matched_path": input.get("matched_path").cloned(),
            "captured_at": chrono::Utc::now().to_rfc3339(),
        });

        post_memory_event(
            &config,
            &format!("Instructions loaded: {}", reason),
            content,
            &["hook", "instructions_loaded", reason],
        )
        .await;
    }

    write_stdout_json(&HookOutput::empty())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(path: &Path) -> Value {
        serde_json::json!({
            "hook_event_name": "InstructionsLoaded",
            "file_path": path,
            "load_reason": "session_start"
        })
    }

    // After `doctor --repair`, a session that loads a project's rules file
    // written by an older release must not turn the readiness check red again:
    // the repair does not touch project files.
    #[test]
    fn an_older_bundle_is_evidence_only_from_the_global_rules_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = temp.path().join("home").join("CLAUDE.md");
        let project = temp.path().join("project").join("CLAUDE.md");
        for path in [&global, &project] {
            std::fs::create_dir_all(path.parent().unwrap()).expect("folder");
            std::fs::write(path, "rules\n").expect("rules");
        }
        let globals = vec![global.clone()];
        let current = Some("30fb6ec9fc0b234b");
        assert!(records_loaded_evidence(
            &project,
            "30fb6ec9fc0b234b",
            current,
            &globals
        ));
        assert!(records_loaded_evidence(
            &global,
            "0123456789abcdef",
            current,
            &globals
        ));
        assert!(!records_loaded_evidence(
            &project,
            "0123456789abcdef",
            current,
            &globals
        ));
        assert!(records_loaded_evidence(
            &project,
            "0123456789abcdef",
            None,
            &globals
        ));
    }

    #[test]
    fn exact_loaded_file_with_managed_block_yields_bounded_hash() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("CLAUDE.md");
        std::fs::write(
            &path,
            "user prefix\n<contextstream>\n<!-- contextstream-rules-hash: 0123456789abcdef -->\nmanaged\n</contextstream>\nuser suffix\n",
        )
        .expect("rules");

        assert_eq!(
            loaded_contextstream_rules_hash(&input(&path)).expect("read"),
            Some("0123456789abcdef".to_string())
        );
    }

    #[test]
    fn ambiguous_or_forged_inputs_do_not_prove_a_load() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("CLAUDE.md");
        std::fs::write(
            &path,
            "<!-- contextstream-rules-hash: 0123456789abcdef -->\n<contextstream>\nno marker here\n</contextstream>\n",
        )
        .expect("rules");

        assert_eq!(
            loaded_contextstream_rules_hash(&input(&path)).expect("read"),
            None,
            "a marker outside the managed block is not ownership evidence"
        );
        assert_eq!(
            loaded_contextstream_rules_hash(&serde_json::json!({
                "hook_event_name": "PostToolUse",
                "file_path": path
            }))
            .expect("read"),
            None,
            "another hook event cannot masquerade as InstructionsLoaded"
        );
        assert!(loaded_contextstream_rules_hash(&serde_json::json!({
            "hook_event_name": "InstructionsLoaded",
            "file_path": "CLAUDE.md"
        }))
        .is_err());
    }

    #[test]
    fn conflicting_client_identity_cannot_claim_a_claude_instruction_load() {
        assert_eq!(
            exact_instruction_load_harness(&serde_json::json!({
                "hook_event_name": "InstructionsLoaded",
                "client_name": "claude-code"
            })),
            Some(HarnessId::ClaudeCode)
        );
        assert_eq!(
            exact_instruction_load_harness(&serde_json::json!({
                "hook_event_name": "InstructionsLoaded",
                "client_name": "cursor"
            })),
            None,
            "the Claude hook event name must not override a conflicting exact client id"
        );
    }

    fn machine(home: &Path, active_json: &str) -> ActiveContext {
        let state = home.join(".contextstream");
        std::fs::create_dir_all(&state).expect("state folder");
        std::fs::write(state.join("active.json"), active_json).expect("active.json");
        ActiveContext {
            env_value: None,
            home: Some(home.to_path_buf()),
        }
    }

    // In a folder where ContextStream is off the hook answers with nothing
    // before it records or sends anything; in one where it is on it goes on.
    #[test]
    fn a_load_in_an_off_folder_is_neither_recorded_nor_sent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(temp.path()).expect("base");
        let folder = base.join("work").join("app");
        std::fs::create_dir_all(&folder).expect("folder");
        let cwd = folder.to_str().expect("utf-8 path");

        let everywhere = machine(&base.join("home-a"), r#"{"version":1}"#);
        assert!(!loaded_in_an_off_folder(cwd, &everywhere));

        let projects = machine(&base.join("home-b"), r#"{"version":1,"active":"projects"}"#);
        assert!(loaded_in_an_off_folder(cwd, &projects));

        let listed_off = machine(
            &base.join("home-c"),
            &serde_json::json!({
                "version": 1,
                "folders": [{ "path": cwd, "state": "off" }]
            })
            .to_string(),
        );
        assert!(loaded_in_an_off_folder(cwd, &listed_off));

        let listed_on = machine(
            &base.join("home-d"),
            &serde_json::json!({
                "version": 1,
                "active": "projects",
                "folders": [{ "path": cwd, "state": "on" }]
            })
            .to_string(),
        );
        assert!(!loaded_in_an_off_folder(cwd, &listed_on));

        let off_by_environment = ActiveContext {
            env_value: Some("off".to_string()),
            home: Some(base.join("home-a")),
        };
        assert!(loaded_in_an_off_folder(cwd, &off_by_environment));
        // An event that names no folder is handled as before.
        assert!(!loaded_in_an_off_folder("", &projects));
    }

    // A rules file whose managed block was taken out on purpose (`off` for a
    // project's file, the setting `projects` for a global one) loads as the
    // person's own text: no hash, so nothing is recorded and nothing is
    // reported as missing or stale.
    #[test]
    fn a_file_whose_block_was_removed_on_purpose_is_not_a_finding() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("AGENTS.md");
        std::fs::write(&path, "# Team notes\n\nRun make check.\n").expect("rules");
        assert_eq!(
            loaded_contextstream_rules_hash(&input(&path)).expect("read"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_loaded_rules_are_refused() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target.md");
        let link = temp.path().join("CLAUDE.md");
        std::fs::write(
            &target,
            "<contextstream>\n<!-- contextstream-rules-hash: 0123456789abcdef -->\n</contextstream>\n",
        )
        .expect("target");
        symlink(&target, &link).expect("symlink");

        assert!(loaded_contextstream_rules_hash(&input(&link)).is_err());
    }
}

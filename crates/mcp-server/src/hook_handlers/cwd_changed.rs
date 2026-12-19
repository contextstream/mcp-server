//! CwdChanged hook handler (Claude Code: a shell command of the main
//! conversation changed the session's working directory).
//!
//! It prints nothing. Claude Code delivers nothing a `CwdChanged` hook
//! prints, to the model or to the person (seen with Claude Code 2.1.352 for
//! `hookSpecificOutput.additionalContext`, `systemMessage` and plain
//! output), so a line said here is never read.
//!
//! Nothing needs to be recorded here either. Every later hook of the
//! session carries the session's folder and is decided by it: into an off
//! folder the session's hooks go silent, and out of one they speak again.
//! What a move cannot change is the tool list the session connected with;
//! that is kept from its connection (`super::connected_off`) and told with
//! the next prompt, which Claude Code does deliver.

use anyhow::Result;

use super::{write_stdout_json, HookOutput};

/// Handle the CwdChanged hook.
pub async fn handle() -> Result<()> {
    write_stdout_json(&HookOutput::empty())
}

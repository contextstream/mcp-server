//! How ContextStream starts `git` to read a checkout.
//!
//! A hook or a tool reads the state of whatever folder a session works in,
//! without being asked to. Git looks for a repository from that folder up, and
//! takes a folder that itself looks like a repository's insides (`HEAD`,
//! `objects`, `refs`, `config`) for a bare one, with the settings its `config`
//! holds. Such a folder can be ordinary content of a checkout. A read never
//! needs it: a checkout, a linked worktree and a submodule all have a `.git`,
//! and a repository the caller names (`GIT_DIR`, as Git sets it for its own
//! hooks) is used as before.

/// The arguments every read starts with: only a repository that a `.git` leads
/// to, or that `GIT_DIR` names, is used. A git before 2.38 ignores the setting.
pub const READ_ARGS: [&str; 2] = ["-c", "safe.bareRepository=explicit"];

/// `git`, ready for a read's own arguments. It never takes the index lock.
pub fn command() -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command.args(READ_ARGS).env("GIT_OPTIONAL_LOCKS", "0");
    command
}

#[cfg(test)]
#[path = "git_tests.rs"]
mod tests;

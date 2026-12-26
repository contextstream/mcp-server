//! ContextStream MCP Server Library.
//!
//! This module provides the core functionality for the MCP server,
//! exposing transport, hooks, and configuration for testing.

#![recursion_limit = "512"]
// Stylistic clippy lints accepted crate-wide (see mcp-tools/mcp-client for rationale):
// many setup/transport helpers take wide parameter lists by design, and a few
// `from_str` helpers are domain parsers rather than std `FromStr` impls.
#![allow(clippy::too_many_arguments)]
#![allow(clippy::should_implement_trait)]

#[cfg(test)]
#[path = "../build_metadata.rs"]
mod build_metadata_tests;

/// Set by the hook that indexes for hosted MCP when it starts the background
/// worker to catch up a working index an older file selection wrote: the
/// worker then reports on the desktop only a failure.
pub const SELECTION_CATCH_UP_ENV: &str = "CONTEXTSTREAM_INDEX_CATCH_UP";

pub mod acceleration;
pub mod account_tool;
pub mod active;
pub mod active_account;
pub mod active_gate;
pub mod agentic_telemetry;
pub mod atlas;
pub mod auth;
pub mod await_answer;
pub mod config;
pub mod connect;
pub mod first_session;
pub mod guest_trial;
pub mod handover;
pub mod helper_update;
pub mod hook_handlers;
pub mod hooks;
pub mod hosted_run;
pub mod known_projects;
pub mod limited_mode;
pub mod link;
pub mod project_folder;
pub mod server;
// Relocated to `mcp-session` so the `context()` tool (in `mcp-tools`) can read
// the per-session model too. Re-exported here so existing
// `crate::session_model_cache::…` references keep working unchanged.
pub use mcp_session::session_model_cache;
pub mod setup;
pub mod transport;
pub mod update_install;
pub mod watch;

pub use hooks::{HookContext, HookManager, HookResult, HookType, HooksConfig};

fn feature_gate_value(value: Option<&str>, default: bool) -> bool {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return default;
    };
    matches!(
        value.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn feature_gate_enabled(name: &str, default: bool) -> bool {
    feature_gate_value(std::env::var(name).ok().as_deref(), default)
}

/// Unit tests exercise setup and hook code against synthetic paths. They must
/// never publish diagnostic readiness evidence into the developer's real
/// `~/.contextstream` state. Process-level sandbox tests use the normal binary
/// build and therefore keep the production behavior enabled.
pub(crate) const fn readiness_evidence_writes_enabled() -> bool {
    !cfg!(test)
}

/// Rollback gate for optional MCP lifecycle `instructions`.
///
/// The current 2024 protocol never emits this field. Newer, fully implemented
/// revisions remain opt-in during the teaching rollout so disabling this
/// surface cannot hide or disable any MCP tool.
pub(crate) fn protocol_harness_teaching_enabled() -> bool {
    feature_gate_enabled("CONTEXTSTREAM_HARNESS_TEACHING_PROTOCOL_ENABLED", false)
}

/// Rollback gate for evidence derived from managed editor hooks.
///
/// Static rules, MCP config, and every MCP tool keep working when disabled.
/// Local setup/runtime evidence remains available; only hook-derived
/// `loaded`/deterministic-practice observations are skipped.
pub(crate) fn hook_readiness_evidence_enabled() -> bool {
    readiness_evidence_writes_enabled()
        && feature_gate_enabled(
            "CONTEXTSTREAM_HARNESS_READINESS_HOOK_EVIDENCE_ENABLED",
            true,
        )
}

/// True only while the CLI is dispatching a hook command carrying the exact
/// ownership marker emitted by our installer. This is not an authentication
/// boundary (a local user can invoke the binary), but it prevents ad-hoc or
/// legacy unmarked hook calls from being mistaken for managed readiness
/// evidence.
pub(crate) fn managed_hook_invocation() -> bool {
    std::env::var("CONTEXTSTREAM_MANAGED_HOOK_INVOCATION").as_deref() == Ok("1")
}

/// The one lock for tests that touch the process environment.
///
/// `std::env::set_var` / `remove_var` change the whole process, so a test
/// holds this lock for as long as it sets or removes a variable (HOME above
/// all), and for as long as it depends on one: reading it, calling code that
/// reads it (`dirs::home_dir()`), or running a program that does (`cargo`
/// finds its toolchain through HOME). A test that reads HOME without it can
/// see another test's temporary home between two reads.
#[cfg(test)]
pub fn env_test_mutex() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

#[cfg(test)]
mod rollout_gate_tests {
    use super::feature_gate_value;

    #[test]
    fn rollout_gates_are_explicit_and_fail_to_the_declared_default() {
        for enabled in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(feature_gate_value(Some(enabled), false), "{enabled}");
        }
        for disabled in ["0", "false", "FALSE", " no ", "off", "unexpected"] {
            assert!(!feature_gate_value(Some(disabled), true), "{disabled}");
        }
        assert!(feature_gate_value(None, true));
        assert!(!feature_gate_value(None, false));
        assert!(feature_gate_value(Some("   "), true));
        assert!(!feature_gate_value(Some("   "), false));
    }
}

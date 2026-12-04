//! Tool definitions for the ContextStream MCP server.
//!
//! This crate provides:
//! - Tool registry with JSON Schema generation
//! - Tool handlers for all domain tools
//! - Tool filtering by toolset (light/standard/complete)
//! - Atlas remote-layer gating helpers ([`atlas_flags`]) —
//! - Testing utilities (behind `cfg(test)`)

// Stylistic clippy lints we accept crate-wide rather than mass-rewriting:
// - too_many_arguments: many domain handlers take wide parameter lists by design.
// - manual_clamp: the explicit `.max().min()` form avoids clamp's panic-on-inverted-bounds.
// - should_implement_trait: several `from_str` helpers are domain parsers, not std FromStr.
#![allow(clippy::too_many_arguments)]
#![allow(clippy::manual_clamp)]
#![allow(clippy::should_implement_trait)]

pub mod atlas_flags;
pub mod client_identity;
pub mod domains;
pub mod go_ahead;
pub mod input_shape;
pub mod notices;
pub mod peer;
pub mod portable_schema;
pub mod registry;
pub mod schema;
pub mod spend;
pub mod wire_tokens;

#[cfg(test)]
pub mod testing;

/// The mark of a process whose home is a test home. The test binary sets it
/// when it takes its home ([`take_a_test_home`]); a child process a test
/// starts inherits it and keeps the home the test gives it.
#[cfg(test)]
pub const TEST_HOME_MARK: &str = "CONTEXTSTREAM_TEST_HOME";

/// Before any test runs, the test binary takes a home of its own: a new
/// folder under the system's temporary folder becomes `HOME` and
/// `USERPROFILE`, so whatever a test writes under its home (the installation
/// state the first request writes, a mapping, a cache) stays out of the home
/// the run was started with. It runs before `main`, while the process has
/// one thread, so no test reads the environment while it changes.
#[cfg(test)]
extern "C" fn take_a_test_home() {
    if std::env::var_os(TEST_HOME_MARK).is_some() {
        return;
    }
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let home = std::env::temp_dir().join(format!(
        "contextstream-test-home-{}-{started}",
        std::process::id()
    ));
    if std::fs::create_dir_all(&home).is_err() {
        return;
    }
    std::env::set_var("HOME", &home);
    std::env::set_var("USERPROFILE", &home);
    std::env::set_var(TEST_HOME_MARK, &home);
}

/// [`take_a_test_home`], run by the loader before `main`.
#[cfg(test)]
#[used]
#[cfg_attr(
    any(target_os = "linux", target_os = "android", target_os = "freebsd"),
    link_section = ".init_array"
)]
#[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(windows, link_section = ".CRT$XCU")]
static TAKE_A_TEST_HOME: extern "C" fn() = take_a_test_home;

pub use atlas_flags::{gate_decision, AtlasProductGate};
pub use registry::{RegisteredTool, ToolRegistry};

/// Shared mutex for tests that mutate process-global state (env vars or the
/// current working directory). `std::env::set_var` / `std::env::set_current_dir`
/// affect the whole process, so every test that touches them must hold this lock
/// to avoid races under parallel execution. Mirrors `mcp_server::env_test_mutex`.
#[cfg(test)]
pub fn env_test_mutex() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

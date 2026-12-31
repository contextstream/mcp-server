//! Domain-specific tool implementations.

pub mod account_mode;
pub mod answer;
pub mod atlas_jobs;
pub mod atlas_warm_cache;
pub mod caller_access;
pub mod capsule;
pub mod charts;
pub mod coach;
mod context_answer;
pub mod coordination;
mod coordination_queue;
pub mod destructive;
pub mod display_title;
pub mod doc_ops;
pub mod entity;
pub(crate) mod excerpt;
pub mod feed;
pub mod flash;
pub mod graph;
pub mod grounding;
pub mod help;
pub mod hosted_tools;
pub mod hosted_tools_contract;
pub mod index_keeper;
mod init_answer;
mod init_beside;
pub mod integrations;
pub(crate) mod linked_workspaces;
mod list_filters;
pub(crate) mod lookup;
pub mod media;
pub mod memory;
pub(crate) mod plan_loops;
pub mod progress;
pub mod project;
pub mod project_brief;
pub mod qa;
pub mod questions;
pub mod read_only;
pub mod reminder;
pub mod remote_checks;
pub(crate) mod result_cache;
pub mod review_capsule;
mod row_text;
pub mod run_deliveries;
mod run_requirements;
pub(crate) mod scope;
pub mod scope_line;
pub(crate) mod scope_resolution;
pub mod search;
pub(crate) mod search_query_kind;
pub(crate) mod search_structure;
pub mod session;
pub mod skill;
pub mod slipstream;
pub mod studio;
pub mod vcs;
pub(crate) mod working_set;
pub mod workspace;
pub mod workspace_drift;

#[cfg(test)]
mod answer_truth_tests;
#[cfg(test)]
mod capture_reason_tests;
#[cfg(test)]
mod coached_rules_tests;
#[cfg(test)]
pub(crate) mod excerpt_test_support;
#[cfg(test)]
mod hosted_tools_contract_tests;
#[cfg(test)]
mod parity_eval_tests;
#[cfg(test)]
mod plan_loops_tests;
#[cfg(test)]
mod reference_resolution_tests;
#[cfg(test)]
mod request_probe;
#[cfg(test)]
mod write_visibility_tests;

// Re-export all domain tools
pub use answer::*;
pub use atlas_jobs::*;
pub use capsule::*;
pub use charts::*;
pub use coordination::*;
pub use entity::*;
pub use feed::*;
pub use flash::*;
pub use graph::*;
pub use help::*;
pub use index_keeper::*;
pub use integrations::*;
pub use media::*;
pub use memory::*;
pub use project::*;
pub use reminder::*;
pub use scope::current_session_id;
pub use search::*;
pub use session::*;
pub use skill::*;
pub use vcs::*;
pub use workspace::*;

mod delivery_bindings;

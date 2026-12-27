//! Session management for the ContextStream MCP server.
//!
//! This crate provides session tracking, auto-initialization,
//! and context pressure detection.

pub mod active;
pub mod auto_init;
pub mod checkout_identity;
pub mod git_exclude;
pub mod grounding_state;
pub mod manager;
pub mod project_link;
pub mod save_choice;
pub mod session_model_cache;

pub use checkout_identity::{
    checkout_repository_layout, current_checkout_fingerprint, current_repository_canonical_url,
    current_repository_fingerprint, current_repository_remote_identity, git_exclude_target,
    validate_checkout_binding, CheckoutId, CheckoutIdentityError, CheckoutIdentityKind,
    CheckoutRepositoryLayout, GitExcludeTarget, RepositoryFingerprint, RepositoryRemoteIdentity,
    ValidatedCheckoutBinding,
};
pub use manager::{
    ChildProjectInfo, Conversation, ProjectRelationKind, RelatedProjectInfo, SessionManager,
    SessionState,
};

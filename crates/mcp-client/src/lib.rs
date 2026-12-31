//! HTTP client for the ContextStream API.
//!
//! This crate provides a high-performance async HTTP client with:
//! - Automatic retries with exponential backoff
//! - Rate limit handling
//! - Connection pooling
//! - Auth override support

// Several request/ingest helpers legitimately take many parameters (workspace,
// project, paths, flags, origin, reroot, ...). Refactoring them into option
// structs is out of scope for the clippy cleanup, so allow the stylistic lint
// crate-wide rather than scattering per-fn attributes.
#![allow(clippy::too_many_arguments)]

pub mod activation;
pub mod agent_handle;
pub mod auth;
pub mod cache;
pub mod check_routing;
pub mod checkout_snapshot;
pub mod checkouts;
pub mod client;
pub mod client_session;
pub mod coach;
pub mod command_hints;
pub mod contract_check;
pub mod credit_hold;
pub mod deliveries;
pub mod edge_deadline;
pub mod environment;
pub mod folder_active;
pub mod frames;
pub mod grant_session;
pub mod grant_store;
pub mod harness_readiness;
pub mod harness_remote;
pub mod hook_rules;
pub mod host_session;
pub mod hosted_tools;
pub mod http;
pub mod ingest_guard;
pub mod json;
pub mod line_programs;
pub mod parity;
pub mod path_inside;
pub mod plan_loops;
pub mod questions;
pub mod rankings;
pub mod rejected_files;
pub mod remote_checks;
pub mod retry;
pub mod run_progress;
mod script_output;
pub mod session_scope;
mod shell_line;
pub mod stage_timings;
pub mod studio;
pub mod ticket;
pub mod type_check_inputs;
pub mod typed_builds;
pub mod verification_gates;
mod version_files;
pub mod wait_deadline;

pub use cache::{Cache, CacheKey};
pub use client::resolve_capsule_share_token_str;
pub use client::RowFilter;
pub use client::SessionRefreshHook;
pub use client::TaskListFilters;
pub use client::GRAPH_USAGES_MAX_LIMIT;
pub use client::MEDIA_INDEX_MAX_BYTES;
pub use client::{
    answer_reads_linked_workspaces, any_project_ingest_running_here, background_tasks_running,
    count_api_calls, current_answer_cache_identity, current_client_cache_identity,
    get_task_auth_override, get_task_caller_cache_identity, get_task_config_override,
    get_task_edge_geography, get_task_installation_id, get_task_mcp_session_id, get_task_model_id,
    get_task_session_key, get_task_tool_surface_profile, knowledge_link_generation,
    memory_write_generation, note_knowledge_link_change_for_test, run_beside_session_start,
    run_capturing_tenant_home, run_counting_api_calls, run_with_auth_override,
    run_with_caller_cache_identity, run_with_capsule_scope, run_with_config_override,
    run_with_edge_geography, run_with_installation_id, run_with_mcp_session_id, run_with_model_id,
    run_with_session_key, run_with_tool_surface_profile, spawn_lasting_with_task_context,
    spawn_with_task_context, ApiCallStats, CapturedTenantHome, TaskContextSnapshot,
    TENANT_HOME_SCOPE_HEADER,
};
pub use client::{capsule_live_path, CapsuleLiveParams, CAPSULE_LIVE_PAGES};
pub use client::{
    delta_since,
    entity_kind_to_path,
    feed_source_key,
    filter_memory_events_by_type,
    infer_memory_query_node_type,
    replacement_title,
    unsupported_entity_kind_reason,
    with_list_offset,
    with_list_time,
    // Workspace params
    CallPathParams,
    CapsuleAckParams,
    CapsuleAuditParams,
    CapsuleChunkParams,
    CapsuleContextDocParams,
    CapsuleListSharesParams,
    CapsuleOpenParams,
    CapsulePrimerParams,
    CapsuleShareParams,
    CapsuleStreamParams,
    // Compliance types
    // Plan params
    CapturePlanParams,
    CaptureReason,
    // VCS params
    CaptureVcsLocalEventParams,
    CheckoutRoutingScope,
    ContextParams,
    ContextStreamClient,
    CoordinationAgentsParams,
    CoordinationCheckInParams,
    CoordinationInboxParams,
    CoordinationMessagesParams,
    // Doc params
    CreateCapsuleParams,
    // Diagram params
    CreateDiagramParams,
    CreateDocParams,
    CreateMemoryEventParams,
    // Memory params
    CreateMemoryNodeParams,
    CreateReminderParams,
    CreateRoadmapParams,
    // Skill params
    CreateSkillParams,
    // Task params
    CreateTaskParams,
    // Todo params
    CreateTodoParams,
    // Help params
    EditorRulesParams,
    // Project params
    ExactFilePartition,
    ExportSkillParams,
    FastContextExchange,
    FastContextSaving,
    // Context Feed params
    FeedCreateParams,
    FeedFollowParams,
    FeedItemsParams,
    FeedListParams,
    FeedPostParams,
    FeedShareParams,
    FeedSourceParams,
    FeedUpdateParams,
    FlashAckParams,
    FlashBootstrapParams,
    FlashCheckpointParams,
    FlashClearParams,
    FlashGetParams,
    FlashPushEntry,
    FlashPushParams,
    FlashStatsParams,
    FlashVerifyParams,
    GraphDependenciesParams,
    GraphImpactParams,
    GraphRelatedParams,
    // Graph params
    GraphTarget,
    GraphTier,
    HookIngestOutcome,
    ImportMemoryEventsParams,
    ImportSkillParams,
    IndexSettingsParams,
    IngestFolders,
    IngestLocalParams,
    IngestProgressEvent,
    IngestRootLayout,
    IntegrationActivityParams,
    // Integration params
    IntegrationSearchParams,
    // Knowledge Stream params
    KnowledgeStreamSearchParams,
    ListCapsulesParams,
    // Reminder params
    ListRemindersParams,
    ListSuggestedRulesParams,
    ListTodosParams,
    MediaGetClipParams,
    // Media params
    MediaIndexParams,
    MediaSearchParams,
    MediaUpdateParams,
    MediaUploadInitParams,
    MemorySearchParams,
    NotionCreateDatabaseParams,
    NotionCreatePageParams,
    NotionQueryDatabaseParams,
    NotionSearchPagesParams,
    NotionSort,
    NotionUpdatePageParams,
    PlanStep,
    // Q&A surface params + responses
    QaAnswerShape,
    QaAskParams,
    QaAskResult,
    QaCreateKbItemParams,
    QaFeedbackParams,
    QaFeedbackResult,
    QaKbItem,
    QaListKbParams,
    QaListKbResult,
    QaQuestionShape,
    QaSearchHit,
    QaSearchParams,
    QaSearchResult,
    QaUpdateKbItemParams,
    RequestOptions,
    RoadmapMilestone,
    RunSkillParams,
    SaveChoice,
    SearchParams,
    // Transcript params
    SearchTranscriptsParams,
    SessionCaptureLessonParams,
    SessionCaptureParams,
    SessionCompressParams,
    SessionDecisionTraceParams,
    SessionDeltaParams,
    SessionGetLessonsParams,
    // Session params
    SessionInitParams,
    SessionRecallParams,
    SessionRememberParams,
    SessionRestoreContextParams,
    SessionResumeGetParams,
    SessionResumeListParams,
    SessionSmartSearchParams,
    SessionSummaryParams,
    SessionUserContextParams,
    SuggestedRuleActionParams,
    SupersedeMemoryNodeParams,
    SyncBridgeCheckoutRegistration,
    SyncBridgeRefreshClaim,
    TargetedFileDecision,
    UpdateDiagramParams,
    UpdateDocParams,
    UpdateMemoryEventParams,
    UpdateMemoryNodeParams,
    UpdatePlanParams,
    UpdateSkillParams,
    UpdateTaskParams,
    UpdateTodoParams,
    FEED_CHANGES_MAX_PAGE_SIZE,
    FEED_GROUNDING_MAX_ITEMS,
    FEED_MAX_PAGE_SIZE,
    VALID_ENTITY_KINDS,
};
pub use client::{folder_readable_here, session_init_withholds_project_creation};
pub use client::{
    local_files_denied, local_folder_exists, own_folder, runtime_self_update_disabled,
    set_local_files_denied, set_runtime_self_update_disabled,
};
pub use deliveries::{Delivery, DeliveryActor, DeliveryReader};
pub use ingest_guard::{
    broad_ingest_opt_in_from_env, secret_path_rejection_reason, validate_ingest_root,
    IngestRootAssessment, IngestRootOptions, IngestRootRejection, IngestRootRejectionReason,
    ALLOW_BROAD_INGEST_ENV, CREDENTIAL_DIR_NAMES, SENSITIVE_DIR_NAMES,
};
pub use mcp_types::agentic::{ComplianceEventRecorded, ComplianceEventRequest};
pub use mcp_types::answer::{
    AnswerContextScopeV1, AnswerFeedbackEffectV1, AnswerFeedbackRequestV1,
    AnswerFeedbackResponseV1, AnswerFeedbackSchemaVersionV1, AnswerFeedbackSignalV1,
    AnswerFeedbackStatusV1, AnswerFeedbackTargetV1, AnswerLatencyBudgetRequestV1,
    AnswerPlanClientContextV1, AnswerRequestV1, AnswerResponseBudgetRequestV1,
    AnswerResponseModeV1, AnswerResponseV1, AnswerScopeModeV1, AnswerVisibilityV1,
};
pub use parity::{
    normalize_decisions_envelope, CreateDecisionParams, CreateLessonParams, DecisionActionParams,
    ListDecisionsParams, ListLessonsParams, UpdateLessonParams, DECISION_ACTIONS, DECISION_REPORTS,
};
pub use plan_loops::{
    GateResolution, LoopTicketAttachment, NewLoopTicket, PlanLoopConfig, PlanLoopConflict,
    PlanLoopGate,
};
pub use questions::{
    LabeledRow, ListRow, ListSource, NewQuestion, OneRow, QuestionSpec, RowsPage, RunDocument,
    WriteBack,
};
pub use rankings::{NewChoice, NewRanking};
pub use retry::IngestFailure;
pub use run_progress::{
    observe_api_answers, sent_credential, ApiAnswer, RunFilter, SentCredential,
};
pub use ticket::{
    append_ticket_extras, canonical_linked_item_kind, format_linked_summary,
    format_ticket_assignee_summary, format_ticket_fields_not_saved, format_ticket_linked_summary,
    normalize_assignees, normalize_linked_items_with_allowed_kinds, normalize_ticket_body,
    normalize_ticket_linked_items, summarize_ticket_linked_items, ticket_fields_not_saved,
    TicketLinkedSummary, ASSIGNEE_ENTITY_TYPES, LINKED_ITEM_KINDS, PLAN_LINKED_ITEM_KINDS,
};
pub use verification_gates::{
    GatePolicy, GatePolicyResponse, ReceiptCheckResult, GATE_POLICY_CACHE_TTL,
};

/// Process-wide lock for tests that read or mutate environment variables
/// (notably `HOME`). Env is global to the test process, so any test that
/// reads `HOME` (e.g. `ingest_guard` home-rejection tests) must serialize
/// against tests that override it (e.g. `client` index-marker tests). All
/// such tests share this single mutex.
#[cfg(test)]
pub(crate) fn test_env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

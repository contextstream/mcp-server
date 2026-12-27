//! Session manager for tracking session state and context pressure.

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use mcp_client::session_scope::KeptScope;
use mcp_client::{
    get_task_mcp_session_id, get_task_session_key, ContextStreamClient, SessionInitParams,
    SessionRefreshHook,
};
use mcp_types::api::Saving;
use mcp_types::{AccountContextSnapshot, AccountModePreference, ExecutionMode};
use mcp_types::{Config, SessionKey};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::warn;
use uuid::Uuid;

use crate::auto_init::WorkspaceMapping;
use crate::save_choice::{Call, Known, SaveChoices};

fn normalize_match_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut suffix = Vec::new();

    loop {
        if let Ok(canonical) = std::fs::canonicalize(&current) {
            let mut normalized = canonical;
            for component in suffix.iter().rev() {
                normalized.push(component);
            }
            return normalized;
        }

        let Some(parent) = current.parent() else {
            return path.to_path_buf();
        };
        if parent == current {
            return path.to_path_buf();
        }

        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        current = parent.to_path_buf();
    }
}

/// Describes a child project detected within a multi-project parent folder.
/// Used by multi-project workspace mode to route operations to the correct project.
#[derive(Debug, Clone)]
pub struct ChildProjectInfo {
    pub project_id: String,
    pub name: String,
    pub path: String,
}

/// Relation type between the active folder and another project in the workspace graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectRelationKind {
    Current,
    Parent,
    Child,
    Sibling,
}

impl ProjectRelationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Parent => "parent",
            Self::Child => "child",
            Self::Sibling => "sibling",
        }
    }
}

/// Unified relationship record for parent/child/sibling/current project routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedProjectInfo {
    pub project_id: String,
    pub name: String,
    pub path: String,
    pub relation: ProjectRelationKind,
}

/// Estimated tokens per conversation turn for pressure calculation.
const TOKENS_PER_TURN_ESTIMATE: i64 = 800;

/// Context pressure levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureLevel {
    Low,
    Medium,
    High,
    Critical,
}

impl PressureLevel {
    pub fn from_tokens(tokens: i64, threshold: i64) -> Self {
        let ratio = tokens as f64 / threshold as f64;
        if ratio >= 0.9 {
            Self::Critical
        } else if ratio >= 0.75 {
            Self::High
        } else if ratio >= 0.5 {
            Self::Medium
        } else {
            Self::Low
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// Session state.
///
/// A local server that updated itself in the middle of a session also hands it
/// to the new release that goes on in its process
/// ([`SessionManager::resume`]), so a field keeps its name and its meaning. One
/// the other release does not know has its default there.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    /// Session ID
    pub session_id: Option<String>,

    /// The session id the API assigned at init. It differs from `session_id`
    /// when the caller sent none: the server then keeps a random local id,
    /// while snapshots and transcripts are stored under the API's.
    pub api_session_id: Option<String>,

    /// Workspace ID for this session
    pub workspace_id: Option<Uuid>,

    /// Project ID for this session
    pub project_id: Option<Uuid>,

    /// Root folder path
    pub folder_path: Option<String>,

    /// Opaque server-issued handle for the immutable grounding base associated
    /// with the current user/workspace/project scope.  The handle is never
    /// persisted across scope changes and remains isolated by `SessionKey`.
    pub grounding_handle: Option<String>,

    /// Session start time
    pub started_at: DateTime<Utc>,

    /// Number of conversation turns
    pub conversation_turns: i64,

    /// Estimated token count
    pub session_tokens: i64,

    /// Whether session has been initialized
    pub initialized: bool,

    /// Last high pressure timestamp
    pub last_high_pressure_at: Option<DateTime<Utc>>,

    /// Token count at last high pressure
    pub last_high_pressure_tokens: Option<i64>,

    /// Whether context was restored post-compaction
    pub context_restored: bool,

    /// What people said about saving their conversations.
    pub save_choices: SaveChoices,

    /// Where releases before 1.0.220 kept one such word for the whole process.
    /// [`SessionManager::resume`] takes it over from them.
    #[serde(skip_serializing)]
    pub transcript_capture_enabled: Option<bool>,

    /// Default search mode setting from configuration
    pub default_search_mode: Option<String>,

    /// Related projects detected for the active folder.
    /// Key is usually folder name and value captures relation type and routing metadata.
    pub project_relations: HashMap<String, RelatedProjectInfo>,

    /// Legacy hosted-provider capabilities from the server's
    /// `SessionInitResponse.atlas_remote_layer` compatibility block. `None`
    /// means the block was omitted or could not be parsed.
    pub atlas_remote_capabilities: Option<mcp_types::atlas_layer::AtlasRemoteCapabilities>,

    /// Persisted team/personal/auto preference for this session bucket.
    pub account_mode_preference: AccountModePreference,

    /// Resolved execution mode after precedence rules.
    pub active_execution_mode: ExecutionMode,

    /// Latest account context from API or fallback.
    pub account_context: Option<AccountContextSnapshot>,

    /// When true, team-specific assumptions were disabled due to account mismatch.
    pub team_context_degraded: bool,

    /// User id from last successful account context refresh (mismatch detection).
    pub last_account_user_id: Option<Uuid>,

    /// Registered coordination agent id for this session (Coordination v3).
    pub coordination_agent_id: Option<String>,

    /// Explicit human title set for this session (e.g. `"Lead Architect"`).
    pub agent_title: Option<String>,

    /// Canonical role slug set for this session (e.g. `"architect"`).
    pub agent_role: Option<String>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            session_id: None,
            api_session_id: None,
            workspace_id: None,
            project_id: None,
            folder_path: None,
            grounding_handle: None,
            started_at: Utc::now(),
            conversation_turns: 0,
            session_tokens: 0,
            initialized: false,
            last_high_pressure_at: None,
            last_high_pressure_tokens: None,
            context_restored: false,
            save_choices: SaveChoices::default(),
            transcript_capture_enabled: None,
            default_search_mode: None,
            project_relations: HashMap::new(),
            atlas_remote_capabilities: None,
            account_mode_preference: AccountModePreference::Auto,
            active_execution_mode: ExecutionMode::Personal,
            account_context: None,
            team_context_degraded: false,
            last_account_user_id: None,
            coordination_agent_id: None,
            agent_title: None,
            agent_role: None,
        }
    }
}

/// Runs `work` on the conversation of a call that names the session `named`,
/// or none: then it goes by the session's own id, or by the transport's.
fn with_call<T>(state: &SessionState, named: Option<&str>, work: impl FnOnce(Call<'_>) -> T) -> T {
    let transport = get_task_mcp_session_id();
    let own: Vec<&str> = [&state.session_id, &transport, &state.api_session_id]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect();
    let named = named.map(str::trim).filter(|id| !id.is_empty());
    work(Call {
        id: named.or(own.first().copied()).unwrap_or_default(),
        named: named.is_some(),
        own: &own,
    })
}

impl SessionState {
    /// Get total estimated tokens including conversation turns.
    pub fn total_tokens(&self) -> i64 {
        let turn_estimate = self.conversation_turns * TOKENS_PER_TURN_ESTIMATE;
        self.session_tokens + turn_estimate
    }

    /// Mark high context pressure.
    pub fn mark_high_pressure(&mut self) {
        self.mark_high_pressure_with_tokens(self.total_tokens());
    }

    /// Mark high context pressure using a caller-provided token estimate.
    pub fn mark_high_pressure_with_tokens(&mut self, tokens: i64) {
        self.last_high_pressure_at = Some(Utc::now());
        self.last_high_pressure_tokens = Some(tokens.max(0));
        self.context_restored = false;
    }

    /// Check if we should restore context post-compaction.
    pub fn should_restore_post_compact(&self) -> bool {
        self.should_restore_post_compact_for_tokens(self.total_tokens())
    }

    /// Check if we should restore context against a caller-provided
    /// post-compaction token estimate.
    pub fn should_restore_post_compact_for_tokens(&self, current_tokens: i64) -> bool {
        if self.context_restored {
            return false;
        }

        let Some(high_pressure_at) = self.last_high_pressure_at else {
            return false;
        };

        // Too old (more than 10 minutes)
        let elapsed = Utc::now().signed_duration_since(high_pressure_at);
        if elapsed.num_minutes() > 10 {
            return false;
        }

        let Some(high_tokens) = self.last_high_pressure_tokens else {
            return false;
        };

        let current_tokens = current_tokens.max(0);
        let token_drop = high_tokens - current_tokens;

        // Context drop detected: current tokens low and significant drop
        current_tokens < 10_000 && token_drop > (high_tokens / 2)
    }
}

/// Cached workspace mapping with TTL.
#[derive(Clone)]
struct CachedMapping {
    mapping: WorkspaceMapping,
    folder_path: String,
    cached_at: DateTime<Utc>,
}

/// TTL for cached workspace mappings (5 minutes).
const WORKSPACE_CACHE_TTL_SECS: i64 = 300;

/// The most callers' sessions one process keeps in memory. A gateway sees a
/// new one for every session of every caller, accepted by the API or not, and
/// none says when it ends.
const MAX_SESSION_BUCKETS: usize = 20_000;

/// A session id this process gave out at `initialize`.
struct OpenedSession {
    /// Whether the API was seen to accept who opened it.
    accepted: bool,
    /// Whether the session had a scope since.
    scoped: bool,
    opened_at: u64,
}

/// What one caller's session keeps in this process.
struct SessionBucket {
    state: Arc<RwLock<SessionState>>,
    cached_workspace: Arc<RwLock<Option<CachedMapping>>>,
    /// The manager's clock when the bucket was last read or written.
    used_at: AtomicU64,
    /// What the API was given of the session's scope. Held while it is given,
    /// so that the last one given is the last one the session had.
    kept: tokio::sync::Mutex<KeptInApi>,
}

#[derive(Default)]
struct KeptInApi {
    scope: Option<(KeptScope, Instant)>,
    /// Not tried again before, after the API could not take it.
    retry_at: Option<Instant>,
}

/// How long the API is not asked again for a session's scope after it had none
/// or could not say, and is not given one again after it could not take it.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(5);
/// How long nothing is asked or given under a credential the API refused, and
/// nothing given to an API without the route.
const REFUSED_FOR: Duration = Duration::from_secs(60);
/// A scope is given again after this long: the API keeps it for 48 hours.
const KEEP_AGAIN_AFTER: Duration = Duration::from_secs(12 * 60 * 60);
/// The longest a call waits for its session's scope.
const RESTORE_WAIT: Duration = Duration::from_secs(2);
/// The most questions for a scope on their way at once.
const MAX_RESTORES_AT_ONCE: usize = 64;

/// What this process asked the API of the scopes of sessions new to it.
struct Restores {
    /// One question at a time for a session, and when it may be asked again.
    asked: std::sync::Mutex<HashMap<SessionKey, Arc<tokio::sync::Mutex<Option<Instant>>>>>,
    /// Credentials the API refused, by their digest, and until when.
    refused: std::sync::Mutex<HashMap<[u8; 32], Instant>>,
    /// Until when the API is taken to have no route to give a scope to.
    no_route: std::sync::Mutex<Option<Instant>>,
    at_once: tokio::sync::Semaphore,
}

impl Default for Restores {
    fn default() -> Self {
        Self {
            asked: Default::default(),
            refused: Default::default(),
            no_route: Default::default(),
            at_once: tokio::sync::Semaphore::new(MAX_RESTORES_AT_ONCE),
        }
    }
}

fn unpoisoned<T>(lock: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Restores {
    fn question(&self, key: &SessionKey, room: usize) -> Arc<tokio::sync::Mutex<Option<Instant>>> {
        let mut asked = unpoisoned(&self.asked);
        if asked.len() >= room && !asked.contains_key(key) {
            let now = Instant::now();
            // What is being asked stays; then all of the past goes.
            asked.retain(|_, question| {
                question
                    .try_lock()
                    .map_or(true, |until| until.is_some_and(|until| now < until))
            });
            if asked.len() >= room {
                asked.retain(|_, question| Arc::strong_count(question) > 1);
            }
        }
        asked.entry(key.clone()).or_default().clone()
    }

    fn is_refused(&self, credential: &[u8; 32]) -> bool {
        unpoisoned(&self.refused)
            .get(credential)
            .is_some_and(|until| Instant::now() < *until)
    }

    fn note_refused(&self, credential: [u8; 32], room: usize) {
        let now = Instant::now();
        let mut refused = unpoisoned(&self.refused);
        if refused.len() >= room {
            refused.retain(|_, until| now < *until);
            if refused.len() >= room {
                refused.clear();
            }
        }
        refused.insert(credential, now + REFUSED_FOR);
    }
}

impl SessionBucket {
    fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(SessionState::default())),
            cached_workspace: Arc::new(RwLock::new(None)),
            used_at: AtomicU64::new(0),
            kept: Default::default(),
        }
    }

    /// Whether a call holds the bucket now: what it writes would be lost.
    fn in_use(&self) -> bool {
        Arc::strong_count(&self.state) > 1 || Arc::strong_count(&self.cached_workspace) > 1
    }

    fn initialized(&self) -> bool {
        self.state
            .try_read()
            .map_or(true, |state| state.initialized)
    }
}

/// How long what an automatic session start found is given to later calls.
const KEEP_START_FOR: Duration = Duration::from_secs(10 * 60);

/// How long after an automatic start that could not reach the API the next
/// tool calls skip theirs, instead of each paying its retries again (#320).
const START_UNREACHABLE_BACKOFF: Duration = Duration::from_secs(30);

/// What decides what an automatic session start finds: with the same basis a
/// new one would find the same.
#[derive(PartialEq)]
struct StartBasis {
    /// The client's own id of the session the call came from
    /// ([`host_session_id`]).
    host: Option<String>,
    folder_path: Option<String>,
    /// The workspace and project the folder's files link it to.
    linked: Option<(Uuid, Option<Uuid>)>,
    default_workspace_id: Option<Uuid>,
    default_project_id: Option<Uuid>,
    api_url: String,
    api_key: Option<String>,
    jwt: Option<String>,
}

/// What the last automatic session start of this process found.
struct KeptStart {
    basis: StartBasis,
    state: SessionState,
    cached_workspace: Option<CachedMapping>,
    at: Instant,
}

/// The session that the calls of a client belong to
/// ([`SessionManager::note_conversation`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    /// The client's own id of the session, where it is known
    /// ([`host_session_id`]).
    host: Option<String>,
    session_id: String,
}

/// The session the call in hand comes from, as its client names it.
fn host_session_id() -> Option<String> {
    mcp_client::host_session::current().map(|host| host.id)
}

/// Session manager for tracking session state.
///
/// **Multi-tenant isolation contract.** Every mutable piece of session
/// state is partitioned by [`SessionKey`] — derived from the authenticated
/// subject by the HTTP transport and propagated through tokio task-local
/// storage. A caller reading `state()` / `update_scope()` / any of the
/// other methods below only ever sees its own bucket; two callers sharing
/// the same MCP server process can never observe each other's folder_path,
/// workspace_id, project_id, or cached workspace mapping.
///
/// The HTTP and stdio transports both install an explicit task-local key.
/// Legacy direct callers without one still use the local state bucket for API
/// compatibility, but caller-sensitive cache code independently fails closed
/// when the task-local marker is absent.
#[derive(Clone)]
pub struct SessionManager {
    /// Per-subject session state and workspace-mapping cache. The DashMap
    /// keeps per-key locks independent so contention stays local to a single
    /// caller.
    buckets: Arc<DashMap<SessionKey, Arc<SessionBucket>>>,
    /// The most buckets kept ([`MAX_SESSION_BUCKETS`]).
    max_buckets: usize,
    /// Counts bucket reads and writes, to tell which was used longest ago.
    clock: Arc<AtomicU64>,
    /// The session ids given out here, as many as there are buckets.
    opened: Arc<std::sync::Mutex<HashMap<String, OpenedSession>>>,
    restores: Arc<Restores>,
    /// See [`Self::keep_start`]. Only the stdio transport uses it: one
    /// process, one person.
    start: Arc<std::sync::Mutex<Option<KeptStart>>>,
    /// See [`Self::note_conversation`]. Only the stdio transport uses it.
    conversation: Arc<std::sync::Mutex<Option<Conversation>>>,
    /// When an automatic session start last could not reach the API.
    start_unreachable_at: Arc<std::sync::Mutex<Option<Instant>>>,
    client: ContextStreamClient,
    #[allow(dead_code)]
    config: Arc<RwLock<Config>>,
}

impl SessionManager {
    /// Create a new session manager.
    pub fn new(client: ContextStreamClient, config: Config) -> Self {
        Self {
            buckets: Arc::new(DashMap::new()),
            max_buckets: MAX_SESSION_BUCKETS,
            clock: Arc::default(),
            opened: Arc::default(),
            restores: Arc::default(),
            start: Arc::default(),
            conversation: Arc::default(),
            start_unreachable_at: Arc::default(),
            client,
            config: Arc::new(RwLock::new(config)),
        }
    }

    /// Discard a request-scoped state bucket after a stateless transport call.
    ///
    /// Callers must only pass keys that are unique to one completed request;
    /// persistent stdio and initialize-era HTTP keys intentionally remain in
    /// the manager. Removing the bucket prevents modern round-robin traffic
    /// from accumulating hidden session state.
    pub fn discard_transient_state(&self, key: &SessionKey) -> bool {
        self.buckets.remove(key).is_some()
    }

    async fn start_basis(&self, folder_path: Option<&str>) -> StartBasis {
        let linked = match folder_path {
            Some(folder) => crate::auto_init::resolve_workspace(folder)
                .await
                .map(|mapping| (mapping.workspace_id, mapping.project_id)),
            None => None,
        };
        let config = self.client.config().await;
        StartBasis {
            host: host_session_id(),
            folder_path: folder_path.map(str::to_string),
            linked,
            default_workspace_id: config.default_workspace_id,
            default_project_id: config.default_project_id,
            api_url: config.api_url.clone(),
            api_key: config.api_key.clone(),
            jwt: config.jwt.clone(),
        }
    }

    /// Keeps what the automatic session start of the current call found, for
    /// the calls after it. Over MCP 2026-07-28 every call has a session state
    /// of its own that is discarded with it, so each one started a session
    /// before it did its work: a dozen requests and seconds of waiting, on
    /// every call of an agent. What a call itself changes is not kept: this is
    /// taken right after the start, before the tool runs.
    ///
    /// Only for a transport that serves one person per process (stdio).
    pub async fn keep_start(&self, folder_path: Option<&str>) {
        let basis = self.start_basis(folder_path).await;
        let state = self.state().await;
        let cached_workspace = self.cached_workspace_for_current().read().await.clone();
        let kept = state.initialized.then(|| KeptStart {
            basis,
            state,
            cached_workspace,
            at: Instant::now(),
        });
        *unpoisoned(&self.start) = kept;
    }

    /// Gives the current call what the last automatic start found, when a new
    /// one would find the same: the folder and its link, the default scope and
    /// the credential have not changed, and it is not older than
    /// [`KEEP_START_FOR`]. Answers whether it did.
    pub async fn take_up_start(&self, folder_path: Option<&str>) -> bool {
        if unpoisoned(&self.start).is_none() {
            return false;
        }
        let basis = self.start_basis(folder_path).await;
        let Some((state, cached_workspace)) = unpoisoned(&self.start)
            .as_ref()
            .filter(|kept| kept.basis == basis && kept.at.elapsed() < KEEP_START_FOR)
            .map(|kept| (kept.state.clone(), kept.cached_workspace.clone()))
        else {
            return false;
        };
        *self.state_for_current().write().await = state;
        *self.cached_workspace_for_current().write().await = cached_workspace;
        true
    }

    /// The call in hand belongs to the session `named`, else to the one the
    /// API gave its state: what `init` opened, or an automatic start. Later
    /// automatic starts go on with it ([`Self::conversation`]). An id that
    /// this process made up itself is no session of the API's.
    ///
    /// Over MCP 2026-07-28 no state lasts from one call to the next, and each
    /// automatic start opened a session of its own. The API heard of one
    /// agent under more and more ids, and each that nothing tied to the
    /// others stood on the Agent Hub as another agent.
    ///
    /// Only for a transport that serves one person per process (stdio).
    pub async fn note_conversation(&self, named: Option<&str>) {
        let session_id = match named.map(str::trim).filter(|id| !id.is_empty()) {
            Some(named) => Some(named.to_string()),
            None => self.state().await.api_session_id,
        };
        let Some(session_id) = session_id.filter(|id| id.len() <= 255) else {
            return;
        };
        let host = host_session_id();
        // What the last automatic start found is given on under this id.
        if let Some(kept) = unpoisoned(&self.start)
            .as_mut()
            .filter(|kept| kept.basis.host == host)
        {
            kept.state.session_id = Some(session_id.clone());
            kept.state.api_session_id = Some(session_id.clone());
        }
        *unpoisoned(&self.conversation) = Some(Conversation { host, session_id });
    }

    /// The session an automatic start goes on with: the one the last call
    /// belonged to. `None` before any, and when the client is in another
    /// session of its own since, as Claude Code is after `/clear`.
    pub fn conversation(&self) -> Option<String> {
        let host = host_session_id();
        unpoisoned(&self.conversation)
            .as_ref()
            .filter(|known| known.host == host)
            .map(|known| known.session_id.clone())
    }

    /// What [`Self::conversation`] rests on, for the program that takes over
    /// from this one.
    pub fn kept_conversation(&self) -> Option<Conversation> {
        unpoisoned(&self.conversation).clone()
    }

    /// Go on with the conversation of the program this one took over from.
    pub fn resume_conversation(&self, conversation: Conversation) {
        *unpoisoned(&self.conversation) = Some(conversation);
    }

    /// Whether an automatic session start reached the API.
    pub fn note_start_reached(&self, reached: bool) {
        *unpoisoned(&self.start_unreachable_at) = (!reached).then(Instant::now);
    }

    /// Whether one could not in the last [`START_UNREACHABLE_BACKOFF`].
    pub fn start_recently_unreachable(&self) -> bool {
        unpoisoned(&self.start_unreachable_at)
            .is_some_and(|at| at.elapsed() < START_UNREACHABLE_BACKOFF)
    }

    /// The next call starts a session of its own again.
    pub fn forget_start(&self) {
        *unpoisoned(&self.start) = None;
    }

    /// After a call that failed although the API refused nothing, such as one
    /// with a wrong argument: what was kept stays when it holds a workspace
    /// and a project. Without them the next call looks again, because the
    /// person may just have made the one that was missing.
    pub fn forget_start_without_scope(&self) {
        let mut start = unpoisoned(&self.start);
        let complete = start
            .as_ref()
            .is_some_and(|KeptStart { state, basis, .. }| {
                (state.workspace_id.or(basis.default_workspace_id)).is_some()
                    && (state.project_id.or(basis.default_project_id)).is_some()
            });
        if !complete {
            *start = None;
        }
    }

    /// How many callers' sessions this process keeps.
    pub fn session_count(&self) -> usize {
        self.buckets.len()
    }

    /// Whether this process keeps a session under `key`.
    pub fn has_session(&self, key: &SessionKey) -> bool {
        self.buckets.contains_key(key)
    }

    /// The bucket under `key`, when its session has resolved a scope, and when
    /// that session began.
    async fn scoped_bucket(&self, key: &SessionKey) -> Option<(Arc<SessionBucket>, DateTime<Utc>)> {
        let bucket = self.buckets.get(key).map(|entry| entry.value().clone())?;
        let (scoped, began) = {
            let state = bucket.state.read().await;
            (state.initialized, state.started_at)
        };
        scoped.then_some((bucket, began))
    }

    /// Whether the session under `key` has resolved a scope.
    pub async fn has_scoped_session(&self, key: &SessionKey) -> bool {
        self.scoped_bucket(key).await.is_some()
    }

    fn opened(&self) -> std::sync::MutexGuard<'_, HashMap<String, OpenedSession>> {
        self.opened
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// This process answered `initialize` with `session_id`, for a caller the
    /// API was seen to accept, or not (`accepted`). When there is no room, the
    /// ones of callers it did not accept are forgotten first, then the oldest.
    pub fn note_opened(&self, session_id: &str, accepted: bool) {
        let opened_at = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut opened = self.opened();
        if opened.len() >= self.max_buckets {
            let mut ids: Vec<(bool, u64, String)> = opened
                .iter()
                .map(|(id, session)| (session.accepted, session.opened_at, id.clone()))
                .collect();
            ids.sort_unstable();
            for (_, _, id) in ids.into_iter().take((self.max_buckets / 10).max(1)) {
                opened.remove(&id);
            }
        }
        opened.insert(
            session_id.to_string(),
            OpenedSession {
                accepted,
                scoped: false,
                opened_at,
            },
        );
    }

    /// Whether this process knows where the session `session_id`, kept under
    /// `key`, saves: it has a scope here, or it was opened here and never had
    /// one, which leaves it the account's default workspace. One that had a
    /// scope and now shows none has lost it.
    pub async fn knows_scope_of(&self, session_id: &str, key: &SessionKey) -> bool {
        let scoped = self.has_scoped_session(key).await;
        let mut opened = self.opened();
        let Some(session) = opened.get_mut(session_id) else {
            return scoped;
        };
        session.scoped |= scoped;
        scoped || !session.scoped
    }

    /// Gives the session the request in hand names the scope it had at the
    /// process that answered it before, when this one does not know it. The
    /// API is asked under the caller's own credential, and it keeps scopes by
    /// that credential's user, so nobody is given another account's.
    ///
    /// Calls that come together wait for one question. Where the API has no
    /// scope, or does not say in [`RESTORE_WAIT`], the session stays unknown.
    ///
    /// Answers what came of it, in a word for a count, when this call is the
    /// one that asked: `restored`, `none` (the API has no scope) or `failed`.
    /// A call that gave up waiting is `late`.
    pub async fn restore_scope(&self) -> Option<&'static str> {
        let session = mcp_client::session_scope::current().filter(|s| s.is_unknown())?;
        let key = get_task_session_key()?;
        let question = self.restores.question(&key, self.max_buckets);
        let restored = tokio::time::timeout(RESTORE_WAIT, async {
            let mut not_before = question.lock().await;
            // Another call restored it, or ran `init`.
            if self.has_scoped_session(&key).await {
                return (true, None);
            }
            if not_before.is_some_and(|until| Instant::now() < until) {
                return (false, None);
            }
            let Some(credential) = self.client.credential_fingerprint().await else {
                return (false, None);
            };
            if self.restores.is_refused(&credential) {
                return (false, None);
            }
            // After a restart everybody asks at once: they queue, no longer than
            // any call waits.
            let _permit = self.restores.at_once.acquire().await;
            let (pause, outcome) = match self.client.kept_session_scope(session.id()).await {
                Ok(Some(scope)) => {
                    self.take_scope(session.id(), scope).await;
                    return (true, Some("restored"));
                }
                Ok(None) => (ASK_AGAIN_AFTER, "none"),
                Err(error) => {
                    tracing::debug!("a session's scope was not restored: {error}");
                    if matches!(error, mcp_types::Error::Http { status: 401, .. }) {
                        self.restores.note_refused(credential, self.max_buckets);
                        (REFUSED_FOR, "failed")
                    } else {
                        (ASK_AGAIN_AFTER, "failed")
                    }
                }
            };
            *not_before = Some(Instant::now() + pause);
            (false, Some(outcome))
        })
        .await;
        let (known, outcome) = restored.unwrap_or((false, Some("late")));
        if known {
            session.now_known();
        }
        outcome
    }

    /// The current session goes on with `scope`, as after an `init` that
    /// resolved it. One that ran meanwhile is not undone.
    async fn take_scope(&self, session_id: &str, scope: KeptScope) {
        let bucket = self.with_current_bucket(Arc::clone);
        let mut kept = bucket.kept.lock().await;
        let mut state = bucket.state.write().await;
        if state.initialized {
            return;
        }
        state.workspace_id = scope.workspace_id;
        state.project_id = scope.project_id;
        state.session_id = Some(session_id.to_string());
        state.started_at = Utc::now();
        state.initialized = true;
        kept.scope = Some((scope, Instant::now()));
    }

    /// Gives the API the scope the session the request in hand names has now,
    /// when it has another one than the API was given: whichever call moved it.
    /// Returns once the API has it, so that the caller is not told of a move
    /// that the next process would not know.
    pub async fn keep_scope(&self) {
        let (Some(session), Some(key)) =
            (mcp_client::session_scope::current(), get_task_session_key())
        else {
            return;
        };
        let Some(bucket) = self.buckets.get(&key).map(|entry| entry.value().clone()) else {
            return;
        };
        let mut kept = bucket.kept.lock().await;
        let scope = {
            let state = bucket.state.read().await;
            KeptScope {
                workspace_id: state.workspace_id,
                project_id: state.project_id.filter(|_| state.workspace_id.is_some()),
            }
        };
        let now = Instant::now();
        let up_to_date = match kept.scope {
            Some((given, at)) => given == scope && now.duration_since(at) < KEEP_AGAIN_AFTER,
            None => scope.workspace_id.is_none(),
        };
        if up_to_date
            || kept.retry_at.is_some_and(|at| now < at)
            || unpoisoned(&self.restores.no_route).is_some_and(|until| now < until)
        {
            return;
        }
        let Some(credential) = self.client.credential_fingerprint().await else {
            return;
        };
        if self.restores.is_refused(&credential) {
            return;
        }
        match self.client.keep_session_scope(session.id(), scope).await {
            // Refused for this scope: the API has dropped the one before.
            Ok(()) | Err(mcp_types::Error::Http { status: 403, .. }) => {
                kept.scope = Some((scope, now));
                kept.retry_at = None;
            }
            Err(error) => {
                tracing::debug!("a session's scope was not kept: {error}");
                match error {
                    mcp_types::Error::Http { status: 401, .. } => {
                        self.restores.note_refused(credential, self.max_buckets);
                    }
                    mcp_types::Error::Http {
                        status: 404 | 405, ..
                    } => {
                        *unpoisoned(&self.restores.no_route) = Some(now + REFUSED_FOR);
                    }
                    _ => kept.retry_at = Some(Instant::now() + ASK_AGAIN_AFTER),
                }
            }
        }
    }

    /// From now on `to` opens the session under `from` as well. Where `to` has
    /// one of its own, the one that began last is kept under it. A session
    /// without a scope is not worth keeping and moves nowhere. `from` keeps
    /// working, for the calls that are running under it.
    ///
    /// Callers must know that both keys are one caller's.
    pub async fn share_session(&self, from: &SessionKey, to: &SessionKey) {
        let Some((bucket, began)) = self.scoped_bucket(from).await else {
            return;
        };
        if let Some((kept, kept_began)) = self.scoped_bucket(to).await {
            if Arc::ptr_eq(&kept, &bucket) || kept_began >= began {
                return;
            }
        }
        if self.buckets.len() >= self.max_buckets && !self.buckets.contains_key(to) {
            self.make_room();
        }
        self.buckets.insert(to.clone(), bucket);
    }

    /// The bucket of the current request, made when the caller hasn't been
    /// seen before. The bucket key comes from the tokio task-local set by HTTP
    /// or stdio. Legacy direct library callers fall back to
    /// `SessionKey::Local`; cache eligibility never infers stdio from that
    /// absence.
    fn with_current_bucket<T>(&self, read: impl FnOnce(&Arc<SessionBucket>) -> T) -> T {
        let key = get_task_session_key().unwrap_or(SessionKey::Local);
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        if self.buckets.len() >= self.max_buckets && !self.buckets.contains_key(&key) {
            self.make_room();
        }
        let bucket = self
            .buckets
            .entry(key)
            .or_insert_with(|| Arc::new(SessionBucket::new()));
        bucket.used_at.store(now, Ordering::Relaxed);
        read(&bucket)
    }

    /// Drops a tenth of the buckets: first those of sessions that never
    /// resolved a scope (all a caller the API refuses can make), then the ones
    /// used longest ago. A session that comes back starts over, as it does on
    /// another gateway process. The process's own bucket and one a call holds
    /// stay.
    fn make_room(&self) {
        let mut idle: Vec<(bool, u64, SessionKey)> = self
            .buckets
            .iter()
            .filter(|entry| *entry.key() != SessionKey::Local && !entry.value().in_use())
            .map(|entry| {
                (
                    entry.value().initialized(),
                    entry.value().used_at.load(Ordering::Relaxed),
                    entry.key().clone(),
                )
            })
            .collect();
        idle.sort_unstable_by_key(|(initialized, used_at, _)| (*initialized, *used_at));
        for (_, _, key) in idle.into_iter().take((self.max_buckets / 10).max(1)) {
            self.buckets.remove_if(&key, |_, bucket| !bucket.in_use());
        }
    }

    /// The session state of the current request.
    fn state_for_current(&self) -> Arc<RwLock<SessionState>> {
        self.with_current_bucket(|bucket| bucket.state.clone())
    }

    /// Same shape as [`state_for_current`] for the workspace cache.
    fn cached_workspace_for_current(&self) -> Arc<RwLock<Option<CachedMapping>>> {
        self.with_current_bucket(|bucket| bucket.cached_workspace.clone())
    }

    /// Register the session refresh hook on the client so that 403 workspace
    /// errors automatically trigger a session re-init and retry.
    /// Call this once after creating the SessionManager.
    pub async fn register_session_refresh_hook(self: &Arc<Self>) {
        let session_weak = Arc::downgrade(self);
        let hook: SessionRefreshHook = Arc::new(move || {
            let session_weak = session_weak.clone();
            Box::pin(async move {
                let Some(session) = session_weak.upgrade() else {
                    return false;
                };
                session.forget_start();
                // The refresh hook fires on the same task as the original
                // tool call, so the TASK_SESSION_KEY task-local (and
                // TASK_AUTH_OVERRIDE) are already set — we'll end up in
                // the right per-subject bucket below. If we somehow fire
                // outside a request scope we land in the Local bucket,
                // which only contains CLI state and is safe to refresh.
                let state_handle = session.state_for_current();
                let state = state_handle.read().await;
                let workspace_id = state.workspace_id;
                let project_id = state.project_id;
                let folder_path = state.folder_path.clone();
                drop(state);

                if workspace_id.is_none() {
                    warn!("[session-refresh] no workspace_id in session state, cannot refresh");
                    return false;
                }

                let params = SessionInitParams {
                    workspace_id,
                    project_id,
                    repository_url: folder_path.as_deref().and_then(|folder_path| {
                        crate::current_repository_canonical_url(folder_path)
                            .ok()
                            .flatten()
                    }),
                    folder_path,
                    ..Default::default()
                };

                match session.client.session_init_quick(params).await {
                    Ok(result) => {
                        let grounding_handle = result
                            .get("grounding_handle")
                            .and_then(|value| value.as_str())
                            .map(str::to_string);
                        session.set_grounding_handle(grounding_handle).await;
                        // Re-set client defaults from the (possibly updated) state
                        session.client.set_defaults(workspace_id, project_id).await;
                        warn!("[session-refresh] re-init succeeded");
                        true
                    }
                    Err(e) => {
                        warn!("[session-refresh] re-init failed: {}", e);
                        false
                    }
                }
            })
        });

        self.client.set_session_refresh_hook(hook).await;
    }

    /// Get the current session state.
    pub async fn state(&self) -> SessionState {
        self.state_for_current().read().await.clone()
    }

    /// Update the legacy hosted-provider capability snapshot after a
    /// `session_init` response is parsed.
    pub async fn set_atlas_remote_capabilities(
        &self,
        capabilities: Option<mcp_types::atlas_layer::AtlasRemoteCapabilities>,
    ) {
        let handle = self.state_for_current();
        handle.write().await.atlas_remote_capabilities = capabilities;
    }

    /// Update account mode preference (persisted for session bucket).
    pub async fn set_account_mode_preference(&self, preference: AccountModePreference) {
        let handle = self.state_for_current();
        handle.write().await.account_mode_preference = preference;
    }

    /// Apply resolved execution mode + account context snapshot.
    pub async fn set_account_execution_state(
        &self,
        preference: AccountModePreference,
        execution_mode: ExecutionMode,
        account_context: Option<AccountContextSnapshot>,
        team_context_degraded: bool,
    ) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.account_mode_preference = preference;
        state.active_execution_mode = execution_mode;
        if let Some(ref ctx) = account_context {
            state.last_account_user_id = ctx.user_id;
        }
        state.account_context = account_context;
        state.team_context_degraded = team_context_degraded;
    }

    /// Clear team-context degradation after account/context is healthy again.
    pub async fn clear_team_context_degradation(&self) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.team_context_degraded = false;
    }

    /// Mark team context degraded (account switch safety).
    pub async fn degrade_team_context(&self, reason: &str) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.team_context_degraded = true;
        state.active_execution_mode = ExecutionMode::Personal;
        if let Some(ref mut ctx) = state.account_context {
            ctx.has_team_membership = false;
            ctx.selected_context = "personal".to_string();
        }
        warn!("Team context degraded: {}", reason);
    }

    /// Current resolved execution mode.
    pub async fn active_execution_mode(&self) -> ExecutionMode {
        self.state_for_current().read().await.active_execution_mode
    }

    /// Whether team features should be active for tool gating.
    pub async fn team_features_enabled(&self) -> bool {
        let handle = self.state_for_current();
        let state = handle.read().await;
        if state.team_context_degraded {
            return false;
        }
        state
            .account_context
            .as_ref()
            .map(|ctx| ctx.team_features_available())
            .unwrap_or(false)
            && matches!(state.active_execution_mode, ExecutionMode::Team)
    }

    /// Check persisted account metadata against freshly fetched context.
    pub async fn detect_account_mismatch(&self, fresh: &AccountContextSnapshot) -> bool {
        let handle = self.state_for_current();
        let state = handle.read().await;
        if let (Some(prev), Some(next)) = (state.last_account_user_id, fresh.user_id) {
            if prev != next {
                return true;
            }
        }
        if state.team_context_degraded {
            return false;
        }
        if let Some(ref prev_ctx) = state.account_context {
            if prev_ctx.team_features_available()
                && !fresh.team_features_available()
                && matches!(state.active_execution_mode, ExecutionMode::Team)
            {
                return true;
            }
        }
        false
    }

    /// Check if session is initialized.
    pub async fn is_initialized(&self) -> bool {
        self.state_for_current().read().await.initialized
    }

    /// Initialize the session.
    pub async fn initialize(
        &self,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        folder_path: Option<String>,
        default_search_mode: Option<String>,
    ) {
        self.initialize_with_session_id(
            workspace_id,
            project_id,
            folder_path,
            default_search_mode,
            None,
        )
        .await;
    }

    /// Initialize the session while preserving a caller- or transport-issued
    /// durable identity.
    ///
    /// Hosted MCP requests may land on different gateway processes. Keeping
    /// the same id that was sent to `/session/init` lets later context/search
    /// requests rehydrate the server-side scope instead of silently switching
    /// to a process-local random UUID. Local/direct callers retain the legacy
    /// random UUID fallback.
    pub async fn initialize_with_session_id(
        &self,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        folder_path: Option<String>,
        default_search_mode: Option<String>,
        session_id: Option<String>,
    ) {
        self.initialize_named_or_given(
            workspace_id,
            project_id,
            folder_path,
            default_search_mode,
            session_id,
            None,
        )
        .await;
    }

    /// [`Self::initialize_with_session_id`] for an `init` that named
    /// `session_id`, or that named none and was `given` one by the API.
    ///
    /// The choice whether to save a conversation holds until it ends, and an
    /// `init` need not begin a new one: agents call it again after a
    /// compaction. One that names the session it is in changes nothing about
    /// the choice. One that names none may be either, so "do not save" counts
    /// for the new id too, until somebody says otherwise. Only another
    /// session's id begins a new one.
    pub async fn initialize_named_or_given(
        &self,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        folder_path: Option<String>,
        default_search_mode: Option<String>,
        session_id: Option<String>,
        given: Option<String>,
    ) {
        let not_blank = |id: String| {
            let trimmed = id.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        let named = session_id
            .and_then(not_blank)
            .or_else(get_task_mcp_session_id);
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        if let Some(id) = &named {
            // `init` shows the API's id, so an agent may name the session by it.
            let own = [state.session_id.clone(), state.api_session_id.clone()];
            let own: Vec<&str> = own.iter().flatten().map(String::as_str).collect();
            if own.contains(&id.as_str()) {
                let call = Call {
                    id,
                    named: true,
                    own: &own,
                };
                state.save_choices.goes_on_as(call, id);
            } else {
                state.save_choices.another_begins();
            }
        }
        let session_id = named
            .or_else(|| given.and_then(not_blank))
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        state.workspace_id = workspace_id;
        state.project_id = project_id;
        state.folder_path = folder_path;
        state.grounding_handle = None;
        state.initialized = true;
        state.started_at = Utc::now();
        state.session_id = Some(session_id);
        state.api_session_id = None;
        state.default_search_mode = default_search_mode;

        // Update client defaults
        drop(state);
        self.client.set_defaults(workspace_id, project_id).await;
    }

    /// Go on with `state`, the session of the program this one took over from:
    /// the client noticed nothing and starts no new session. Everything stays
    /// as it was, unlike with [`Self::initialize_with_session_id`]: also a
    /// person's choice not to save the conversation.
    pub async fn resume(&self, mut state: SessionState) {
        if let Some(save) = state.transcript_capture_enabled.take() {
            if state.save_choices.is_empty() {
                let id = state.session_id.clone().unwrap_or_default();
                state.save_choices.say(&id, save);
            }
        }
        let (workspace_id, project_id) = (state.workspace_id, state.project_id);
        *self.state_for_current().write().await = state;
        self.client.set_defaults(workspace_id, project_id).await;
    }

    /// Update active workspace/project scope without resetting session identity.
    pub async fn update_scope(
        &self,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        folder_path: Option<String>,
    ) {
        let handle = self.state_for_current();
        let (effective_workspace_id, effective_project_id) = {
            let mut state = handle.write().await;
            let previous_scope = (
                state.workspace_id,
                state.project_id,
                state.folder_path.clone(),
            );
            if workspace_id.is_some() {
                state.workspace_id = workspace_id;
            }
            if project_id.is_some() {
                state.project_id = project_id;
            }
            if folder_path.is_some() {
                state.folder_path = folder_path;
            }
            if state.workspace_id.is_some() || state.project_id.is_some() {
                state.initialized = true;
            }
            if previous_scope
                != (
                    state.workspace_id,
                    state.project_id,
                    state.folder_path.clone(),
                )
            {
                state.grounding_handle = None;
            }
            (state.workspace_id, state.project_id)
        };

        self.client
            .set_defaults(effective_workspace_id, effective_project_id)
            .await;
    }

    /// Replace active workspace/project scope exactly, including clearing a
    /// stale folder path when the caller has proven it no longer matches.
    pub async fn replace_scope(
        &self,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        folder_path: Option<String>,
    ) {
        let handle = self.state_for_current();
        {
            let mut state = handle.write().await;
            let scope_changed = state.workspace_id != workspace_id
                || state.project_id != project_id
                || state.folder_path != folder_path;
            state.workspace_id = workspace_id;
            state.project_id = project_id;
            state.folder_path = folder_path;
            if scope_changed {
                state.grounding_handle = None;
            }
            if state.workspace_id.is_some() || state.project_id.is_some() {
                state.initialized = true;
            }
        }

        self.client.set_defaults(workspace_id, project_id).await;
    }

    /// Store the latest server-issued grounding handle for this caller's
    /// current scope. Empty or unreasonably large values are discarded so an
    /// untrusted upstream response cannot turn session state into an unbounded
    /// allocation sink.
    pub async fn set_grounding_handle(&self, grounding_handle: Option<String>) {
        let normalized = grounding_handle.and_then(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() || trimmed.len() > 1024 {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        let handle = self.state_for_current();
        handle.write().await.grounding_handle = normalized;
    }

    /// Record the session id the API returned from init. Empty values, and ones
    /// over the 255 bytes the API accepts, are discarded.
    pub async fn set_api_session_id(&self, session_id: Option<String>) {
        let normalized = session_id.and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty() && trimmed.len() <= 255).then(|| trimmed.to_string())
        });
        let handle = self.state_for_current();
        handle.write().await.api_session_id = normalized;
    }

    /// Record Coordination v3 identity registered for this session so later
    /// check-ins, sends, and inbox calls keep the same agent_id/title/role.
    pub async fn set_coordination_identity(
        &self,
        agent_id: Option<String>,
        title: Option<String>,
        role: Option<String>,
    ) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        if let Some(id) = agent_id.filter(|v| !v.trim().is_empty()) {
            state.coordination_agent_id = Some(id);
        }
        if let Some(t) = title.filter(|v| !v.trim().is_empty()) {
            state.agent_title = Some(t);
        }
        if let Some(r) = role.filter(|v| !v.trim().is_empty()) {
            state.agent_role = Some(r);
        }
    }

    /// Clear cached explicit agent title in session state after `set_title(title="")`
    /// so subsequent check-ins, sends, and mid-run polls do not re-apply the old title.
    pub async fn clear_coordination_title(&self) {
        let handle = self.state_for_current();
        handle.write().await.agent_title = None;
    }

    /// Increment conversation turn count.
    pub async fn increment_turn(&self) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.conversation_turns += 1;
    }

    /// Add to session token count.
    pub async fn add_tokens(&self, tokens: i64) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.session_tokens += tokens;
    }

    /// Get current pressure level.
    pub async fn pressure_level(&self, threshold: i64) -> PressureLevel {
        let handle = self.state_for_current();
        let state = handle.read().await;
        PressureLevel::from_tokens(state.total_tokens(), threshold)
    }

    /// Mark high context pressure.
    pub async fn mark_high_pressure(&self) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.mark_high_pressure();
    }

    /// Mark high context pressure using the token estimate returned by the
    /// context API.
    pub async fn mark_high_pressure_with_tokens(&self, tokens: i64) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.mark_high_pressure_with_tokens(tokens);
    }

    /// Check if we should restore context.
    pub async fn should_restore_context(&self) -> bool {
        let handle = self.state_for_current();
        let state = handle.read().await;
        state.should_restore_post_compact()
    }

    /// Check if we should restore context using a caller-provided token count.
    pub async fn should_restore_context_for_tokens(&self, current_tokens: i64) -> bool {
        let handle = self.state_for_current();
        let state = handle.read().await;
        state.should_restore_post_compact_for_tokens(current_tokens)
    }

    /// Mark context as restored.
    pub async fn mark_context_restored(&self) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.context_restored = true;
        state.last_high_pressure_at = None;
        state.last_high_pressure_tokens = None;
    }

    /// Reset session state.
    pub async fn reset(&self) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        *state = SessionState::default();
    }

    /// What is known about saving the conversation of a call that names the
    /// session `named`, or none.
    pub async fn save_choice(&self, named: Option<&str>) -> Known {
        let state = self.state_for_current();
        let state = state.read().await;
        with_call(&state, named, |call| state.save_choices.known(call))
    }

    /// [`Self::save_choice`] for an `init`. One that names another session
    /// begins another conversation: what was said of the last is not about it.
    pub async fn save_choice_at_init(&self, named: Option<&str>) -> Known {
        match self.save_choice(named).await {
            Known::NotWithAnother if named.is_some() => Known::Nothing,
            known => known,
        }
    }

    /// Whether the conversation of such a call is to be saved: said with it.
    pub async fn say_save_choice(&self, named: Option<&str>, save: bool) {
        let state = self.state_for_current();
        let mut state = state.write().await;
        let id = with_call(&state, named, |call| call.id.to_string());
        state.save_choices.say(&id, save);
    }

    /// The API's answer to such a call, which went out knowing `asked`.
    /// `by_settings` is what holds where nothing was said. Returns what is
    /// known now.
    pub async fn save_choice_answered(
        &self,
        named: Option<&str>,
        asked: Known,
        saving: Option<Saving>,
        by_settings: bool,
    ) -> Known {
        if let Some(saving) = saving {
            let state = self.state_for_current();
            let mut state = state.write().await;
            let mut choices = std::mem::take(&mut state.save_choices);
            with_call(&state, named, |call| {
                choices.answered(call, asked, saving, by_settings);
            });
            state.save_choices = choices;
        }
        self.save_choice(named).await
    }

    /// Get a cached workspace mapping for the given folder path.
    /// Returns the cached mapping if it exists, matches the folder path, and is within TTL.
    pub async fn get_cached_workspace(&self, folder_path: &str) -> Option<WorkspaceMapping> {
        let handle = self.cached_workspace_for_current();
        let cache = handle.read().await;
        if let Some(ref cached) = *cache {
            if cached.folder_path == folder_path {
                let elapsed = Utc::now().signed_duration_since(cached.cached_at);
                if elapsed.num_seconds() < WORKSPACE_CACHE_TTL_SECS {
                    return Some(cached.mapping.clone());
                }
            }
        }
        None
    }

    /// Cache a workspace mapping for the given folder path.
    pub async fn set_cached_workspace(&self, folder_path: &str, mapping: WorkspaceMapping) {
        let handle = self.cached_workspace_for_current();
        let mut cache = handle.write().await;
        *cache = Some(CachedMapping {
            mapping,
            folder_path: folder_path.to_string(),
            cached_at: Utc::now(),
        });
    }

    /// Clear the cached workspace mapping (e.g., on force re-init).
    pub async fn clear_cached_workspace(&self) {
        let handle = self.cached_workspace_for_current();
        let mut cache = handle.write().await;
        *cache = None;
    }

    /// Get the client.
    pub fn client(&self) -> &ContextStreamClient {
        &self.client
    }

    // =========================================================================
    // Child Project Registry (Multi-Project Parent Folder)
    // =========================================================================

    /// Store the map of related projects detected during init.
    pub async fn set_project_relations(&self, projects: HashMap<String, RelatedProjectInfo>) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        state.project_relations = projects;
    }

    /// Get all related projects for the current session.
    pub async fn get_project_relations(&self) -> HashMap<String, RelatedProjectInfo> {
        self.state_for_current()
            .read()
            .await
            .project_relations
            .clone()
    }

    /// Store the map of child projects detected during init.
    /// Backward-compatible shim that maps children into the relation graph.
    pub async fn set_child_projects(&self, projects: HashMap<String, ChildProjectInfo>) {
        let handle = self.state_for_current();
        let mut state = handle.write().await;
        let mut related = HashMap::new();
        for (key, child) in projects {
            related.insert(
                key,
                RelatedProjectInfo {
                    project_id: child.project_id,
                    name: child.name,
                    path: child.path,
                    relation: ProjectRelationKind::Child,
                },
            );
        }
        state.project_relations = related;
    }

    /// Get the current child projects map.
    pub async fn get_child_projects(&self) -> HashMap<String, ChildProjectInfo> {
        self.state_for_current()
            .read()
            .await
            .project_relations
            .iter()
            .filter(|&(_key, related)| related.relation == ProjectRelationKind::Child)
            .map(|(key, related)| {
                (
                    key.clone(),
                    ChildProjectInfo {
                        project_id: related.project_id.clone(),
                        name: related.name.clone(),
                        path: related.path.clone(),
                    },
                )
            })
            .collect()
    }

    /// Check if the session has child projects.
    pub async fn has_child_projects(&self) -> bool {
        self.state_for_current()
            .read()
            .await
            .project_relations
            .values()
            .any(|related| related.relation == ProjectRelationKind::Child)
    }

    /// Resolve a child project by folder name or project name.
    /// Matches case-insensitively against both the folder key and the project name.
    pub async fn resolve_child_project_by_name(&self, name: &str) -> Option<ChildProjectInfo> {
        let handle = self.state_for_current();
        let state = handle.read().await;
        if state.project_relations.is_empty() {
            return None;
        }

        let lower = name.to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }

        // Exact folder-key match first
        for (child_key, child) in &state.project_relations {
            if child.relation != ProjectRelationKind::Child {
                continue;
            }
            if child_key.to_ascii_lowercase() == lower {
                return Some(ChildProjectInfo {
                    project_id: child.project_id.clone(),
                    name: child.name.clone(),
                    path: child.path.clone(),
                });
            }
        }

        // Then project-name match
        for child in state.project_relations.values() {
            if child.relation == ProjectRelationKind::Child
                && child.name.to_ascii_lowercase() == lower
            {
                return Some(ChildProjectInfo {
                    project_id: child.project_id.clone(),
                    name: child.name.clone(),
                    path: child.path.clone(),
                });
            }
        }

        // Partial/contains match as last resort
        for (child_key, child) in &state.project_relations {
            if child.relation != ProjectRelationKind::Child {
                continue;
            }
            let key_lower = child_key.to_ascii_lowercase();
            let name_lower = child.name.to_ascii_lowercase();
            if key_lower.contains(&lower)
                || lower.contains(&key_lower)
                || name_lower.contains(&lower)
                || lower.contains(&name_lower)
            {
                return Some(ChildProjectInfo {
                    project_id: child.project_id.clone(),
                    name: child.name.clone(),
                    path: child.path.clone(),
                });
            }
        }

        None
    }

    /// Resolve a child project from a file path.
    /// If the file path is inside one of the child project directories,
    /// returns that child project info.
    pub async fn resolve_child_project_by_path(
        &self,
        target_path: &str,
    ) -> Option<ChildProjectInfo> {
        let handle = self.state_for_current();
        let state = handle.read().await;
        if state.project_relations.is_empty() {
            return None;
        }

        let target = normalize_match_path(std::path::Path::new(target_path));
        for child in state.project_relations.values() {
            if child.relation != ProjectRelationKind::Child {
                continue;
            }
            let child_path = normalize_match_path(std::path::Path::new(&child.path));
            if target == child_path || target.starts_with(&child_path) {
                return Some(ChildProjectInfo {
                    project_id: child.project_id.clone(),
                    name: child.name.clone(),
                    path: child.path.clone(),
                });
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_client::{run_with_mcp_session_id, run_with_session_key};

    fn test_session_manager() -> SessionManager {
        SessionManager::new(
            ContextStreamClient::new(Config::default()),
            Config::default(),
        )
    }

    #[tokio::test]
    async fn a_kept_start_is_given_only_while_a_new_one_would_find_the_same() {
        let session = test_session_manager();
        let workspace = Uuid::new_v4();
        let start = || async {
            session
                .initialize(Some(workspace), None, Some("/repo".to_string()), None)
                .await;
            session.keep_start(Some("/repo")).await;
        };
        let taken = |request: &'static str, folder: Option<&'static str>| {
            let session = session.clone();
            async move {
                run_with_session_key(SessionKey::for_anonymous_http(request), || async {
                    let taken = session.take_up_start(folder).await;
                    let state = session.state().await;
                    assert_eq!(state.initialized, taken);
                    assert_eq!(state.workspace_id.is_some(), taken);
                    taken
                })
                .await
            }
        };

        assert!(!taken("before-any", Some("/repo")).await);
        run_with_session_key(SessionKey::for_anonymous_http("first"), start).await;
        assert!(taken("second", Some("/repo")).await);
        assert!(!taken("another-folder", Some("/other")).await);
        assert!(!taken("no-folder", None).await);

        // Another default scope.
        session
            .client
            .set_defaults(Some(Uuid::new_v4()), None)
            .await;
        assert!(!taken("another-scope", Some("/repo")).await);

        // Another process, or another key, has another manager.
        run_with_session_key(SessionKey::for_anonymous_http("ours"), start).await;
        assert!(taken("ours-again", Some("/repo")).await);
        let other = test_session_manager();
        assert!(!other.take_up_start(Some("/repo")).await);

        // Forgotten, and too old.
        run_with_session_key(SessionKey::for_anonymous_http("third"), start).await;
        assert!(taken("fourth", Some("/repo")).await);
        session.forget_start();
        assert!(!taken("forgotten", Some("/repo")).await);
        run_with_session_key(SessionKey::for_anonymous_http("fifth"), start).await;
        if let Some(long_ago) = Instant::now().checked_sub(KEEP_START_FOR) {
            unpoisoned(&session.start).as_mut().unwrap().at = long_ago;
            assert!(!taken("too-old", Some("/repo")).await);
        }
    }

    /// Runs one call of a client that names its own session `host`, or none.
    async fn a_call<F: std::future::Future>(
        host: Option<&str>,
        request: &str,
        call: impl FnOnce() -> F,
    ) -> F::Output {
        let host = host.and_then(mcp_client::host_session::HostSession::named);
        let key = SessionKey::for_anonymous_http(request);
        mcp_client::host_session::run_with(host, run_with_session_key(key, call)).await
    }

    #[tokio::test]
    async fn an_automatic_start_goes_on_with_the_session_of_the_last_call() {
        let session = test_session_manager();
        let opened = |id: &'static str| {
            let session = session.clone();
            move || async move {
                session
                    .initialize_named_or_given(None, None, None, None, None, Some(id.into()))
                    .await;
                session.set_api_session_id(Some(id.into())).await;
                session.note_conversation(None).await;
            }
        };
        for host in [None, Some("window-1")] {
            let goes_on_with = |host: Option<&'static str>| {
                let session = session.clone();
                a_call(host, "asks", move || async move { session.conversation() })
            };
            assert_eq!(goes_on_with(host).await, None, "{host:?}: before any");
            a_call(host, "init", opened("cs-1")).await;
            assert_eq!(goes_on_with(host).await.as_deref(), Some("cs-1"));

            // A call that started nothing says nothing, one that names its
            // session is believed.
            a_call(host, "nothing", || session.note_conversation(None)).await;
            a_call(host, "on-its-own", || async {
                session.initialize(None, None, None, None).await;
                assert!(session.state().await.session_id.is_some());
                session.note_conversation(None).await;
            })
            .await;
            a_call(host, "blank", || session.note_conversation(Some("  "))).await;
            let long = "x".repeat(256);
            a_call(host, "too-long", || session.note_conversation(Some(&long))).await;
            assert_eq!(goes_on_with(host).await.as_deref(), Some("cs-1"));
            a_call(host, "context", || {
                session.note_conversation(Some(" cs-2 "))
            })
            .await;
            assert_eq!(goes_on_with(host).await.as_deref(), Some("cs-2"));

            // The client is in another session of its own.
            assert_eq!(goes_on_with(Some("window-2")).await, None);

            // The program that takes over goes on with it.
            let next = test_session_manager();
            next.resume_conversation(session.kept_conversation().expect("kept"));
            assert_eq!(
                a_call(host, "after", || async { next.conversation() })
                    .await
                    .as_deref(),
                Some("cs-2")
            );
        }
    }

    #[tokio::test]
    async fn a_kept_start_is_given_on_as_the_session_the_agent_named_and_to_no_other() {
        let session = test_session_manager();
        let ids = |host: Option<&'static str>, request: &'static str| {
            let session = session.clone();
            a_call(host, request, move || async move {
                let taken = session.take_up_start(Some("/repo")).await;
                let state = session.state().await;
                assert_eq!(state.session_id, state.api_session_id);
                assert_eq!(state.initialized, taken);
                state.api_session_id
            })
        };
        let window = Some("window-1");
        a_call(window, "first", || async {
            session
                .initialize_named_or_given(
                    Some(Uuid::new_v4()),
                    None,
                    Some("/repo".into()),
                    None,
                    None,
                    Some("by-itself".into()),
                )
                .await;
            session.set_api_session_id(Some("by-itself".into())).await;
            session.keep_start(Some("/repo")).await;
            session.note_conversation(None).await;
        })
        .await;
        assert_eq!(ids(window, "second").await.as_deref(), Some("by-itself"));
        a_call(window, "context", || {
            session.note_conversation(Some("cs-1"))
        })
        .await;
        assert_eq!(ids(window, "third").await.as_deref(), Some("cs-1"));
        // Another session of the client starts anew.
        assert_eq!(ids(Some("window-2"), "cleared").await, None);
        assert_eq!(ids(None, "unnamed").await, None);
    }

    /// Every field is named here, so that a new one is thought of too: what a
    /// program does not hand on, a session loses when its server updates itself.
    #[tokio::test]
    async fn a_session_is_resumed_as_it_was() {
        use mcp_types::atlas_layer::AtlasRemoteCapabilities;

        let related = RelatedProjectInfo {
            project_id: Uuid::new_v4().to_string(),
            name: "shop".to_string(),
            path: "/work/shop".to_string(),
            relation: ProjectRelationKind::Sibling,
        };
        let state = SessionState {
            session_id: Some("ours".to_string()),
            api_session_id: Some("theirs".to_string()),
            workspace_id: Some(Uuid::new_v4()),
            project_id: Some(Uuid::new_v4()),
            folder_path: Some("/repo".to_string()),
            grounding_handle: Some("handle".to_string()),
            started_at: Utc::now(),
            conversation_turns: 3,
            session_tokens: 4_000,
            initialized: true,
            last_high_pressure_at: Some(Utc::now()),
            last_high_pressure_tokens: Some(90_000),
            context_restored: true,
            save_choices: {
                let mut choices = SaveChoices::default();
                choices.say("ours", false);
                choices
            },
            // Read, and not handed on.
            transcript_capture_enabled: None,
            default_search_mode: Some("keyword".to_string()),
            project_relations: HashMap::from([("shop".to_string(), related)]),
            atlas_remote_capabilities: Some(AtlasRemoteCapabilities {
                enabled: true,
                products: Vec::new(),
            }),
            account_mode_preference: AccountModePreference::Team,
            active_execution_mode: ExecutionMode::Team,
            account_context: Some(AccountContextSnapshot {
                account_type: "team".to_string(),
                ..AccountContextSnapshot::default()
            }),
            team_context_degraded: true,
            last_account_user_id: Some(Uuid::new_v4()),
            coordination_agent_id: Some("agent".to_string()),
            agent_title: Some("Lead Architect".to_string()),
            agent_role: Some("architect".to_string()),
        };
        let written = serde_json::to_value(&state).expect("written");
        let read: SessionState = serde_json::from_value(written.clone()).expect("read");

        let session = test_session_manager();
        session.resume(read).await;
        let resumed = serde_json::to_value(session.state().await).expect("state");
        assert_eq!(resumed, written);
        // None of it is the value a new session has.
        let new = serde_json::to_value(SessionState::default()).expect("state");
        for (field, value) in written.as_object().expect("fields") {
            assert_ne!(&new[field], value, "{field}");
        }
        let config = session.client.config().await;
        assert_eq!(config.default_workspace_id, state.workspace_id);
        assert_eq!(config.default_project_id, state.project_id);
    }

    /// Releases before 1.0.220 kept one choice for the whole process.
    #[tokio::test]
    async fn the_choice_an_older_program_hands_on_is_its_sessions() {
        for save in [true, false] {
            let older = serde_json::json!({
                "session_id": "ours",
                "transcript_capture_enabled": save,
            });
            let session = test_session_manager();
            session
                .resume(serde_json::from_value(older).expect("a state"))
                .await;

            let known = Known::Said { save, kept: false };
            assert_eq!(session.save_choice(Some("ours")).await, known);
            assert_eq!(session.save_choice(None).await, known);
            let state = serde_json::to_value(session.state().await).expect("state");
            assert!(state.get("transcript_capture_enabled").is_none(), "{state}");
        }
    }

    /// The ids of a session name one conversation; the API may answer for the
    /// one a call goes by.
    #[tokio::test]
    async fn a_choice_is_known_by_every_id_of_its_session() {
        let id = |id: &str| Some(id.to_string());
        let session = test_session_manager();
        session
            .initialize_with_session_id(None, None, None, None, id("ours"))
            .await;
        session.set_api_session_id(id("theirs")).await;
        assert_eq!(session.save_choice(None).await, Known::Nothing);

        session.say_save_choice(Some(" theirs "), false).await;
        let not_kept = Known::Said {
            save: false,
            kept: false,
        };
        for named in [None, Some("ours"), Some("theirs"), Some("  ")] {
            assert_eq!(session.save_choice(named).await, not_kept, "{named:?}");
        }

        // The call without an id goes by the session's own.
        let kept = Some(Saving {
            choice: false,
            kept: true,
        });
        let now = session
            .save_choice_answered(None, not_kept, kept, true)
            .await;
        let is_kept = Known::Said {
            save: false,
            kept: true,
        };
        assert_eq!(now, is_kept);
        assert_eq!(session.save_choice(Some("ours")).await, is_kept);
        assert_eq!(session.save_choice(Some("theirs")).await, not_kept);
        // An answer without a word about it changes nothing.
        let now = session.save_choice_answered(None, now, None, true).await;
        assert_eq!(now, is_kept);
    }

    #[tokio::test]
    async fn initialization_preserves_explicit_or_transport_session_identity() {
        let session = test_session_manager();

        run_with_session_key(SessionKey::Jwt("explicit-user".into()), || async {
            run_with_mcp_session_id("transport-session".to_string(), || async {
                session
                    .initialize_with_session_id(
                        None,
                        None,
                        Some("/repo/explicit".to_string()),
                        None,
                        Some("  explicit-session  ".to_string()),
                    )
                    .await;
                assert_eq!(
                    session.state().await.session_id.as_deref(),
                    Some("explicit-session")
                );
            })
            .await;
        })
        .await;

        run_with_session_key(SessionKey::Jwt("transport-user".into()), || async {
            run_with_mcp_session_id("transport-session".to_string(), || async {
                session
                    .initialize(None, None, Some("/repo/transport".to_string()), None)
                    .await;
                assert_eq!(
                    session.state().await.session_id.as_deref(),
                    Some("transport-session")
                );
            })
            .await;
        })
        .await;
    }

    /// Agents call `init` again in the middle of a conversation, after a
    /// compaction for one. Until 1.0.217 that forgot a person's choice, and
    /// the next exchange was saved.
    #[tokio::test]
    async fn an_init_in_the_middle_of_a_conversation_keeps_the_choice_to_save_it() {
        let named = |id: &str| Some(id.to_string());
        for (chosen, init_names, api_gives, kept) in [
            (Some(false), named("mine"), None, Some(false)),
            (Some(false), named(" mine "), named("other"), Some(false)),
            (Some(true), named("mine"), None, Some(true)),
            (Some(false), named("the API's"), None, Some(false)),
            (Some(true), named("the API's"), None, Some(true)),
            // No session is named: it may be the same conversation.
            (Some(false), None, None, Some(false)),
            (Some(false), named("  "), named("new"), Some(false)),
            (Some(true), None, named("new"), None),
            // Another session.
            (Some(false), named("new"), None, None),
            (Some(true), named("new"), None, None),
            (None, named("mine"), None, None),
            (None, None, None, None),
        ] {
            let case = format!("{chosen:?}, init names {init_names:?}, given {api_gives:?}");
            let session = test_session_manager();
            session
                .initialize_with_session_id(None, None, None, None, named("mine"))
                .await;
            session.set_api_session_id(named("the API's")).await;
            let known = || async { session.save_choice(None).await.save() };
            assert_eq!(known().await, None, "{case}");
            if let Some(save) = chosen {
                session.say_save_choice(None, save).await;
            }
            assert_eq!(known().await, chosen, "{case}");
            session
                .initialize_named_or_given(None, None, None, None, init_names, api_gives)
                .await;
            assert_eq!(known().await, kept, "{case}");
            // A call of the conversation itself still knows it.
            let its_own = session.save_choice(Some("mine")).await.save();
            assert_eq!(its_own, chosen, "{case}");
        }
    }

    #[tokio::test]
    async fn an_init_takes_the_id_it_names_before_the_one_it_is_given() {
        let id = |id: &str| Some(id.to_string());
        for (named, given, taken) in [
            (id(" mine "), id("given"), Some("mine")),
            (None, id(" given "), Some("given")),
            (id("  "), id("given"), Some("given")),
            (None, id("  "), None),
            (None, None, None),
        ] {
            let session = test_session_manager();
            session
                .initialize_named_or_given(None, None, None, None, named, given)
                .await;
            let session_id = session.state().await.session_id.expect("an id");
            match taken {
                Some(taken) => assert_eq!(session_id, taken),
                None => assert!(Uuid::parse_str(&session_id).is_ok(), "{session_id}"),
            }
        }
    }

    #[tokio::test]
    async fn the_api_session_id_is_trimmed_bounded_and_forgotten_by_a_new_init() {
        let session = test_session_manager();
        session
            .initialize_with_session_id(None, None, None, None, Some("local".to_string()))
            .await;
        assert_eq!(
            session.state().await.api_session_id,
            None,
            "nothing is recorded until init returns one"
        );

        session
            .set_api_session_id(Some("  api-id  ".to_string()))
            .await;
        let state = session.state().await;
        assert_eq!(state.api_session_id.as_deref(), Some("api-id"));
        assert_eq!(
            state.session_id.as_deref(),
            Some("local"),
            "the API's id is kept beside the local one, not instead of it"
        );

        session.set_api_session_id(Some("   ".to_string())).await;
        assert_eq!(session.state().await.api_session_id, None);
        session.set_api_session_id(Some("x".repeat(256))).await;
        assert_eq!(
            session.state().await.api_session_id,
            None,
            "the API rejects ids over 255 bytes"
        );
        session.set_api_session_id(Some("x".repeat(255))).await;
        assert_eq!(
            session
                .state()
                .await
                .api_session_id
                .as_deref()
                .map(str::len),
            Some(255)
        );
        session.set_api_session_id(None).await;
        assert_eq!(session.state().await.api_session_id, None);

        session.set_api_session_id(Some("api-id".to_string())).await;
        session
            .initialize_with_session_id(None, None, None, None, Some("local-2".to_string()))
            .await;
        assert_eq!(
            session.state().await.api_session_id,
            None,
            "a new init forgets the previous session's id"
        );
    }

    #[tokio::test]
    async fn resolves_child_projects_by_folder_key_and_project_name() {
        let session = test_session_manager();
        let mut projects = HashMap::new();
        projects.insert(
            "contextstream".to_string(),
            ChildProjectInfo {
                project_id: "11111111-1111-4111-8111-111111111111".to_string(),
                name: "ContextStream".to_string(),
                path: "/tmp/contextstream".to_string(),
            },
        );
        projects.insert(
            "mcp-server".to_string(),
            ChildProjectInfo {
                project_id: "22222222-2222-4222-8222-222222222222".to_string(),
                name: "MCP Server".to_string(),
                path: "/tmp/mcp-server".to_string(),
            },
        );
        session.set_child_projects(projects).await;

        assert_eq!(
            session
                .resolve_child_project_by_name("contextstream")
                .await
                .expect("folder key match")
                .project_id,
            "11111111-1111-4111-8111-111111111111"
        );
        assert_eq!(
            session
                .resolve_child_project_by_name("mcp server")
                .await
                .expect("project name match")
                .project_id,
            "22222222-2222-4222-8222-222222222222"
        );
        assert_eq!(
            session
                .resolve_child_project_by_name("context")
                .await
                .expect("partial match")
                .project_id,
            "11111111-1111-4111-8111-111111111111"
        );
    }

    #[tokio::test]
    async fn resolves_child_projects_by_real_or_symlinked_paths(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = std::env::temp_dir().join(format!("mcp-session-{}", Uuid::new_v4()));
        let real_root = temp.join("real-root");
        let linked_root = temp.join("linked-root");
        let child_dir = real_root.join("contextstream").join("src");
        std::fs::create_dir_all(&child_dir)?;
        let child_file = child_dir.join("lib.rs");
        std::fs::write(&child_file, "pub fn smoke() {}\n")?;

        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_root, &linked_root)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real_root, &linked_root)?;

        let session = test_session_manager();
        let mut projects = HashMap::new();
        projects.insert(
            "contextstream".to_string(),
            ChildProjectInfo {
                project_id: "33333333-3333-4333-8333-333333333333".to_string(),
                name: "ContextStream".to_string(),
                path: linked_root
                    .join("contextstream")
                    .to_string_lossy()
                    .to_string(),
            },
        );
        session.set_child_projects(projects).await;

        let resolved = session
            .resolve_child_project_by_path(child_file.to_string_lossy().as_ref())
            .await
            .expect("real path should resolve through symlinked child root");
        assert_eq!(resolved.project_id, "33333333-3333-4333-8333-333333333333");

        std::fs::remove_dir_all(&temp)?;
        Ok(())
    }

    /// Regression: before per-subject state, the `folder_path` written by
    /// one caller's `update_scope(...)` would leak into another caller's
    /// `state().await` because all requests shared a single
    /// `Arc<RwLock<SessionState>>` inside `SessionManager`. This test
    /// isolates two simulated subjects via `run_with_session_key` and
    /// confirms each only sees its own value.
    #[tokio::test]
    async fn session_state_is_isolated_by_session_key() {
        let session = test_session_manager();

        // Subject A writes its folder_path, reads it back: should see its own.
        run_with_session_key(SessionKey::Jwt("user-a".into()), || async {
            session
                .update_scope(
                    None,
                    None,
                    Some("/Users/alice/projects/contextstream".to_string()),
                )
                .await;
            let state = session.state().await;
            assert_eq!(
                state.folder_path.as_deref(),
                Some("/Users/alice/projects/contextstream")
            );
        })
        .await;

        // Subject B reads state WITHOUT having written anything. Must see
        // empty state, NOT Subject A's folder_path.
        run_with_session_key(SessionKey::Jwt("user-b".into()), || async {
            let state = session.state().await;
            assert_eq!(
                state.folder_path, None,
                "subject B must not observe subject A's folder_path"
            );

            // Subject B writes its own and reads back — still isolated.
            session
                .update_scope(None, None, Some("/home/bob/code/other".to_string()))
                .await;
            let state = session.state().await;
            assert_eq!(state.folder_path.as_deref(), Some("/home/bob/code/other"));
        })
        .await;

        // Subject A reads again: still its own, unchanged by Subject B.
        run_with_session_key(SessionKey::Jwt("user-a".into()), || async {
            let state = session.state().await;
            assert_eq!(
                state.folder_path.as_deref(),
                Some("/Users/alice/projects/contextstream"),
                "subject A's folder_path must not have been overwritten by subject B"
            );
        })
        .await;

        // Local (unscoped) callers — e.g. CLI — share one bucket distinct
        // from both JWT-keyed subjects.
        {
            let state = session.state().await;
            assert_eq!(
                state.folder_path, None,
                "local/unscoped bucket must not inherit from any subject"
            );
        }
    }

    #[tokio::test]
    async fn the_sessions_kept_are_bounded_and_the_ones_in_use_stay() {
        let mut session = test_session_manager();
        session.max_buckets = 50;
        let key = |name: &str| SessionKey::for_http_api_key("a-key", Some(name));
        let folder = |name: &str| {
            let session = session.clone();
            run_with_session_key(
                key(name),
                || async move { session.state().await.folder_path },
            )
        };

        // This process's own session, a resolved one, and one a call holds.
        session
            .update_scope(None, None, Some("/local".to_string()))
            .await;
        run_with_session_key(key("resolved"), || {
            session.update_scope(Some(Uuid::new_v4()), None, Some("/resolved".to_string()))
        })
        .await;
        let held =
            run_with_session_key(key("held"), || async { session.state_for_current() }).await;

        // Callers that come once and never resolve a scope.
        for n in 0..1_000 {
            run_with_session_key(key(&format!("passing-{n}")), || async {
                session.state().await;
                session.get_cached_workspace("/nowhere").await;
            })
            .await;
            assert!(session.buckets.len() <= 50);
        }

        assert_eq!(session.state().await.folder_path.as_deref(), Some("/local"));
        assert_eq!(folder("resolved").await.as_deref(), Some("/resolved"));
        held.write().await.folder_path = Some("/held".to_string());
        assert_eq!(folder("held").await.as_deref(), Some("/held"));

        // Resolved sessions are bounded too: the ones used longest ago go.
        for n in 0..1_000 {
            run_with_session_key(key(&format!("resolved-{n}")), || {
                session.update_scope(Some(Uuid::new_v4()), None, None)
            })
            .await;
            assert!(session.buckets.len() <= 50);
        }
        assert_eq!(folder("resolved").await, None);
    }

    #[tokio::test]
    async fn a_session_is_known_by_its_scope_or_by_having_been_opened_here() {
        let mut session = test_session_manager();
        session.max_buckets = 20;
        let key = |name: &str| SessionKey::for_http_api_key("a-key", Some(name));
        let init = |name: &str| {
            run_with_session_key(key(name), || {
                session.initialize(Some(Uuid::new_v4()), None, None, None)
            })
        };

        assert!(!session.knows_scope_of("elsewhere", &key("elsewhere")).await);
        init("elsewhere").await;
        assert!(session.knows_scope_of("elsewhere", &key("elsewhere")).await);

        session.note_opened("here", true);
        assert!(session.knows_scope_of("here", &key("here")).await);
        init("here").await;
        assert!(session.knows_scope_of("here", &key("here")).await);
        // Its scope is gone, or this caller is shown none: not the default.
        session.discard_transient_state(&key("here"));
        assert!(!session.knows_scope_of("here", &key("here")).await);

        // Callers the API did not accept do not push the others out.
        session.note_opened("kept", true);
        for n in 0..1_000 {
            session.note_opened(&format!("refused-{n}"), false);
            assert!(session.opened().len() <= 20);
        }
        assert!(session.knows_scope_of("kept", &key("kept")).await);
        for n in 0..1_000 {
            session.note_opened(&format!("accepted-{n}"), true);
            assert!(session.opened().len() <= 20);
        }
        assert!(!session.knows_scope_of("kept", &key("kept")).await);
    }

    #[tokio::test]
    async fn a_shared_session_is_one_and_the_same_under_both_keys() {
        let mut session = test_session_manager();
        session.max_buckets = 20;
        let key = |name: &str| SessionKey::for_http_api_key("a-key", Some(name));
        let folder = |name: &str| {
            let session = session.clone();
            run_with_session_key(
                key(name),
                || async move { session.state().await.folder_path },
            )
        };
        let open = |name: &str, folder: &str| {
            let (session, folder) = (session.clone(), folder.to_string());
            run_with_session_key(key(name), || async move {
                session
                    .initialize(Some(Uuid::new_v4()), None, Some(folder), None)
                    .await;
            })
        };

        // Nothing to share: no session, and one without a scope.
        session.share_session(&key("one"), &key("both")).await;
        assert_eq!(folder("one").await, None);
        session.share_session(&key("one"), &key("both")).await;
        assert!(!session.has_session(&key("both")));

        // What either writes, the other reads, a call already running included.
        open("one", "/first").await;
        let running =
            run_with_session_key(key("one"), || async { session.state_for_current() }).await;
        session.share_session(&key("one"), &key("both")).await;
        assert_eq!(folder("both").await.as_deref(), Some("/first"));
        running.write().await.folder_path = Some("/second".to_string());
        drop(running);
        assert_eq!(folder("both").await.as_deref(), Some("/second"));

        // The session that began last is kept, in whichever order they come.
        open("two", "/latest").await;
        session.share_session(&key("two"), &key("both")).await;
        session.share_session(&key("one"), &key("both")).await;
        assert_eq!(folder("both").await.as_deref(), Some("/latest"));
        assert_eq!(folder("one").await.as_deref(), Some("/second"));

        // Sharing keeps to the limit, and passing callers do not take it away.
        for n in 0..100 {
            let passing = key(&format!("passing-{n}"));
            run_with_session_key(passing.clone(), || async { session.state().await }).await;
            session.share_session(&passing, &key("both")).await;
            assert!(session.session_count() <= 20);
        }
        assert_eq!(folder("both").await.as_deref(), Some("/latest"));
        for n in 0..100 {
            open(&format!("open-{n}"), "/open").await;
            let to = key(&format!("shared-{n}"));
            session.share_session(&key(&format!("open-{n}")), &to).await;
            assert!(session.session_count() <= 20);
        }
    }

    #[tokio::test]
    async fn transient_request_state_can_be_discarded_without_residue() {
        let session = test_session_manager();
        let key =
            SessionKey::for_http_jwt("stateless-user", Some("stateless-request:request-nonce"));
        let mapping = WorkspaceMapping {
            workspace_id: Uuid::new_v4(),
            workspace_name: "transient-workspace".to_string(),
            project_id: Some(Uuid::new_v4()),
            project_name: Some("transient-project".to_string()),
        };

        run_with_session_key(key.clone(), || async {
            session
                .update_scope(None, None, Some("/repo/transient".to_string()))
                .await;
            session
                .set_cached_workspace("/repo/transient", mapping)
                .await;
            assert_eq!(
                session.state().await.folder_path.as_deref(),
                Some("/repo/transient")
            );
            assert!(session
                .get_cached_workspace("/repo/transient")
                .await
                .is_some());
        })
        .await;

        assert!(session.discard_transient_state(&key));
        assert!(!session.discard_transient_state(&key));

        run_with_session_key(key, || async {
            assert_eq!(session.state().await.folder_path, None);
            assert!(session
                .get_cached_workspace("/repo/transient")
                .await
                .is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn anonymous_http_sessions_never_share_scope_or_grounding_handle() {
        let session = test_session_manager();
        let anonymous_a = SessionKey::for_anonymous_http("mcp-session-a");
        let anonymous_b = SessionKey::for_anonymous_http("mcp-session-b");

        run_with_session_key(anonymous_a, || async {
            session
                .update_scope(None, None, Some("/private/anonymous-a".to_string()))
                .await;
            session
                .set_grounding_handle(Some("grounding-a".to_string()))
                .await;
        })
        .await;

        run_with_session_key(anonymous_b, || async {
            let state = session.state().await;
            assert_eq!(state.folder_path, None);
            assert_eq!(state.grounding_handle, None);
        })
        .await;

        // Missing-header requests receive request-unique partition ids from
        // the HTTP transport and therefore cannot observe one another either.
        let missing_header_a = SessionKey::for_anonymous_http("anonymous-request:nonce-a");
        let missing_header_b = SessionKey::for_anonymous_http("anonymous-request:nonce-b");
        run_with_session_key(missing_header_a, || async {
            session
                .set_grounding_handle(Some("missing-header-a".to_string()))
                .await;
        })
        .await;
        run_with_session_key(missing_header_b, || async {
            assert_eq!(session.state().await.grounding_handle, None);
        })
        .await;
    }

    #[tokio::test]
    async fn grounding_handle_is_tenant_isolated_and_cleared_on_scope_change() {
        let session = test_session_manager();
        let workspace_a = Uuid::from_u128(1);
        let project_a = Uuid::from_u128(2);
        let project_b = Uuid::from_u128(3);

        run_with_session_key(SessionKey::Jwt("user-a".into()), || async {
            session
                .initialize(
                    Some(workspace_a),
                    Some(project_a),
                    Some("/repo/a".to_string()),
                    None,
                )
                .await;
            session
                .set_grounding_handle(Some(" grounding-a ".to_string()))
                .await;
            assert_eq!(
                session.state().await.grounding_handle.as_deref(),
                Some("grounding-a")
            );

            // Re-applying the exact scope keeps the reusable handle.
            session
                .update_scope(
                    Some(workspace_a),
                    Some(project_a),
                    Some("/repo/a".to_string()),
                )
                .await;
            assert_eq!(
                session.state().await.grounding_handle.as_deref(),
                Some("grounding-a")
            );

            // A project switch invalidates the prior scope-bound handle.
            session
                .update_scope(Some(workspace_a), Some(project_b), None)
                .await;
            assert_eq!(session.state().await.grounding_handle, None);
        })
        .await;

        run_with_session_key(SessionKey::Jwt("user-b".into()), || async {
            assert_eq!(
                session.state().await.grounding_handle,
                None,
                "subject B must not observe subject A's grounding handle"
            );
        })
        .await;
    }

    /// Regression: the workspace-mapping cache is also per-subject.
    #[tokio::test]
    async fn workspace_cache_is_isolated_by_session_key() {
        let session = test_session_manager();

        let mapping = WorkspaceMapping {
            workspace_id: Uuid::new_v4(),
            workspace_name: "ws-a".into(),
            project_id: Some(Uuid::new_v4()),
            project_name: Some("proj-a".into()),
        };

        run_with_session_key(SessionKey::ApiKey("aaaa".into()), || async {
            session
                .set_cached_workspace("/path/a", mapping.clone())
                .await;
            let got = session.get_cached_workspace("/path/a").await;
            assert!(got.is_some());
        })
        .await;

        run_with_session_key(SessionKey::ApiKey("bbbb".into()), || async {
            let got = session.get_cached_workspace("/path/a").await;
            assert!(
                got.is_none(),
                "subject B must not see subject A's cached workspace mapping"
            );
        })
        .await;
    }

    #[test]
    fn detects_restore_need_after_large_token_drop() {
        let mut state = SessionState::default();
        state.mark_high_pressure_with_tokens(80_000);

        assert!(state.should_restore_post_compact_for_tokens(8_000));
        assert!(!state.should_restore_post_compact_for_tokens(50_000));
    }

    #[test]
    fn restore_detection_stops_after_mark_restored() {
        let mut state = SessionState::default();
        state.mark_high_pressure_with_tokens(80_000);
        state.context_restored = true;

        assert!(!state.should_restore_post_compact_for_tokens(8_000));

        state.mark_high_pressure_with_tokens(90_000);
        assert!(state.should_restore_post_compact_for_tokens(7_000));
    }
}

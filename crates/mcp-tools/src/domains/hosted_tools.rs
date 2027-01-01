//! Tools the ContextStream API defines for the caller ("hosted tools").
//!
//! `tools/list` adds the caller's hosted tools beside the registry's own. Their
//! definitions come from the API (`GET /mcp/hosted-tools`) and are cached per
//! caller, as studio's offer is: 5 minutes once known, and read again after
//! 30 s when the API could not be reached, keeping the tools known before so a
//! blip never takes one away mid-session. A route the API doesn't have, or a
//! caller it defines nothing for, lists nothing.
//!
//! A call to a hosted tool runs through the transport its definition names:
//! - `api`: the API runs it (`POST /mcp/hosted-tools/{name}/call`) and answers
//!   with the result;
//! - `stream`: the API answers that call with a WebSocket address, a token for
//!   that one call and a description of the run. This client opens the socket
//!   with the token (never its API key), sends the description with the
//!   checkout (`mcp_client::frames`), answers what the service asks for of the
//!   checkout, and returns the result the service made. The service's
//!   heartbeats become progress notifications. When the service does not run
//!   the call, or cannot be reached, the caller is told to do it itself. When
//!   the stream of a run the service keeps breaks before its result, the call
//!   is made again with the run's key and the run is joined where its output
//!   stopped ([`drive_run`]).
//!
//! A caller that gives up on a call (its own timeout came first) and asks the
//! same thing again, of the same checkout, is handed the finished result
//! instead of a second run.
//!
//! A hosted tool never shadows a tool the registry has.

use crate::call_folder::{self, CallFolder};
use crate::domains::slipstream::listing_workspace;
use crate::peer;
use mcp_client::checkout_snapshot::{CheckoutSnapshot, SnapshotError};
use mcp_client::command_hints::{self, CachedTool, CheckMarker, Hints};
use mcp_client::environment;
use mcp_client::frames::{self, Delivery, Event, ExchangeError};
use mcp_client::grant_session::{self, CallEnd, Ending, Grant, NoGrant, Unmade};
use mcp_client::grant_store;
use mcp_client::hosted_tools::{HostedToolsAnswer, KNOWN_TTL, UNREACHABLE_RETRY};
use mcp_client::type_check_inputs;
use mcp_client::typed_builds;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::tool::{ContentItem, ToolResult};
use serde_json::Value;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub mod http;

/// How long a listing waits for the caller's definitions.
pub const LISTING_BUDGET: Duration = Duration::from_millis(2500);
/// How long the check after a tool call waits for them.
pub const CHANGE_CHECK_BUDGET: Duration = Duration::from_millis(500);
/// Callers remembered at once; beyond it the oldest reads go first.
const MAX_ENTRIES: usize = 4096;
/// Hosted tools listed for one caller at most.
pub const MAX_TOOLS: usize = 16;
/// How long one hosted call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(300);
/// Bounded (<100 ms) HTTP timeout for fail-open context-enriched failure diagnostics.
const DIAGNOSE_TIMEOUT: Duration = Duration::from_millis(95);
/// Server-side lookup budget requested from `/calls/{call_id}/diagnose`.
const DIAGNOSE_BUDGET_MS: u64 = 65;
/// Set to `off` to read no definitions and list no hosted tools.
pub const ENV_SWITCH: &str = command_hints::ENV_SWITCH;

/// Whether the value of [`ENV_SWITCH`] turns hosted tools off.
fn off_by(value: Option<&str>) -> bool {
    command_hints::switched_off(value)
}

/// How a hosted tool's calls run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// The API runs the call and answers with its result.
    Api,
    /// The API names an endpoint for the call, which answers with its result.
    Stream,
}

/// One tool the API defines for the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct HostedTool {
    pub name: String,
    pub title: Option<String>,
    pub description: String,
    pub input_schema: Value,
    pub annotations: Option<Value>,
    pub transport: Transport,
    /// Extra things a call to this tool carries, named by its definition.
    pub attachments: Vec<Attachment>,
    /// The shell commands the tool says it takes, when it says.
    pub command_hints: Option<Hints>,
}

/// Something a call carries beyond its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attachment {
    /// A snapshot of the checkout (`mcp_client::checkout_snapshot`): the call
    /// carries who the repository is, its two trees and what was withheld.
    CheckoutSnapshot,
}

impl HostedTool {
    /// Whether a call to the tool is about a checkout on the caller's machine.
    pub fn takes_a_checkout(&self) -> bool {
        self.attachments.contains(&Attachment::CheckoutSnapshot)
    }

    /// The tool's `tools/list` entry. One that is about a checkout asks for the folder it is about
    /// ([`call_folder`]).
    pub fn list_entry(&self) -> Value {
        let mut input_schema = self.input_schema.clone();
        if self.takes_a_checkout() {
            call_folder::ask_for_it(&mut input_schema);
        }
        let mut entry = serde_json::json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": input_schema,
        });
        if let Some(title) = &self.title {
            entry["title"] = Value::String(title.clone());
        }
        if let Some(annotations) = &self.annotations {
            entry["annotations"] = annotations.clone();
        }
        entry
    }
}

/// Whether `name` can name a hosted tool: a lowercase letter, then lowercase
/// letters, digits and `_`, 64 characters at most.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && matches!(chars.next(), Some('a'..='z'))
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
}

/// The tools in one catalog answer (`{"tools": [...]}`). A definition without a
/// valid name, a description and an object input schema, or with a transport
/// this client doesn't know, is left out, as is a repeated name.
pub fn parse_catalog(data: &Value) -> Vec<HostedTool> {
    parse_catalog_where(data, |_, _| true)
}

fn parse_catalog_where(
    data: &Value,
    include: impl Fn(&Value, Transport) -> bool,
) -> Vec<HostedTool> {
    let mut tools: Vec<HostedTool> = Vec::new();
    for item in data
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| valid_name(name))
        else {
            continue;
        };
        let Some(description) = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|description| !description.is_empty())
        else {
            continue;
        };
        let Some(input_schema) = item
            .get("input_schema")
            .or_else(|| item.get("inputSchema"))
            .filter(|schema| schema.get("type").and_then(Value::as_str) == Some("object"))
            .cloned()
        else {
            continue;
        };
        let transport = match item
            .pointer("/transport/kind")
            .and_then(Value::as_str)
            .unwrap_or("api")
        {
            "api" => Transport::Api,
            "stream" => Transport::Stream,
            _ => continue,
        };
        if !include(item, transport) || tools.iter().any(|tool| tool.name == name) {
            continue;
        }
        tools.push(HostedTool {
            name: name.to_string(),
            title: item
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            description: description.to_string(),
            input_schema,
            annotations: item.get("annotations").filter(|a| a.is_object()).cloned(),
            transport,
            attachments: item
                .get("attachments")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter_map(|name| match name {
                    "checkout_snapshot" => Some(Attachment::CheckoutSnapshot),
                    // One this client does not know is left out, not an error.
                    _ => None,
                })
                .collect(),
            command_hints: Hints::from_definition(item),
        });
        if tools.len() == MAX_TOOLS {
            break;
        }
    }
    tools
}

/// Extract the account's `speculative_checks` opt-in boolean from a catalog response,
/// checking top-level `speculative_checks` or the `check` tool's `command_hints.speculative_checks`.
pub fn parse_speculative_checks(data: &Value) -> Option<bool> {
    if let Some(flag) = data.get("speculative_checks").and_then(Value::as_bool) {
        return Some(flag);
    }
    data.get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|item| item.get("name").and_then(Value::as_str) == Some("check"))
        .and_then(|item| item.pointer("/command_hints/speculative_checks"))
        .and_then(Value::as_bool)
}

/// Whether a catalog answer names tools the caller may turn on for itself (`available`). The API
/// says so for an account that has not turned a tool on, whatever workspace the read named.
fn offers_tools(data: &Value) -> bool {
    data.get("available")
        .and_then(Value::as_array)
        .is_some_and(|names| !names.is_empty())
}

/// What one read of the catalog said.
#[derive(Debug, Clone)]
enum Read {
    /// The API answered: these tools (none for a caller it defines none for).
    Known {
        tools: Arc<Vec<HostedTool>>,
        speculative_checks: Option<bool>,
        /// Whether an answer that lists no tool is the caller's own, whatever workspace the read
        /// named: it names a tool the caller may turn on for itself (`available`, the account's own
        /// switch), or the API has no catalog at all (404). Otherwise an empty list for a named
        /// workspace may be that workspace's alone ([`read_to_keep`]).
        account_wide: bool,
    },
    /// The API could not be reached.
    Unreachable,
    /// The API refused this caller now (401 or 403). A list read before for the same caller stands, as
    /// for [`Read::Unreachable`]: a key the API could not check at a restart or a database blip is not
    /// a tool taken away, which the API says with a 200 that lists fewer tools. With no list before,
    /// it is no tools.
    Refused,
}

impl Read {
    async fn fetch(
        client: &ContextStreamClient,
        workspace: Option<&str>,
        budget: Duration,
    ) -> Self {
        match client.hosted_tools_catalog(workspace, budget).await {
            Ok(answer) => Self::from_answer(&answer),
            Err(_) => Self::Unreachable,
        }
    }

    fn from_answer(answer: &HostedToolsAnswer) -> Self {
        match answer.status {
            // Only an answer with a list of tools is the catalog. A web page in the API's place (a
            // parked domain, a hotel's sign-in page, a proxy) is a 200 too, and says nothing of what
            // the caller has.
            200..=299 if answer.data.get("tools").is_some_and(Value::is_array) => Self::Known {
                tools: Arc::new(parse_catalog(&answer.data)),
                speculative_checks: parse_speculative_checks(&answer.data),
                account_wide: offers_tools(&answer.data),
            },
            401 | 403 => Self::Refused,
            // An API without the route answers in JSON or with no body.
            404 if !answer.body.is_string() => Self::Known {
                tools: Arc::new(Vec::new()),
                speculative_checks: None,
                account_wide: true,
            },
            _ => Self::Unreachable,
        }
    }

    fn tools(&self) -> Arc<Vec<HostedTool>> {
        match self {
            Self::Known { tools, .. } => tools.clone(),
            Self::Unreachable | Self::Refused => Arc::new(Vec::new()),
        }
    }
}

struct Entry {
    read: Read,
    read_at: Instant,
    refresh_at: Instant,
    /// What `tools/list` last showed this caller of its hosted tools.
    shown: Option<String>,
    settings_changed: Option<SystemTime>,
}

/// The process-wide cache of each caller's hosted tools.
#[derive(Default)]
pub struct HostedToolsGate {
    entries: Mutex<HashMap<String, Entry>>,
    // Serialize catalog reads with settings refreshes for the same caller. A
    // listing started before a PUT must never overwrite its new command hints.
    readers: [tokio::sync::Mutex<()>; 32],
}

impl HostedToolsGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// The gate every registry shares.
    pub fn global() -> Arc<Self> {
        static GATE: OnceLock<Arc<HostedToolsGate>> = OnceLock::new();
        GATE.get_or_init(|| Arc::new(Self::new())).clone()
    }

    /// The caller's tools, when the read is still fresh.
    fn fresh(&self, identity: &str, changed: Option<SystemTime>) -> Option<Arc<Vec<HostedTool>>> {
        let now = Instant::now();
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(identity)
            .filter(|entry| now < entry.refresh_at && changed == entry.settings_changed)
            .map(|entry| entry.read.tools())
    }

    /// Store one read. An unreachable API never replaces tools read before.
    fn record(
        &self,
        identity: &str,
        read: Read,
        changed: Option<SystemTime>,
    ) -> Arc<Vec<HostedTool>> {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let shown = entries.get(identity).and_then(|entry| entry.shown.clone());
        let kept = match (&read, entries.get(identity)) {
            (Read::Unreachable | Read::Refused, Some(previous))
                if matches!(previous.read, Read::Known { .. }) =>
            {
                Entry {
                    read: previous.read.clone(),
                    read_at: previous.read_at,
                    refresh_at: now + UNREACHABLE_RETRY,
                    settings_changed: changed,
                    shown,
                }
            }
            (Read::Unreachable, _) => Entry {
                read: Read::Unreachable,
                read_at: now,
                refresh_at: now + UNREACHABLE_RETRY,
                settings_changed: changed,
                shown,
            },
            (Read::Refused, _) => Entry {
                read: Read::Known {
                    tools: Arc::new(Vec::new()),
                    speculative_checks: None,
                    account_wide: false,
                },
                read_at: now,
                refresh_at: now + KNOWN_TTL,
                settings_changed: changed,
                shown,
            },
            _ => Entry {
                read: read.clone(),
                read_at: now,
                refresh_at: now + KNOWN_TTL,
                settings_changed: changed,
                shown,
            },
        };
        let tools = kept.read.tools();
        entries.insert(identity.to_string(), kept);
        if entries.len() > MAX_ENTRIES {
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.read_at)
                .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest);
            }
        }
        tools
    }

    /// The caller's tools: the cached read when fresh, else the catalog read
    /// within `budget` (a read that doesn't finish counts as unreachable).
    async fn tools(
        &self,
        client: &ContextStreamClient,
        identity: &str,
        workspace: Option<&str>,
        budget: Duration,
    ) -> Arc<Vec<HostedTool>> {
        self.read_catalog(client, identity, workspace, budget, false)
            .await
    }

    async fn read_catalog(
        &self,
        client: &ContextStreamClient,
        identity: &str,
        workspace: Option<&str>,
        budget: Duration,
        force: bool,
    ) -> Arc<Vec<HostedTool>> {
        let config = client.config().await;
        let local = !config.is_http_transport && identity.starts_with("local:");
        let changed = || {
            local
                .then(|| CheckMarker::SettingsChanged.modified(identity, &config.api_url))
                .flatten()
        };
        if !force {
            if off_by(std::env::var(ENV_SWITCH).ok().as_deref()) {
                return Arc::new(Vec::new());
            }
            if let Some(tools) = self.fresh(identity, changed()) {
                return tools;
            }
        }
        let mut hash = DefaultHasher::new();
        identity.hash(&mut hash);
        let reader = &self.readers[hash.finish() as usize % self.readers.len()];
        let deadline = tokio::time::Instant::now() + budget;
        // A prefetch can have a longer deadline than tools/list. Waiting for
        // its read must not spend the caller's budget a second time.
        let _reading = if force {
            reader.lock().await
        } else {
            match tokio::time::timeout_at(deadline, reader.lock()).await {
                Ok(guard) => guard,
                Err(_) => {
                    return self
                        .entries
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(identity)
                        .filter(|entry| entry.settings_changed == changed())
                        .map(|entry| entry.read.tools())
                        .unwrap_or_default()
                }
            }
        };
        if force && local {
            CheckMarker::SettingsChanged.mark(identity, &config.api_url);
        }
        let changed = changed();
        if !force {
            if let Some(tools) = self.fresh(identity, changed) {
                return tools;
            }
        }
        // After a settings change, a failed refresh must not keep offering a
        // disabled check. Preserve 'shown' for notifications/tools/list_changed.
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(identity)
        {
            if force || changed != entry.settings_changed {
                if let Read::Known { tools, .. } = &mut entry.read {
                    Arc::make_mut(tools).retain(|tool| tool.name != "check");
                }
                entry.refresh_at = Instant::now();
            }
        }
        if off_by(std::env::var(ENV_SWITCH).ok().as_deref()) {
            return self.record(
                identity,
                Read::Known {
                    tools: Arc::new(Vec::new()),
                    speculative_checks: None,
                    account_wide: false,
                },
                changed,
            );
        }
        let remaining = if force {
            budget
        } else {
            deadline.saturating_duration_since(tokio::time::Instant::now())
        };
        let read_deadline = tokio::time::Instant::now() + remaining;
        let read = tokio::time::timeout(remaining, Read::fetch(client, workspace, remaining))
            .await
            .unwrap_or(Read::Unreachable);
        // This caller's listing goes by the answer for its own workspace; the hints file, which
        // every folder of the caller reads, keeps what holds in all of them (`read_to_keep`).
        if local {
            if let Some(Read::Known {
                tools,
                speculative_checks,
                ..
            }) = read_to_keep(client, workspace, &read, read_deadline).await
            {
                remember_hints(
                    identity,
                    &config.api_url,
                    &tools,
                    speculative_checks,
                    changed,
                )
                .await;
            }
        }
        self.record(identity, read, changed)
    }

    fn mark_shown(&self, identity: &str, shown: String) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(identity)
        {
            entry.shown = Some(shown);
        }
    }

    fn shown(&self, identity: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(identity)
            .and_then(|entry| entry.shown.clone())
    }
}

/// Read the local caller's command hints, refreshing them if they are missing
/// or stale. A failed refresh skips remote execution and is shared with the
/// next invocation so it doesn't wait on the same unreachable API.
pub async fn command_hints_for_run(
    client: &ContextStreamClient,
    session: &SessionManager,
    identity: &str,
    budget: Duration,
) -> Option<command_hints::Cache> {
    hints_within(client, session, identity, budget, true).await
}

/// [`command_hints_for_run`] for a run that has nowhere else to go (`run --remote-only`): a
/// refresh that failed for an earlier invocation does not answer for this one, which asks again.
pub async fn command_hints_for_remote_only(
    client: &ContextStreamClient,
    session: &SessionManager,
    identity: &str,
    budget: Duration,
) -> Option<command_hints::Cache> {
    hints_within(client, session, identity, budget, false).await
}

/// The hints of both, `heed_failure` being whether a refresh that failed lately is not tried again.
async fn hints_within(
    client: &ContextStreamClient,
    session: &SessionManager,
    identity: &str,
    budget: Duration,
    heed_failure: bool,
) -> Option<command_hints::Cache> {
    let config = client.config().await;
    let api_url = &config.api_url;
    let settings_changed = || CheckMarker::SettingsChanged.modified(identity, api_url);
    let changed = settings_changed();
    if let Some(cache) = command_hints::read(identity, api_url)
        .filter(|cache| cache.settings_changed == changed && cache.is_fresh(KNOWN_TTL))
    {
        return Some(cache);
    }
    // The list last read for this caller stands while the catalog cannot be read: an API that is
    // restarting or refuses a key it cannot check never turns remote checks off for every command
    // of the next five minutes (2026-12-21: a host's hints held no tools after the API's restart,
    // and its sessions ran their cargo locally).
    let last_good = || last_good_hints(command_hints::read(identity, api_url), changed);
    if heed_failure
        && CheckMarker::CatalogUnreachable
            .modified(identity, api_url)
            .filter(|failed| changed.is_none_or(|changed| *failed >= changed))
            .and_then(|failed| failed.elapsed().ok())
            .is_some_and(|age| age < UNREACHABLE_RETRY)
    {
        return last_good();
    }

    let deadline = tokio::time::Instant::now() + budget;
    let (workspace, read) = tokio::time::timeout_at(deadline, async {
        let workspace = workspace_of(client, session).await;
        let read = Read::fetch(client, workspace.as_deref(), budget).await;
        (workspace, read)
    })
    .await
    .unwrap_or((None, Read::Unreachable));
    match &read {
        Read::Known {
            tools,
            speculative_checks,
            ..
        } => {
            // This run goes by the answer for its own workspace; the hints file, which every
            // folder of the caller reads, keeps what holds in all of them (`read_to_keep`).
            let this_run = hints_cache(identity, api_url, tools, *speculative_checks, changed);
            let kept = read_to_keep(client, workspace.as_deref(), &read, deadline).await;
            if let Some(Read::Known {
                tools,
                speculative_checks,
                ..
            }) = kept
            {
                remember_hints(identity, api_url, &tools, speculative_checks, changed).await;
            }
            Some(this_run).filter(|cache| cache.settings_changed == settings_changed())
        }
        Read::Unreachable | Read::Refused => {
            if changed == settings_changed() {
                CheckMarker::CatalogUnreachable.mark(identity, api_url);
            }
            last_good()
        }
    }
}

/// The hints read before for this caller, when they still say what it may run: written under the
/// same settings (a check turned off since is never offered again) and naming a tool.
fn last_good_hints(
    cache: Option<command_hints::Cache>,
    changed: Option<SystemTime>,
) -> Option<command_hints::Cache> {
    cache.filter(|cache| cache.settings_changed == changed && !cache.tools.is_empty())
}

/// What a catalog read keeps in the caller's hints file. The editor hook and the run command keep
/// one file per caller, whatever folder it was read for (`command_hints::cache_path`), so it keeps
/// `read` itself unless `read` named a workspace and listed no tool for a reason that may be that
/// workspace's alone. The caller's answer with no workspace named is read then, within `deadline`,
/// and kept instead: one folder's workspace never empties every folder's list. 2026-12-21: on one
/// host a folder bound to a workspace the host's key could not read listed nothing, and every
/// remote check on the host ran locally until the file was read again. A list that names tools is
/// kept as it is: in a workspace that does not have them, a call is refused and runs where it is.
/// `None`: nothing to keep (the read failed, or the read without a workspace could not be made).
async fn read_to_keep(
    client: &ContextStreamClient,
    workspace: Option<&str>,
    read: &Read,
    deadline: tokio::time::Instant,
) -> Option<Read> {
    match read {
        Read::Known {
            tools,
            account_wide,
            ..
        } if tools.is_empty() && !account_wide && workspace.is_some() => {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, Read::fetch(client, None, remaining)).await {
                Ok(read @ Read::Known { .. }) => Some(read),
                _ => None,
            }
        }
        Read::Known { .. } => Some(read.clone()),
        Read::Unreachable | Read::Refused => None,
    }
}

/// Keep a local caller's command hints where the editor hook can read them,
/// including an empty catalog when a tool was taken away.
async fn remember_hints(
    identity: &str,
    api_url: &str,
    tools: &[HostedTool],
    speculative_checks: Option<bool>,
    changed: Option<SystemTime>,
) {
    let cache = hints_cache(identity, api_url, tools, speculative_checks, changed);
    // Best effort, and off the executor.
    let _ = tokio::task::spawn_blocking(move || command_hints::write(&cache)).await;
}

/// A local caller's command hints for `tools`, as one catalog read gave them.
fn hints_cache(
    identity: &str,
    api_url: &str,
    tools: &[HostedTool],
    speculative_checks: Option<bool>,
    changed: Option<SystemTime>,
) -> command_hints::Cache {
    let cached: Vec<CachedTool> = tools
        .iter()
        .filter_map(|tool| {
            Some(CachedTool {
                name: tool.name.clone(),
                transport: match tool.transport {
                    Transport::Api => "api",
                    Transport::Stream => "stream",
                }
                .to_string(),
                attachments: tool
                    .attachments
                    .iter()
                    .map(|attachment| match attachment {
                        Attachment::CheckoutSnapshot => "checkout_snapshot".to_string(),
                    })
                    .collect(),
                hints: tool.command_hints.clone()?,
            })
        })
        .collect();
    let mut cache = command_hints::Cache::new(identity, api_url, cached)
        .with_speculative_checks(speculative_checks);
    cache.settings_changed = changed;
    cache
}

/// The `tools/list` entries for `tools`, leaving out names `taken` says another
/// tool already has.
fn entries_for(tools: &[HostedTool], taken: &impl Fn(&str) -> bool) -> Vec<Value> {
    tools
        .iter()
        .filter(|tool| !taken(&tool.name))
        .map(HostedTool::list_entry)
        .collect()
}

/// The `tools/list` entries for the caller's hosted tools, recorded as what this
/// caller was shown. `taken` names the tools the registry already lists.
pub async fn listing_entries(
    gate: &HostedToolsGate,
    client: &ContextStreamClient,
    session: &SessionManager,
    budget: Duration,
    taken: impl Fn(&str) -> bool,
) -> Vec<Value> {
    let Some(identity) = crate::domains::slipstream::caller_identity(client).await else {
        return Vec::new();
    };
    let workspace = workspace_of(client, session).await;
    let tools = gate
        .tools(client, &identity, workspace.as_deref(), budget)
        .await;
    let entries = entries_for(&tools, &taken);
    gate.mark_shown(&identity, Value::Array(entries.clone()).to_string());
    entries
}

/// Whether what `tools/list` would show of the caller's hosted tools differs
/// from what it last showed this caller. Never before a first listing.
pub async fn listing_changed(
    gate: &HostedToolsGate,
    client: &ContextStreamClient,
    session: &SessionManager,
    taken: impl Fn(&str) -> bool,
) -> bool {
    let Some(identity) = crate::domains::slipstream::caller_identity(client).await else {
        return false;
    };
    let Some(shown) = gate.shown(&identity) else {
        return false;
    };
    let workspace = workspace_of(client, session).await;
    let tools = gate
        .tools(client, &identity, workspace.as_deref(), CHANGE_CHECK_BUDGET)
        .await;
    let now = Value::Array(entries_for(&tools, &taken)).to_string();
    now != shown
}

/// Refresh both the advertised tools and the editor hook's disk cache after
/// an account change, even before this caller's first tools/list.
pub async fn refresh_settings(client: &ContextStreamClient, workspace: Option<&str>) {
    if let Some(identity) = crate::domains::slipstream::caller_identity(client).await {
        HostedToolsGate::global()
            .read_catalog(client, &identity, workspace, LISTING_BUDGET, true)
            .await;
    }
}

/// The caller's hosted tool `name`, if the API defines one.
pub async fn find(
    gate: &HostedToolsGate,
    client: &ContextStreamClient,
    session: &SessionManager,
    name: &str,
) -> Option<HostedTool> {
    let identity = crate::domains::slipstream::caller_identity(client).await?;
    let workspace = workspace_of(client, session).await;
    gate.tools(client, &identity, workspace.as_deref(), LISTING_BUDGET)
        .await
        .iter()
        .find(|tool| tool.name == name)
        .cloned()
}

/// Read the caller's definitions in the background, so the `tools/list` after
/// an initialize finds them ready.
pub fn prefetch(
    gate: Arc<HostedToolsGate>,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
) {
    mcp_client::spawn_with_task_context(async move {
        if let Some(identity) = crate::domains::slipstream::caller_identity(&client).await {
            let workspace = workspace_of(&client, &session).await;
            gate.tools(
                &client,
                &identity,
                workspace.as_deref(),
                Duration::from_secs(10),
            )
            .await;
        }
    });
}

/// The workspace the caller works in, as the API is told it.
async fn workspace_of(client: &ContextStreamClient, session: &SessionManager) -> Option<String> {
    if let Some(scope) = Scope::of_the_call() {
        return scope.workspace.map(|id| id.to_string());
    }
    listing_workspace(client, session)
        .await
        .map(|id| id.to_string())
}

/// The project the caller works in, when known to the session, request auth, or local config.
async fn project_of(client: &ContextStreamClient, session: &SessionManager) -> Option<String> {
    if let Some(scope) = Scope::of_the_call() {
        return scope.project.map(|id| id.to_string());
    }
    let state = session.state().await;
    if let Some(project_id) = state.project_id {
        return Some(project_id.to_string());
    }
    if let Some(project_id) = mcp_client::get_task_auth_override().and_then(|a| a.project_id) {
        return Some(project_id.to_string());
    }
    let config = client.config().await;
    if config.is_http_transport {
        return None;
    }
    config.default_project_id.map(|id| id.to_string())
}

/// Extract the hosted call id from a `POST /hosted-tools/{name}/call` response payload.
pub fn call_id_of(data: &Value) -> Option<&str> {
    ["/call/id", "/stream/request/id"]
        .into_iter()
        .find_map(|path| data.pointer(path).and_then(Value::as_str))
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// Extract the hosted call `repo_key` from a `POST /hosted-tools/{name}/call` response payload.
pub fn repo_key_of(data: &Value) -> Option<&str> {
    data.pointer("/stream/request/repo_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
}

fn frame_field<'a>(frame: &'a Value, key: &str) -> Option<&'a Value> {
    frame.get(key).filter(|value| !value.is_null()).or_else(|| {
        frame
            .pointer(&format!("/tool_result/structuredContent/{key}"))
            .filter(|value| !value.is_null())
    })
}

fn frame_needs_diagnose(frame: &Value) -> bool {
    if frame.get("ran").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if frame
        .get("environment")
        .filter(|value| value.is_object())
        .is_some()
    {
        return false;
    }
    let non_zero_exit = frame
        .get("exit")
        .or_else(|| frame.pointer("/tool_result/structuredContent/exit"))
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
        || frame
            .pointer("/tool_result/isError")
            .and_then(Value::as_bool)
            == Some(true);
    if !non_zero_exit {
        return false;
    }
    if frame_field(frame, "diagnostics").is_some_and(Value::is_object) {
        return false;
    }
    let has_failures = frame_field(frame, "failures")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    let has_new_fob = frame_field(frame, "failing_on_base")
        .and_then(|value| value.get("new"))
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    has_failures || has_new_fob
}

/// Enrich a failing streamed result frame in place from
/// `POST /api/v1/mcp/hosted-tools/calls/{call_id}/diagnose` within a strict
/// `<100 ms` fail-open budget.
pub async fn enrich_frame_diagnostics(
    client: &ContextStreamClient,
    call_id: Option<&str>,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
    repo_key: Option<&str>,
    frame: &mut Value,
) {
    enrich_frame_diagnostics_within(
        DIAGNOSE_TIMEOUT,
        client,
        call_id,
        workspace_id,
        project_id,
        repo_key,
        frame,
    )
    .await;
}

/// [`enrich_frame_diagnostics`] waiting up to `timeout` instead of
/// `DIAGNOSE_TIMEOUT`. For a test of what is asked and how the answer lands:
/// a loaded host cannot promise a round trip within 95 ms, so with the real
/// bound such a test passes or fails by the host's load. The bound itself
/// is tested on a frozen clock (`run_fails_open_when_diagnose_endpoint_fails_or_times_out`).
#[doc(hidden)]
pub async fn enrich_frame_diagnostics_within(
    timeout: Duration,
    client: &ContextStreamClient,
    call_id: Option<&str>,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
    repo_key: Option<&str>,
    frame: &mut Value,
) {
    if !frame_needs_diagnose(frame) {
        return;
    }
    let Some(call_id) = call_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    let mut body = serde_json::Map::new();
    body.insert("budget_ms".to_string(), Value::from(DIAGNOSE_BUDGET_MS));
    if let Some(ws) = workspace_id.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("workspace_id".to_string(), Value::String(ws.to_string()));
    }
    if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("project_id".to_string(), Value::String(pid.to_string()));
    }
    if let Some(rk) = repo_key.map(str::trim).filter(|s| !s.is_empty()) {
        body.insert("repo_key".to_string(), Value::String(rk.to_string()));
    }
    if let Some(failures) = frame_field(frame, "failures").cloned() {
        body.insert("failures".to_string(), failures);
    }
    if let Some(fob) = frame_field(frame, "failing_on_base").cloned() {
        body.insert("failing_on_base".to_string(), fob);
    }
    let req_body = Value::Object(body);
    let Ok(Ok(answer)) = tokio::time::timeout(
        timeout,
        client.hosted_tool_diagnose(call_id, &req_body, timeout),
    )
    .await
    else {
        return;
    };
    if !answer.is_success() || !answer.data.is_object() {
        return;
    }
    let diag = answer.data;
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("diagnostics".to_string(), diag.clone());
    }
    if let Some(sc) = frame
        .pointer_mut("/tool_result/structuredContent")
        .and_then(Value::as_object_mut)
    {
        sc.entry("diagnostics".to_string()).or_insert(diag);
    }
}

/// Whose a call is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scope {
    pub workspace: Option<uuid::Uuid>,
    pub project: Option<uuid::Uuid>,
}

tokio::task_local! {
    /// The scope of the call in hand, when that is not the session's.
    static SCOPE: Scope;
}

impl Scope {
    /// The workspace and project of a call about another repository than the session's: what its
    /// folder is linked to, else the session's workspace and no project. `None` for a call about
    /// the session's own.
    pub(crate) async fn of(
        client: &ContextStreamClient,
        session: &SessionManager,
        place: &CallFolder,
    ) -> Option<Self> {
        if call_folder::is_the_sessions(client, session, place).await {
            return None;
        }
        let folder = place.folder.to_string_lossy();
        let linked = mcp_session::auto_init::resolve_workspace(&folder).await;
        Some(match linked {
            Some(link) => Self {
                workspace: Some(link.workspace_id),
                project: link.project_id,
            },
            None => Self {
                workspace: listing_workspace(client, session).await,
                project: None,
            },
        })
    }

    /// See [`SCOPE`].
    pub(super) fn of_the_call() -> Option<Self> {
        SCOPE.try_with(Clone::clone).ok()
    }
}

/// The answer to a call that has no outcome to tell, and why. It says so in both its parts: a
/// program looks at `ran`, and a client may show its model the fields alone.
fn no_outcome(words: String) -> ToolResult {
    ToolResult {
        structured_content: Some(serde_json::json!({"ran": false, "reason": words})),
        content: vec![ContentItem::text(words)],
        is_error: true,
        meta: None,
    }
}

/// Why a snapshot that a call to `tool` needs was not taken, and what to do instead: the
/// command that it was to run, where it has one.
fn snapshot_refusal(tool: &str, arguments: &Value, why: &str) -> ToolResult {
    let Some(command) = arguments["command"].as_str() else {
        return no_outcome(format!(
            "{tool} was not run: it needs a snapshot of this checkout and none was taken ({why}). Do what it was for yourself."
        ));
    };
    not_run(tool, command, arguments["cwd"].as_str().unwrap_or(""), why)
}

/// Results of calls whose caller gave up on them (its own timeout came first),
/// kept for the same call asked again: keyed by tool, workspace, the checkout's
/// tree and the arguments, each handed out once.
static GIVEN_UP: OnceLock<Mutex<Vec<(String, Instant, ToolResult)>>> = OnceLock::new();
/// How long a finished result waits for its caller to come back.
const GIVEN_UP_TTL: Duration = Duration::from_secs(900);
/// Results kept at once.
const GIVEN_UP_MAX: usize = 8;

fn given_up() -> std::sync::MutexGuard<'static, Vec<(String, Instant, ToolResult)>> {
    GIVEN_UP
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn keep_given_up(key: String, result: ToolResult) {
    let mut kept = given_up();
    kept.retain(|(_, at, _)| at.elapsed() < GIVEN_UP_TTL);
    kept.retain(|(other, _, _)| *other != key);
    if kept.len() >= GIVEN_UP_MAX {
        kept.remove(0);
    }
    kept.push((key, Instant::now(), result));
}

/// Whether a result is kept for this tool, workspace and arguments, whatever the checkout was.
fn has_given_up(prefix: &str) -> bool {
    let wanted = format!("{prefix}\0");
    let mut kept = given_up();
    kept.retain(|(_, at, _)| at.elapsed() < GIVEN_UP_TTL);
    kept.iter().any(|(key, _, _)| key.starts_with(&wanted))
}

/// Whether a result waits for a caller that gave up on it and may ask again.
pub fn keeps_given_up_results() -> bool {
    let mut kept = given_up();
    kept.retain(|(_, at, _)| at.elapsed() < GIVEN_UP_TTL);
    !kept.is_empty()
}

fn take_given_up(key: &str) -> Option<ToolResult> {
    let mut kept = given_up();
    kept.retain(|(_, at, _)| at.elapsed() < GIVEN_UP_TTL);
    let position = kept.iter().position(|(other, _, _)| other == key)?;
    Some(kept.remove(position).2)
}

/// What a call on a stream came to.
enum Streamed {
    /// The service ran it and said how it went.
    Ran(ToolResult),
    /// It was not run there; the caller is told to do it itself.
    NotRun(ToolResult),
}

/// A snapshot a tool asked for, begun: whose checkout it is is known, and the
/// rest is being taken while the caller goes on. Dropping it stops that.
pub struct PendingSnapshot {
    /// What a call that carries no more of the snapshot sends: the repository's identity.
    pub identity: Value,
    /// The folder the call is about, relative to the repository's root (`""` for the root).
    pub folder: String,
    task: Option<tokio::task::JoinHandle<Result<CheckoutSnapshot, SnapshotError>>>,
}

impl Drop for PendingSnapshot {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl PendingSnapshot {
    /// [`PendingSnapshot::finish`] for a call with `arguments`: when it runs a
    /// `command` (in its `cwd`, from the root, when it names one), a type
    /// check's inputs that git ignores go with it, exactly as they are here
    /// ([`CheckoutSnapshot::carry_type_check_inputs`]), or the result says why
    /// the check is for the caller to run.
    pub async fn finish_for(
        self,
        tool: &str,
        arguments: &Value,
    ) -> Result<CheckoutSnapshot, ToolResult> {
        let taken = self.finish().await;
        let mut snapshot =
            taken.map_err(|error| snapshot_refusal(tool, arguments, &error.to_string()))?;
        if let Some(command) = arguments["command"].as_str() {
            let folder = arguments["cwd"].as_str();
            if let Err(why) = snapshot.carry_type_check_inputs(folder, command).await {
                return Err(snapshot_refusal(tool, arguments, &why));
            }
        }
        Ok(snapshot)
    }

    /// The finished snapshot, or why there is none.
    pub async fn finish(mut self) -> Result<CheckoutSnapshot, SnapshotError> {
        let taken = match self.task.take() {
            Some(task) => task.await.ok(),
            None => None,
        };
        taken.unwrap_or_else(|| Err(SnapshotError::Io("it could not be finished".into())))
    }
}

/// Begin the snapshot a tool asks for (`None` for a tool that asks for none) of
/// the checkout `folder` is in, or say why it cannot be taken. Refusals that do
/// not need the whole checkout (the person's switches, no repository, a
/// submodule's files in it) come at once, before anything is sent anywhere.
pub async fn begin_snapshot(
    tool: &HostedTool,
    folder: &Path,
) -> Result<Option<PendingSnapshot>, SnapshotError> {
    if !tool.takes_a_checkout() {
        return Ok(None);
    }
    let start = CheckoutSnapshot::begin(folder).await?;
    let identity = start.identity();
    let folder = start.folder().to_string();
    let task = tokio::spawn(start.complete());
    Ok(Some(PendingSnapshot {
        identity,
        folder,
        task: Some(task),
    }))
}

const CREDIT_RETRY: Duration = Duration::from_secs(180);
pub const CREDIT_MESSAGE: &str = "Your account is out of Context Credits for remote checks.";
pub const ADD_CREDITS: &str = "Add credits at https://contextstream.io/account/billing";

#[derive(Debug)]
pub enum CallRefusal {
    OutOfCredits,
    Other(ToolResult),
}

impl CallRefusal {
    /// Why the call was not taken, in one line.
    pub fn reason(&self) -> String {
        match self {
            Self::OutOfCredits => CREDIT_MESSAGE.to_string(),
            Self::Other(result) => result
                .content
                .iter()
                .find_map(|item| match item {
                    ContentItem::Text { text } => frames::display_text(text),
                    _ => None,
                })
                .unwrap_or_else(|| "the call was not taken".to_string()),
        }
    }

    fn into_result(self) -> ToolResult {
        match self {
            Self::OutOfCredits => no_outcome(format!(
                "{CREDIT_MESSAGE} Run the command locally. {ADD_CREDITS}"
            )),
            Self::Other(result) => result,
        }
    }
}

/// Local calls (including one-shot hook processes) share a timestamp on disk.
/// The HTTP gateway keeps only scoped, expiring entries in its own memory.
async fn credit_cooldown(client: &ContextStreamClient, remember: bool) -> bool {
    let Some(identity) = crate::domains::slipstream::caller_identity(client).await else {
        return false;
    };
    let config = client.config().await;
    if !config.is_http_transport {
        if remember {
            CheckMarker::OutOfCredits.mark(&identity, &config.api_url);
        }
        return CheckMarker::OutOfCredits
            .modified(&identity, &config.api_url)
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age < CREDIT_RETRY);
    }
    static REFUSED: OnceLock<Mutex<HashMap<(String, String), Instant>>> = OnceLock::new();
    let mut refused = REFUSED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let key = (identity, config.api_url);
    if remember {
        refused.retain(|_, at| at.elapsed() < CREDIT_RETRY);
        if refused.len() < MAX_ENTRIES {
            refused.insert(key, Instant::now());
        }
        return true;
    }
    refused
        .get(&key)
        .is_some_and(|at| at.elapsed() < CREDIT_RETRY)
}

/// Make the call to the API: its answer's data, or the result that says why
/// there is none.
pub async fn call_api(
    client: &ContextStreamClient,
    session: &SessionManager,
    tool: &HostedTool,
    arguments: &Value,
    checkout: Option<Value>,
) -> Result<Value, CallRefusal> {
    call_api_with_trace(client, session, tool, arguments, checkout, None).await
}

async fn call_api_with_trace(
    client: &ContextStreamClient,
    session: &SessionManager,
    tool: &HostedTool,
    arguments: &Value,
    checkout: Option<Value>,
    verification_trace_id: Option<uuid::Uuid>,
) -> Result<Value, CallRefusal> {
    if tool.name == "check" && credit_cooldown(client, false).await {
        return Err(CallRefusal::OutOfCredits);
    }
    let refused = |words: String| {
        CallRefusal::Other(if tool.takes_a_checkout() {
            no_outcome(words)
        } else {
            ToolResult::error(words)
        })
    };
    let mut body = serde_json::json!({ "arguments": arguments });
    if let Some(workspace) = workspace_of(client, session).await {
        body["workspace_id"] = Value::String(workspace);
    }
    if let Some(checkout) = checkout {
        body["checkout"] = checkout;
    }
    if let Some(trace) = verification_trace_id {
        body["verification_trace_id"] = serde_json::json!(trace);
    }
    let answer = match client
        .hosted_tool_call(&tool.name, &body, CALL_TIMEOUT)
        .await
    {
        Ok(answer) => answer,
        Err(error) => {
            return Err(refused(format!(
                "{} could not be reached: {error}",
                tool.name
            )))
        }
    };
    if tool.name == "check" && answer.insufficient_credits() {
        credit_cooldown(client, true).await;
        return Err(CallRefusal::OutOfCredits);
    }
    if !answer.is_success() {
        return Err(refused(answer.error_message().unwrap_or_else(|| {
            format!("{} failed (HTTP {})", tool.name, answer.status)
        })));
    }
    Ok(answer.data)
}

/// Run a call to `tool` with `arguments`, as whoever called gave them. Every
/// failure is a tool error the caller reads, never a protocol error. A call that
/// is about a checkout is run in the one it names, and its answer says which
/// that is ([`call_folder`]). Such an answer is the command's output, a failed
/// one's too, so a coding agent's client gets its text alone
/// ([`crate::text_answers::for_a_model`]).
pub async fn run(
    client: &ContextStreamClient,
    session: &SessionManager,
    tool: &HostedTool,
    arguments: Value,
) -> ToolResult {
    if !tool.takes_a_checkout() {
        let grant_off = grant_session::off_in_env();
        return run_as(client, session, tool, arguments, None, None, grant_off).await;
    }
    let named = call_folder::named_in(&arguments);
    crate::text_answers::for_a_model(match call_folder::of_call(client, session, named).await {
        Ok(place) => {
            let scope = Scope::of(client, session, &place).await;
            let mut result = run_in(client, session, tool, arguments, &place, scope, None).await;
            place.name_in(&mut result);
            result
        }
        Err(unplaced) => no_outcome(unplaced.words(&tool.name)),
    })
}

/// Run a call to `tool`, which is about a checkout, at `place`, whatever folder
/// its `arguments` name. It is of the session's workspace and project unless
/// `scope` says of which it is.
pub(crate) async fn run_in(
    client: &ContextStreamClient,
    session: &SessionManager,
    tool: &HostedTool,
    mut arguments: Value,
    place: &CallFolder,
    scope: Option<Scope>,
    verification_trace_id: Option<uuid::Uuid>,
) -> ToolResult {
    if let Some(arguments) = arguments.as_object_mut() {
        // The API takes the folder from the top of the checkout, for a tool that runs in one.
        arguments.remove(call_folder::ARGUMENT);
        let below = place.below_top();
        let known = tool.input_schema.pointer("/properties/cwd").is_some();
        if known && !below.is_empty() {
            arguments.insert(call_folder::ARGUMENT.to_string(), Value::String(below));
        }
    }
    let run = run_as(
        client,
        session,
        tool,
        arguments,
        Some(place.top()),
        verification_trace_id,
        grant_session::off_in_env(),
    );
    match scope {
        Some(scope) => SCOPE.scope(scope, run).await,
        None => run.await,
    }
}

/// Run a call to `tool`, for the checkout whose top folder is `checkout` where
/// it is about one. `grant_off`: the session grant is switched off
/// ([`grant_session::ENV_SWITCH`]).
async fn run_as(
    client: &ContextStreamClient,
    session: &SessionManager,
    tool: &HostedTool,
    arguments: Value,
    checkout_top: Option<&Path>,
    verification_trace_id: Option<uuid::Uuid>,
    grant_off: bool,
) -> ToolResult {
    let streamed = tool.transport == Transport::Stream;
    let workspace = workspace_of(client, session).await.unwrap_or_default();
    let top = checkout_top.map(|top| top.display().to_string());
    let kept = format!(
        "{}\0{workspace}\0{}\0{arguments}",
        tool.name,
        top.unwrap_or_default()
    );
    // Held until the call is over: the snapshot owns the objects it will be asked for.
    let mut pending = match checkout_top {
        Some(top) => match begin_snapshot(tool, top).await {
            Ok(pending) => pending,
            Err(error) => return snapshot_refusal(&tool.name, &arguments, &error.to_string()),
        },
        None => None,
    };
    let mut snapshot: Option<CheckoutSnapshot> = None;
    let mut checkout: Option<Value> = None;
    // A call to a tool that answers on a stream carries only who the repository
    // is, so it is made while the rest of the snapshot is taken. A call asked
    // again after its caller gave up on it picks up what that run found, when
    // the checkout is the same, so it waits for the snapshot to look for it.
    let overlap = streamed && !has_given_up(&kept);
    if let Some(begun) = pending.take() {
        if overlap {
            checkout = Some(begun.identity.clone());
            pending = Some(begun);
        } else {
            let taken = match begun.finish_for(&tool.name, &arguments).await {
                Ok(taken) => taken,
                Err(refusal) => return refusal,
            };
            checkout = Some(if streamed {
                taken.identity()
            } else {
                taken.attachment()
            });
            snapshot = Some(taken);
        }
    }
    if let (true, Some(taken)) = (streamed, &snapshot) {
        if let Some(done) = take_given_up(&format!("{kept}\0{}", taken.target_tree)) {
            return done;
        }
    }
    // What a call that comes back for its run sends again: who the repository is.
    let checkout_again = checkout.clone().filter(|_| streamed);
    // THE SESSION GRANT: a call the API has described before goes on the session its
    // workspace's grant opens, with no word to the API, when the description and the grant are
    // both on hand. Whatever keeps the session from carrying it (a session that does not open
    // or is refused, anything this client does not expect of one) leaves the call unmade, and
    // it is made below as every call is. The API is asked for a grant beside such a call,
    // never in front of one.
    let grant = if grant_off {
        None
    } else {
        SessionGrant::of(
            client,
            session,
            tool,
            &arguments,
            checkout.as_ref(),
            verification_trace_id,
        )
        .await
    };
    let mut on_session: Option<Streamed> = None;
    let held = match &grant {
        Some(grant) => grant.held_call(grant_session::USABLE_OVER_S).await,
        None => None,
    };
    if let Some(data) = held {
        if let Some(begun) = pending.take() {
            snapshot = match begun.finish_for(&tool.name, &arguments).await {
                Ok(taken) => Some(taken),
                Err(refusal) => return refusal,
            };
        }
        let workspace_id = workspace_of(client, session).await;
        let project_id = project_of(client, session).await;
        let (ran, unmade) = run_stream(
            &tool.name,
            &data,
            snapshot.as_ref(),
            client,
            workspace_id.as_deref(),
            project_id.as_deref(),
            || async {
                call_api_with_trace(
                    client,
                    session,
                    tool,
                    &arguments,
                    checkout_again.clone(),
                    verification_trace_id,
                )
                .await
                .map_err(|refusal| refusal.reason())
            },
        )
        .await;
        // A call the session left unmade ran nothing there: it is made below, once, and
        // whatever it lacked (a new grant) is asked for beside it.
        if unmade.is_none() {
            on_session = Some(ran);
        }
    }
    let data = match &on_session {
        Some(_) => Value::Null,
        None => {
            if let Some(grant) = &grant {
                grant.ask_beside(grant_session::USABLE_OVER_S).await;
            }
            let answer = call_api_with_trace(
                client,
                session,
                tool,
                &arguments,
                checkout,
                verification_trace_id,
            )
            .await;
            match answer {
                Ok(data) => {
                    if let Some(grant) = &grant {
                        grant.learn(&data);
                    }
                    data
                }
                Err(failure) => return failure.into_result(),
            }
        }
    };
    if let Some(begun) = pending.take() {
        snapshot = match begun.finish_for(&tool.name, &arguments).await {
            Ok(taken) => Some(taken),
            Err(refusal) => return refusal,
        };
    }
    if let (Some(snapshot), Some(command)) = (&snapshot, arguments["command"].as_str()) {
        let config = client.config().await;
        if tool.name == "check"
            && !config.is_http_transport
            && arguments["speculative"] != true
            && arguments["prepare"] != true
        {
            if let Some(key) = config.api_key.as_deref() {
                let identity = command_hints::local_identity(key);
                let enabled = speculative_opt_in(&identity, &config.api_url);
                if enabled {
                    let repo = prepare_repo_key(&snapshot.repo_name, &snapshot.origin_sha256);
                    if let Some(path) = command_hints::speculative_path(
                        "recent",
                        &[&identity, &config.api_url, &repo],
                    ) {
                        let digest = command_hints::command_digest(
                            arguments["cwd"].as_str().unwrap_or(""),
                            command,
                        );
                        let _ = command_hints::update_speculative_state(
                            &path,
                            |recent: &mut Vec<String>| {
                                recent.retain(|entry| entry != &digest);
                                recent.insert(0, digest);
                                recent.truncate(5);
                            },
                        );
                    }
                }
            }
        }
    }
    let workspace_id = workspace_of(client, session).await;
    let project_id = project_of(client, session).await;
    let mut result = match tool.transport {
        Transport::Api => result_from(&tool.name, &data, String::new()),
        Transport::Stream => match match on_session {
            Some(ran) => ran,
            None => {
                run_stream(
                    &tool.name,
                    &data,
                    snapshot.as_ref(),
                    client,
                    workspace_id.as_deref(),
                    project_id.as_deref(),
                    || async {
                        call_api_with_trace(
                            client,
                            session,
                            tool,
                            &arguments,
                            checkout_again.clone(),
                            verification_trace_id,
                        )
                        .await
                        .map_err(|refusal| refusal.reason())
                    },
                )
                .await
                .0
            }
        } {
            Streamed::Ran(result) => {
                let abandoned = peer::current().is_some_and(|peer| peer.was_cancelled());
                if let (true, Some(taken)) = (abandoned, &snapshot) {
                    keep_given_up(format!("{kept}\0{}", taken.target_tree), result.clone());
                }
                result
            }
            Streamed::NotRun(result) => result,
        },
    };
    if tool.name == "check" {
        crate::domains::hosted_tools_contract::verify_consumer_contracts(
            client,
            session,
            &arguments,
            snapshot.as_ref(),
            &mut result,
        )
        .await;
    }
    result
}

/// The stream an API answer names for a call.
#[derive(Debug)]
pub struct StreamCall<'a> {
    pub url: &'a str,
    pub token: &'a str,
    pub protocol: Option<&'a str>,
    /// The description of the run the API made.
    pub request: &'a Value,
    /// The command it is for, as the API has it.
    pub command: &'a str,
    /// The folder it is run from, inside the repository.
    pub cwd: &'a str,
}

/// Read the stream out of an API answer, or say how the answer is wrong.
pub fn stream_call(data: &Value) -> Result<StreamCall<'_>, String> {
    let stream = data.get("stream").filter(|stream| stream.is_object());
    let url = stream.and_then(|s| s.get("url")).and_then(Value::as_str);
    let token = stream.and_then(|s| s.get("token")).and_then(Value::as_str);
    let (Some(stream), Some(url), Some(token)) = (stream, url, token) else {
        return Err("the API named no stream for this call".to_string());
    };
    let Some(request) = stream.get("request").filter(|request| request.is_object()) else {
        return Err("the API described no run for this call".to_string());
    };
    Ok(StreamCall {
        url,
        token,
        protocol: stream.get("protocol").and_then(Value::as_str),
        request,
        command: request
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        cwd: request
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    })
}

/// Run the call on its stream: open it, send the checkout, answer what the
/// service asks of it, and return the service's `result` frame. What the
/// service sends meanwhile goes to `events`. `tool_result` asks the service to
/// make the tool's result itself (it then sends no output as it goes) and
/// `buffered` that the caller takes the output at the end (see [`Delivery`]).
/// The service is also told about the local environment while the stream is
/// opened ([`environment::describe`]). The error is why the call was not run
/// there, in words for the caller.
pub async fn drive_stream(
    call: &StreamCall<'_>,
    snapshot: &CheckoutSnapshot,
    delivery: Delivery,
    events: tokio::sync::mpsc::UnboundedSender<Event>,
) -> Result<Value, String> {
    stream_usable(call)?;
    let hello = hello_of(call, snapshot, delivery)?;
    let named = named_exact(&hello);
    let deadline = frames::deadline_of(call.request);
    let outcome = async {
        let (socket, pack, environment) = tokio::join!(
            frames::connect(call.url, call.token),
            snapshot.initial_pack(),
            environment::describe(call.request, &snapshot.root)
        );
        let socket = socket?;
        let pack = pack.map_err(|e| ExchangeError::Snapshot(e.to_string()))?;
        let hello = frames::with_environment(hello, environment);
        frames::exchange_with_pack(socket, &hello, pack, snapshot, deadline, events).await
    }
    .await;
    match outcome {
        Ok(frame) if type_check_inputs::unheard(&named, &frame) => {
            type_check_inputs::note_unheard();
            Err(type_check_inputs::UNHEARD.to_string())
        }
        other => other.map_err(|error| reason_of(&error).to_string()),
    }
}

/// What [`type_check_inputs::unheard`] reads of a hello: the paths it named in `exact`.
fn named_exact(hello: &Value) -> Value {
    serde_json::json!({ "exact": hello.get("exact").cloned().unwrap_or(Value::Null) })
}

/// Whether the call's stream is one this client opens: a protocol it knows,
/// and no variable set here that changes the command and is never sent (then
/// the stream is not opened, and the caller runs the command here).
fn stream_usable(call: &StreamCall<'_>) -> Result<(), String> {
    if call.protocol != Some(frames::PROTOCOL) {
        return Err("its stream is of a kind this client does not know".to_string());
    }
    if let Some(name) = frames::set_here(call.request, |variable| {
        std::env::var_os(variable).is_some()
    }) {
        return Err(format!(
            "this session sets {name}, which changes what the command does and is never sent"
        ));
    }
    Ok(())
}

/// The hello of a call, before the local environment is added.
fn hello_of(
    call: &StreamCall<'_>,
    snapshot: &CheckoutSnapshot,
    delivery: Delivery,
) -> Result<Value, String> {
    let env = frames::forwarded_env(call.request, |variable| std::env::var(variable).ok());
    frames::hello(call.request, snapshot.request_fields(), env, delivery)
}

/// When a call comes back for a run whose stream broke, counted from the
/// break in [`REJOIN_UNIT`]s: at once, then at 2, 5, 10, 15, 25, 35 and 45,
/// for as long as the service keeps the run ([`REJOIN_WINDOW`]). A try that
/// takes longer moves the next one to its own time, never later. Two tries
/// two seconds apart were too few (ticket c965d86d, 2026-12-07): a check's
/// stream was closed 1,274 s into the call while its machine was deep in
/// swap. The machine's door answered 502 to both tries, and the run went on
/// there with nobody to take its result. The door's answer comes on the
/// call's own stream, as a result with nothing run: until 2026-12-22 that was
/// read as "the run is gone" and ended the tries at the first one.
const REJOIN_AT: [u32; 8] = [0, 2, 5, 10, 15, 25, 35, 45];
/// How long after the break a call may still come back, in
/// [`REJOIN_UNIT`]s. The service keeps a run for a minute.
const REJOIN_WINDOW: u32 = 50;
/// The unit of [`REJOIN_AT`] and [`REJOIN_WINDOW`]: a second. In this
/// crate's tests it is a fiftieth of one, so a test of a run that is given up
/// on does not wait out the whole window.
#[cfg(not(test))]
const REJOIN_UNIT: Duration = Duration::from_secs(1);
#[cfg(test)]
const REJOIN_UNIT: Duration = Duration::from_millis(20);
/// How long the API is given to answer the call that comes back.
const REJOIN_CALL_WAIT: Duration = Duration::from_secs(15);
/// The most times one run is joined again.
const REJOINS_MAX: usize = 8;
/// What the person is told when the stream of a kept run breaks.
pub const REJOIN_NOTICE: &str = "the connection to the remote run broke; joining the run again";

/// Why a call on a stream came to no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoResult {
    /// Why, in the words every caller of a stream is given.
    pub reason: String,
    /// How the stream ended, when it was open and ended before a result.
    pub ended: Option<String>,
    /// Why the run was not joined again, when a call came back for it.
    pub not_joined: Option<String>,
    /// The caller's stop was given: the socket was closed with a closing frame.
    pub stopped: bool,
}

impl NoResult {
    fn plain(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            ended: None,
            not_joined: None,
            stopped: false,
        }
    }

    fn with_join(&self, mut words: String) -> String {
        if let Some(why) = &self.not_joined {
            words.push_str("; the run could not be joined again: ");
            words.push_str(why);
        }
        words
    }

    /// All of it in one clause: the reason, how the stream ended, and why
    /// the run was not joined again.
    pub fn words(&self) -> String {
        self.with_join(match &self.ended {
            Some(ended) => format!("{}: {ended}", self.reason),
            None => self.reason.clone(),
        })
    }

    /// The same for a line that already says the run ended without a result:
    /// how the stream ended (else the reason), and why it was not joined again.
    pub fn how(&self) -> String {
        self.with_join(self.ended.clone().unwrap_or_else(|| self.reason.clone()))
    }
}

/// What a run on a stream came to.
#[derive(Debug, Clone, PartialEq)]
pub struct Driven {
    /// The service's `result` frame.
    pub frame: Value,
    /// The API's answer to the call that was given the result, when that was
    /// a call that came back for the run and not the first one. The run's
    /// record is that call's.
    pub joined_call: Option<Value>,
}

/// [`drive_stream`] for a run a person waits on. Every hello carries the
/// run's key ([`frames::Run`]). When the stream ends before a result, the
/// service said it keeps the run and `stop` was not given, the call is made
/// again (`call_again` asks the API for a new call of the same tool and
/// arguments, and returns its data or why there is none) with the same key
/// and what this client holds of the run. A call that is answered `joined`
/// goes on where the output stopped; `events` is told once per break
/// ([`Event::Notice`]). A service that no longer has the run, or cannot be
/// reached at any of [`REJOIN_AT`] within [`REJOIN_WINDOW`], ends the call as
/// it ended before, with the last reason and how many tries were made. When
/// `stop` is given, the socket is closed with a closing frame so
/// the service stops the run at once.
pub async fn drive_run<F, Fut>(
    call: &StreamCall<'_>,
    snapshot: &CheckoutSnapshot,
    delivery: Delivery,
    events: tokio::sync::mpsc::UnboundedSender<Event>,
    stop: frames::Stop,
    call_again: F,
) -> Result<Driven, NoResult>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    drive_run_acknowledging(call, snapshot, delivery, events, stop, None, call_again).await
}

/// [`drive_run`] for a run that takes files back (`take`): every call of the
/// run tells the service what `acknowledged` hears was taken of them
/// ([`frames::Run::acknowledge`]), so the service sends no further ahead than
/// its window.
pub async fn drive_run_acknowledging<F, Fut>(
    call: &StreamCall<'_>,
    snapshot: &CheckoutSnapshot,
    delivery: Delivery,
    events: tokio::sync::mpsc::UnboundedSender<Event>,
    stop: frames::Stop,
    acknowledged: Option<frames::Acknowledged>,
    call_again: F,
) -> Result<Driven, NoResult>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let mut unmade = None;
    drive_run_noting(
        call,
        snapshot,
        delivery,
        events,
        stop,
        acknowledged,
        call_again,
        &mut unmade,
    )
    .await
}

/// [`drive_run_acknowledging`] for a call that may be one on a session with
/// a grant: `unmade` is set when the session did not carry the call and
/// nothing of it was run there, so that the caller makes it again as a call
/// with a token of its own.
#[allow(clippy::too_many_arguments)]
pub async fn drive_run_noting<F, Fut>(
    call: &StreamCall<'_>,
    snapshot: &CheckoutSnapshot,
    delivery: Delivery,
    events: tokio::sync::mpsc::UnboundedSender<Event>,
    stop: frames::Stop,
    acknowledged: Option<frames::Acknowledged>,
    mut call_again: F,
    unmade: &mut Option<Unmade>,
) -> Result<Driven, NoResult>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    stream_usable(call).map_err(NoResult::plain)?;
    let hello = hello_of(call, snapshot, delivery).map_err(NoResult::plain)?;
    // A call that named paths git ignores (a type check's generated inputs) is believed only
    // when its answer says what the run had there.
    let named = named_exact(&hello);
    let mut stopping = stop.clone();
    let mut run = frames::Run::new(stop);
    if let Some(acknowledged) = acknowledged {
        run.acknowledge(acknowledged);
    }
    let mut described = None;
    let mut outcome = one_call(call, hello, snapshot, &events, &mut run, &mut described).await;
    let mut joined_call = None;
    let mut joins = 0;
    loop {
        let error = match outcome {
            Ok(frame) if type_check_inputs::unheard(&named, &frame) => {
                type_check_inputs::note_unheard();
                return Err(NoResult::plain(type_check_inputs::UNHEARD));
            }
            Ok(frame) => return Ok(Driven { frame, joined_call }),
            Err(error) => error,
        };
        if let ExchangeError::Session(why) = &error {
            *unmade = Some(why.clone());
            return Err(NoResult::plain(reason_of(&error)));
        }
        let broke = Instant::now();
        let mut failure = NoResult {
            reason: reason_of(&error).to_string(),
            ended: run.end().map(frames::StreamEnd::words),
            not_joined: None,
            stopped: matches!(error, ExchangeError::Stopped),
        };
        let stopped = |mut failure: NoResult| {
            failure.reason = reason_of(&ExchangeError::Stopped).to_string();
            failure.stopped = true;
            failure
        };
        // A stop given as the stream ended is a stop: no call comes back for the run.
        if stopping.is_set() {
            return Err(stopped(failure));
        }
        let comes_back = matches!(error, ExchangeError::Ended | ExchangeError::Wire(_))
            && run.kept()
            && run.end().is_some();
        if !comes_back {
            return Err(failure);
        }
        if joins >= REJOINS_MAX {
            failure.not_joined = Some(format!("its stream broke {} times", joins + 1));
            return Err(failure);
        }
        joins += 1;
        let _ = events.send(Event::Notice(REJOIN_NOTICE.to_string()));
        run.join_next();
        let mut why = String::new();
        let mut next = None;
        let mut tries = 0;
        for at in REJOIN_AT {
            let wait = (REJOIN_UNIT * at).saturating_sub(broke.elapsed());
            tokio::select! {
                biased;
                () = stopping.given() => return Err(stopped(failure)),
                () = tokio::time::sleep(wait) => {}
            }
            if broke.elapsed() >= REJOIN_UNIT * REJOIN_WINDOW {
                if why.is_empty() {
                    why = "the time the service keeps a run for had passed".to_string();
                }
                break;
            }
            tries += 1;
            let answer = tokio::select! {
                biased;
                () = stopping.given() => return Err(stopped(failure)),
                answer = tokio::time::timeout(REJOIN_CALL_WAIT, call_again()) => answer,
            };
            let data = match answer {
                Ok(Ok(data)) => data,
                Ok(Err(reason)) => {
                    why = reason;
                    continue;
                }
                Err(_) => {
                    why = "the API did not answer in time".to_string();
                    continue;
                }
            };
            let prepared = stream_call(&data).and_then(|again| {
                stream_usable(&again)?;
                let hello = hello_of(&again, snapshot, delivery)?;
                Ok((again, hello))
            });
            let (again, hello) = match prepared {
                Ok(prepared) => prepared,
                Err(reason) => {
                    why = reason;
                    continue;
                }
            };
            match one_call(&again, hello, snapshot, &events, &mut run, &mut described).await {
                Err(ExchangeError::Stopped) => return Err(stopped(failure)),
                // The service has no such run any more: asking again would only start it again.
                Err(ExchangeError::NotJoined(reason)) => {
                    why = reason;
                    break;
                }
                // Turned away before it reached the run, which may still be there: the next try, at its time.
                Err(ExchangeError::NotReached(reason)) => why = reason,
                Err(error) if !run.joined() => why = reason_of(&error).to_string(),
                result => {
                    next = Some(result);
                    joined_call = Some(data);
                    break;
                }
            }
        }
        match next {
            Some(result) => outcome = result,
            None => {
                if tries > 1 {
                    why = format!(
                        "{why} ({tries} tries in {} s)",
                        broke.elapsed().as_secs_f64().round()
                    );
                }
                failure.not_joined = Some(why);
                return Err(failure);
            }
        }
    }
}

/// One call of a run with a key: open its socket and exchange its frames. The
/// local environment is described once a run (`described`).
async fn one_call(
    call: &StreamCall<'_>,
    hello: Value,
    snapshot: &CheckoutSnapshot,
    events: &tokio::sync::mpsc::UnboundedSender<Event>,
    run: &mut frames::Run,
    described: &mut Option<Option<Value>>,
) -> Result<Value, ExchangeError> {
    if grant_session::is_grant(call.token) {
        return session_call(call, hello, snapshot, events, run, described).await;
    }
    let deadline = frames::deadline_of(call.request);
    let known = described.clone();
    let describe = async {
        match known {
            Some(environment) => environment,
            None => environment::describe(call.request, &snapshot.root).await,
        }
    };
    let (socket, pack, environment) = tokio::join!(
        frames::connect(call.url, call.token),
        snapshot.initial_pack(),
        describe
    );
    *described = Some(environment.clone());
    let socket = socket?;
    let pack = pack.map_err(|e| ExchangeError::Snapshot(e.to_string()))?;
    let hello = frames::with_environment(hello, environment);
    frames::exchange_run(
        socket,
        &hello,
        pack,
        snapshot,
        deadline,
        events.clone(),
        run,
    )
    .await
}

/// [`one_call`] for a call whose token is a session grant: its frames go on a
/// stream of the session kept for the workspace
/// ([`grant_session::Sessions::open`]), and are exchanged as on a socket of
/// its own. How the stream ended decides what the call's outcome means:
/// - a session that did not open, a grant the service refused (the refusal is
///   its answer to the stream, and ran nothing) or was over before the call
///   began, a kept session that had gone, and anything this client does not
///   expect of a session: the call was not made
///   ([`ExchangeError::Session`]), and is made again by the caller;
/// - any other end: the outcome is the call's, as on a socket of its own.
///
/// A grant that is over or did not work is dropped on the way
/// ([`grant_session::Grants`]).
async fn session_call(
    call: &StreamCall<'_>,
    hello: Value,
    snapshot: &CheckoutSnapshot,
    events: &tokio::sync::mpsc::UnboundedSender<Event>,
    run: &mut frames::Run,
    described: &mut Option<Option<Value>>,
) -> Result<Value, ExchangeError> {
    let deadline = frames::deadline_of(call.request);
    let known = described.clone();
    let describe = async {
        match known {
            Some(environment) => environment,
            None => environment::describe(call.request, &snapshot.root).await,
        }
    };
    let sessions = grant_session::Sessions::global();
    let grants = grant_session::Grants::global();
    let key = format!("{}\0{}", call.url, repo_key_in(call.request));
    let (opened, pack, environment) = tokio::join!(
        sessions.open(&key, call.url, call.token),
        snapshot.initial_pack(),
        describe
    );
    *described = Some(environment.clone());
    let (socket, stream) = match opened {
        Ok(opened) => opened,
        Err(why) => {
            grants.failed(call.token);
            return Err(ExchangeError::Session(Unmade::NotOpened(why)));
        }
    };
    let pack = pack.map_err(|e| ExchangeError::Snapshot(e.to_string()))?;
    let hello = frames::with_environment(hello, environment);
    let outcome = frames::exchange_run(
        socket,
        &hello,
        pack,
        snapshot,
        deadline,
        events.clone(),
        run,
    )
    .await;
    let ran = outcome
        .as_ref()
        .is_ok_and(|frame| frame.get("ran").and_then(Value::as_bool) == Some(true));
    let mut ending = Box::pin(stream.end(outcome.is_ok()));
    let Ending { end, sent } = if ran {
        // A result that ran is the call's, whatever follows it on the session. Its stream's
        // end is waited for a moment only, so that the next call finds the session kept; a
        // later end still says what became of the grant.
        match tokio::time::timeout(SESSION_END_GRACE, &mut ending).await {
            Ok(ending) => ending,
            Err(_) => {
                let token = call.token.to_string();
                tokio::spawn(async move {
                    match ending.await.end {
                        CallEnd::Over => grants.over(&token),
                        CallEnd::Refused | CallEnd::Surprise(_) => grants.failed(&token),
                        CallEnd::Ended | CallEnd::Closed => {}
                    }
                });
                return outcome;
            }
        }
    } else {
        ending.await
    };
    // The service's own word that it ran nothing of the call: a result that did not run, with
    // exit 2 (it refuses the grant, or the call's hello).
    let refusal = !ran
        && outcome
            .as_ref()
            .is_ok_and(|frame| frame.get("exit").and_then(Value::as_i64) == Some(2));
    if refusal {
        match &end {
            CallEnd::Over => grants.over(call.token),
            CallEnd::Refused | CallEnd::Surprise(_) | CallEnd::Closed => grants.failed(call.token),
            CallEnd::Ended => {}
        }
        let why = match end {
            CallEnd::Refused => Unmade::Refused,
            _ => Unmade::Declined,
        };
        return Err(ExchangeError::Session(why));
    }
    // Nothing of the run came back: no frame of it is held.
    let nothing = outcome.is_err() && run.have() == 0;
    match end {
        CallEnd::Refused if nothing => {
            grants.failed(call.token);
            Err(ExchangeError::Session(Unmade::Refused))
        }
        CallEnd::Over if nothing => {
            grants.over(call.token);
            Err(ExchangeError::Session(Unmade::Over))
        }
        // The session closed, or did the unexpected, before the call's `OPEN` went out:
        // nothing of the call was sent.
        CallEnd::Closed | CallEnd::Surprise(_) if nothing && !sent => {
            grants.failed(call.token);
            Err(ExchangeError::Session(Unmade::Unsent))
        }
        CallEnd::Over => {
            grants.over(call.token);
            outcome
        }
        // The `OPEN` was sent and the session ended in a way that says nothing of it: the
        // call may have run. It is not made again; its outcome is what a call on a socket
        // of its own comes to when its socket ends that way. The workspace's next calls
        // are made as before.
        CallEnd::Refused | CallEnd::Surprise(_) | CallEnd::Closed => {
            grants.failed(call.token);
            outcome
        }
        CallEnd::Ended => outcome,
    }
}

/// The repository's key in what the API made of a call.
fn repo_key_in(request: &Value) -> &str {
    request
        .get("repo_key")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// How long a call that has its result waits for its stream's end on the
/// session. The service ends a stream as it sends the result.
const SESSION_END_GRACE: Duration = Duration::from_millis(250);
/// How long what the API made of a call is used for the same call again.
const LEARNED_FOR: Duration = Duration::from_secs(grant_store::REQUEST_FOR_S);
/// How long the API is given to answer with a grant.
const GRANT_WAIT: Duration = Duration::from_secs(5);

/// What the API made of the calls it was asked for (the `request` of each
/// answer's stream), by who asked, where, and for what.
fn learned() -> std::sync::MutexGuard<'static, HashMap<String, (Instant, Value)>> {
    static LEARNED: OnceLock<Mutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();
    LEARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A call that a session with a grant may carry, and what is known for it:
/// the grant of its workspace and what the API made of the same call before,
/// in this process or kept on disk by another ([`grant_store`]).
///
/// The API is never asked for a grant in front of a call. A call that finds
/// both on hand goes on the session with no word to the API
/// ([`SessionGrant::held_call`]); any other is made as before, and the grant
/// is asked for beside it on a task nobody waits for
/// ([`SessionGrant::ask_beside`]), unless the API said less than ten minutes
/// ago that the caller has none.
pub struct SessionGrant {
    client: ContextStreamClient,
    /// The name the call goes by: the caller, the API, the workspace, the
    /// arguments and whose checkout it is.
    key: String,
    identity: String,
    api_url: String,
    workspace_id: Option<String>,
    /// The repository's key as this client makes it, for a grant asked for
    /// before the API has named it.
    repo_key: Option<String>,
}

impl SessionGrant {
    /// The session grant's side of a call, when it is one a session may
    /// carry: a `check` on a stream, by a caller of this machine, that is
    /// neither a speculative run nor a prepare (the API keeps accounts of its
    /// own for each of those) and belongs to no verification trace (the API
    /// records the call in it).
    pub async fn of(
        client: &ContextStreamClient,
        session: &SessionManager,
        tool: &HostedTool,
        arguments: &Value,
        checkout: Option<&Value>,
        verification_trace_id: Option<uuid::Uuid>,
    ) -> Option<Self> {
        if tool.transport != Transport::Stream
            || tool.name != "check"
            || verification_trace_id.is_some()
            || arguments.get("speculative").and_then(Value::as_bool) == Some(true)
            || arguments.get("prepare").and_then(Value::as_bool) == Some(true)
        {
            return None;
        }
        let config = client.config().await;
        if config.is_http_transport {
            return None;
        }
        let identity = crate::domains::slipstream::caller_identity(client).await?;
        let workspace_id = workspace_of(client, session).await;
        let key = format!(
            "{identity}\0{}\0{}\0{arguments}\0{}",
            config.api_url,
            workspace_id.as_deref().unwrap_or_default(),
            checkout.map(Value::to_string).unwrap_or_default()
        );
        let text = |path: &str| {
            checkout
                .and_then(|c| c.pointer(path))
                .and_then(Value::as_str)
        };
        let repo_key = text("/repo/name")
            .zip(text("/repo/origin_sha256"))
            .map(|(name, origin)| prepare_repo_key(name, origin));
        Some(Self {
            client: client.clone(),
            key,
            identity,
            api_url: config.api_url,
            workspace_id,
            repo_key,
        })
    }

    /// What is kept of this call, when the API made it less than a quarter
    /// of an hour ago: its `request`, and the `service` address its stream
    /// was at.
    fn request(&self) -> Option<Value> {
        let here = learned()
            .get(&self.key)
            .filter(|(at, _)| at.elapsed() < LEARNED_FOR)
            .map(|(_, request)| request.clone());
        here.or_else(|| grant_store::Store::user()?.request(&self.key))
    }

    /// Keep what the API made of this call, from its answer `data`: its
    /// `request` and the address of its stream, here and on disk. A request
    /// that says it is a speculative run or a prepare is not kept, whatever
    /// the arguments said. Nothing is written to disk while the API's word
    /// is that the workspace has no grant.
    pub fn learn(&self, data: &Value) {
        let Ok(call) = stream_call(data) else {
            return;
        };
        let says = |key: &str| call.request.get(key).and_then(Value::as_bool) == Some(true);
        if call.protocol != Some(frames::PROTOCOL)
            || repo_key_in(call.request).is_empty()
            || says("speculative")
            || says("prepare")
        {
            return;
        }
        let kept = serde_json::json!({ "request": call.request, "service": call.url });
        let off = grant_session::Grants::global()
            .holding(&self.grant_key(repo_key_in(call.request)), 0)
            == grant_session::Holding::Off;
        if let Some(store) = grant_store::Store::user().filter(|_| !off) {
            store.keep_request(&self.key, &kept);
        }
        let mut all = learned();
        all.retain(|_, (at, _)| at.elapsed() < LEARNED_FOR);
        if all.len() >= MAX_ENTRIES {
            all.clear();
        }
        all.insert(self.key.clone(), (Instant::now(), kept));
    }

    /// The name a grant, or the note that there is none, goes by: the
    /// caller, the API, the workspace the calls are made in and the
    /// repository's key. The API signs a grant for all four, so none of them
    /// may be left out: one workspace's grant never carries another's call,
    /// and the API's "none" for one says nothing of another.
    fn grant_key(&self, repo_key: &str) -> String {
        format!(
            "{}\0{}\0{}\0{repo_key}",
            self.identity,
            self.api_url,
            self.workspace_id.as_deref().unwrap_or_default()
        )
    }

    fn fetch(&self, repo_key: &str) -> grant_session::Fetch {
        let mut body = serde_json::json!({ "workspace": repo_key });
        if let Some(workspace) = &self.workspace_id {
            body["workspace_id"] = Value::String(workspace.clone());
        }
        let client = self.client.clone();
        Arc::new(move || {
            let (client, body) = (client.clone(), body.clone());
            Box::pin(async move { fetch_grant(&client, &body).await })
        })
    }

    /// The answer the API would give for this call, with the session's
    /// address and the grant in the place of a stream's address and a call's
    /// token, and what the API made of the call as its `request`, under a
    /// new id.
    fn on_session(grant: &Grant, mut request: Value) -> Value {
        let id = uuid::Uuid::new_v4().simple().to_string();
        request["id"] = Value::String(format!("mc-{}", &id[..16]));
        serde_json::json!({
            "stream": {
                "url": grant.url,
                "token": grant.token,
                "protocol": frames::PROTOCOL,
                "request": request,
            },
        })
    }

    /// This call as one on its workspace's session, when what the API made
    /// of it and a grant with more than `least_s` seconds left are both on
    /// hand, and the grant's session is at the service the API named for the
    /// call's stream. The API is not asked for anything. `None` also when the
    /// caller is out of credit: the call as before then says so. A grant used
    /// with under a minute left is asked for again behind the call.
    pub async fn held_call(&self, least_s: u64) -> Option<Value> {
        let kept = self.request()?;
        let request = kept.get("request").filter(|request| request.is_object())?;
        let service = kept.get("service").and_then(Value::as_str)?;
        if credit_cooldown(&self.client, false).await {
            return None;
        }
        let repo_key = repo_key_in(request).to_string();
        let key = self.grant_key(&repo_key);
        let grants = grant_session::Grants::global();
        let grant_session::Holding::Grant(grant) = grants.holding(&key, least_s) else {
            return None;
        };
        if !grant.at_the_service_of(service) {
            return None;
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        if grant.exp <= now + grant_session::REFRESH_UNDER_S {
            grants.ask_behind(&key, self.fetch(&repo_key));
        }
        Some(Self::on_session(&grant, request.clone()))
    }

    /// Ask the API for the workspace's grant beside a call that is made as
    /// before, on a task nobody waits for: only when no grant with more than
    /// `least_s` seconds left is on hand, the API has not said in the last
    /// ten minutes that there is none, and the caller is not out of credit
    /// (the API would only say so again). The next call finds the answer.
    pub async fn ask_beside(&self, least_s: u64) {
        if credit_cooldown(&self.client, false).await {
            return;
        }
        let kept = self.request();
        let repo_key = kept
            .as_ref()
            .and_then(|kept| kept.get("request"))
            .map(repo_key_in)
            .filter(|key| !key.is_empty())
            .or(self.repo_key.as_deref());
        let Some(repo_key) = repo_key else {
            return;
        };
        let key = self.grant_key(repo_key);
        let grants = grant_session::Grants::global();
        if grants.holding(&key, least_s) == grant_session::Holding::Nothing {
            grants.ask_behind(&key, self.fetch(repo_key));
        }
    }
}

/// Ask the API for a grant. 403 is its word that grants are not enabled for
/// the caller; an API that does not know the route (404, 405), does not take
/// the workspace (400), or answers with what is no grant has none either: not
/// asked again for ten minutes, by any process. Any other refusal (no credit,
/// too many calls) or failure is for now only.
async fn fetch_grant(client: &ContextStreamClient, body: &Value) -> Result<Grant, NoGrant> {
    match client.hosted_tool_grant(body, GRANT_WAIT).await {
        Ok(answer) if answer.is_success() => {
            grant_session::grant_of(&answer.data).ok_or(NoGrant::Off)
        }
        Ok(answer) if matches!(answer.status, 400 | 403..=405) => Err(NoGrant::Off),
        _ => Err(NoGrant::NotNow),
    }
}

/// Run the call the API answered with a stream for, and turn its result into the tool's;
/// the service's heartbeats are reported as progress while it runs. Beside it, for a call
/// on a session with a grant: why the session did not carry it, when it did not.
async fn run_stream<F, Fut>(
    name: &str,
    data: &Value,
    snapshot: Option<&CheckoutSnapshot>,
    client: &ContextStreamClient,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
    call_again: F,
) -> (Streamed, Option<Unmade>)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let call = match stream_call(data) {
        Ok(call) => call,
        Err(message) => {
            let result = no_outcome(format!("{name}: {message}"));
            return (Streamed::NotRun(result), None);
        }
    };
    let Some(snapshot) = snapshot else {
        let result = no_outcome(format!(
            "{name} was not run: it needs a snapshot of this checkout and none was taken"
        ));
        return (Streamed::NotRun(result), None);
    };
    let (events, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    // The service's heartbeats keep the caller's own clock from running out
    // (clients that reset their timeout on progress). Plain heartbeats pass on
    // nothing the service said; structured stage progress updates forward the
    // step, total, and sanitized stage message.
    let peer = peer::current().filter(peer::CallPeer::reports_progress);
    let started = Instant::now();
    let pump = async {
        let mut active_stage: Option<(u64, u64)> = None;
        while let Some(event) = inbox.recv().await {
            let Some(peer) = &peer else {
                continue;
            };
            match event {
                // What the service says for the person (`Event::Info`) keeps the caller's
                // clock going as a heartbeat does, and is passed on no more than one is: a
                // tool call's answer is the one the service makes.
                Event::Heartbeat | Event::Info(_) => {
                    let (progress, total) = match active_stage {
                        Some((step, total)) => (step as f64, Some(total as f64)),
                        None => (started.elapsed().as_secs_f64().clamp(0.1, 0.9), None),
                    };
                    peer.progress(progress, total, Some("still running")).await;
                }
                Event::StageProgress {
                    stage,
                    step,
                    total,
                    message,
                } => {
                    active_stage = Some((step, total));
                    let summary = message.unwrap_or_else(|| format!("[{step}/{total}] {stage}"));
                    peer.progress(step as f64, Some(total as f64), Some(&summary))
                        .await;
                }
                // The stream broke and the run is being joined again: said as progress.
                Event::Notice(text) => {
                    let (progress, total) = match active_stage {
                        Some((step, total)) => (step as f64, Some(total as f64)),
                        None => (started.elapsed().as_secs_f64().clamp(0.1, 0.9), None),
                    };
                    peer.progress(progress, total, Some(&text)).await;
                }
                // A tool call takes nothing back: only `contextstream-mcp run` asks for files.
                Event::Output(_)
                | Event::Artifact(_)
                | Event::ArtifactData(_)
                | Event::TreeAt(_) => {}
            }
        }
    };
    // A caller that gives up on a tool call does not stop its run: the result is kept for
    // the same call asked again (see `keep_given_up`), so no stop is ever given here.
    let mut unmade = None;
    let (outcome, ()) = tokio::join!(
        drive_run_noting(
            &call,
            snapshot,
            Delivery::ToolResult,
            events,
            frames::Stop::never(),
            None,
            call_again,
            &mut unmade,
        ),
        pump
    );
    let streamed = match outcome {
        Ok(Driven {
            mut frame,
            joined_call,
        }) => {
            // A run that was joined again is recorded under the call that got its result.
            let answered = joined_call.as_ref().unwrap_or(data);
            // A call that ran on a session has no record at the API to look its failure up by.
            if joined_call.is_some() || !grant_session::is_grant(call.token) {
                enrich_frame_diagnostics(
                    client,
                    call_id_of(answered),
                    workspace_id,
                    project_id,
                    repo_key_of(answered),
                    &mut frame,
                )
                .await;
            }
            match interpret(name, call.command, call.cwd, &frame) {
                Streamed::Ran(result) => Streamed::Ran(with_what_stays_there(
                    result,
                    call.command,
                    &snapshot.root.join(call.cwd),
                    exit_of(&frame) == Some(0),
                )),
                not_run => not_run,
            }
        }
        // Its stream ended, or never began: whether the run there did is not known.
        Err(failure) => Streamed::NotRun(without_remote_result(
            name,
            call.command,
            call.cwd,
            &failure.words(),
        )),
    };
    (streamed, unmade)
}

/// What the service's `result` frame comes to: the result it made, or that it
/// did not run the command.
fn interpret(name: &str, command: &str, cwd: &str, frame: &Value) -> Streamed {
    if frame.get("ran").and_then(Value::as_bool) != Some(true) {
        if let Some(error) = frames::error_there(frame) {
            return Streamed::NotRun(without_remote_result(name, command, cwd, &error));
        }
        let Some(reason) = frames::declined_reason(frame) else {
            return Streamed::NotRun(not_run(
                name,
                command,
                cwd,
                "the service declined to run it",
            ));
        };
        let explanation = frames::decline_explanation(&reason);
        let class = frame.get("refused_class").and_then(Value::as_str);
        let mut result = if frame.get("exit").and_then(Value::as_i64) == Some(2) {
            // The command is not taken as written, or its call is not: nothing of it ran.
            let why = format!("the service declined to run it ({explanation})");
            not_run(name, command, cwd, &why)
        } else {
            // The run may have begun and been ended, which a result does not say: only that it has none.
            let why = if frames::from_the_service_itself(frame) {
                // No machine is to blame, such as for an account that is low on credits: the reason says it all.
                explanation.to_string()
            } else if matches!(class, Some("repo" | "session")) {
                // The check needs this machine: its files, its tools, or the files that the run itself writes.
                format!("the remote machine can't stand in for this one ({explanation})")
            } else {
                // The machine's own trouble, such as too little memory or disk, or a cause it does not class.
                format!("the remote machine gave none ({explanation})")
            };
            without_remote_result(name, command, cwd, &why)
        };
        if let Some(Value::Object(fields)) = &mut result.structured_content {
            fields.insert("declined_reason".into(), Value::String(reason));
            if frame.get("refused_code").is_some()
                || frame.get("refused_class").is_some()
                || frame.get("detail").is_some()
            {
                for key in ["refused_code", "refused_class", "detail"] {
                    if let Some(val) = frame.get(key).and_then(Value::as_str) {
                        fields.insert(key.into(), Value::String(val.to_string()));
                    }
                }
            }
        }
        return Streamed::NotRun(result);
    }
    if !says_how_it_ended(frame) {
        return Streamed::NotRun(no_result(name, command, cwd));
    }
    if let Some(made) = frame.get("tool_result").filter(|made| made.is_object()) {
        let mut enriched = made.clone();
        if let Some(sc) = enriched
            .get_mut("structuredContent")
            .and_then(Value::as_object_mut)
        {
            for key in ["failures", "failing_on_base", "diagnostics"] {
                if !sc.contains_key(key) {
                    if let Some(val) = frame.get(key).filter(|v| !v.is_null()) {
                        sc.insert(key.to_string(), val.clone());
                    }
                }
            }
        } else if let Some(obj) = enriched.as_object_mut() {
            let mut sc = serde_json::Map::new();
            for key in ["failures", "failing_on_base", "diagnostics"] {
                if let Some(val) = frame.get(key).filter(|v| !v.is_null()) {
                    sc.insert(key.to_string(), val.clone());
                }
            }
            if !sc.is_empty() {
                obj.insert("structuredContent".to_string(), Value::Object(sc));
            }
        }
        return Streamed::Ran(result_from(name, &enriched, String::new()));
    }
    // It ran but sent no formatted result: the command's own status is all there is,
    // enriched with diagnostics when present on the frame.
    let Some(exit) = exit_of(frame) else {
        return Streamed::NotRun(no_result(name, command, cwd));
    };
    let mut sc = serde_json::Map::new();
    sc.insert("exit".to_string(), Value::from(exit));
    sc.insert("ran".to_string(), Value::Bool(true));
    for key in ["failures", "failing_on_base", "diagnostics"] {
        if let Some(val) = frame.get(key).filter(|v| !v.is_null()) {
            sc.insert(key.to_string(), val.clone());
        }
    }
    let sc_val = Value::Object(sc);
    let text = format_diagnostic_report(&sc_val, "")
        .unwrap_or_else(|| format!("{name}: the command exited with status {exit}."));
    Streamed::Ran(ToolResult {
        content: vec![ContentItem::text(text)],
        structured_content: Some(sc_val),
        is_error: exit != 0,
        meta: None,
    })
}

/// The result of a command that ran in the remote copy of `folder`, which also
/// says what it made that is not in this checkout: a build's files, or the
/// report of its tests. Both in its text and in its fields, since some clients
/// show the model only one of the two.
fn with_what_stays_there(
    mut result: ToolResult,
    command: &str,
    folder: &Path,
    passed: bool,
) -> ToolResult {
    let Some(what) = typed_builds::stays_there(command, folder, passed) else {
        return result;
    };
    let note = format!(
        "It ran on another machine: {what} are there, not in this checkout. If you need them here, run the command yourself."
    );
    if let Some(Value::Object(fields)) = &mut result.structured_content {
        fields.insert("note".into(), Value::String(note.clone()));
    }
    result.content.push(ContentItem::text(note));
    result
}

/// The command's own exit status in the service's `result` frame, or in the
/// result the service made of it; `None` when neither names one.
pub(super) fn exit_of(frame: &Value) -> Option<i64> {
    frame.get("exit").and_then(Value::as_i64).or_else(|| {
        frame
            .pointer("/tool_result/structuredContent/exit")
            .and_then(Value::as_i64)
    })
}

/// Whether a `result` frame that says the command ran also says how it ended:
/// an exit status, or a made result that says whether it is an error.
fn says_how_it_ended(frame: &Value) -> bool {
    exit_of(frame).is_some()
        || ["/tool_result/isError", "/tool_result/is_error"]
            .iter()
            .any(|at| frame.pointer(at).is_some_and(Value::is_boolean))
}

/// Why a `result` frame that says the command ran, and not how it ended, is no
/// result: nobody knows whether it passed.
pub(super) const NO_EXIT: &str =
    "the result did not arrive (the service said that it ran, and not how it ended)";

/// The caller is told that nobody knows how the command ended, and never that it passed.
fn no_result(name: &str, command: &str, cwd: &str) -> ToolResult {
    let place = if cwd.is_empty() {
        String::new()
    } else {
        format!(" (from the folder {cwd})")
    };
    no_outcome(format!(
        "{name}: {NO_EXIT}. It has neither passed nor failed. Run it again, or yourself: {command}{place}"
    ))
}

/// The caller is told that the call was not run remotely and what to do instead.
fn not_run(name: &str, command: &str, cwd: &str, reason: &str) -> ToolResult {
    run_it_here(
        &format!("{name} was not run remotely"),
        command,
        cwd,
        reason,
    )
}

/// The caller is told that the call has no result from there and what to do instead, where a run may have begun: one
/// that the service ended for want of credits read "was not run remotely".
fn without_remote_result(name: &str, command: &str, cwd: &str, reason: &str) -> ToolResult {
    run_it_here(
        &format!("{name} has no remote result"),
        command,
        cwd,
        reason,
    )
}

fn run_it_here(what: &str, command: &str, cwd: &str, reason: &str) -> ToolResult {
    let place = if cwd.is_empty() {
        String::new()
    } else {
        format!(" (from the folder {cwd})")
    };
    no_outcome(format!(
        "{what}: {reason}. Run it yourself: {command}{place}"
    ))
}

fn reason_of(error: &ExchangeError) -> &'static str {
    match error {
        ExchangeError::Silent(_) => "the service did not answer in time",
        ExchangeError::Ended => "the connection ended before a result",
        ExchangeError::Deadline => "it ran past its limits",
        ExchangeError::Wire(_) => "the service could not be reached",
        ExchangeError::Protocol(_) => {
            "the service answered in a way this client does not understand"
        }
        ExchangeError::Snapshot(_) => "the checkout could not be offered to it",
        ExchangeError::Stopped => "it was stopped here",
        ExchangeError::NotJoined(_) | ExchangeError::NotReached(_) => {
            "the run could not be joined again"
        }
        ExchangeError::Session(_) => "the session could not carry the call",
    }
}

fn failure_label(item: &Value) -> String {
    let file = item.get("file").and_then(Value::as_str).unwrap_or("");
    let line = item.get("line").and_then(Value::as_i64);
    let col = item.get("col").and_then(Value::as_i64);
    let code = item
        .get("error_code")
        .or_else(|| item.get("code"))
        .or_else(|| item.get("rule"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let symbol = item
        .get("symbol")
        .or_else(|| item.get("test"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = item.get("message").and_then(Value::as_str).unwrap_or("");
    let mut loc = String::new();
    if !file.is_empty() {
        loc.push_str(file);
        if let Some(l) = line.filter(|l| *l > 0) {
            loc.push_str(&format!(":{l}"));
            if let Some(c) = col.filter(|c| *c > 0) {
                loc.push_str(&format!(":{c}"));
            }
        }
    }
    let mut parts = Vec::new();
    if !loc.is_empty() {
        parts.push(loc);
    }
    if !code.is_empty() {
        parts.push(format!("[{code}]"));
    }
    if !symbol.is_empty() {
        parts.push(format!("({symbol})"));
    }
    if !message.is_empty() {
        let short: String = message.chars().take(160).collect();
        parts.push(short);
    }
    let callers: Vec<&str> = item
        .get("callers")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).take(3).collect())
        .unwrap_or_default();
    if !callers.is_empty() {
        parts.push(format!("callers: {}", callers.join(", ")));
    }
    let defs: Vec<&str> = item
        .get("definitions")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).take(2).collect())
        .unwrap_or_default();
    if !defs.is_empty() {
        parts.push(format!("defs: {}", defs.join(", ")));
    }
    parts.join(" ")
}

fn is_noisy_passing_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("compiling ")
        || lower.starts_with("checking ")
        || lower.starts_with("downloading ")
        || lower.starts_with("downloaded ")
        || lower.starts_with("finished ")
        || lower.starts_with("running ")
        || lower.starts_with("pass ")
        || lower.starts_with("✓ ")
        || lower.starts_with("ok ")
        || lower.starts_with("--- pass")
        || lower.starts_with("=== run")
        || (lower.starts_with("test ") && lower.ends_with(" ... ok"))
        || (lower.starts_with("ok\t") || lower.starts_with("ok  "))
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let h_bytes = haystack.as_bytes();
    let mut start = 0usize;
    while start <= haystack.len() {
        let Some(rel) = haystack[start..].find(needle) else {
            return false;
        };
        let idx = start + rel;
        let end = idx + needle.len();
        let left_ok = idx == 0 || !is_ident_byte(h_bytes[idx - 1]);
        let right_ok = end == h_bytes.len() || !is_ident_byte(h_bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        let step = haystack[idx..].chars().next().map_or(1, char::len_utf8);
        start = idx + step;
    }
    false
}

fn item_codes_lower(items: &[Value]) -> std::collections::HashSet<String> {
    let mut codes = std::collections::HashSet::new();
    for item in items {
        for key in ["error_code", "code", "rule"] {
            if let Some(val) = item.get(key).and_then(Value::as_str) {
                let v = val.trim();
                if v.len() >= 3 {
                    codes.insert(v.to_ascii_lowercase());
                }
            }
        }
    }
    codes
}

fn item_files_lower(items: &[Value]) -> std::collections::HashSet<String> {
    let mut files = std::collections::HashSet::new();
    for item in items {
        if let Some(val) = item.get("file").and_then(Value::as_str) {
            let v = val.trim();
            if v.len() >= 3 {
                files.insert(v.to_ascii_lowercase());
                if let Some(base) = v.rsplit('/').next() {
                    if base.len() >= 3 {
                        files.insert(base.to_ascii_lowercase());
                    }
                }
            }
        }
    }
    files
}

fn line_matches_any_token(line_lower: &str, tokens: &[String]) -> bool {
    tokens.iter().any(|t| contains_token(line_lower, t))
}

fn line_matches_symbol_or_test(line_lower: &str, items: &[Value]) -> bool {
    items.iter().any(|item| {
        for key in ["symbol", "test"] {
            if let Some(val) = item.get(key).and_then(Value::as_str) {
                let v = val.trim();
                if v.len() >= 3 && contains_token(line_lower, &v.to_ascii_lowercase()) {
                    return true;
                }
            }
        }
        false
    })
}

fn line_matches_identity(line_lower: &str, items: &[Value]) -> bool {
    items.iter().any(|item| {
        for key in ["file", "symbol", "test"] {
            if let Some(val) = item.get(key).and_then(Value::as_str) {
                let v = val.trim();
                if v.len() >= 3 && contains_token(line_lower, &v.to_ascii_lowercase()) {
                    return true;
                }
                if key == "file" {
                    if let Some(base) = v.rsplit('/').next() {
                        if base.len() >= 3 && contains_token(line_lower, &base.to_ascii_lowercase())
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    })
}

fn line_matches_code(
    line_lower: &str,
    items: &[Value],
    excluded_codes: Option<&std::collections::HashSet<String>>,
) -> bool {
    items.iter().any(|item| {
        for key in ["error_code", "code", "rule"] {
            if let Some(val) = item.get(key).and_then(Value::as_str) {
                let v = val.trim();
                if v.len() >= 3 {
                    let lower = v.to_ascii_lowercase();
                    if excluded_codes.is_some_and(|ex| ex.contains(&lower)) {
                        continue;
                    }
                    if contains_token(line_lower, &lower) {
                        return true;
                    }
                }
            }
        }
        false
    })
}

fn is_pytest_failure_section_header(trimmed: &str) -> bool {
    trimmed.starts_with("____ ")
        || (trimmed.len() > 8 && trimmed.starts_with("____") && trimmed.ends_with("____"))
}

fn is_pytest_banner_header(trimmed: &str) -> bool {
    trimmed.starts_with("==== ")
        || (trimmed.len() > 8 && trimmed.starts_with("====") && trimmed.ends_with("===="))
}

fn is_pytest_captured_subheader(trimmed: &str) -> bool {
    if !(trimmed.len() > 8 && trimmed.starts_with("----") && trimmed.ends_with("----")) {
        return false;
    }
    let inner = trimmed.trim_matches('-').trim().to_ascii_lowercase();
    inner.starts_with("live log ")
        || (inner.starts_with("captured ")
            && (inner.ends_with(" call")
                || inner.ends_with(" setup")
                || inner.ends_with(" teardown")))
}

fn is_cargo_test_section_header(trimmed: &str) -> bool {
    !is_pytest_captured_subheader(trimmed)
        && trimmed.len() > 8
        && trimmed.starts_with("----")
        && (trimmed.ends_with(" stdout ----") || trimmed.ends_with(" stderr ----"))
}

fn is_non_captured_dash_header(trimmed: &str) -> bool {
    !is_pytest_captured_subheader(trimmed)
        && (trimmed.starts_with("---- ")
            || (trimmed.len() > 8 && trimmed.starts_with("----") && trimmed.ends_with("----")))
}

fn is_test_case_header_line(trimmed: &str) -> bool {
    trimmed.starts_with("FAILED ")
        || trimmed.starts_with("ERROR ")
        || trimmed.starts_with("FAIL ")
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("● ")
        || trimmed.starts_with("× ")
        || trimmed.starts_with("✗ ")
}

fn is_named_error_or_exception_line(trimmed: &str) -> bool {
    let Some((prefix, rest)) = trimmed.split_once(':') else {
        return false;
    };
    if prefix.is_empty()
        || !(prefix.ends_with("Error") || prefix.ends_with("Exception"))
        || prefix.contains("..")
    {
        return false;
    }
    let bytes = prefix.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        return false;
    }
    let final_segment = prefix.rsplit('.').next().unwrap_or(prefix);
    if !final_segment
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_uppercase())
    {
        return false;
    }
    rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace())
}

fn is_goroutine_header_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("goroutine ") else {
        return false;
    };
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    digits > 0 && rest[digits..].starts_with(" [")
}

fn is_go_stack_frame_line(trimmed: &str) -> bool {
    trimmed.ends_with(')')
        || trimmed.starts_with("created by ")
        || trimmed.starts_with("...")
        || trimmed.starts_with("[originating from goroutine ")
}

fn is_failure_header_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    is_test_case_header_line(trimmed)
        || trimmed.starts_with("error[")
        || lower.starts_with("error:")
        || lower.starts_with("fatal:")
        || lower.starts_with("panic:")
        || is_named_error_or_exception_line(trimmed)
}

fn is_failure_continuation_line(line: &str, trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if line.starts_with(' ') || line.starts_with('\t') {
        return true;
    }
    if trimmed.starts_with('|')
        || trimmed.starts_with("-->")
        || trimmed.starts_with("= ")
        || trimmed.starts_with("> ")
        || trimmed.starts_with("E ")
        || trimmed.starts_with("E\t")
        || trimmed.starts_with("at ")
        || trimmed.starts_with("_ _ _")
        || is_named_error_or_exception_line(trimmed)
        || is_goroutine_header_line(trimmed)
        || trimmed.starts_with("note:")
        || trimmed.starts_with("help:")
        || trimmed.starts_with("left:")
        || trimmed.starts_with("right:")
        || trimmed.starts_with("❯")
        || trimmed.starts_with("Expected:")
        || trimmed.starts_with("Received:")
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("Serialized Error:")
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if (lower.starts_with("assertion ") && lower.contains("failed"))
        || (trimmed.starts_with("thread '") && trimmed.contains(" panicked"))
    {
        return true;
    }
    if let Some((prefix, _)) = trimmed.split_once('|') {
        let p = prefix.trim();
        if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiagBlockKind {
    PytestSection {
        in_captured: bool,
    },
    CargoTestSection,
    FailureBlock {
        is_test_case: bool,
        in_goroutine_stack: bool,
    },
    Line,
    ExitFooter,
}

#[derive(Clone, Copy)]
struct DiagBlock {
    kind: DiagBlockKind,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiagDisposition {
    SuppressOld,
    KeepNew,
    KeepGeneric,
    Skip,
}

fn line_starts_diagnostic_block(
    trimmed_lower: &str,
    new_items: &[Value],
    old_items: &[Value],
    shared_codes: &std::collections::HashSet<String>,
) -> bool {
    (!new_items.is_empty() && line_matches_identity(trimmed_lower, new_items))
        || (!old_items.is_empty() && line_matches_identity(trimmed_lower, old_items))
        || (!new_items.is_empty()
            && line_matches_code(trimmed_lower, new_items, Some(shared_codes)))
        || (!old_items.is_empty()
            && line_matches_code(trimmed_lower, old_items, Some(shared_codes)))
        || trimmed_lower.contains("error")
        || trimmed_lower.contains("failed")
        || trimmed_lower.contains("panic")
        || trimmed_lower.contains("fatal")
}

fn segment_diagnostic_blocks(
    lines: &[&str],
    new_items: &[Value],
    old_items: &[Value],
    shared_codes: &std::collections::HashSet<String>,
) -> Vec<DiagBlock> {
    let mut blocks = Vec::new();
    let mut active: Option<DiagBlock> = None;
    let mut in_summary_list = false;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("[exit ") && idx + 1 == lines.len() {
            if let Some(b) = active.take() {
                blocks.push(b);
            }
            in_summary_list = false;
            blocks.push(DiagBlock {
                kind: DiagBlockKind::ExitFooter,
                start: idx,
                end: idx + 1,
            });
            continue;
        }

        if let Some(mut b) = active {
            match b.kind {
                DiagBlockKind::PytestSection { in_captured } => {
                    if is_pytest_captured_subheader(trimmed) {
                        b.kind = DiagBlockKind::PytestSection { in_captured: true };
                        b.end = idx + 1;
                        active = Some(b);
                        continue;
                    }
                    let exit_section = is_pytest_failure_section_header(trimmed)
                        || is_pytest_banner_header(trimmed)
                        || is_cargo_test_section_header(trimmed)
                        || (!in_captured
                            && (trimmed.starts_with("FAILED ")
                                || trimmed.starts_with("FAIL ")
                                || trimmed.starts_with("--- FAIL:")
                                || trimmed.starts_with("error[")));
                    if !exit_section {
                        b.end = idx + 1;
                        active = Some(b);
                        continue;
                    }
                    blocks.push(b);
                    active = None;
                }
                DiagBlockKind::CargoTestSection => {
                    let exit_section = is_pytest_failure_section_header(trimmed)
                        || is_pytest_banner_header(trimmed)
                        || is_non_captured_dash_header(trimmed)
                        || trimmed == "failures:"
                        || trimmed.starts_with("test result:")
                        || trimmed.starts_with("FAILED ")
                        || trimmed.starts_with("FAIL ")
                        || trimmed.starts_with("FAIL\t")
                        || trimmed.starts_with("--- FAIL:")
                        || trimmed.starts_with("error[")
                        || (!trimmed.is_empty() && is_noisy_passing_line(trimmed));
                    if !exit_section {
                        b.end = idx + 1;
                        active = Some(b);
                        continue;
                    }
                    blocks.push(b);
                    active = None;
                }
                DiagBlockKind::FailureBlock {
                    is_test_case,
                    in_goroutine_stack,
                } => {
                    let force_exit = is_pytest_failure_section_header(trimmed)
                        || is_pytest_banner_header(trimmed)
                        || is_non_captured_dash_header(trimmed)
                        || trimmed == "failures:"
                        || trimmed.starts_with("test result:")
                        || is_test_case_header_line(trimmed)
                        || trimmed.starts_with("FAIL\t")
                        || trimmed.starts_with("error[")
                        || (!trimmed.is_empty() && is_noisy_passing_line(trimmed));
                    if force_exit {
                        blocks.push(b);
                        active = None;
                    } else if trimmed.is_empty() {
                        let keep_blank = (idx + 1..lines.len())
                            .find(|&j| !lines[j].trim().is_empty())
                            .is_some_and(|next_idx| {
                                let next_line = lines[next_idx];
                                let next_trimmed = next_line.trim();
                                let next_exit = next_trimmed.starts_with("[exit ")
                                    && next_idx + 1 == lines.len();
                                let next_force_exit =
                                    is_pytest_failure_section_header(next_trimmed)
                                        || is_pytest_banner_header(next_trimmed)
                                        || is_non_captured_dash_header(next_trimmed)
                                        || next_trimmed == "failures:"
                                        || next_trimmed.starts_with("test result:")
                                        || is_test_case_header_line(next_trimmed)
                                        || next_trimmed.starts_with("FAIL\t")
                                        || next_trimmed.starts_with("error[")
                                        || is_noisy_passing_line(next_trimmed);
                                let next_lower = next_trimmed.to_ascii_lowercase();
                                let next_is_test_case_detail = is_test_case
                                    && (next_lower.starts_with("error:")
                                        || next_lower.starts_with("fatal:")
                                        || next_lower.starts_with("panic:")
                                        || next_lower.starts_with("fatal error:")
                                        || next_lower.starts_with("runtime error:"));
                                !next_exit
                                    && !next_force_exit
                                    && ((is_failure_continuation_line(next_line, next_trimmed)
                                        && (is_test_case || !is_failure_header_line(next_trimmed)))
                                        || next_is_test_case_detail)
                            });
                        if keep_blank {
                            b.end = idx + 1;
                            active = Some(b);
                        } else {
                            blocks.push(b);
                            active = None;
                        }
                        continue;
                    } else if is_goroutine_header_line(trimmed) {
                        b.kind = DiagBlockKind::FailureBlock {
                            is_test_case,
                            in_goroutine_stack: true,
                        };
                        b.end = idx + 1;
                        active = Some(b);
                        continue;
                    } else if (is_failure_continuation_line(line, trimmed)
                        && (is_test_case
                            || line.starts_with(' ')
                            || line.starts_with('\t')
                            || !is_failure_header_line(trimmed)))
                        || (in_goroutine_stack && is_go_stack_frame_line(trimmed))
                    {
                        b.end = idx + 1;
                        active = Some(b);
                        continue;
                    } else {
                        let lower = trimmed.to_ascii_lowercase();
                        if (is_test_case || in_goroutine_stack)
                            && (lower.starts_with("error:")
                                || lower.starts_with("fatal:")
                                || lower.starts_with("panic:")
                                || lower.starts_with("fatal error:")
                                || lower.starts_with("runtime error:"))
                        {
                            b.end = idx + 1;
                            active = Some(b);
                            continue;
                        }
                        blocks.push(b);
                        active = None;
                    }
                }
                DiagBlockKind::Line | DiagBlockKind::ExitFooter => {
                    blocks.push(b);
                    active = None;
                }
            }
        }

        if trimmed == "failures:" {
            in_summary_list = true;
            continue;
        }
        if trimmed.is_empty() || is_noisy_passing_line(trimmed) {
            in_summary_list = false;
            continue;
        }
        if trimmed.starts_with("test result:") || is_pytest_banner_header(trimmed) {
            in_summary_list = false;
            blocks.push(DiagBlock {
                kind: DiagBlockKind::Line,
                start: idx,
                end: idx + 1,
            });
            continue;
        }
        if is_pytest_failure_section_header(trimmed) {
            in_summary_list = false;
            active = Some(DiagBlock {
                kind: DiagBlockKind::PytestSection { in_captured: false },
                start: idx,
                end: idx + 1,
            });
            continue;
        }
        if is_non_captured_dash_header(trimmed) {
            in_summary_list = false;
            active = Some(DiagBlock {
                kind: DiagBlockKind::CargoTestSection,
                start: idx,
                end: idx + 1,
            });
            continue;
        }
        if in_summary_list {
            blocks.push(DiagBlock {
                kind: DiagBlockKind::Line,
                start: idx,
                end: idx + 1,
            });
            continue;
        }
        if is_failure_header_line(trimmed) {
            active = Some(DiagBlock {
                kind: DiagBlockKind::FailureBlock {
                    is_test_case: is_test_case_header_line(trimmed),
                    in_goroutine_stack: false,
                },
                start: idx,
                end: idx + 1,
            });
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !is_failure_continuation_line(line, trimmed)
            && line_starts_diagnostic_block(&lower, new_items, old_items, shared_codes)
        {
            active = Some(DiagBlock {
                kind: DiagBlockKind::FailureBlock {
                    is_test_case: false,
                    in_goroutine_stack: false,
                },
                start: idx,
                end: idx + 1,
            });
            continue;
        }
        blocks.push(DiagBlock {
            kind: DiagBlockKind::Line,
            start: idx,
            end: idx + 1,
        });
    }

    if let Some(b) = active {
        blocks.push(b);
    }
    blocks
}

#[allow(clippy::too_many_arguments)]
fn classify_diagnostic_block(
    lines: &[&str],
    block: DiagBlock,
    new_items: &[Value],
    old_items: &[Value],
    shared_codes: &std::collections::HashSet<String>,
    new_only_files: &[String],
    old_only_files: &[String],
) -> DiagDisposition {
    let hdr_lower = lines[block.start].trim().to_ascii_lowercase();
    let hdr_new_id = !new_items.is_empty() && line_matches_identity(&hdr_lower, new_items);
    let hdr_old_id = !old_items.is_empty() && line_matches_identity(&hdr_lower, old_items);
    let hdr_new_sym = !new_items.is_empty() && line_matches_symbol_or_test(&hdr_lower, new_items);
    let hdr_old_sym = !old_items.is_empty() && line_matches_symbol_or_test(&hdr_lower, old_items);
    let hdr_new_only_file = line_matches_any_token(&hdr_lower, new_only_files);
    let hdr_old_only_file = line_matches_any_token(&hdr_lower, old_only_files);
    let hdr_new_unshared_code =
        !new_items.is_empty() && line_matches_code(&hdr_lower, new_items, Some(shared_codes));
    let hdr_old_unshared_code =
        !old_items.is_empty() && line_matches_code(&hdr_lower, old_items, Some(shared_codes));

    let mut any_new_id = false;
    let mut any_old_id = false;
    let mut any_new_sym = false;
    let mut any_old_sym = false;
    let mut any_new_only_file = false;
    let mut any_old_only_file = false;
    let mut any_generic_failure = false;

    for line in &lines[block.start..block.end] {
        let t = line.trim();
        if t.is_empty() || is_noisy_passing_line(t) {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if !new_items.is_empty() {
            any_new_id |= line_matches_identity(&lower, new_items);
            any_new_sym |= line_matches_symbol_or_test(&lower, new_items);
        }
        if !old_items.is_empty() {
            any_old_id |= line_matches_identity(&lower, old_items);
            any_old_sym |= line_matches_symbol_or_test(&lower, old_items);
        }
        any_new_only_file |= line_matches_any_token(&lower, new_only_files);
        any_old_only_file |= line_matches_any_token(&lower, old_only_files);
        any_generic_failure |= lower.contains("error")
            || lower.contains("failed")
            || lower.contains("panic")
            || lower.contains("fatal");
    }

    // Priority 1: Symbol/test disambiguation across whole block
    if any_old_sym && !any_new_sym && !any_new_only_file {
        return DiagDisposition::SuppressOld;
    }
    if any_new_sym && !any_old_sym && !any_old_only_file {
        return DiagDisposition::KeepNew;
    }

    // Priority 2: Whole-block identity
    if any_old_id && !any_new_id {
        return DiagDisposition::SuppressOld;
    }
    if any_new_id && !any_old_id {
        return DiagDisposition::KeepNew;
    }
    if any_new_id && any_old_id {
        if hdr_old_sym && !hdr_new_sym && !hdr_new_only_file {
            return DiagDisposition::SuppressOld;
        }
        if hdr_new_sym && !hdr_old_sym && !hdr_old_only_file {
            return DiagDisposition::KeepNew;
        }
        if hdr_old_id && !hdr_new_id {
            return DiagDisposition::SuppressOld;
        }
        if hdr_new_id && !hdr_old_id {
            return DiagDisposition::KeepNew;
        }
        if any_old_only_file && !any_new_only_file {
            return DiagDisposition::SuppressOld;
        }
        if any_new_only_file && !any_old_only_file {
            return DiagDisposition::KeepNew;
        }
        if hdr_old_unshared_code && !hdr_new_unshared_code {
            return DiagDisposition::SuppressOld;
        }
        if hdr_new_unshared_code && !hdr_old_unshared_code {
            return DiagDisposition::KeepNew;
        }
        return DiagDisposition::KeepNew;
    }

    // Priority 3: Header-only unshared error_code (never body lines)
    if hdr_old_unshared_code && !hdr_new_unshared_code {
        return DiagDisposition::SuppressOld;
    }
    if hdr_new_unshared_code && !hdr_old_unshared_code {
        return DiagDisposition::KeepNew;
    }

    // Priority 4: Generic unstructured failure fallback
    if any_generic_failure {
        return DiagDisposition::KeepGeneric;
    }
    DiagDisposition::Skip
}

fn trim_diagnostic_slice(
    raw_text: &str,
    new_items: &[Value],
    old_items: &[Value],
    max_bytes: usize,
) -> String {
    if raw_text.trim().is_empty() || max_bytes == 0 {
        return String::new();
    }
    let lines: Vec<&str> = raw_text.lines().collect();
    let new_codes = item_codes_lower(new_items);
    let old_codes = item_codes_lower(old_items);
    let shared_codes: std::collections::HashSet<String> =
        new_codes.intersection(&old_codes).cloned().collect();
    let new_files = item_files_lower(new_items);
    let old_files = item_files_lower(old_items);
    let new_only_files: Vec<String> = new_files.difference(&old_files).cloned().collect();
    let old_only_files: Vec<String> = old_files.difference(&new_files).cloned().collect();

    let blocks = segment_diagnostic_blocks(&lines, new_items, old_items, &shared_codes);
    // The last line says how the command ended. A model that is shown the text alone learns it
    // from nothing else, so the other lines leave room for it.
    let ending = blocks
        .iter()
        .find(|block| block.kind == DiagBlockKind::ExitFooter)
        .map(|block| lines[block.start]);
    let max_bytes = max_bytes.saturating_sub(ending.map_or(0, |line| line.len() + 1));
    let mut out = String::new();
    let mut budget_exhausted = false;

    for block in blocks {
        if block.kind == DiagBlockKind::ExitFooter {
            continue;
        }
        let disp = classify_diagnostic_block(
            &lines,
            block,
            new_items,
            old_items,
            &shared_codes,
            &new_only_files,
            &old_only_files,
        );
        if !matches!(
            disp,
            DiagDisposition::KeepNew | DiagDisposition::KeepGeneric
        ) {
            continue;
        }
        for line in &lines[block.start..block.end] {
            if line.trim().is_empty() || is_noisy_passing_line(line) {
                continue;
            }
            let sep = usize::from(!out.is_empty());
            if out.len() + sep + line.len() > max_bytes {
                budget_exhausted = true;
                break;
            }
            if sep > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        if budget_exhausted {
            break;
        }
    }
    if let Some(line) = ending {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

/// Format a compact structured diagnostic header and trimmed diagnostic slice
/// from `structured` (`failures`, `failing_on_base`, `diagnostics`) and `raw_text`.
/// Returns `None` when no structured failures or diagnostic enrichment are present.
pub fn format_diagnostic_report(structured: &Value, raw_text: &str) -> Option<String> {
    let diag = structured.get("diagnostics").filter(|v| v.is_object());
    let fob = structured.get("failing_on_base").filter(|v| v.is_object());
    let raw_failures = structured
        .get("failures")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut new_items: Vec<Value> = diag
        .and_then(|d| d.get("new_failures"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if new_items.is_empty() {
        if let Some(fob_new) = fob.and_then(|f| f.get("new")).and_then(Value::as_array) {
            new_items = fob_new.clone();
        } else {
            new_items = raw_failures;
        }
    }
    let old_items: Vec<Value> = fob
        .and_then(|f| f.get("old"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let base_suppressed = diag
        .and_then(|d| d.get("base_failures_suppressed"))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(old_items.len());
    let new_count = diag
        .and_then(|d| d.get("new_failures_count"))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(new_items.len());

    let decisions: Vec<&Value> = diag
        .and_then(|d| d.get("decisions"))
        .and_then(Value::as_array)
        .map(|a| a.iter().take(3).collect())
        .unwrap_or_default();
    let commits: Vec<&Value> = diag
        .and_then(|d| d.get("commits"))
        .and_then(Value::as_array)
        .map(|a| a.iter().take(3).collect())
        .unwrap_or_default();
    let lessons: Vec<&Value> = diag
        .and_then(|d| d.get("lessons"))
        .and_then(Value::as_array)
        .map(|a| a.iter().take(3).collect())
        .unwrap_or_default();

    if new_items.is_empty()
        && base_suppressed == 0
        && decisions.is_empty()
        && commits.is_empty()
        && lessons.is_empty()
    {
        return None;
    }

    let mut header = if base_suppressed > 0 || fob.is_some() {
        format!(
            "[diagnostics: {} new failure(s), {} base failure(s) suppressed]",
            new_count, base_suppressed
        )
    } else {
        format!("[diagnostics: {} failure(s)]", new_count)
    };

    if !commits.is_empty() {
        let cited: Vec<String> = commits
            .iter()
            .filter_map(|c| {
                let sha = c.get("sha").and_then(Value::as_str)?;
                let msg = c.get("message").and_then(Value::as_str).unwrap_or("");
                let short_msg: String = msg.chars().take(60).collect();
                Some(format!("{sha} {short_msg}").trim().to_string())
            })
            .collect();
        if !cited.is_empty() {
            header.push_str(&format!("\ncommits: {}", cited.join(" | ")));
        }
    }
    if !decisions.is_empty() {
        let cited: Vec<String> = decisions
            .iter()
            .filter_map(|d| d.get("summary").and_then(Value::as_str))
            .map(|s| s.chars().take(80).collect())
            .collect();
        if !cited.is_empty() {
            header.push_str(&format!("\ndecisions: {}", cited.join(" | ")));
        }
    }
    if !lessons.is_empty() {
        let cited: Vec<String> = lessons
            .iter()
            .filter_map(|l| {
                let title = l.get("title").and_then(Value::as_str)?;
                let prev = l.get("prevention").and_then(Value::as_str).unwrap_or("");
                if prev.is_empty() {
                    Some(title.chars().take(80).collect())
                } else {
                    Some(format!(
                        "{}: {}",
                        title.chars().take(50).collect::<String>(),
                        prev.chars().take(60).collect::<String>()
                    ))
                }
            })
            .collect();
        if !cited.is_empty() {
            header.push_str(&format!("\nlessons: {}", cited.join(" | ")));
        }
    }

    for item in new_items.iter().take(10) {
        let line = failure_label(item);
        if !line.is_empty() {
            header.push_str(&format!("\n- {line}"));
        }
    }
    if new_items.len() > 10 {
        header.push_str(&format!(
            "\n(+{} more new failure(s))",
            new_items.len() - 10
        ));
    }
    if base_suppressed > 0 {
        header.push_str(&format!(
            "\n(+{base_suppressed} base failure(s) suppressed)"
        ));
    }

    let raw_len = raw_text.len();
    // Monotonic piecewise-linear budget: preserve at least 512 bytes for short
    // outputs while keeping large noisy outputs well below 50% of raw bytes.
    let scaled_budget = (raw_len * 45 / 100).saturating_sub(header.len()).min(4096);
    let slice_budget = scaled_budget.max(512);
    let slice = trim_diagnostic_slice(raw_text, &new_items, &old_items, slice_budget);
    if slice.is_empty() {
        Some(header)
    } else {
        Some(format!("{header}\n{slice}"))
    }
}

/// A call's result from its answer (`{content, isError, structuredContent}`),
/// after `output` when there is some.
fn result_from(name: &str, data: &Value, output: String) -> ToolResult {
    let mut content: Vec<ContentItem> = match data.get("content") {
        None | Some(Value::Null) => Vec::new(),
        Some(items) => match serde_json::from_value(items.clone()) {
            Ok(items) => items,
            Err(_) => {
                return ToolResult::error(format!(
                    "{name} answered with content this client can't read"
                ))
            }
        },
    };
    if !output.is_empty() {
        content.insert(0, ContentItem::text(output));
    }
    let structured_content = data
        .get("structuredContent")
        .filter(|value| value.is_object())
        .cloned();
    if content.is_empty() && structured_content.is_none() {
        return ToolResult::error(format!("{name} answered with no result"));
    }
    let is_error = data
        .get("isError")
        .or_else(|| data.get("is_error"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(sc) = &structured_content {
        let raw_text = content
            .iter()
            .filter_map(|item| match item {
                ContentItem::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(formatted) = format_diagnostic_report(sc, &raw_text) {
            content = vec![ContentItem::text(formatted)];
        }
    }
    ToolResult {
        content,
        structured_content,
        is_error,
        meta: None,
    }
}

/// How long a successful `:prepare` keeps its checkout (at its base tree)
/// from being prepared again.
pub const PREWARM_DEDUP_TTL: Duration = Duration::from_secs(600);
const PREWARM_FAILURE_BACKOFF: Duration = Duration::from_secs(60);
const PREWARM_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const PREWARM_STREAM_TIMEOUT: Duration = Duration::from_secs(300);
const PREWARM_HINTS_BUDGET: Duration = Duration::from_secs(3);

/// Compute the worker workspace key (`repoKey`), matching `contextstream` `check_tool::repo_key` byte-for-byte.
pub fn prepare_repo_key(repo_name: &str, origin_sha256: &str) -> String {
    let base = repo_name
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    let lowered: String = base
        .chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let mut cleaned = String::new();
    let mut in_run = false;
    for c in lowered.chars() {
        if matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-') {
            cleaned.push(c);
            in_run = false;
        } else if !in_run {
            cleaned.push('-');
            in_run = true;
        }
    }
    let mut name = cleaned
        .trim_matches(|c| matches!(c, '-' | '.' | '_'))
        .to_string();
    if name.is_empty() {
        name = "repo".to_string();
    }
    if name.len() > 40 {
        name.truncate(40);
    }
    let prefix: String = origin_sha256.chars().take(8).collect();
    format!("{name}-{prefix}")
}

fn default_prewarm_dir() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| home.join(".contextstream").join("prewarm"))
}

fn prewarm_stamp_path(
    dir: &std::path::Path,
    repo_key: &str,
    base_tree: &str,
) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(
        format!("{repo_key}\0{base_tree}").as_bytes(),
    ));
    dir.join(format!("{digest}.stamp"))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn prewarm_dedup_active(stamp_path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(stamp_path) else {
        return false;
    };
    if !meta.is_file() {
        // Symlink or non-regular file: treat as blocked/active so we never write through symlinks.
        return true;
    }
    let Ok(text) = std::fs::read_to_string(stamp_path) else {
        return false;
    };
    let Some(until) = text.trim().parse::<u64>().ok() else {
        return false;
    };
    now_unix_secs() < until
}

fn write_prewarm_stamp(stamp_path: &std::path::Path, ttl: Duration) {
    use std::io::Write;
    let Some(parent) = stamp_path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    if std::fs::symlink_metadata(stamp_path).is_ok_and(|meta| !meta.is_file()) {
        return;
    }
    let until = now_unix_secs().saturating_add(ttl.as_secs().max(1));
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".prewarm-{}-{nonce}.tmp", std::process::id()));
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
    else {
        return;
    };
    if file.write_all(until.to_string().as_bytes()).is_err() || file.sync_all().is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    drop(file);
    if std::fs::rename(&tmp_path, stamp_path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
}

/// Asynchronously pre-warm the remote worker workspace for `folder`, silently ignoring all errors.
///
/// Whether a `:prepare` ran on the worker and succeeded: `false` when it was
/// not sent (switched off, no `check`, deduplicated, in flight elsewhere) or
/// failed. Only a `true` is followed by the long dedup TTL.
pub async fn fire_and_forget_prepare(
    client: &ContextStreamClient,
    session: &SessionManager,
    folder: &std::path::Path,
) -> bool {
    let dedup_dir = default_prewarm_dir();
    fire_and_forget_prepare_with(
        client,
        session,
        folder,
        dedup_dir.as_deref(),
        PREWARM_DEDUP_TTL,
    )
    .await
}

const PREWARM_INFLIGHT_TTL: Duration = Duration::from_secs(120);

/// How long a stamp that holds no complete time counts as a claim another
/// process is still writing: [`claim_prewarm_inflight`] writes its time just
/// after creating the file, so a stamp left empty or cut short for longer was
/// abandoned.
const PREWARM_CLAIM_WRITE_GRACE: Duration = Duration::from_secs(5);

/// Whether the regular stamp at `stamp_path` (`meta`) is a claim still being
/// written: changed within [`PREWARM_CLAIM_WRITE_GRACE`] of now, either side,
/// and holding no complete time. A complete time is one at or after the
/// stamp's own change, as every time written there is (now plus a TTL); a
/// time cut short by a write in progress has lost digits and falls decades
/// before.
fn prewarm_claim_being_written(stamp_path: &std::path::Path, meta: &std::fs::Metadata) -> bool {
    let Ok(changed) = meta.modified() else {
        return false;
    };
    let now = SystemTime::now();
    let recent = match now.duration_since(changed) {
        Ok(age) => age < PREWARM_CLAIM_WRITE_GRACE,
        Err(ahead) => ahead.duration() < PREWARM_CLAIM_WRITE_GRACE,
    };
    if !recent {
        return false;
    }
    let changed_secs = changed
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let complete = std::fs::read_to_string(stamp_path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .is_some_and(|until| until >= changed_secs);
    !complete
}

/// Whether the stamp at `stamp_path` (`meta`) may be removed to make room for
/// a new claim: a regular file that no other process is still writing and
/// whose time has passed. Its time is read again here, after the look
/// [`claim_prewarm_inflight`] took first: a claim another process created
/// just before that look can have been empty then and be complete and live
/// now, and it is held.
fn prewarm_stamp_may_go(stamp_path: &std::path::Path, meta: &std::fs::Metadata) -> bool {
    meta.is_file()
        && !prewarm_claim_being_written(stamp_path, meta)
        && !prewarm_dedup_active(stamp_path)
}

/// Atomically claim an in-flight prewarm stamp so concurrent hook spawns
/// (`SessionStart` + `PostToolUse`) never stack `:prepare` calls onto the same
/// remote workspace lock. Returns `false` if another live or recent prewarm
/// already holds the stamp.
fn claim_prewarm_inflight(stamp_path: &std::path::Path, inflight_ttl: Duration) -> bool {
    use std::io::Write;
    let Some(parent) = stamp_path.parent() else {
        return true;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return true;
    }
    if prewarm_dedup_active(stamp_path) {
        return false;
    }
    // Remove an expired regular stamp so `create_new` can race cleanly between
    // two processes starting at the same moment. A claim another process has
    // just created and not finished writing reads as no time, or as part of
    // one, and one it finished since the look above reads as a live time:
    // either way it is held, not expired.
    if let Ok(meta) = std::fs::symlink_metadata(stamp_path) {
        if !prewarm_stamp_may_go(stamp_path, &meta) {
            return false;
        }
        let _ = std::fs::remove_file(stamp_path);
    }
    let until = now_unix_secs().saturating_add(inflight_ttl.as_secs().max(1));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(stamp_path)
    {
        Ok(mut file) => {
            let _ = file.write_all(until.to_string().as_bytes());
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another concurrent caller won the race.
            false
        }
        Err(_) => true,
    }
}

/// Testable implementation of [`fire_and_forget_prepare`] with configurable dedup directory and TTL.
pub async fn fire_and_forget_prepare_with(
    client: &ContextStreamClient,
    session: &SessionManager,
    folder: &std::path::Path,
    dedup_dir: Option<&std::path::Path>,
    ttl: Duration,
) -> bool {
    if off_by(std::env::var(ENV_SWITCH).ok().as_deref()) {
        return false;
    }
    let Some(identity) = crate::domains::slipstream::caller_identity(client).await else {
        return false;
    };
    let Some(cache) = command_hints_for_run(client, session, &identity, PREWARM_HINTS_BUDGET).await
    else {
        return false;
    };
    if cache.tool_named("check").is_none() {
        return false;
    }
    let Ok(start) = CheckoutSnapshot::begin(folder).await else {
        return false;
    };
    // Check and claim the dedup stamp BEFORE taking a full checkout snapshot or
    // hitting the API so already-warmed checkouts exit in milliseconds and two
    // overlapping hooks never pile up on the worker's workspace lock.
    let base_tree = start.base_tree().await;
    let repo_key = prepare_repo_key(start.repo_name(), start.origin_sha256());
    let stamp_path = dedup_dir.map(|dir| prewarm_stamp_path(dir, &repo_key, &base_tree));
    if let Some(path) = stamp_path.as_deref() {
        let inflight_ttl = ttl.min(PREWARM_INFLIGHT_TTL);
        if !claim_prewarm_inflight(path, inflight_ttl) {
            return false;
        }
    }
    let failure_backoff = ttl.min(PREWARM_FAILURE_BACKOFF);
    let checkout_identity = start.identity();
    let Ok(snapshot) = start.complete().await else {
        if let Some(path) = stamp_path.as_deref() {
            write_prewarm_stamp(path, failure_backoff);
        }
        return false;
    };
    let languages = mcp_client::remote_checks::local_language_ids(&snapshot.root);
    let mut arguments = serde_json::json!({
        "command": ":prepare",
        "prepare": true,
        "wait_seconds": 5,
    });
    if !languages.is_empty() {
        arguments["languages"] = serde_json::json!(languages);
    }
    let mut body = serde_json::json!({
        "arguments": arguments,
        "checkout": checkout_identity,
    });
    if let Some(workspace) = workspace_of(client, session).await {
        body["workspace_id"] = Value::String(workspace);
    }

    let Ok(answer) = client
        .hosted_tool_call("check", &body, PREWARM_CALL_TIMEOUT)
        .await
    else {
        if let Some(path) = stamp_path.as_deref() {
            write_prewarm_stamp(path, failure_backoff);
        }
        return false;
    };
    if !answer.is_success() {
        if let Some(path) = stamp_path.as_deref() {
            write_prewarm_stamp(path, failure_backoff);
        }
        return false;
    }
    let Ok(call) = stream_call(&answer.data) else {
        if let Some(path) = stamp_path.as_deref() {
            write_prewarm_stamp(path, failure_backoff);
        }
        return false;
    };
    let (events, _inbox) = tokio::sync::mpsc::unbounded_channel();
    let succeeded = match tokio::time::timeout(
        PREWARM_STREAM_TIMEOUT,
        drive_stream(&call, &snapshot, Delivery::ToolResult, events),
    )
    .await
    {
        Ok(Ok(frame)) => {
            frame.get("ran").and_then(Value::as_bool) == Some(true) && exit_of(&frame) == Some(0)
        }
        _ => false,
    };
    if let Some(path) = stamp_path.as_deref() {
        write_prewarm_stamp(path, if succeeded { ttl } else { failure_backoff });
    }
    succeeded
}

const SPECULATIVE_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const SPECULATIVE_STREAM_TIMEOUT: Duration = Duration::from_secs(120);
pub fn speculative_opt_in(identity: &str, api_url: &str) -> bool {
    if command_hints::switched_off(std::env::var(ENV_SWITCH).ok().as_deref()) {
        return false;
    }
    let Some(cache) = command_hints::read(identity, api_url) else {
        return false;
    };
    if !cache.is_fresh(KNOWN_TTL) || cache.tool_named("check").is_none() {
        return false;
    }
    local_speculative_override().unwrap_or(cache.speculative_checks == Some(true))
}

pub fn local_speculative_override() -> Option<bool> {
    match std::env::var(command_hints::SPECULATIVE_ENV_SWITCH)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "0" | "off" | "no" | "false" => Some(false),
        "1" | "on" | "yes" | "true" => Some(true),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeculativeCallStatus {
    Completed {
        ran: bool,
        exit: Option<i64>,
        credits: u32,
    },
    RateLimited {
        status: u16,
    },
    NotStarted,
    Failed,
}

/// Run one debounced speculative `check` using a pre-captured `CheckoutSnapshot`
/// without reading or updating `CheckMarker::OutOfCredits` (`credit_cooldown`).
pub async fn run_speculative_check_with_snapshot(
    client: &ContextStreamClient,
    session: &SessionManager,
    snapshot: &CheckoutSnapshot,
    cwd_rel: &str,
    command: &str,
    credit_limit: u32,
) -> SpeculativeCallStatus {
    let mut arguments = serde_json::json!({
        "command": command.trim(),
        "speculative": true,
        "speculative_credit_limit": credit_limit,
        "wait_seconds": 1,
    });
    if local_speculative_override() == Some(true) {
        arguments["speculative_local_opt_in"] = Value::Bool(true);
    }
    let norm_cwd = cwd_rel.trim().trim_matches('/');
    if !norm_cwd.is_empty() {
        arguments["cwd"] = Value::String(norm_cwd.to_string());
    }
    let mut body = serde_json::json!({
        "arguments": arguments,
        "checkout": snapshot.identity(),
    });
    if let Some(workspace) = workspace_of(client, session).await {
        body["workspace_id"] = Value::String(workspace);
    }
    let answer = match client
        .hosted_tool_call("check", &body, SPECULATIVE_CALL_TIMEOUT)
        .await
    {
        Ok(answer) => answer,
        Err(_) => return SpeculativeCallStatus::NotStarted,
    };
    if matches!(answer.status, 402 | 429) {
        return SpeculativeCallStatus::RateLimited {
            status: answer.status,
        };
    }
    // Older servers do not promise a maximum price. Never open their stream on a local budget.
    let Some(limit) = answer
        .data
        .pointer("/call/speculative_credit_limit")
        .and_then(Value::as_u64)
        .filter(|n| *n <= u64::from(credit_limit))
    else {
        return SpeculativeCallStatus::NotStarted;
    };
    let Some(price) = answer
        .data
        .pointer("/call/credits_per_10s")
        .and_then(Value::as_u64)
    else {
        return SpeculativeCallStatus::NotStarted;
    };
    let Ok(call) = stream_call(&answer.data) else {
        return SpeculativeCallStatus::NotStarted;
    };
    if !answer.is_success() || call.request["speculative"] != true {
        return SpeculativeCallStatus::NotStarted;
    }
    let (events, _inbox) = tokio::sync::mpsc::unbounded_channel();
    match tokio::time::timeout(
        SPECULATIVE_STREAM_TIMEOUT,
        drive_stream(&call, snapshot, Delivery::ToolResult, events),
    )
    .await
    {
        Ok(Ok(frame)) => {
            let ran = frame["ran"].as_bool() == Some(true);
            let exit = frame["exit"].as_i64();
            let credits = if frame["ran"] == false || frame["cache"] == "hit" || exit == Some(75) {
                0
            } else if let Some(seconds) = frame["ran_seconds"].as_f64().filter(|s| *s >= 0.0) {
                // Same millisecond rounding and whole-credit ceiling as gateway usage and billing.
                let ms = (seconds * 1000.0).round() as u64;
                ms.saturating_mul(price).div_ceil(10_000).min(limit)
            } else {
                limit
            };
            SpeculativeCallStatus::Completed {
                ran,
                exit,
                credits: credits as u32,
            }
        }
        _ => SpeculativeCallStatus::Failed,
    }
}

#[cfg(test)]
#[path = "hosted_tools_tests.rs"]
mod tests;

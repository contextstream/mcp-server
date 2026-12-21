//! An agent's handle, human title, canonical role, and cross-device identity.
//!
//! Coordination v3 supports 3-tier identity:
//! 1. **Explicit**: human `title` (spaces allowed, e.g. `"Lead Architect"`) or
//!    handle (`"cc-qa"`) and canonical `role` (`orchestrator`, `facilitator`,
//!    `designer`, `architect`, `product`, `researcher`, `engineer`, `reviewer`,
//!    `qa`, `devops`, `security`, `general`).
//! 2. **Inferred**: derived from explicit title/handle or server-side Bison
//!    classification of branch/repo/activity.
//! 3. **Fallback**: deterministic `fallback_label` (e.g. `"claude-code · devbox · mcp-server/main"`)
//!    so untitled agents work seamlessly everywhere.
//!
//! Hooks, stdio servers, and the hosted HTTP gateway derive identity via the
//! same helpers so a share/message reaches the agent whichever transport
//! registered its session.

use std::path::Path;

/// Canonical Coordination v3 role slugs.
pub const CANONICAL_ROLES: &[&str] = &[
    "orchestrator",
    "facilitator",
    "designer",
    "architect",
    "product",
    "researcher",
    "engineer",
    "reviewer",
    "qa",
    "devops",
    "security",
    "general",
];

/// Normalize an explicit role string or common synonym into a canonical role slug.
pub fn normalize_canonical_role(raw: &str) -> Option<&'static str> {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ':' | ',' | ';'))
        .trim()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        return None;
    }
    let stripped = cleaned.strip_prefix("agent-").unwrap_or(&cleaned);
    let collapsed: String = stripped
        .split(|c: char| c.is_whitespace() || matches!(c, '_' | '/'))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    match collapsed.as_str() {
        "orchestrator" | "orch" | "coord" | "coordinator" | "lead" | "team-lead" | "manager"
        | "commander" | "conductor" | "swarm-coordinator" => Some("orchestrator"),
        "facilitator" | "fac" | "scrum" | "scrum-master" | "moderator" | "program-manager" => {
            Some("facilitator")
        }
        "designer" | "design" | "ui" | "ux" | "ui-ux" | "product-designer" | "ux-designer"
        | "visual-designer" => Some("designer"),
        "architect"
        | "arch"
        | "systems-architect"
        | "staff-architect"
        | "principal-architect"
        | "solutions-architect"
        | "tech-architect" => Some("architect"),
        "product" | "pm" | "product-manager" | "po" | "product-owner" | "spec" => Some("product"),
        "researcher" | "research" | "analyst" | "investigator" | "explorer" | "discovery" => {
            Some("researcher")
        }
        "engineer" | "eng" | "dev" | "developer" | "coder" | "swe" | "software-engineer"
        | "frontend" | "backend" | "fullstack" | "full-stack" | "mobile" | "worker" | "builder"
        | "implementer" => Some("engineer"),
        "reviewer" | "review" | "code-reviewer" | "auditor" | "verifier" | "checker" => {
            Some("reviewer")
        }
        "qa" | "test" | "tester" | "quality" | "sdet" | "qa-engineer" | "e2e" => Some("qa"),
        "devops" | "ops" | "sre" | "infra" | "infrastructure" | "platform" | "deploy"
        | "release" | "ci" | "cd" => Some("devops"),
        "security" | "sec" | "appsec" | "infosec" | "secops" | "security-engineer" => {
            Some("security")
        }
        "general" | "assistant" | "agent" | "generalist" | "helper" => Some("general"),
        _ => None,
    }
}

/// Infer a canonical role slug from a human title or handle such as
/// `"Lead Architect"` -> `Some("architect")`, `"QA Engineer"` -> `Some("qa")`,
/// `"cc-qa"` -> `Some("qa")`, `"mcp-eng2"` -> `Some("engineer")`.
pub fn infer_role_from_title(title: &str) -> Option<&'static str> {
    if let Some(exact) = normalize_canonical_role(title) {
        return Some(exact);
    }
    let tokens: Vec<String> = title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let lowered = part.to_ascii_lowercase();
            // Strip trailing instance numbers like `eng2` -> `eng`, `qa1` -> `qa`.
            let trimmed = lowered.trim_end_matches(|c: char| c.is_ascii_digit());
            if trimmed.len() >= 2 {
                trimmed.to_string()
            } else {
                lowered
            }
        })
        .collect();
    if tokens.is_empty() {
        return None;
    }

    // Specific roles take precedence over broad ones (e.g. "QA Engineer" -> "qa",
    // "Lead Architect" -> "architect", "Product Designer" -> "designer").
    const PRIORITY_ORDER: &[&str] = &[
        "designer",
        "architect",
        "security",
        "qa",
        "reviewer",
        "researcher",
        "devops",
        "facilitator",
        "product",
        "orchestrator",
        "engineer",
        "general",
    ];
    let matched: Vec<&'static str> = tokens
        .iter()
        .filter_map(|token| normalize_canonical_role(token))
        .collect();
    for preferred in PRIORITY_ORDER {
        if matched.contains(preferred) {
            return Some(*preferred);
        }
    }
    None
}

/// Normalize a human-readable agent title (spaces allowed, e.g. `"Lead Architect"`).
/// Single-token scratch folder names like `agent-cc-qa.Cz5v` still strip the
/// `agent-` prefix and temp suffix.
pub fn normalize_agent_title(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ':' | ',' | ';'))
        .trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.chars().count() > 80 {
        return None;
    }
    if !collapsed.contains(' ') && collapsed.to_ascii_lowercase().starts_with("agent-") {
        if let Some(handle) = normalize_agent_handle(&collapsed) {
            return Some(handle);
        }
    }
    Some(collapsed)
}

/// A raw handle in its canonical slug form: `agent-cc-qa.Cz5v` and `Agent-CC-QA`
/// both become `cc-qa`. `None` for an empty or implausible one.
pub fn normalize_agent_handle(raw: &str) -> Option<String> {
    let mut token = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ':' | ',' | ';'))
        .trim();
    if token.is_empty() {
        return None;
    }
    if let Some((stem, suffix)) = token.rsplit_once('.') {
        if stem.to_ascii_lowercase().starts_with("agent-")
            && (3..=10).contains(&suffix.len())
            && suffix.chars().all(|c| c.is_ascii_alphanumeric())
        {
            token = stem;
        }
    }
    let lowered = token.to_ascii_lowercase();
    let stripped = lowered.strip_prefix("agent-").unwrap_or(&lowered);
    let candidate = if !stripped.is_empty() {
        stripped
    } else {
        lowered.as_str()
    };
    (candidate.len() <= 64
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    .then(|| candidate.to_string())
}

/// Normalize a device identifier (UUID or opaque token up to 128 chars).
pub fn normalize_device_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')))
    .then(|| trimmed.to_string())
}

/// Normalize a human-readable device name (up to 64 chars).
pub fn normalize_device_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(64).collect();
    (!truncated.is_empty()).then_some(truncated)
}

/// Normalize an OS label (`linux`, `macos`, `windows`, etc.).
pub fn normalize_device_os(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    (!trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    .then_some(trimmed)
}

/// What this machine is called in coordination: the name the person gave it
/// (`CONTEXTSTREAM_DEVICE_NAME`), else its system and the first four
/// characters of its random machine ID (`Linux 7680`), so that a person with
/// two machines can tell them apart. Never the hostname, which can name a
/// person or a company: docs/data-handling.md says it is not sent. Only for
/// local processes (stdio/hooks/watch).
pub fn local_device_name() -> Option<String> {
    device_name_from(
        std::env::var("CONTEXTSTREAM_DEVICE_NAME").ok().as_deref(),
        crate::ContextStreamClient::local_machine_id().as_deref(),
        local_device_os(),
    )
}

fn device_name_from(chosen: Option<&str>, machine_id: Option<&str>, os: &str) -> Option<String> {
    if let Some(name) = chosen.and_then(normalize_device_name) {
        return Some(name);
    }
    let system = match os {
        "linux" => "Linux",
        "macos" => "Mac",
        "windows" => "Windows",
        other => other,
    };
    let start: String = machine_id?.chars().take(4).collect();
    normalize_device_name(&format!("{system} {start}"))
}

/// This machine's operating system name (`linux`, `macos`, `windows`, ...).
pub fn local_device_os() -> &'static str {
    std::env::consts::OS
}

/// This process's slug handle: `CONTEXTSTREAM_AGENT_NAME` (or `AGENT_NAME`), else
/// a working folder named `agent-<handle>` (one scratch folder per agent).
pub fn agent_handle(folder: Option<&str>) -> Option<String> {
    let env = ["CONTEXTSTREAM_AGENT_NAME", "AGENT_NAME"]
        .into_iter()
        .find_map(|key| {
            std::env::var(key)
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    agent_handle_from(env.as_deref(), folder)
}

/// This process's human title: `CONTEXTSTREAM_AGENT_TITLE`, else
/// `CONTEXTSTREAM_AGENT_NAME` / `AGENT_NAME` (preserving spaces), else an
/// `agent-<handle>` folder.
pub fn agent_title(folder: Option<&str>) -> Option<String> {
    let env = [
        "CONTEXTSTREAM_AGENT_TITLE",
        "CONTEXTSTREAM_AGENT_NAME",
        "AGENT_NAME",
    ]
    .into_iter()
    .find_map(|key| {
        std::env::var(key)
            .ok()
            .and_then(|value| normalize_agent_title(&value))
    });
    env.or_else(|| agent_handle_of_folder(folder))
}

/// The handle a working folder named `agent-<handle>` gives, without this
/// process's environment: for a server that serves other people's sessions
/// (the hosted gateway), whose own environment says nothing about them.
pub fn agent_handle_of_folder(folder: Option<&str>) -> Option<String> {
    agent_handle_from(None, folder)
}

/// The header a hosted client names its agent handle in.
pub const HEADER: &str = "X-ContextStream-Agent-Name";
pub const HEADER_LOWERCASE: &str = "x-contextstream-agent-name";

/// The header a hosted client sends its human agent title (spaces allowed) in.
pub const HEADER_TITLE: &str = "X-ContextStream-Agent-Title";
pub const HEADER_TITLE_LOWERCASE: &str = "x-contextstream-agent-title";

/// The headers a hosted client sends its cross-device identity in.
pub const HEADER_DEVICE_ID: &str = "X-ContextStream-Device-Id";
pub const HEADER_DEVICE_ID_LOWERCASE: &str = "x-contextstream-device-id";
pub const HEADER_DEVICE_NAME: &str = "X-ContextStream-Device-Name";
pub const HEADER_DEVICE_NAME_LOWERCASE: &str = "x-contextstream-device-name";
pub const HEADER_DEVICE_OS: &str = "X-ContextStream-Device-Os";
pub const HEADER_DEVICE_OS_LOWERCASE: &str = "x-contextstream-device-os";

/// Device metadata sent via HTTP headers by a remote client.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceHeaders {
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub device_os: Option<String>,
}

impl DeviceHeaders {
    pub fn is_empty(&self) -> bool {
        self.device_id.is_none() && self.device_name.is_none() && self.device_os.is_none()
    }
}

tokio::task_local! {
    /// The handle the request in hand named in [`HEADER`], in its canonical
    /// form. Set by the hosted transport only.
    static TASK_HEADER_HANDLE: String;
    /// The human title the request in hand named in [`HEADER_TITLE`].
    static TASK_HEADER_TITLE: String;
    /// The device identity headers the request in hand sent.
    static TASK_DEVICE_HEADERS: DeviceHeaders;
}

/// Run a future for a request whose client named its agent `handle`.
pub async fn run_with_header_handle<F, Fut>(handle: String, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    TASK_HEADER_HANDLE.scope(handle, f()).await
}

/// Run a future for a request whose client named its agent title `title`.
pub async fn run_with_header_title<F, Fut>(title: String, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    TASK_HEADER_TITLE.scope(title, f()).await
}

/// Run a future for a request carrying cross-device headers.
pub async fn run_with_device_headers<F, Fut>(headers: DeviceHeaders, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    TASK_DEVICE_HEADERS.scope(headers, f()).await
}

/// The handle the request in hand named in [`HEADER`]. `None` outside a
/// hosted request and for a request that named none.
pub fn header_handle() -> Option<String> {
    TASK_HEADER_HANDLE.try_with(Clone::clone).ok()
}

/// The human title the request in hand named in [`HEADER_TITLE`].
pub fn header_title() -> Option<String> {
    TASK_HEADER_TITLE.try_with(Clone::clone).ok()
}

/// The device headers the request in hand carried.
pub fn header_device_headers() -> Option<DeviceHeaders> {
    TASK_DEVICE_HEADERS.try_with(Clone::clone).ok()
}

pub fn header_device_id() -> Option<String> {
    header_device_headers().and_then(|d| d.device_id)
}

pub fn header_device_name() -> Option<String> {
    header_device_headers().and_then(|d| d.device_name)
}

pub fn header_device_os() -> Option<String> {
    header_device_headers().and_then(|d| d.device_os)
}

/// A hosted caller's handle: the name its client sent in [`HEADER`], else an
/// `agent-<name>` folder its session named. The gateway's own environment
/// says nothing about the caller and is never read.
pub fn agent_handle_of_caller(folder: Option<&str>) -> Option<String> {
    header_handle().or_else(|| agent_handle_of_folder(folder))
}

/// A hosted caller's human title: [`HEADER_TITLE`], else [`HEADER`], else an
/// `agent-<name>` folder. Never reads the gateway's own environment.
pub fn agent_title_of_caller(folder: Option<&str>) -> Option<String> {
    header_title()
        .or_else(header_handle)
        .or_else(|| agent_handle_of_folder(folder))
}

/// Resolved cross-device + agent identity for either a local (stdio/hook) or
/// hosted (HTTP gateway) caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerAgentIdentity {
    pub handle: Option<String>,
    pub title: Option<String>,
    pub role: Option<&'static str>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub device_os: Option<String>,
    pub transport: &'static str,
}

/// Resolve the caller's agent + device identity safely for the active transport.
/// On HTTP (`is_http == true`), the gateway process's own environment and
/// machine-id are NEVER read.
pub fn resolve_caller_identity(
    is_http: bool,
    folder: Option<&str>,
    local_machine_id: Option<String>,
) -> CallerAgentIdentity {
    if is_http {
        let handle = agent_handle_of_caller(folder);
        let title = agent_title_of_caller(folder);
        let role = title
            .as_deref()
            .and_then(infer_role_from_title)
            .or_else(|| handle.as_deref().and_then(infer_role_from_title));
        let device = header_device_headers().unwrap_or_default();
        CallerAgentIdentity {
            handle,
            title,
            role,
            device_id: device.device_id,
            device_name: device.device_name,
            device_os: device.device_os,
            transport: "http",
        }
    } else {
        let handle = header_handle().or_else(|| agent_handle(folder));
        let title = header_title()
            .or_else(|| agent_title(folder))
            .or_else(|| handle.clone());
        let role = title
            .as_deref()
            .and_then(infer_role_from_title)
            .or_else(|| handle.as_deref().and_then(infer_role_from_title));
        let device = header_device_headers().unwrap_or_default();
        CallerAgentIdentity {
            handle,
            title,
            role,
            device_id: device.device_id.or(local_machine_id),
            device_name: device.device_name.or_else(local_device_name),
            device_os: device
                .device_os
                .or_else(|| Some(local_device_os().to_string())),
            transport: "stdio",
        }
    }
}

/// Deterministic, non-empty fallback label for untitled agents, matching the
/// Coordination v3 contract: `"<harness> · <device_name> · <repo/branch>"`.
/// Never empty, never `"Unnamed agent"` or `"Teammate"`.
pub fn fallback_label(
    harness: Option<&str>,
    device_name: Option<&str>,
    repo_name: Option<&str>,
    branch: Option<&str>,
    session_id: Option<&str>,
) -> String {
    fn clean(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(h) = clean(harness) {
        parts.push(h.to_string());
    }
    if let Some(d) = clean(device_name) {
        parts.push(d.to_string());
    }
    match (clean(repo_name), clean(branch)) {
        (Some(repo), Some(br)) => parts.push(format!("{repo}/{br}")),
        (Some(repo), None) => parts.push(repo.to_string()),
        (None, Some(br)) => parts.push(br.to_string()),
        (None, None) => {}
    }
    if parts.is_empty() {
        if let Some(sid) = clean(session_id) {
            let short: String = sid.chars().take(8).collect();
            return format!("mcp · session-{short}");
        }
        return "mcp · local-session".to_string();
    }
    parts.join(" · ")
}

fn agent_handle_from(env: Option<&str>, folder: Option<&str>) -> Option<String> {
    if let Some(handle) = env.and_then(normalize_agent_handle) {
        return Some(handle);
    }
    let base = Path::new(folder?.trim_end_matches('/'))
        .file_name()?
        .to_str()?;
    if !base.to_ascii_lowercase().starts_with("agent-") {
        return None;
    }
    normalize_agent_handle(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_comes_from_the_environment_or_an_agent_folder() {
        assert_eq!(
            normalize_agent_handle("agent-cc-qa.Cz5v").as_deref(),
            Some("cc-qa")
        );
        assert_eq!(normalize_agent_handle("QA-B").as_deref(), Some("qa-b"));
        assert_eq!(
            agent_handle_from(Some("qa-b"), Some("/tmp/agent-qa-a")).as_deref(),
            Some("qa-b")
        );
        assert_eq!(
            agent_handle_from(None, Some("/tmp/x/agent-mcp-eng2c/")).as_deref(),
            Some("mcp-eng2c")
        );
        assert_eq!(agent_handle_from(None, Some("/home/dev/project")), None);
        assert_eq!(agent_handle_from(None, None), None);
        assert_eq!(
            agent_handle_of_folder(Some("/tmp/x/agent-mcp-eng2c")).as_deref(),
            Some("mcp-eng2c")
        );
        assert_eq!(agent_handle_of_folder(Some("/home/dev/project")), None);
    }

    #[test]
    fn canonical_roles_and_human_titles_normalize_cleanly() {
        assert_eq!(
            normalize_canonical_role("Orchestrator"),
            Some("orchestrator")
        );
        assert_eq!(
            normalize_canonical_role("coordinator"),
            Some("orchestrator")
        );
        assert_eq!(
            normalize_canonical_role("Scrum Master"),
            Some("facilitator")
        );
        assert_eq!(normalize_canonical_role("UI/UX"), Some("designer"));
        assert_eq!(
            normalize_canonical_role("Systems Architect"),
            Some("architect")
        );
        assert_eq!(normalize_canonical_role("PM"), Some("product"));
        assert_eq!(normalize_canonical_role("analyst"), Some("researcher"));
        assert_eq!(normalize_canonical_role("backend"), Some("engineer"));
        assert_eq!(normalize_canonical_role("code-reviewer"), Some("reviewer"));
        assert_eq!(normalize_canonical_role("sdet"), Some("qa"));
        assert_eq!(normalize_canonical_role("SRE"), Some("devops"));
        assert_eq!(normalize_canonical_role("appsec"), Some("security"));
        assert_eq!(normalize_canonical_role("generalist"), Some("general"));
        assert_eq!(normalize_canonical_role("unknown-thing"), None);

        assert_eq!(infer_role_from_title("Lead Architect"), Some("architect"));
        assert_eq!(infer_role_from_title("Product Designer"), Some("designer"));
        assert_eq!(infer_role_from_title("QA Engineer"), Some("qa"));
        assert_eq!(infer_role_from_title("cc-qa"), Some("qa"));
        assert_eq!(infer_role_from_title("mcp-eng2"), Some("engineer"));
        assert_eq!(
            normalize_agent_title("  Lead   Architect  ").as_deref(),
            Some("Lead Architect")
        );
        assert_eq!(
            normalize_agent_title("agent-cc-qa.Cz5v").as_deref(),
            Some("cc-qa")
        );
        assert_eq!(normalize_agent_title("bad\ntitle"), None);
    }

    /// The hostname is not a part of it: neither when the person chose a name
    /// nor when they did not.
    #[test]
    fn a_device_is_called_what_its_person_chose_else_a_neutral_name() {
        let id = Some("550e8400-e29b-41d4-a716-446655440000");
        for (chosen, id, os, name) in [
            (
                Some("  Office   desktop "),
                id,
                "linux",
                Some("Office desktop"),
            ),
            (
                Some("Office desktop"),
                None,
                "linux",
                Some("Office desktop"),
            ),
            (None, id, "linux", Some("Linux 550e")),
            (Some("   "), id, "macos", Some("Mac 550e")),
            (Some("bad\nname"), id, "windows", Some("Windows 550e")),
            (None, id, "freebsd", Some("freebsd 550e")),
            (None, None, "linux", None),
        ] {
            assert_eq!(device_name_from(chosen, id, os).as_deref(), name);
        }
    }

    #[test]
    fn fallback_label_is_always_deterministic_and_non_empty() {
        assert_eq!(
            fallback_label(
                Some("claude-code"),
                Some("devbox"),
                Some("mcp-server"),
                Some("main"),
                Some("sess-12345678")
            ),
            "claude-code · devbox · mcp-server/main"
        );
        assert_eq!(
            fallback_label(None, None, None, None, Some("550e8400-e29b-41d4")),
            "mcp · session-550e8400"
        );
        assert_eq!(
            fallback_label(None, None, None, None, None),
            "mcp · local-session"
        );
    }

    #[tokio::test]
    async fn a_hosted_caller_is_named_by_its_header_else_by_its_folder() {
        assert_eq!(
            agent_handle_of_caller(Some("/tmp/agent-qa-a")).as_deref(),
            Some("qa-a")
        );
        assert_eq!(agent_handle_of_caller(None), None);
        let (with_folder, alone, read) =
            run_with_header_handle("floor-live-runs".to_string(), || async {
                (
                    agent_handle_of_caller(Some("/tmp/agent-qa-a")),
                    agent_handle_of_caller(None),
                    header_handle(),
                )
            })
            .await;
        // The client's own name wins over a folder, as the environment does
        // on a local server.
        assert_eq!(with_folder.as_deref(), Some("floor-live-runs"));
        assert_eq!(alone.as_deref(), Some("floor-live-runs"));
        assert_eq!(read.as_deref(), Some("floor-live-runs"));
        // Outside a request that named one: nothing.
        assert_eq!(header_handle(), None);

        // Hosted identity uses headers and never leaks local machine-id.
        let identity = run_with_header_title("Lead Architect".to_string(), || async {
            run_with_device_headers(
                DeviceHeaders {
                    device_id: Some("dev-abc".to_string()),
                    device_name: Some("mbp-pro".to_string()),
                    device_os: Some("macos".to_string()),
                },
                || async {
                    resolve_caller_identity(true, None, Some("gateway-host-id".to_string()))
                },
            )
            .await
        })
        .await;
        assert_eq!(identity.title.as_deref(), Some("Lead Architect"));
        assert_eq!(identity.role, Some("architect"));
        assert_eq!(identity.device_id.as_deref(), Some("dev-abc"));
        assert_eq!(identity.device_name.as_deref(), Some("mbp-pro"));
        assert_eq!(identity.device_os.as_deref(), Some("macos"));
        assert_eq!(identity.transport, "http");

        // Hosted caller with no headers gets None for device_id (never gateway host's machine_id).
        let bare = resolve_caller_identity(true, None, Some("gateway-host-id".to_string()));
        assert_eq!(bare.device_id, None);
    }
}

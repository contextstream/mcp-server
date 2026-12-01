//! Limited mode: the stdio server without credentials.
//!
//! Instead of a dead process, the agent gets a real MCP session with exactly
//! two tools: a lightweight `init` that explains the state and offers the
//! ways to start (a guest trial first, then the browser, then inline email +
//! SMS), and `account`, which performs them. Once credentials are saved the
//! stdio transport swaps in the full tool set and sends
//! `notifications/tools/list_changed` when the client was told at initialize
//! that tools may change (`server::run_limited_server_with_registry`); other
//! clients are told to reconnect the server.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use mcp_session::SessionManager;
use mcp_tools::registry::{ToolHandler, ToolRegistry};
use mcp_tools::schema::SchemaBuilder;
use mcp_types::{
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Config, Result,
};
use serde_json::{json, Value};

use crate::account_tool::{
    detect_credentials_source, AccountTool, AccountToolMode, ACCOUNT_TOOL_NAME,
    RECONNECT_INSTRUCTIONS, SETUP_REQUIRED_MARKER,
};

pub const LIMITED_MODE_TOOLS: [&str; 2] = ["init", ACCOUNT_TOOL_NAME];

/// The connection prompt shown by limited `init`.
pub const CONNECT_PROMPT: &str = "ContextStream is installed but not connected yet. Try it now as a guest with no sign-up, continue securely in your browser, or create an account here using email and SMS verification.";

/// Set by the stdio transport when this client was told at initialize that
/// tools may change, so a connect can turn the full tool set on in place.
static LIVE_TOOL_SWAP: AtomicBool = AtomicBool::new(false);
/// Set by `account` after credentials were saved; taken by the transport.
static FULL_MODE_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn set_live_tool_swap_available(available: bool) {
    LIVE_TOOL_SWAP.store(available, Ordering::SeqCst);
}

/// Whether saving credentials turns the full tool set on in this session.
pub fn live_tool_swap_available() -> bool {
    LIVE_TOOL_SWAP.load(Ordering::SeqCst)
}

/// Ask the transport to switch to the full tool set after this call.
pub fn request_full_mode() {
    FULL_MODE_REQUESTED.store(true, Ordering::SeqCst);
}

/// Whether a switch was requested (clears the request).
pub fn take_full_mode_request() -> bool {
    FULL_MODE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// What the agent is told happens to the tools once an account is connected.
pub fn after_connect_sentence() -> String {
    if live_tool_swap_available() {
        "Once connected, all ContextStream tools turn on in this session; nothing to restart."
            .to_string()
    } else {
        format!("Once connected: {RECONNECT_INSTRUCTIONS}")
    }
}

/// Stand-in `init` for limited mode. Cheap, never fails, and every result is
/// an access gate so runtime readiness never treats it as grounding.
pub struct LimitedInitTool {
    metadata: ToolMetadata,
    api_url: String,
}

impl LimitedInitTool {
    pub fn new(config: &Config) -> Self {
        Self {
            metadata: ToolMetadata {
                name: "init".to_string(),
                title: "Initialize Session".to_string(),
                description: "Initialize a ContextStream session. This server is not connected to an \
                    account yet; init explains the connection routes. Call it FIRST in every conversation."
                    .to_string(),
                category: ToolCategory::Session,
                annotations: ToolAnnotations::read_only(),
                is_pro: false,
                required_tier: None,
            },
            api_url: config.api_url.trim_end_matches('/').to_string(),
        }
    }

    fn result(&self) -> ToolResult {
        let source = detect_credentials_source();
        let text = format!(
            "{SETUP_REQUIRED_MARKER} {CONNECT_PROMPT}\n\n\
             Offer the user these three ways to start as a short numbered list in plain words, guest \
             first, and let them choose:\n\
             1. Try it now, no sign-up: free trial credits, ready in seconds. Call \
             account(action=\"start_guest\"). Everything they do in the trial is kept if they later \
             create a free account.\n\
             2. Continue in the browser: sign in, or create an account. Call \
             account(action=\"connect_browser\"), show the user the link and code it returns, then call \
             account(action=\"connect_poll\") once they have approved it.\n\
             3. Email + SMS, here in the chat: only if account(action=\"status\") lists it as \
             available; then follow the account tool's steps. Do NOT ask for an email address or phone \
             number unless the user picks this option.\n\n\
             For someone who just wants to see what ContextStream does, suggest option 1. \
             Credentials are saved by the server itself and never appear in this chat. {after}",
            after = after_connect_sentence(),
        );
        ToolResult::with_structured(
            text,
            json!({
                "status": "setup_required",
                "mode": "limited",
                "routes": ["guest", "browser", "email"],
                "credentials_source": source,
                "api_url": self.api_url,
                "live_tool_swap": live_tool_swap_available(),
                "next": "account(action=\"start_guest\") or account(action=\"connect_browser\")",
            }),
        )
    }
}

#[async_trait]
impl ToolHandler for LimitedInitTool {
    async fn execute(&self, _input: Value) -> Result<ToolResult> {
        Ok(self.result())
    }

    fn metadata(&self) -> &ToolMetadata {
        &self.metadata
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Initialize a ContextStream session (limited mode: not connected yet)")
            .string(
                "folder_path",
                "Absolute path to the project folder (accepted for compatibility; used after connecting).",
                false,
            )
            .string("context_hint", "The user's first message (accepted for compatibility).", false)
            .boolean("allow_no_workspace", "Accepted for compatibility.", false)
            .build()
    }
}

/// Registry with exactly `init` and `account`.
pub fn build_limited_registry(config: &Config, session: Arc<SessionManager>) -> ToolRegistry {
    let mut registry = ToolRegistry::new(config);
    registry.set_session_manager(session);
    registry.register("init", Arc::new(LimitedInitTool::new(config)));
    registry.register(
        ACCOUNT_TOOL_NAME,
        Arc::new(AccountTool::new(config, AccountToolMode::Limited)),
    );
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_client::ContextStreamClient;

    fn limited_config() -> Config {
        Config {
            api_key: None,
            jwt: None,
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn limited_registry_has_exactly_init_and_account() {
        let config = limited_config();
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(SessionManager::new(client, config.clone()));
        let registry = build_limited_registry(&config, session);
        let mut names: Vec<String> = registry
            .list()
            .into_iter()
            .map(|tool| tool.metadata.name.clone())
            .collect();
        names.sort();
        let mut expected: Vec<String> = LIMITED_MODE_TOOLS.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(names, expected);
    }

    #[tokio::test]
    async fn limited_init_is_an_access_gate_with_both_routes() {
        let tool = LimitedInitTool::new(&limited_config());
        let result = tool
            .execute(json!({"folder_path": "/tmp/x"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(mcp_tools::registry::tool_result_is_access_gate(&result));
        let text = result
            .content
            .iter()
            .filter_map(|c| match c {
                mcp_types::tool::ContentItem::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains("connect_browser"));
        assert!(text.contains("Do NOT ask for an email address or phone number"));
        // The guest trial is offered first.
        let guest = text.find("start_guest").expect("guest route offered");
        let browser = text.find("connect_browser").unwrap();
        let email = text.find("Email + SMS").unwrap();
        assert!(guest < browser && browser < email, "{text}");
        let structured = result.structured_content.clone().unwrap_or_default();
        if !structured.is_null() {
            assert_eq!(structured["routes"], json!(["guest", "browser", "email"]));
        }
        assert!(!text.contains('!'));
    }

    #[test]
    fn full_mode_requests_are_taken_once() {
        request_full_mode();
        assert!(take_full_mode_request());
        assert!(!take_full_mode_request());
    }
}
